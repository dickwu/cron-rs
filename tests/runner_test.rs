use std::path::PathBuf;

use cron_rs::db;
use cron_rs::models::task::ConcurrencyPolicy;
use cron_rs::models::*;
use cron_rs::runner;
use cron_rs::runner::executor;
use cron_rs::runner::retry;

/// Create a temp DB path with a unique name.
fn temp_db_path() -> PathBuf {
    let id = uuid::Uuid::new_v4();
    let dir = PathBuf::from(format!("/tmp/cron-rs-test-{id}"));
    std::fs::create_dir_all(&dir).expect("Failed to create test directory");
    dir.join("cron-rs.db")
}

/// Create and initialize a fresh test database, returning (Database, path_string).
async fn setup_db() -> (db::Database, PathBuf) {
    let path = temp_db_path();
    let database = db::Database::new(&path)
        .await
        .expect("Failed to create database");
    database
        .run_migrations()
        .await
        .expect("Failed to run migrations");
    (database, path)
}

fn cleanup_db(path: &PathBuf) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(format!("{}-wal", path.display()));
    let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    if let Some(parent) = path.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
}

fn make_test_task(name: &str, command: &str) -> Task {
    Task {
        id: String::new(),
        name: name.to_string(),
        command: command.to_string(),
        schedule: "*-*-* *:00:00".to_string(),
        tags: Vec::new(),
        description: "test task".to_string(),
        enabled: true,
        max_retries: 0,
        retry_delay_secs: 5,
        timeout_secs: None,
        concurrency_policy: ConcurrencyPolicy::Skip,
        lock_key: None,
        sandbox_profile: None,
        created_at: String::new(),
        updated_at: String::new(),
    }
}

// T5: Command succeeds -> status='success'
#[tokio::test]
async fn t5_command_succeeds_status_success() {
    let (database, path) = setup_db().await;
    let conn = database.connect().await.unwrap();

    let task = make_test_task("success-task", "echo hello && exit 0");
    let created = db::tasks::create(&conn, &task).await.unwrap();

    let db_path_str = path.to_str().unwrap();
    let exit_code = runner::run_task(&created.id, &created.name, db_path_str)
        .await
        .unwrap();
    assert_eq!(exit_code, 0, "Successful command should return exit code 0");

    // Verify the run record in DB
    let runs = db::runs::list_job_run_summaries(&conn, Some(&created.id), None, None, None, None)
        .await
        .unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, JobRunStatus::Success);
    assert_eq!(runs[0].exit_code, Some(0));

    cleanup_db(&path);
}

// T6: Command fails -> status='failed'
#[tokio::test]
async fn t6_command_fails_status_failed() {
    let (database, path) = setup_db().await;
    let conn = database.connect().await.unwrap();

    let task = make_test_task("fail-task", "exit 1");
    let created = db::tasks::create(&conn, &task).await.unwrap();

    let db_path_str = path.to_str().unwrap();
    let exit_code = runner::run_task(&created.id, &created.name, db_path_str)
        .await
        .unwrap();
    assert_eq!(exit_code, 1, "Failed command should return exit code 1");

    let runs = db::runs::list_job_run_summaries(&conn, Some(&created.id), None, None, None, None)
        .await
        .unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, JobRunStatus::Failed);
    assert_eq!(runs[0].exit_code, Some(1));

    cleanup_db(&path);
}

// T10: stdout/stderr captured correctly
#[tokio::test]
async fn t10_stdout_stderr_captured() {
    let result =
        executor::execute_command("echo stdout_content; echo stderr_content >&2", None, None)
            .await
            .unwrap();

    assert_eq!(result.exit_code, 0);
    assert!(
        result.stdout.contains("stdout_content"),
        "stdout should contain 'stdout_content', got: '{}'",
        result.stdout
    );
    assert!(
        result.stderr.contains("stderr_content"),
        "stderr should contain 'stderr_content', got: '{}'",
        result.stderr
    );
    assert!(!result.timed_out);
    assert!(result.duration_ms >= 0);
}

// T8: Retry succeeds on 2nd attempt (counter file approach)
#[tokio::test]
async fn t8_retry_succeeds_on_second_attempt() {
    let (database, path) = setup_db().await;
    let conn = database.connect().await.unwrap();

    // Use a counter file: fail on first run, succeed on second
    let counter_file = format!("/tmp/cron-rs-retry-test-{}", uuid::Uuid::new_v4());
    let command = format!(
        "if [ -f '{}' ]; then exit 0; else touch '{}'; exit 1; fi",
        counter_file, counter_file
    );

    let mut task = make_test_task("retry-task", &command);
    task.max_retries = 2;
    task.retry_delay_secs = 1; // Short delay for tests
    let created = db::tasks::create(&conn, &task).await.unwrap();

    let db_path_str = path.to_str().unwrap();
    let exit_code = runner::run_task(&created.id, &created.name, db_path_str)
        .await
        .unwrap();
    assert_eq!(exit_code, 0, "Should succeed on retry");

    // Verify the run ended as success after retrying
    let runs = db::runs::list_job_run_summaries(&conn, Some(&created.id), None, None, None, None)
        .await
        .unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, JobRunStatus::Success);
    assert_eq!(runs[0].attempt, 2, "Should have succeeded on attempt 2");

    // Cleanup
    let _ = std::fs::remove_file(&counter_file);
    cleanup_db(&path);
}

