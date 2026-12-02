use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tracing::{info, warn};

use crate::db::helpers::parse_run_ts;
use crate::db::{self, Database};
use crate::systemd::SystemdManager;

const SWEEP_INTERVAL: Duration = Duration::from_secs(300);

/// Runs younger than this are never swept, so a run is not marked crashed
/// between its DB insert and its process/service becoming observable.
pub const SWEEP_GRACE_SECS: i64 = 120;

/// Absolute backstop: a run stuck in running/retrying longer than this is
/// marked crashed even if a liveness signal says otherwise (e.g. PID reuse).
const MAX_STUCK_SECS: i64 = 7 * 86_400;

/// Spawn the background orphan sweep: once at startup, then periodically.
pub fn spawn(db: Arc<Database>, systemd: Arc<dyn SystemdManager>) {
    tokio::spawn(async move { run(db, systemd).await });
}

async fn run(db: Arc<Database>, systemd: Arc<dyn SystemdManager>) {
    let mut interval = tokio::time::interval(SWEEP_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        interval.tick().await;
        match sweep_once(&db, systemd.as_ref(), SWEEP_GRACE_SECS).await {
            Ok(0) => {}
            Ok(n) => info!("orphan sweep: marked {} run(s) as crashed", n),
            Err(e) => warn!("orphan sweep failed: {}", e),
        }
    }
}

/// Mark runs as crashed when they claim to be running/retrying but their
/// runner is provably gone (recorded PID no longer exists, or no PID and the
/// task's service unit is inactive). Runs younger than `grace_secs`, and runs
/// whose runner is still alive — e.g. across a daemon restart — are left
/// untouched. Returns the number of runs marked crashed.
pub async fn sweep_once(
    db: &Database,
    systemd: &dyn SystemdManager,
    grace_secs: i64,
) -> anyhow::Result<u64> {
    let conn = db.connect().await?;
    let stuck = db::runs::list_stuck_run_summaries(&conn).await?;
    if stuck.is_empty() {
        return Ok(0);
    }

    // task_id -> name lookup; runs of deleted tasks have no live runner.
    let tasks = db::tasks::list(&conn).await?;
    let tasks: std::collections::HashMap<String, crate::models::Task> =
        tasks.into_iter().map(|t| (t.id.clone(), t)).collect();

    let now = chrono::Utc::now();
    let mut crashed = 0u64;
    for (run, runner_pid) in stuck {
        let age_secs = parse_run_ts(&run.started_at).map(|ts| (now - ts).num_seconds());
        if let Some(age) = age_secs {
            if age < grace_secs {
                continue;
            }
        }

        let task = tasks.get(&run.task_id);
        // A run older than the longest it could possibly take (all attempts
        // timing out plus backoff) or the absolute backstop is dead whatever
        // a liveness probe says.
        let limit = task.and_then(max_run_secs).unwrap_or(MAX_STUCK_SECS);
        let past_backstop = age_secs.is_some_and(|age| age > limit.min(MAX_STUCK_SECS));
        let run_started = parse_run_ts(&run.started_at);
        let alive = if past_backstop {
            false
        } else {
            match runner_pid {
                Some(pid) if pid > 0 => runner_alive(pid, run_started),
                // No PID recorded (legacy rows): fall back to the service
                // unit. A systemctl failure is not proof of death, so it
                // counts as alive; `max_run_secs` / MAX_STUCK_SECS bound it.
                _ => match task {
                    Some(task) => match systemd.is_service_active(&task.name).await {
                        Ok(active) => active,
                        Err(e) => {
                            warn!(
                                "orphan sweep: cannot query service of '{}' ({:#}); keeping run {}",
                                task.name, e, run.id
                            );
                            true
                        }
                    },
                    None => false,
                },
            }
        };
        if alive {
            continue;
        }

        if db::runs::mark_run_crashed(&conn, &run.id).await? {
            crashed += 1;
        }
    }

    Ok(crashed)
}

/// Upper bound on how long a run of `task` can legitimately stay
/// running/retrying, or None when the task has no timeout.
fn max_run_secs(task: &crate::models::Task) -> Option<i64> {
    let timeout = i64::from(task.timeout_secs?.max(1));
    let attempts = i64::from(task.max_retries.max(0)) + 1;
    let backoff: i64 = (1..attempts)
        .map(|a| crate::runner::retry::retry_delay_secs(task.retry_delay_secs, a as i32) as i64)
        .sum();
    // + kill grace / output drain per attempt, + generous slack for lock waits.
    Some(attempts * (timeout + 10) + backoff + 3600)
}

/// Slack between the runner process starting and its run row's started_at
/// (second resolution, written right after start-up).
const PID_START_SLACK_SECS: i64 = 5;

/// True when `pid` exists and is plausibly the runner that created the run:
/// a process that started after the run did is a reused PID, not the runner.
fn runner_alive(pid: i64, run_started: Option<chrono::DateTime<chrono::Utc>>) -> bool {
    if !Path::new(&format!("/proc/{}", pid)).exists() {
        return false;
    }
    match (process_start_time(pid), run_started) {
        (Some(proc_start), Some(run_start)) => {
            (proc_start - run_start).num_seconds() <= PID_START_SLACK_SECS
        }
        // Cannot tell: trust existence (bounded by max_run_secs).
        _ => true,
    }
}

/// Start time of a process from /proc/<pid>/stat (field 22, clock ticks
/// since boot) and the boot time in /proc/stat.
fn process_start_time(pid: i64) -> Option<chrono::DateTime<chrono::Utc>> {
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
    // comm (field 2) may contain spaces/parens; fields resume after the last ')'.
    let rest = &stat[stat.rfind(')')? + 1..];
    let start_ticks: i64 = rest.split_whitespace().nth(19)?.parse().ok()?;
    let btime: i64 = std::fs::read_to_string("/proc/stat")
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    // SAFETY: sysconf has no preconditions.
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if ticks <= 0 {
        return None;
    }
    let millis = btime * 1000 + start_ticks * 1000 / ticks as i64;
    chrono::DateTime::from_timestamp_millis(millis)
}

// process_start_time reads /proc, so these only run on Linux.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn own_process_start_time_is_in_the_past() {
        let start = process_start_time(std::process::id() as i64).unwrap();
        let now = chrono::Utc::now();
        assert!(start <= now + chrono::Duration::seconds(1));
        assert!(now - start < chrono::Duration::hours(1));
    }

    #[test]
    fn reused_pid_is_not_the_runner() {
        let me = std::process::id() as i64;
        let long_ago = chrono::Utc::now() - chrono::Duration::hours(2);
        assert!(!runner_alive(me, Some(long_ago)));
        assert!(runner_alive(me, Some(chrono::Utc::now())));
        assert!(runner_alive(me, None));
    }
}
