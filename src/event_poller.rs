//! Turns database changes into SSE events.
//!
//! Runs are written by separate `cron-rs run` processes, so the daemon polls
//! the database once a second. Memory is bounded: only runs that are still
//! active or started within [`RECENT_WINDOW`] (at most [`MAX_TRACKED`]) are
//! tracked, and events never carry stdout/stderr: `run_output` only says
//! how many bytes an active run has written so clients fetch the new range
//! from `/runs/{id}/log`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tracing::warn;

use crate::db::helpers::RUN_SUMMARY_COLUMNS;
use crate::db::{self, Database};
use crate::event_bus::{publish, EventBus};
use crate::models::{JobRunSummary, Task};

/// How far back finished runs / hook runs are remembered.
const RECENT_WINDOW: chrono::Duration = chrono::Duration::minutes(10);
/// Hard cap on rows fetched (and therefore tracked) per poll.
const MAX_TRACKED: i64 = 1000;

pub fn spawn(db: Arc<Database>, bus: EventBus) {
    tokio::spawn(async move { run(db, bus).await });
}

fn is_terminal(status: &str) -> bool {
    !matches!(status, "running" | "retrying")
}

/// Pure state machine so it can be unit-tested without a database.
#[derive(Default)]
pub struct PollerState {
    /// run id -> (status, attempt, stdout_bytes + stderr_bytes)
    runs: HashMap<String, (String, i32, i64)>,
    /// task id -> (updated_at, enabled)
    tasks: HashMap<String, (String, bool)>,
    /// hook runs already announced (or seen finished at startup)
    hook_runs: HashSet<String>,
}