#[tokio::test]
async fn global_success_hooks_execute_for_task_runs() {
    let (database, path) = setup_db().await;
    let conn = database.connect().await.unwrap();

    let task = make_test_task("global-hook-success-task", "echo hello && exit 0");
    let created = db::tasks::create(&conn, &task).await.unwrap();

    let hook = Hook {
        id: String::new(),
        task_id: None,
        hook_type: HookType::Success,
        command: "echo global_success_hook".to_string(),
        timeout_secs: Some(5),
        run_order: 0,
        created_at: String::new(),
    };
    db::hooks::create(&conn, &hook).await.unwrap();

    let db_path_str = path.to_str().unwrap();
    let exit_code = runner::run_task(&created.id, &created.name, db_path_str)
        .await
        .unwrap();
    assert_eq!(exit_code, 0);

    let runs = db::runs::list_job_run_summaries(&conn, Some(&created.id), None, None, None, None)
        .await
        .unwrap();
    assert_eq!(runs.len(), 1);

    let hook_runs = db::runs::list_hook_runs(&conn, &runs[0].id).await.unwrap();
    assert_eq!(hook_runs.len(), 1);
    assert_eq!(hook_runs[0].status, HookRunStatus::Success);
    assert!(hook_runs[0].stdout.contains("global_success_hook"));

    cleanup_db(&path);
}

// Retry logic unit tests
#[test]
fn test_should_retry_no_retries() {
    assert!(
        !retry::should_retry(0, 1),
        "0 max_retries means no retries at all"
    );
    assert!(!retry::should_retry(0, 2));
}

#[test]
fn test_should_retry_with_retries() {
    // max_retries=3 means attempts 1,2,3 are ok, attempt 4 is not
    assert!(retry::should_retry(3, 1));
    assert!(retry::should_retry(3, 2));
    assert!(retry::should_retry(3, 3));
    assert!(!retry::should_retry(3, 4));
}

#[test]
fn test_retry_delay_exponential_backoff() {
    // base_delay_secs=5
    assert_eq!(retry::retry_delay_secs(5, 1), 5); // 5 * 2^0
    assert_eq!(retry::retry_delay_secs(5, 2), 10); // 5 * 2^1
    assert_eq!(retry::retry_delay_secs(5, 3), 20); // 5 * 2^2
    assert_eq!(retry::retry_delay_secs(5, 4), 40); // 5 * 2^3
}

#[test]
fn test_retry_delay_capped_at_3600() {
    assert_eq!(retry::retry_delay_secs(1000, 5), 3600);
    assert_eq!(retry::retry_delay_secs(1, 30), 3600);
}

#[test]
fn test_retry_delay_minimum_base() {
    // Base delay of 0 is treated as 1
    assert_eq!(retry::retry_delay_secs(0, 1), 1);
    assert_eq!(retry::retry_delay_secs(-5, 1), 1);
}

// Test executor: command timeout
#[tokio::test]
async fn test_executor_command_timeout() {
    let result = executor::execute_command("sleep 60", Some(1), None)
        .await
        .unwrap();

    assert!(result.timed_out, "Command should have timed out");
    assert_eq!(result.exit_code, -1);
}

// Test executor: successful command
#[tokio::test]
async fn test_executor_successful_command() {
    let result = executor::execute_command("echo test_output", None, None)
        .await
        .unwrap();

    assert_eq!(result.exit_code, 0);
    assert!(!result.timed_out);
    assert!(result.stdout.contains("test_output"));
    assert!(result.duration_ms >= 0);
}

// Test executor: failing command
#[tokio::test]
async fn test_executor_failing_command() {
    let result = executor::execute_command("exit 42", None, None)
        .await
        .unwrap();

    assert_eq!(result.exit_code, 42);
    assert!(!result.timed_out);
}

