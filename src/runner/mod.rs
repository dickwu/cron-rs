pub mod executor;
pub mod hooks;
pub mod lock;
pub mod retry;

use std::path::Path;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tracing::{error, info, warn};

use crate::db;
use crate::db::helpers::now_timestamp;
use crate::db::output::{max_output_bytes, OutputWriter};
use crate::models::{ConcurrencyPolicy, HookType, JobRun, JobRunStatus};
use executor::{OutputEvent, OutputSender, OutputStream};

/// Run a task by ID. This is the entry point called by the systemd service unit.
/// Returns the final exit code (0 for success, 1 for failure/timeout).
pub async fn run_task(task_id: &str, task_name: &str, db_path: &str) -> anyhow::Result<i32> {
    info!(task_id = %task_id, task_name = %task_name, "Starting task runner");

    // 1. Open DB connection
    let database = db::Database::new(Path::new(db_path)).await?;
    let conn = database.connect().await?;

    // 2. Read task config from DB
    let task = match db::tasks::get_by_id(&conn, task_id).await {
        Ok(t) => t,
        Err(db::helpers::DbError::NotFound) => {
            error!(
                task_id = %task_id,
                task_name = %task_name,
                "Task '{}' not found in database",
                task_name
            );
            return Err(anyhow::anyhow!(
                "Task '{}' (id: {}) not found in database",
                task_name,
                task_id
            ));
        }
        Err(e) => {
            error!(
                task_id = %task_id,
                task_name = %task_name,
                "Failed to read task config: {}",
                e
            );
            return Err(e.into());
        }
    };

    // Same directory as the generated units' `lock_key` flocks (the unit
    // passes CRON_RS_LOCK_DIR explicitly so both always agree).
    let lock_dir = crate::systemd::unit_gen::lock_dir(db_path);

    // 3. Check concurrency policy
    let _lock_guard;
    match task.concurrency_policy {
        ConcurrencyPolicy::Skip => {
            match lock::try_acquire_lock(&lock_dir, task_id)? {
                Some(guard) => {
                    _lock_guard = Some(guard);
                    info!(
                        task_name = %task_name,
                        "Lock acquired for task (skip policy)"
                    );
                }
                None => {
                    // Another instance is running; skip this execution
                    info!(
                        task_name = %task_name,
                        "Task already running, skipping (skip policy)"
                    );

                    // Insert a skipped job_run record
                    let skipped_run = JobRun {
                        id: String::new(),
                        task_id: task_id.to_string(),
                        started_at: String::new(),
                        finished_at: Some(now_timestamp()),
                        exit_code: None,
                        stdout: String::new(),
                        stderr: String::new(),
                        status: JobRunStatus::Skipped,
                        attempt: 1,
                        duration_ms: Some(0),
                    };
                    if let Err(e) = db::runs::create_job_run(&conn, &skipped_run).await {
                        warn!(
                            task_name = %task_name,
                            "Failed to record skipped run: {}",
                            e
                        );
                    }
                    return Ok(0);
                }
            }
        }
        ConcurrencyPolicy::Allow => {
            // Try to get the lock, but proceed even without it
            match lock::try_acquire_lock(&lock_dir, task_id) {
                Ok(Some(guard)) => {
                    _lock_guard = Some(guard);
                }
                _ => {
                    _lock_guard = None;
                    info!(
                        task_name = %task_name,
                        "Proceeding without exclusive lock (allow policy)"
                    );
                }
            }
        }
        ConcurrencyPolicy::Queue => {
            // Blocking acquire — wait until the lock is available
            let guard = lock::acquire_lock(&lock_dir, task_id)?;
            _lock_guard = Some(guard);
            info!(
                task_name = %task_name,
                "Lock acquired for task (queue policy)"
            );
        }
    }

    // 4. Insert job_run record with status='running'
    let mut job_run = JobRun {
        id: String::new(),
        task_id: task_id.to_string(),
        started_at: String::new(),
        finished_at: None,
        exit_code: None,
        stdout: String::new(),
        stderr: String::new(),
        status: JobRunStatus::Running,
        attempt: 1,
        duration_ms: None,
    };

    job_run = match db::runs::create_job_run(&conn, &job_run).await {
        Ok(r) => r,
        Err(e) => {
            error!(
                task_name = %task_name,
                "Failed to create job_run record: {}",
                e
            );
            return Err(e.into());
        }
    };

    // Record this process's PID so the daemon's orphan sweep can tell a dead
    // runner from a live one (covers systemd and detached trigger runs alike).
    if let Err(e) = db::runs::set_runner_pid(&conn, &job_run.id, std::process::id() as i64).await {
        warn!(
            job_run_id = %job_run.id,
            "Failed to record runner pid: {}",
            e
        );
    }

    info!(
        task_name = %task_name,
        job_run_id = %job_run.id,
        "Job run created, executing command: {}",
        task.command
    );

    // Output is streamed from the executor's pipes to a consumer that
    // appends only the new bytes to `run_output` (batched about once a
    // second), instead of rewriting a 1 MB tail into the job_runs row.
    let (out_tx, out_rx) = mpsc::channel::<OutputEvent>(64);
    let consumer = spawn_output_consumer(database.clone(), job_run.id.clone(), out_rx);

    // 5-8. Execute with retry loop. Every attempt appends to the same output
    // (separated by a marker line) so earlier attempts are not lost.
    let mut attempt = 1;
    let (final_status, fire_exhausted) = loop {
        info!(
            task_name = %task_name,
            attempt = attempt,
            "Executing command (attempt {})",
            attempt
        );
        if attempt > 1 {
            send_marker(
                &out_tx,
                OutputStream::Stdout,
                format!("\n[cron-rs] --- attempt {attempt} ---\n"),
            )
            .await;
        }

        let result =
            executor::execute_command(&task.command, task.timeout_secs, Some(out_tx.clone())).await;
        job_run.attempt = attempt;

        let failure = match result {
            Ok(cmd_result) => {
                job_run.exit_code = Some(cmd_result.exit_code);
                job_run.duration_ms = Some(cmd_result.duration_ms);
                if cmd_result.timed_out {
                    warn!(task_name = %task_name, "Command timed out on attempt {}", attempt);
                    send_marker(
                        &out_tx,
                        OutputStream::Stderr,
                        format!(
                            "\n[cron-rs] attempt {attempt} timed out after {}s\n",
                            task.timeout_secs.unwrap_or(0)
                        ),
                    )
                    .await;
                    Some(JobRunStatus::Timeout)
                } else if cmd_result.exit_code == 0 {
                    info!(task_name = %task_name, "Command succeeded on attempt {}", attempt);
                    None
                } else {
                    warn!(
                        task_name = %task_name,
                        exit_code = cmd_result.exit_code,
                        "Command failed with exit code {} on attempt {}",
                        cmd_result.exit_code,
                        attempt
                    );
                    Some(JobRunStatus::Failed)
                }
            }
            Err(e) => {
                // The command could not even be started; retrying won't help.
                error!(
                    task_name = %task_name,
                    "Command execution error on attempt {}: {}",
                    attempt,
                    e
                );
                send_marker(
                    &out_tx,
                    OutputStream::Stderr,
                    format!("Execution error: {e}\n"),
                )
                .await;
                break (JobRunStatus::Failed, false);
            }
        };

        let Some(status) = failure else {
            break (JobRunStatus::Success, false);
        };

        let next_attempt = attempt + 1;
        // `max_retries = N` means up to N retries, i.e. N + 1 attempts.
        // (Previously the next attempt number was passed here, which gave
        // only N attempts in total.)
        if retry::should_retry(task.max_retries, attempt) {
            info!(
                task_name = %task_name,
                "Will retry (attempt {}/{})",
                next_attempt,
                task.max_retries + 1
            );
            flush_output(&out_tx).await;
            job_run.status = JobRunStatus::Retrying;
            if let Err(e) = db::runs::update_job_run(&conn, &job_run).await {
                error!(task_name = %task_name, "Failed to update job_run: {}", e);
            }
            retry::sleep_with_backoff(task.retry_delay_secs, attempt).await;
            attempt = next_attempt;
            continue;
        }

        error!(
            task_name = %task_name,
            "Giving up after {} attempt(s) ({})",
            attempt,
            status
        );
        // Timeouts count as failures for retry purposes: they retry and fire
        // on_retry_exhausted exactly like a non-zero exit.
        break (status, true);
    };

    // Persist every remaining byte before the terminal status becomes
    // visible, so readers that see a finished run see its full output.
    drop(out_tx);
    if let Err(e) = consumer.await {
        warn!("output consumer task failed: {e}");
    }

    job_run.status = final_status.clone();
    job_run.finished_at = Some(now_timestamp());
    if let Err(e) = db::runs::update_job_run(&conn, &job_run).await {
        error!(task_name = %task_name, "Failed to update job_run: {}", e);
    }

    let ctx = HookContext {
        task_id: &task.id,
        task_name,
        run: &job_run,
    };
    if final_status == JobRunStatus::Success {
        run_hooks_by_type(&conn, &ctx, HookType::Success, db_path).await;
        Ok(0)
    } else {
        run_hooks_by_type(&conn, &ctx, HookType::Failure, db_path).await;
        if fire_exhausted {
            run_hooks_by_type(&conn, &ctx, HookType::RetryExhausted, db_path).await;
        }
        Ok(1)
    }
}

