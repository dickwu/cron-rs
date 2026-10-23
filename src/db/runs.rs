use crate::db::helpers::{new_uuid, now_timestamp, DbError, FromRow, RUN_SUMMARY_COLUMNS};
use crate::models::{HookRun, JobRun, JobRunSummary};
use libsql::Connection;

/// Convert an Option<i32> to a libsql::Value (Integer or Null).
fn opt_i32_to_value(v: Option<i32>) -> libsql::Value {
    match v {
        Some(val) => libsql::Value::Integer(val as i64),
        None => libsql::Value::Null,
    }
}

/// Convert an Option<i64> to a libsql::Value (Integer or Null).
fn opt_i64_to_value(v: Option<i64>) -> libsql::Value {
    match v {
        Some(val) => libsql::Value::Integer(val),
        None => libsql::Value::Null,
    }
}

/// Convert an Option<String> to a libsql::Value (Text or Null).
fn opt_string_to_value(v: &Option<String>) -> libsql::Value {
    match v {
        Some(s) => libsql::Value::Text(s.clone()),
        None => libsql::Value::Null,
    }
}

/// Insert a new job run.
/// Generates an id and started_at if they are empty. New runs store their
/// output in `run_output` chunks (`output_chunked = 1`); the legacy
/// `stdout`/`stderr` columns are only written if the caller fills them.
pub async fn create_job_run(conn: &Connection, run: &JobRun) -> Result<JobRun, DbError> {
    let id = if run.id.is_empty() {
        new_uuid()
    } else {
        run.id.clone()
    };
    let now = now_timestamp();
    let started_at = if run.started_at.is_empty() {
        now
    } else {
        run.started_at.clone()
    };

    conn.execute(
        "INSERT INTO job_runs (id, task_id, started_at, finished_at, exit_code, stdout, stderr, status, attempt, duration_ms,
                               stdout_bytes, stderr_bytes, output_chunked)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        libsql::params![
            id.clone(),
            run.task_id.clone(),
            started_at,
            opt_string_to_value(&run.finished_at),
            opt_i32_to_value(run.exit_code),
            run.stdout.clone(),
            run.stderr.clone(),
            run.status.to_string(),
            run.attempt,
            opt_i64_to_value(run.duration_ms),
            run.stdout.len() as i64,
            run.stderr.len() as i64,
            (run.stdout.is_empty() && run.stderr.is_empty()) as i64
        ],
    )
    .await?;

    get_job_run_by_id(conn, &id).await
}

/// Get a job run by its id, including the legacy inline output columns.
/// For runs created by >= 0.2.0 those columns are empty; use
/// [`crate::db::output::read_log`] to read output.
pub async fn get_job_run_by_id(conn: &Connection, id: &str) -> Result<JobRun, DbError> {
    let mut rows = conn
        .query(
            "SELECT id, task_id, started_at, finished_at, exit_code, stdout, stderr, status, attempt, duration_ms
             FROM job_runs WHERE id = ?1",
            [id],
        )
        .await?;

    match rows.next().await? {
        Some(row) => JobRun::from_row(&row),
        None => Err(DbError::NotFound),
    }
}

/// Get a run including (at most) the last `cap` bytes of each output stream,
/// whether stored in `run_output` chunks or legacy inline columns.
pub async fn get_job_run_with_output(
    conn: &Connection,
    id: &str,
    cap: i64,
) -> Result<JobRun, DbError> {
    use crate::db::output::{read_log, LogStream};
    let mut run = get_job_run_by_id(conn, id).await?;
    run.stdout = read_log(conn, id, LogStream::Stdout, None, Some(cap), Some(cap))
        .await?
        .data;
    run.stderr = read_log(conn, id, LogStream::Stderr, None, Some(cap), Some(cap))
        .await?
        .data;
    Ok(run)
}

/// Get a run's metadata (no output).
pub async fn get_job_run_summary(conn: &Connection, id: &str) -> Result<JobRunSummary, DbError> {
    let sql = format!("SELECT {RUN_SUMMARY_COLUMNS} FROM job_runs WHERE id = ?1");
    let mut rows = conn.query(&sql, [id]).await?;
    match rows.next().await? {
        Some(row) => JobRunSummary::from_row(&row),
        None => Err(DbError::NotFound),
    }
}