// Executor streams output chunks while the command is still running, not
// only once it finishes; with a sender nothing is buffered in the result.
#[tokio::test]
async fn test_executor_streams_chunks() {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<executor::OutputEvent>(16);

    let handle = tokio::spawn(async move {
        executor::execute_command("echo START; sleep 1; echo END >&2", None, Some(tx)).await
    });

    // The first chunk must arrive before the command finishes.
    let first = tokio::time::timeout(std::time::Duration::from_millis(800), rx.recv())
        .await
        .expect("chunk should stream before the command exits")
        .unwrap();
    match first {
        executor::OutputEvent::Chunk(executor::OutputStream::Stdout, data) => {
            assert_eq!(data, b"START\n")
        }
        other => panic!("unexpected event {other:?}"),
    }
    let mut rest = Vec::new();
    while let Some(ev) = rx.recv().await {
        rest.push(ev);
    }
    assert!(rest.iter().any(|e| matches!(
        e,
        executor::OutputEvent::Chunk(executor::OutputStream::Stderr, d) if d == b"END\n"
    )));

    let result = handle.await.unwrap().unwrap();
    assert_eq!(result.exit_code, 0);
    assert!(
        result.stdout.is_empty(),
        "streamed output is not duplicated in memory"
    );
}

// Timeouts kill the whole process group (including background children).
#[tokio::test]
async fn test_executor_timeout_kills_process_group() {
    let marker = std::env::temp_dir().join(format!("cron-rs-pg-{}", uuid::Uuid::new_v4()));
    let cmd = format!("(sleep 3; touch {}) & sleep 30", marker.display());
    let result = executor::execute_command(&cmd, Some(1), None)
        .await
        .unwrap();
    assert!(result.timed_out);
    assert_eq!(result.exit_code, -1);
    assert!(result.duration_ms < 10_000);
    tokio::time::sleep(std::time::Duration::from_millis(3500)).await;
    assert!(
        !marker.exists(),
        "background child should have been killed with the group"
    );
}

// Hook commands get the run context as environment variables.
#[tokio::test]
async fn test_executor_passes_env() {
    let env = vec![("CRON_RS_RUN_STATUS".to_string(), "failed".to_string())];
    let result =
        executor::execute_command_with_env("printf %s \"$CRON_RS_RUN_STATUS\"", None, &env, None)
            .await
            .unwrap();
    assert_eq!(result.stdout, "failed");
}

async fn read_all(
    conn: &libsql::Connection,
    run_id: &str,
    stream: db::output::LogStream,
) -> String {
    db::output::read_log(
        conn,
        run_id,
        stream,
        Some(0),
        Some(db::output::MAX_LOG_LIMIT),
        None,
    )
    .await
    .unwrap()
    .data
}

// Full runner path: partial output is visible in the DB while the run is still
// in flight (drives the dashboard's live terminal), and the final write is
// complete once it finishes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_run_task_persists_partial_output_while_running() {
    let (database, path) = setup_db().await;
    let conn = database.connect().await.unwrap();

    // START prints immediately; END only after a 3s sleep.
    let task = make_test_task("live-task", "echo START; sleep 3; echo END");
    let created = db::tasks::create(&conn, &task).await.unwrap();

    let db_path_str = path.to_str().unwrap().to_string();
    let run_handle = {
        let id = created.id.clone();
        let name = created.name.clone();
        tokio::spawn(async move { runner::run_task(&id, &name, &db_path_str).await })
    };

    // After the run starts and the ~1s tailer flushes — but before END at ~3s —
    // the DB row should already carry the partial output.
    tokio::time::sleep(std::time::Duration::from_millis(1800)).await;
    let mid = db::runs::list_job_run_summaries(&conn, Some(&created.id), None, None, None, None)
        .await
        .unwrap();
    assert_eq!(mid.len(), 1, "run row should exist while running");
    assert_eq!(
        mid[0].status,
        JobRunStatus::Running,
        "run should still be in flight"
    );
    let partial = read_all(&conn, &mid[0].id, db::output::LogStream::Stdout).await;
    assert!(
        partial.contains("START"),
        "partial output should be visible mid-run, got: {partial:?}"
    );
    assert!(
        !partial.contains("END"),
        "END must not appear before the command finishes, got: {partial:?}"
    );

    // Let it finish and confirm the authoritative final output landed.
    let exit = run_handle.await.unwrap().unwrap();
    assert_eq!(exit, 0);
    let done = db::runs::get_job_run_by_id(&conn, &mid[0].id)
        .await
        .unwrap();
    assert_eq!(done.status, JobRunStatus::Success);
    let full = read_all(&conn, &done.id, db::output::LogStream::Stdout).await;
    assert!(
        full.contains("START") && full.contains("END"),
        "final output should be complete, got: {full:?}"
    );

    cleanup_db(&path);
}

async fn hook(conn: &libsql::Connection, task_id: &str, hook_type: HookType, command: &str) {
    db::hooks::create(
        conn,
        &Hook {
            id: String::new(),
            task_id: Some(task_id.to_string()),
            hook_type,
            command: command.to_string(),
            timeout_secs: Some(5),
            run_order: 0,
            created_at: String::new(),
        },
    )
    .await
    .unwrap();
}