/// How often buffered output is written to the database.
const OUTPUT_FLUSH_INTERVAL: Duration = Duration::from_millis(1000);
/// Flush early once this much output is buffered.
const OUTPUT_FLUSH_BYTES: usize = 256 * 1024;

/// Spawn the task that appends streamed output to `run_output`. It exits once
/// every [`OutputSender`] is dropped, after writing whatever is still buffered.
fn spawn_output_consumer(
    database: db::Database,
    run_id: String,
    mut rx: mpsc::Receiver<OutputEvent>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let conn = match database.connect().await {
            Ok(c) => Some(c),
            Err(e) => {
                warn!("output consumer: db connect failed: {e}");
                None
            }
        };
        let mut writer = OutputWriter::new(&run_id, max_output_bytes());
        let mut pending: Vec<(OutputStream, Vec<u8>)> = Vec::new();
        let mut pending_bytes = 0usize;
        let mut ticker = tokio::time::interval(OUTPUT_FLUSH_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        async fn flush(
            conn: &Option<libsql::Connection>,
            writer: &mut OutputWriter,
            pending: &mut Vec<(OutputStream, Vec<u8>)>,
            pending_bytes: &mut usize,
        ) {
            if pending.is_empty() {
                return;
            }
            if let Some(conn) = conn {
                if let Err(e) = writer.append(conn, pending).await {
                    warn!("output consumer: append failed: {e}");
                }
            }
            pending.clear();
            *pending_bytes = 0;
        }

        loop {
            tokio::select! {
                ev = rx.recv() => match ev {
                    None => {
                        flush(&conn, &mut writer, &mut pending, &mut pending_bytes).await;
                        break;
                    }
                    Some(OutputEvent::Chunk(stream, data)) => {
                        pending_bytes += data.len();
                        pending.push((stream, data));
                        if pending_bytes >= OUTPUT_FLUSH_BYTES {
                            flush(&conn, &mut writer, &mut pending, &mut pending_bytes).await;
                        }
                    }
                    Some(OutputEvent::Flush(ack)) => {
                        flush(&conn, &mut writer, &mut pending, &mut pending_bytes).await;
                        let _ = ack.send(());
                    }
                },
                _ = ticker.tick() => {
                    flush(&conn, &mut writer, &mut pending, &mut pending_bytes).await;
                }
            }
        }
    })
}