/// List job runs without output payloads (offset pagination; used by the
/// dashboard and task detail which only need the first page).
pub async fn list_job_run_summaries(
    conn: &Connection,
    task_id: Option<&str>,
    status: Option<&str>,
    started_after: Option<&str>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> Result<Vec<JobRunSummary>, DbError> {
    let filter = RunFilter {
        task_id,
        status,
        started_after,
    };
    let (mut sql, mut params) = filter.where_clause();
    sql.push_str(" ORDER BY started_at DESC, id DESC LIMIT ? OFFSET ?");
    params.push(libsql::Value::Integer(
        limit.unwrap_or(if started_after.is_some() { 50_000 } else { 100 }),
    ));
    params.push(libsql::Value::Integer(offset.unwrap_or(0).max(0)));

    let mut rows = conn.query(&sql, params).await?;
    let mut runs = Vec::new();
    while let Some(row) = rows.next().await? {
        runs.push(JobRunSummary::from_row(&row)?);
    }
    Ok(runs)
}

/// Filters shared by run list queries.
#[derive(Debug, Default, Clone, Copy)]
pub struct RunFilter<'a> {
    pub task_id: Option<&'a str>,
    pub status: Option<&'a str>,
    /// Inclusive RFC 3339 lower bound on `started_at`.
    pub started_after: Option<&'a str>,
}

impl RunFilter<'_> {
    fn where_clause(&self) -> (String, Vec<libsql::Value>) {
        let mut sql = format!("SELECT {RUN_SUMMARY_COLUMNS} FROM job_runs WHERE 1=1");
        let mut params: Vec<libsql::Value> = Vec::new();
        if let Some(tid) = self.task_id {
            sql.push_str(" AND task_id = ?");
            params.push(libsql::Value::Text(tid.to_string()));
        }
        if let Some(st) = self.status {
            sql.push_str(" AND status = ?");
            params.push(libsql::Value::Text(st.to_string()));
        }
        if let Some(after) = self.started_after {
            sql.push_str(" AND started_at >= ?");
            params.push(libsql::Value::Text(after.to_string()));
        }
        (sql, params)
    }
}

/// Keyset cursor: the `(started_at, id)` of the last row of the previous page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunCursor {
    /// Continue strictly after this row in `(started_at DESC, id DESC)` order.
    After { started_at: String, id: String },
    /// Only rows that started strictly before this RFC 3339 instant.
    Before(String),
}