// max_retries = N gives N + 1 attempts; every attempt's output is kept,
// separated by a marker, and timeouts retry and fire on_retry_exhausted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeout_retries_keep_all_output_and_fire_exhausted_hooks() {
    let (database, path) = setup_db().await;
    let conn = database.connect().await.unwrap();

    let mut task = make_test_task("timeout-retry", "echo try; sleep 5");
    task.max_retries = 1;
    task.retry_delay_secs = 1;
    task.timeout_secs = Some(1);
    let created = db::tasks::create(&conn, &task).await.unwrap();
    hook(
        &conn,
        &created.id,
        HookType::Failure,
        "printf 'fail:%s:%s' \"$CRON_RS_RUN_STATUS\" \"$CRON_RS_ATTEMPT\"",
    )
    .await;
    hook(
        &conn,
        &created.id,
        HookType::RetryExhausted,
        "printf 'exhausted:%s' \"$CRON_RS_TASK_NAME\"",
    )
    .await;

    let exit = runner::run_task(&created.id, &created.name, path.to_str().unwrap())
        .await
        .unwrap();
    assert_eq!(exit, 1);

    let runs = db::runs::list_job_run_summaries(&conn, Some(&created.id), None, None, None, None)
        .await
        .unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, JobRunStatus::Timeout);
    assert_eq!(runs[0].attempt, 2, "max_retries=1 means two attempts");

    let out = read_all(&conn, &runs[0].id, db::output::LogStream::Combined).await;
    assert_eq!(
        out.matches("try\n").count(),
        2,
        "both attempts kept: {out:?}"
    );
    assert!(out.contains("--- attempt 2 ---"), "{out:?}");
    assert!(out.contains("timed out"), "{out:?}");

    let mut hook_out: Vec<String> = db::runs::list_hook_runs(&conn, &runs[0].id)
        .await
        .unwrap()
        .into_iter()
        .map(|h| {
            assert_eq!(h.status, HookRunStatus::Success);
            h.stdout
        })
        .collect();
    hook_out.sort();
    assert_eq!(
        hook_out,
        vec![
            "exhausted:timeout-retry".to_string(),
            "fail:timeout:2".to_string()
        ]
    );

    cleanup_db(&path);
}

// Output beyond CRON_RS_MAX_OUTPUT_BYTES keeps head + tail and is flagged.
#[tokio::test]
async fn output_cap_keeps_head_and_tail() {
    let (database, path) = setup_db().await;
    let conn = database.connect().await.unwrap();
    let task = db::tasks::create(&conn, &make_test_task("cap", "true"))
        .await
        .unwrap();
    let run = db::runs::create_job_run(
        &conn,
        &JobRun {
            id: String::new(),
            task_id: task.id.clone(),
            started_at: String::new(),
            finished_at: None,
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            status: JobRunStatus::Running,
            attempt: 1,
            duration_ms: None,
        },
    )
    .await
    .unwrap();

    use db::output::OutputStream::Stdout;
    let mut w = db::output::OutputWriter::new(&run.id, 16 * 1024);
    w.append(&conn, &[(Stdout, b"HEAD".to_vec())])
        .await
        .unwrap();
    for _ in 0..20 {
        w.append(&conn, &[(Stdout, vec![b'.'; 4096])])
            .await
            .unwrap();
    }
    w.append(&conn, &[(Stdout, b"TAIL".to_vec())])
        .await
        .unwrap();

    let summary = db::runs::get_job_run_summary(&conn, &run.id).await.unwrap();
    assert_eq!(summary.stdout_bytes, 8 + 20 * 4096);
    assert!(summary.output_truncated);

    let mut rows = conn
        .query(
            "SELECT COALESCE(SUM(length(data)), 0) FROM run_output WHERE run_id = ?1",
            [run.id.as_str()],
        )
        .await
        .unwrap();
    let stored: i64 = rows.next().await.unwrap().unwrap().get(0).unwrap();
    assert!(stored <= 16 * 1024 + 4096, "stored {stored} bytes");

    let head = db::output::read_log(
        &conn,
        &run.id,
        db::output::LogStream::Stdout,
        Some(0),
        Some(4),
        None,
    )
    .await
    .unwrap();
    assert_eq!(head.data, "HEAD");
    let tail = db::output::read_log(
        &conn,
        &run.id,
        db::output::LogStream::Stdout,
        None,
        None,
        Some(4),
    )
    .await
    .unwrap();
    assert_eq!(tail.data, "TAIL");
    assert!(tail.truncated);

    cleanup_db(&path);
}