/// An event to publish.
pub type Event = (&'static str, Value);

impl PollerState {
    /// Process the current set of tracked runs. `runs` must contain every
    /// run in the window plus every run previously seen as active.
    pub fn observe_runs(&mut self, runs: Vec<JobRunSummary>, emit: bool) -> Vec<Event> {
        let mut events = Vec::new();
        let mut next = HashMap::with_capacity(runs.len());
        for run in runs {
            let status = run.status.to_string();
            let bytes = run.stdout_bytes + run.stderr_bytes;
            let prev = self.runs.get(&run.id);
            if emit {
                match prev {
                    None => {
                        events.push(("run_started", json!({ "run": run })));
                        // Started and finished between two polls: still
                        // report the outcome.
                        if is_terminal(&status) {
                            if let Some(ev) = terminal_event(&status) {
                                events.push((ev, json!({ "run": run })));
                            }
                        }
                    }
                    Some((p, attempt, _)) if *p != status || *attempt != run.attempt => {
                        if *p != status && is_terminal(&status) {
                            if let Some(ev) = terminal_event(&status) {
                                events.push((ev, json!({ "run": run })));
                            }
                        }
                        events.push(("run_updated", json!({ "run": run })));
                    }
                    Some((_, _, prev_bytes)) if bytes > *prev_bytes && !is_terminal(&status) => {
                        events.push((
                            "run_output",
                            json!({
                                "run_id": run.id,
                                "task_id": run.task_id,
                                "stdout_bytes": run.stdout_bytes,
                                "stderr_bytes": run.stderr_bytes,
                                "next_offset": bytes,
                            }),
                        ));
                    }
                    _ => {}
                }
            }
            next.insert(run.id.clone(), (status, run.attempt, bytes));
        }
        self.runs = next;
        events
    }

    /// Ids of runs that were active last time; they must be re-fetched even
    /// if they fell out of the recent window.
    pub fn active_run_ids(&self) -> Vec<String> {
        self.runs
            .iter()
            .filter(|(_, (s, _, _))| !is_terminal(s))
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub fn observe_tasks(&mut self, tasks: Vec<Task>, emit: bool) -> Vec<Event> {
        let mut events = Vec::new();
        let current: HashSet<String> = tasks.iter().map(|t| t.id.clone()).collect();
        for task in tasks {
            let prev = self.tasks.get(&task.id).cloned();
            if emit {
                match prev {
                    None => events.push(("task_created", json!({ "task": task }))),
                    Some((updated_at, enabled)) if updated_at != task.updated_at => {
                        if enabled != task.enabled {
                            let ev = if task.enabled {
                                "task_enabled"
                            } else {
                                "task_disabled"
                            };
                            events.push((ev, json!({ "task": task })));
                        }
                        events.push(("task_updated", json!({ "task": task })));
                    }
                    _ => {}
                }
            }
            self.tasks
                .insert(task.id.clone(), (task.updated_at.clone(), task.enabled));
        }
        let stale: Vec<String> = self
            .tasks
            .keys()
            .filter(|id| !current.contains(*id))
            .cloned()
            .collect();
        for id in stale {
            if emit {
                events.push(("task_deleted", json!({ "task_id": id })));
            }
            self.tasks.remove(&id);
        }
        events
    }

    /// `hook_runs`: recent hook runs as JSON objects with `id` and `status`.
    /// A hook run is announced once, when first seen finished.
    pub fn observe_hook_runs(&mut self, hook_runs: Vec<Value>, emit: bool) -> Vec<Event> {
        let mut events = Vec::new();
        let mut keep = HashSet::with_capacity(hook_runs.len());
        for hr in hook_runs {
            let Some(id) = hr.get("id").and_then(Value::as_str).map(str::to_string) else {
                continue;
            };
            let finished = hr.get("status").and_then(Value::as_str) != Some("running");
            if finished {
                if emit && !self.hook_runs.contains(&id) {
                    events.push(("hook_fired", json!({ "hook_run": hr })));
                }
                keep.insert(id);
            }
        }
        self.hook_runs = keep;
        events
    }
}

fn terminal_event(status: &str) -> Option<&'static str> {
    match status {
        "success" => Some("run_completed"),
        "failed" | "crashed" | "timeout" => Some("run_failed"),
        _ => None,
    }
}

async fn fetch_runs(
    conn: &libsql::Connection,
    since: &str,
    extra_ids: &[String],
) -> anyhow::Result<Vec<JobRunSummary>> {
    use crate::db::helpers::FromRow;
    let sql = format!(
        "SELECT {RUN_SUMMARY_COLUMNS} FROM job_runs
         WHERE started_at >= ?1 OR status IN ('running', 'retrying')
         ORDER BY started_at DESC, id DESC LIMIT ?2"
    );
    let mut rows = conn
        .query(&sql, libsql::params![since, MAX_TRACKED])
        .await?;
    let mut runs = Vec::new();
    let mut ids = HashSet::new();
    while let Some(row) = rows.next().await? {
        let run = JobRunSummary::from_row(&row)?;
        ids.insert(run.id.clone());
        runs.push(run);
    }
    // Runs that were active but are neither recent nor active any more
    // (e.g. long jobs that just finished).
    for id in extra_ids {
        if !ids.contains(id) {
            if let Ok(run) = db::runs::get_job_run_summary(conn, id).await {
                runs.push(run);
            }
        }
    }
    Ok(runs)
}

async fn fetch_hook_runs(conn: &libsql::Connection, since: &str) -> anyhow::Result<Vec<Value>> {
    let mut rows = conn
        .query(
            "SELECT id, job_run_id, hook_id, exit_code, started_at, finished_at, status
             FROM hook_runs WHERE started_at >= ?1
             ORDER BY started_at DESC LIMIT ?2",
            libsql::params![since, MAX_TRACKED],
        )
        .await?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().await? {
        out.push(json!({
            "id": row.get::<String>(0)?,
            "job_run_id": row.get::<String>(1)?,
            "hook_id": row.get::<String>(2)?,
            "exit_code": row.get::<Option<i64>>(3)?,
            "started_at": row.get::<String>(4)?,
            "finished_at": row.get::<Option<String>>(5)?,
            "status": row.get::<String>(6)?,
        }));
    }
    Ok(out)
}

async fn poll_once(
    db: &Database,
    state: &mut PollerState,
    emit: bool,
) -> anyhow::Result<Vec<Event>> {
    let conn = db.connect().await?;
    let since =
        (chrono::Utc::now() - RECENT_WINDOW).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let mut events = Vec::new();

    let runs = fetch_runs(&conn, &since, &state.active_run_ids()).await?;
    events.extend(state.observe_runs(runs, emit));

    let hook_runs = fetch_hook_runs(&conn, &since).await?;
    events.extend(state.observe_hook_runs(hook_runs, emit));

    let tasks = db::tasks::list(&conn).await?;
    events.extend(state.observe_tasks(tasks, emit));
    Ok(events)
}

async fn run(db: Arc<Database>, bus: EventBus) {
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut state = PollerState::default();
    if let Err(e) = poll_once(&db, &mut state, false).await {
        warn!("event_poller: initial poll failed: {e}");
    }

    loop {
        interval.tick().await;
        // Keep polling with no subscribers so state never goes stale (a
        // reconnecting client must not get a burst of old events).
        match poll_once(&db, &mut state, true).await {
            Ok(events) => {
                if bus.receiver_count() > 0 {
                    for (name, data) in events {
                        publish(&bus, name, data);
                    }
                }
            }
            Err(e) => warn!("event_poller: poll failed: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::JobRunStatus;

    fn run(id: &str, status: JobRunStatus, attempt: i32) -> JobRunSummary {
        JobRunSummary {
            id: id.into(),
            task_id: "t".into(),
            started_at: "2026-01-01T00:00:00Z".into(),
            finished_at: None,
            exit_code: None,
            status,
            attempt,
            duration_ms: None,
            stdout_bytes: 0,
            stderr_bytes: 0,
            output_truncated: false,
        }
    }

    fn names(events: &[Event]) -> Vec<&str> {
        events.iter().map(|(n, _)| *n).collect()
    }

    #[test]
    fn run_that_starts_and_finishes_between_polls_emits_outcome() {
        let mut st = PollerState::default();
        st.observe_runs(vec![], false);
        let ev = st.observe_runs(vec![run("a", JobRunStatus::Failed, 1)], true);
        assert_eq!(names(&ev), vec!["run_started", "run_failed"]);
        let ev = st.observe_runs(vec![run("b", JobRunStatus::Success, 1)], true);
        assert_eq!(names(&ev), vec!["run_started", "run_completed"]);
    }

    #[test]
    fn transitions_emit_updates_and_no_output() {
        let mut st = PollerState::default();
        st.observe_runs(vec![run("a", JobRunStatus::Running, 1)], false);
        let ev = st.observe_runs(vec![run("a", JobRunStatus::Retrying, 1)], true);
        assert_eq!(names(&ev), vec!["run_updated"]);
        let ev = st.observe_runs(vec![run("a", JobRunStatus::Running, 2)], true);
        assert_eq!(names(&ev), vec!["run_updated"]);
        let ev = st.observe_runs(vec![run("a", JobRunStatus::Timeout, 2)], true);
        assert_eq!(names(&ev), vec!["run_failed", "run_updated"]);
        assert!(ev[0].1["run"].get("stdout").is_none());
        assert!(ev[0].1["run"].get("stderr").is_none());
        // Unchanged: nothing.
        assert!(st
            .observe_runs(vec![run("a", JobRunStatus::Timeout, 2)], true)
            .is_empty());
    }

    #[test]
    fn growing_output_of_active_run_emits_run_output() {
        let mut st = PollerState::default();
        st.observe_runs(vec![run("a", JobRunStatus::Running, 1)], false);
        // No growth: nothing.
        assert!(st
            .observe_runs(vec![run("a", JobRunStatus::Running, 1)], true)
            .is_empty());
        let mut r = run("a", JobRunStatus::Running, 1);
        r.stdout_bytes = 100;
        r.stderr_bytes = 5;
        let ev = st.observe_runs(vec![r.clone()], true);
        assert_eq!(names(&ev), vec!["run_output"]);
        assert_eq!(ev[0].1["run_id"], "a");
        assert_eq!(ev[0].1["next_offset"], 105);
        assert!(ev[0].1.get("data").is_none());
        // Finishing with more output reports the outcome, not run_output.
        r.status = JobRunStatus::Success;
        r.stdout_bytes = 200;
        let ev = st.observe_runs(vec![r], true);
        assert_eq!(names(&ev), vec!["run_completed", "run_updated"]);
    }

    #[test]
    fn memory_is_bounded_to_current_window() {
        let mut st = PollerState::default();
        let many: Vec<_> = (0..100)
            .map(|i| run(&format!("r{i}"), JobRunStatus::Success, 1))
            .collect();
        st.observe_runs(many, false);
        assert_eq!(st.runs.len(), 100);
        st.observe_runs(vec![run("x", JobRunStatus::Running, 1)], true);
        assert_eq!(st.runs.len(), 1);
        assert_eq!(st.active_run_ids(), vec!["x".to_string()]);
    }

    #[test]
    fn hook_runs_announced_once_when_finished() {
        let mut st = PollerState::default();
        let running = json!({"id": "h1", "status": "running"});
        let done = json!({"id": "h1", "status": "success"});
        assert!(st.observe_hook_runs(vec![running], true).is_empty());
        let ev = st.observe_hook_runs(vec![done.clone()], true);
        assert_eq!(names(&ev), vec!["hook_fired"]);
        assert!(st.observe_hook_runs(vec![done], true).is_empty());
    }
}