/// Resolve a `before=` value: an RFC 3339 timestamp, or a run id (whose
/// `(started_at, id)` becomes the cursor). Unknown ids are `InvalidInput`.
pub async fn resolve_cursor(conn: &Connection, before: &str) -> Result<RunCursor, DbError> {
    let before = before.trim();
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(before) {
        return Ok(RunCursor::Before(
            dt.with_timezone(&chrono::Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        ));
    }
    let mut rows = conn
        .query("SELECT started_at FROM job_runs WHERE id = ?1", [before])
        .await?;
    match rows.next().await? {
        Some(row) => Ok(RunCursor::After {
            started_at: row.get::<String>(0)?,
            id: before.to_string(),
        }),
        None => Err(DbError::InvalidInput(format!(
            "unknown cursor '{before}' (expected a run id or RFC 3339 timestamp)"
        ))),
    }
}

/// One page of runs in `(started_at DESC, id DESC)` order plus the cursor for
/// the next page (`None` when this is the last page). Uses the
/// `(…, started_at, id)` indexes so cost is O(limit) regardless of table size.
pub async fn list_run_page(
    conn: &Connection,
    filter: RunFilter<'_>,
    cursor: Option<&RunCursor>,
    limit: i64,
) -> Result<(Vec<JobRunSummary>, Option<String>), DbError> {
    let limit = limit.max(1);
    let (sql, params) = run_page_sql(filter, cursor, limit);
    let mut rows = conn.query(&sql, params).await?;
    let mut runs = Vec::new();
    while let Some(row) = rows.next().await? {
        runs.push(JobRunSummary::from_row(&row)?);
    }
    let next = if runs.len() as i64 > limit {
        runs.truncate(limit as usize);
        runs.last().map(|r| r.id.clone())
    } else {
        None
    };
    Ok((runs, next))
}

/// SQL + params for [`list_run_page`] (fetches `limit + 1` rows to detect a
/// next page). Public so tests can `EXPLAIN QUERY PLAN` the exact query.
pub fn run_page_sql(
    filter: RunFilter<'_>,
    cursor: Option<&RunCursor>,
    limit: i64,
) -> (String, Vec<libsql::Value>) {
    let (mut sql, mut params) = filter.where_clause();
    match cursor {
        Some(RunCursor::After { started_at, id }) => {
            sql.push_str(" AND (started_at, id) < (?, ?)");
            params.push(libsql::Value::Text(started_at.clone()));
            params.push(libsql::Value::Text(id.clone()));
        }
        Some(RunCursor::Before(ts)) => {
            sql.push_str(" AND started_at < ?");
            params.push(libsql::Value::Text(ts.clone()));
        }
        None => {}
    }
    sql.push_str(" ORDER BY started_at DESC, id DESC LIMIT ?");
    params.push(libsql::Value::Integer(limit.max(1) + 1));
    (sql, params)
}

/// Update an existing job run's status/exit/timing fields. Output is written
/// separately through [`crate::db::output::OutputWriter`] and never touched
/// here, so a status update can't clobber streamed output.
pub async fn update_job_run(conn: &Connection, run: &JobRun) -> Result<(), DbError> {
    let rows_changed = conn
        .execute(
            "UPDATE job_runs SET
                status = ?2,
                exit_code = ?3,
                finished_at = ?4,
                duration_ms = ?5,
                attempt = ?6
             WHERE id = ?1",
            libsql::params![
                run.id.clone(),
                run.status.to_string(),
                opt_i32_to_value(run.exit_code),
                opt_string_to_value(&run.finished_at),
                opt_i64_to_value(run.duration_ms),
                run.attempt
            ],
        )
        .await?;

    if rows_changed == 0 {
        return Err(DbError::NotFound);
    }

    Ok(())
}

/// RFC 3339 cutoff for "older than `days` days", in the same format as stored
/// `started_at` values so the text comparison is exact.
pub fn retention_cutoff(days: u32, now: chrono::DateTime<chrono::Utc>) -> String {
    (now - chrono::Duration::days(days as i64)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Delete job_runs (with their output chunks and hook_runs) older than `days`
/// days based on `started_at`. Returns the number of job_runs deleted. A
/// `days` value of 0 is treated as "no retention" and deletes nothing.
///
/// The cutoff is computed in Rust as RFC 3339 (`…T…Z`): comparing stored
/// RFC 3339 text against SQLite's `datetime()` format (`… …`, space
/// separator) was off by up to a day because `'T' > ' '`.
pub async fn prune_runs_older_than(conn: &Connection, days: u32) -> Result<u64, DbError> {
    if days == 0 {
        return Ok(0);
    }
    let cutoff = retention_cutoff(days, chrono::Utc::now());

    let tx = conn.transaction().await?;
    tx.execute(
        "DELETE FROM run_output
         WHERE run_id IN (SELECT id FROM job_runs WHERE started_at < ?1)",
        [cutoff.clone()],
    )
    .await?;
    tx.execute(
        "DELETE FROM hook_runs
         WHERE job_run_id IN (SELECT id FROM job_runs WHERE started_at < ?1)",
        [cutoff.clone()],
    )
    .await?;
    let deleted = tx
        .execute("DELETE FROM job_runs WHERE started_at < ?1", [cutoff])
        .await?;
    tx.commit().await?;

    if deleted > 0 {
        // Return freed pages to the OS when the database was created with
        // auto_vacuum=INCREMENTAL (all databases created by >= 0.2.0); a
        // no-op otherwise, where SQLite reuses the free pages instead.
        if let Ok(mut rows) = conn.query("PRAGMA incremental_vacuum", ()).await {
            while let Ok(Some(_)) = rows.next().await {}
        }
    }

    Ok(deleted)
}

/// Record the PID of the `cron-rs run` process executing a run, so the orphan
/// sweep can tell a dead runner from a live one.
pub async fn set_runner_pid(conn: &Connection, id: &str, pid: i64) -> Result<(), DbError> {
    conn.execute(
        "UPDATE job_runs SET runner_pid = ?2 WHERE id = ?1",
        libsql::params![id, pid],
    )
    .await?;
    Ok(())
}

/// List runs still marked running/retrying, with their recorded runner PID.
/// Candidates for the orphan sweep; whether each is truly orphaned is decided
/// by checking the runner process and the task's service unit.
pub async fn list_stuck_run_summaries(
    conn: &Connection,
) -> Result<Vec<(JobRunSummary, Option<i64>)>, DbError> {
    let sql = format!(
        "SELECT {RUN_SUMMARY_COLUMNS}, runner_pid
         FROM job_runs WHERE status IN ('running', 'retrying')
         ORDER BY started_at ASC"
    );
    let mut rows = conn.query(&sql, ()).await?;

    let mut runs = Vec::new();
    while let Some(row) = rows.next().await? {
        let summary = JobRunSummary::from_row(&row)?;
        let pid = row.get::<Option<i64>>(11)?;
        runs.push((summary, pid));
    }
    Ok(runs)
}

/// Mark a single run as crashed. Guarded on status so a run that finished
/// between sweep listing and this update is left untouched.
pub async fn mark_run_crashed(conn: &Connection, id: &str) -> Result<bool, DbError> {
    let rows_changed = conn
        .execute(
            "UPDATE job_runs SET status = 'crashed', finished_at = ?2
             WHERE id = ?1 AND status IN ('running', 'retrying')",
            libsql::params![id, now_timestamp()],
        )
        .await?;

    Ok(rows_changed > 0)
}

/// Per-status run counts since the cutoff, aggregated in SQL so results are
/// exact regardless of row volume.
pub async fn status_counts_since(
    conn: &Connection,
    started_after: Option<&str>,
) -> Result<Vec<(String, i64)>, DbError> {
    let (sql, params) = if let Some(after) = started_after {
        (
            "SELECT status, COUNT(*) FROM job_runs WHERE started_at >= ?1 GROUP BY status",
            vec![libsql::Value::Text(after.to_string())],
        )
    } else {
        (
            "SELECT status, COUNT(*) FROM job_runs GROUP BY status",
            Vec::new(),
        )
    };

    let mut rows = conn.query(sql, params).await?;
    let mut counts = Vec::new();
    while let Some(row) = rows.next().await? {
        counts.push((row.get::<String>(0)?, row.get::<i64>(1)?));
    }
    Ok(counts)
}

/// Per-bucket, per-status run counts since the cutoff. `key_len` selects the
/// bucket granularity over the normalized RFC 3339 UTC `started_at` column:
/// 10 = day (`2026-06-11`), 13 = hour (`2026-06-11T14`).
pub async fn bucket_status_counts(
    conn: &Connection,
    started_after: &str,
    key_len: u8,
) -> Result<Vec<(String, String, i64)>, DbError> {
    let mut rows = conn
        .query(
            "SELECT substr(started_at, 1, ?2) AS bucket, status, COUNT(*)
             FROM job_runs WHERE started_at >= ?1
             GROUP BY bucket, status ORDER BY bucket ASC",
            libsql::params![started_after, key_len as i64],
        )
        .await?;

    let mut counts = Vec::new();
    while let Some(row) = rows.next().await? {
        counts.push((
            row.get::<String>(0)?,
            row.get::<String>(1)?,
            row.get::<i64>(2)?,
        ));
    }
    Ok(counts)
}

/// Per-task, per-status run counts since the cutoff.
pub async fn per_task_status_counts(
    conn: &Connection,
    started_after: &str,
) -> Result<Vec<(String, String, i64)>, DbError> {
    let mut rows = conn
        .query(
            "SELECT task_id, status, COUNT(*)
             FROM job_runs WHERE started_at >= ?1
             GROUP BY task_id, status",
            [started_after],
        )
        .await?;

    let mut counts = Vec::new();
    while let Some(row) = rows.next().await? {
        counts.push((
            row.get::<String>(0)?,
            row.get::<String>(1)?,
            row.get::<i64>(2)?,
        ));
    }
    Ok(counts)
}

/// Per-task, per-day, per-status run counts since the cutoff. Feeds the tasks
/// page activity sparklines without shipping raw run rows.
pub async fn per_task_daily_status_counts(
    conn: &Connection,
    started_after: &str,
) -> Result<Vec<(String, String, String, i64)>, DbError> {
    let mut rows = conn
        .query(
            "SELECT task_id, substr(started_at, 1, 10) AS day, status, COUNT(*)
             FROM job_runs WHERE started_at >= ?1
             GROUP BY task_id, day, status ORDER BY day ASC",
            [started_after],
        )
        .await?;

    let mut counts = Vec::new();
    while let Some(row) = rows.next().await? {
        counts.push((
            row.get::<String>(0)?,
            row.get::<String>(1)?,
            row.get::<String>(2)?,
            row.get::<i64>(3)?,
        ));
    }
    Ok(counts)
}

/// Most recent unsuccessful runs (failed/timeout/crashed) since the cutoff.
pub async fn list_failed_run_summaries(
    conn: &Connection,
    started_after: &str,
    limit: i64,
) -> Result<Vec<JobRunSummary>, DbError> {
    let sql = format!(
        "SELECT {RUN_SUMMARY_COLUMNS}
         FROM job_runs
         WHERE status IN ('failed', 'timeout', 'crashed') AND started_at >= ?1
         ORDER BY started_at DESC LIMIT ?2"
    );
    let mut rows = conn
        .query(&sql, libsql::params![started_after, limit])
        .await?;

    let mut runs = Vec::new();
    while let Some(row) = rows.next().await? {
        runs.push(JobRunSummary::from_row(&row)?);
    }
    Ok(runs)
}

/// Insert a new hook run.
/// Generates an id and started_at if they are empty.
pub async fn create_hook_run(conn: &Connection, run: &HookRun) -> Result<HookRun, DbError> {
    let id = if run.id.is_empty() {
        new_uuid()
    } else {
        run.id.clone()
    };
    let now = now_timestamp();
    let started_at = if run.started_at.is_empty() {
        now
    } else {
        run.started_at.clone()
    };

    conn.execute(
        "INSERT INTO hook_runs (id, job_run_id, hook_id, exit_code, stdout, stderr, started_at, finished_at, status)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        libsql::params![
            id.clone(),
            run.job_run_id.clone(),
            run.hook_id.clone(),
            opt_i32_to_value(run.exit_code),
            run.stdout.clone(),
            run.stderr.clone(),
            started_at,
            opt_string_to_value(&run.finished_at),
            run.status.to_string()
        ],
    )
    .await?;

    get_hook_run_by_id(conn, &id).await
}

/// Get a hook run by its id.
async fn get_hook_run_by_id(conn: &Connection, id: &str) -> Result<HookRun, DbError> {
    let mut rows = conn
        .query(
            "SELECT id, job_run_id, hook_id, exit_code, stdout, stderr, started_at, finished_at, status
             FROM hook_runs WHERE id = ?1",
            [id],
        )
        .await?;

    match rows.next().await? {
        Some(row) => HookRun::from_row(&row),
        None => Err(DbError::NotFound),
    }
}

/// Update an existing hook run.
pub async fn update_hook_run(conn: &Connection, run: &HookRun) -> Result<(), DbError> {
    let rows_changed = conn
        .execute(
            "UPDATE hook_runs SET
                status = ?2,
                exit_code = ?3,
                stdout = ?4,
                stderr = ?5,
                finished_at = ?6
             WHERE id = ?1",
            libsql::params![
                run.id.clone(),
                run.status.to_string(),
                opt_i32_to_value(run.exit_code),
                run.stdout.clone(),
                run.stderr.clone(),
                opt_string_to_value(&run.finished_at)
            ],
        )
        .await?;

    if rows_changed == 0 {
        return Err(DbError::NotFound);
    }

    Ok(())
}

/// List all hook runs for a given job run.
pub async fn list_hook_runs(conn: &Connection, job_run_id: &str) -> Result<Vec<HookRun>, DbError> {
    let mut rows = conn
        .query(
            "SELECT id, job_run_id, hook_id, exit_code, stdout, stderr, started_at, finished_at, status
             FROM hook_runs WHERE job_run_id = ?1 ORDER BY started_at",
            [job_run_id],
        )
        .await?;

    let mut runs = Vec::new();
    while let Some(row) = rows.next().await? {
        runs.push(HookRun::from_row(&row)?);
    }
    Ok(runs)
}