async fn send_marker(tx: &OutputSender, stream: OutputStream, text: String) {
    let _ = tx.send(OutputEvent::Chunk(stream, text.into_bytes())).await;
}

/// Wait until everything sent so far has been written to the database.
async fn flush_output(tx: &OutputSender) {
    let (ack_tx, ack_rx) = oneshot::channel();
    if tx.send(OutputEvent::Flush(ack_tx)).await.is_ok() {
        let _ = ack_rx.await;
    }
}

/// What a hook is told about the run that triggered it.
pub struct HookContext<'a> {
    pub task_id: &'a str,
    pub task_name: &'a str,
    pub run: &'a JobRun,
}

impl HookContext<'_> {
    /// Environment passed to hook commands.
    pub fn env(&self, hook_type: &HookType) -> Vec<(String, String)> {
        vec![
            ("CRON_RS_TASK_ID".into(), self.task_id.to_string()),
            ("CRON_RS_TASK_NAME".into(), self.task_name.to_string()),
            ("CRON_RS_RUN_ID".into(), self.run.id.clone()),
            ("CRON_RS_RUN_STATUS".into(), self.run.status.to_string()),
            (
                "CRON_RS_EXIT_CODE".into(),
                self.run
                    .exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_default(),
            ),
            ("CRON_RS_ATTEMPT".into(), self.run.attempt.to_string()),
            (
                "CRON_RS_DURATION_MS".into(),
                self.run
                    .duration_ms
                    .map(|d| d.to_string())
                    .unwrap_or_default(),
            ),
            ("CRON_RS_HOOK_TYPE".into(), hook_type.to_string()),
        ]
    }
}

/// Helper to fetch hooks of a given type and execute them.
async fn run_hooks_by_type(
    conn: &libsql::Connection,
    ctx: &HookContext<'_>,
    hook_type: HookType,
    db_path: &str,
) {
    let task_id = ctx.task_id;
    let task_name = ctx.task_name;
    let job_run_id = ctx.run.id.as_str();
    let mut matched_hooks = match db::hooks::get_by_type(conn, task_id, &hook_type).await {
        Ok(task_hooks) => task_hooks,
        Err(e) => {
            warn!(
                task_name = %task_name,
                "Failed to fetch task-scoped {} hooks: {}",
                hook_type,
                e
            );
            Vec::new()
        }
    };

    match db::hooks::get_global_by_type(conn, &hook_type).await {
        Ok(global_hooks) => matched_hooks.extend(global_hooks),
        Err(e) => {
            warn!(
                task_name = %task_name,
                "Failed to fetch global {} hooks: {}",
                hook_type,
                e
            );
        }
    }

    if !matched_hooks.is_empty() {
        info!(
            task_name = %task_name,
            hook_type = %hook_type,
            count = matched_hooks.len(),
            "Running {} hooks",
            hook_type
        );
        if let Err(e) =
            hooks::execute_hooks(&matched_hooks, job_run_id, db_path, &ctx.env(&hook_type)).await
        {
            warn!(
                task_name = %task_name,
                "Error executing {} hooks: {}",
                hook_type,
                e
            );
        }
    }
}
