//! Run endpoints.
//!
//! List and detail endpoints return metadata only: output can be many MB per
//! run, so it is served separately and incrementally by
//! `GET /api/v1/runs/{id}/log` (paged) and `/log/download` (streamed).

use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::error;

use super::AppState;
use crate::db;
use crate::db::helpers::{since_cutoff, DbError};
use crate::db::output::{read_log, LogStream, MAX_LOG_LIMIT};
use crate::db::runs::{RunCursor, RunFilter};
use crate::models::{HookRun, JobRunStatus, JobRunSummary};

/// Default page size for run lists.
pub const DEFAULT_RUN_PAGE: i64 = 50;
/// Maximum page size for run lists.
pub const MAX_RUN_PAGE: i64 = 500;

// --- Request/Response types ---

#[derive(Debug, Default, Deserialize)]
pub struct ListRunsQuery {
    pub task_id: Option<String>,
    pub status: Option<String>,
    /// Page size: default 50, max 500.
    pub limit: Option<i64>,
    /// Keyset cursor: the `next_cursor` of the previous page (a run id), or
    /// an RFC 3339 timestamp (runs that started strictly before it).
    pub before: Option<String>,
    /// Time-window filter: relative (`24h`, `7d`) or RFC 3339.
    pub since: Option<String>,
    /// `format=array` returns the pre-0.1.6 bare JSON array and honours
    /// `offset`. Deprecated; the default is `{runs, next_cursor}`.
    pub format: Option<String>,
    /// Only with `format=array`.
    pub offset: Option<i64>,
}

/// Paged run list.
#[derive(Debug, Serialize, Deserialize)]
pub struct RunPage {
    pub runs: Vec<JobRunSummary>,
    /// Pass as `before=` to get the next page; null on the last page.
    pub next_cursor: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct GetRunQuery {
    /// Include (up to the last 1 MiB of) stdout/stderr inline. Prefer
    /// `/runs/{id}/log`.
    pub include_output: Option<bool>,
}

#[derive(Debug, Serialize)]
pub struct RunWithOutputResponse {
    #[serde(flatten)]
    pub run: JobRunSummary,
    pub stdout: String,
    pub stderr: String,
    /// True when stdout/stderr here are only the tail of the stored output.
    pub output_capped: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct LogQuery {
    #[serde(default)]
    pub stream: LogStream,
    pub offset: Option<i64>,
    /// Max bytes to return: default 64 KiB, max 1 MiB.
    pub limit: Option<i64>,
    /// Return the last N bytes (capped by `limit`); overrides `offset`.
    pub tail: Option<i64>,
}

#[derive(Debug, Default, Deserialize)]
pub struct DownloadQuery {
    #[serde(default)]
    pub stream: LogStream,
}

#[derive(Debug, Serialize)]
pub struct HookRunResponse {
    pub id: String,
    pub job_run_id: String,
    pub hook_id: String,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub status: crate::models::HookRunStatus,
}

impl From<HookRun> for HookRunResponse {
    fn from(run: HookRun) -> Self {
        HookRunResponse {
            id: run.id,
            job_run_id: run.job_run_id,
            hook_id: run.hook_id,
            exit_code: run.exit_code,
            stdout: run.stdout,
            stderr: run.stderr,
            started_at: run.started_at,
            finished_at: run.finished_at,
            status: run.status,
        }
    }
}

// --- Helpers ---

fn bad_request(msg: impl Into<String>) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error": msg.into()}))).into_response()
}

fn internal(context: &str, e: impl std::fmt::Display) -> Response {
    error!("{context}: {e}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"error": "Internal server error"})),
    )
        .into_response()
}

fn db_error(context: &str, e: DbError, not_found: &str) -> Response {
    match e {
        DbError::NotFound => {
            (StatusCode::NOT_FOUND, Json(json!({"error": not_found}))).into_response()
        }
        DbError::InvalidInput(msg) => bad_request(msg),
        other => internal(context, other),
    }
}

async fn list_runs_inner(
    state: &AppState,
    task_id: Option<&str>,
    query: &ListRunsQuery,
) -> Response {
    let status = match query
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(s) => match s.parse::<JobRunStatus>() {
            Ok(_) => Some(s),
            Err(e) => return bad_request(e),
        },
        None => None,
    };
    let cutoff = match query
        .since
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(s) => match since_cutoff(s) {
            Some(c) => Some(c),
            None => {
                return bad_request(format!(
                    "invalid since '{s}' (expected e.g. 24h, 7d or an RFC 3339 timestamp)"
                ))
            }
        },
        None => None,
    };
    let limit = match query.limit {
        Some(l) if l < 1 => return bad_request("limit must be >= 1"),
        Some(l) => l.min(MAX_RUN_PAGE),
        None => DEFAULT_RUN_PAGE,
    };
    let legacy = match query.format.as_deref() {
        None | Some("page") => false,
        Some("array") => true,
        Some(other) => return bad_request(format!("unknown format '{other}' (page|array)")),
    };
    if query.offset.is_some_and(|o| o < 0) {
        return bad_request("offset must be >= 0");
    }
    if !legacy && query.offset.is_some_and(|o| o > 0) {
        return bad_request("offset requires format=array; use before=<next_cursor> instead");
    }

    let conn = match state.db.connect().await {
        Ok(c) => c,
        Err(e) => return internal("Database connection error", e),
    };

    if legacy {
        return match db::runs::list_job_run_summaries(
            &conn,
            task_id,
            status,
            cutoff.as_deref(),
            Some(limit),
            query.offset,
        )
        .await
        {
            Ok(runs) => (StatusCode::OK, Json(json!(runs))).into_response(),
            Err(e) => internal("Failed to list runs", e),
        };
    }

    let cursor: Option<RunCursor> = match query
        .before
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(b) => match db::runs::resolve_cursor(&conn, b).await {
            Ok(c) => Some(c),
            Err(e) => return db_error("Failed to resolve cursor", e, "Run not found"),
        },
        None => None,
    };
    let filter = RunFilter {
        task_id,
        status,
        started_after: cutoff.as_deref(),
    };
    match db::runs::list_run_page(&conn, filter, cursor.as_ref(), limit).await {
        Ok((runs, next_cursor)) => {
            (StatusCode::OK, Json(RunPage { runs, next_cursor })).into_response()
        }
        Err(e) => internal("Failed to list runs", e),
    }
}

// --- Handlers ---

/// GET /api/v1/runs — keyset-paginated run summaries (no output).
pub async fn list_runs(
    State(state): State<AppState>,
    Query(query): Query<ListRunsQuery>,
) -> Response {
    let task_id = query.task_id.clone();
    list_runs_inner(&state, task_id.as_deref().filter(|s| !s.is_empty()), &query).await
}

/// GET /api/v1/tasks/:task_id/runs — same as `/runs?task_id=`.
pub async fn list_task_runs(
    State(state): State<AppState>,
    Path(task_id): Path<String>,
    Query(query): Query<ListRunsQuery>,
) -> Response {
    let conn = match state.db.connect().await {
        Ok(c) => c,
        Err(e) => return internal("Database connection error", e),
    };
    if let Err(e) = db::tasks::get_by_id(&conn, &task_id).await {
        return db_error("Database error", e, "Task not found");
    }
    drop(conn);
    list_runs_inner(&state, Some(&task_id), &query).await
}

/// GET /api/v1/runs/:id — metadata only unless `include_output=true`.
pub async fn get_run(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<GetRunQuery>,
) -> Response {
    let conn = match state.db.connect().await {
        Ok(c) => c,
        Err(e) => return internal("Database connection error", e),
    };
    let summary = match db::runs::get_job_run_summary(&conn, &id).await {
        Ok(s) => s,
        Err(e) => return db_error("Failed to get run", e, "Run not found"),
    };
    if query.include_output != Some(true) {
        return (StatusCode::OK, Json(summary)).into_response();
    }
    match db::runs::get_job_run_with_output(&conn, &id, MAX_LOG_LIMIT).await {
        Ok(run) => {
            let output_capped =
                summary.stdout_bytes > MAX_LOG_LIMIT || summary.stderr_bytes > MAX_LOG_LIMIT;
            (
                StatusCode::OK,
                Json(RunWithOutputResponse {
                    run: summary,
                    stdout: run.stdout,
                    stderr: run.stderr,
                    output_capped,
                }),
            )
                .into_response()
        }
        Err(e) => db_error("Failed to get run output", e, "Run not found"),
    }
}

/// GET /api/v1/runs/:id/log — one page of output.
pub async fn get_run_log(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<LogQuery>,
) -> Response {
    if query.offset.is_some_and(|o| o < 0) {
        return bad_request("offset must be >= 0");
    }
    if query.limit.is_some_and(|l| l < 1) {
        return bad_request("limit must be >= 1");
    }
    if query.tail.is_some_and(|t| t < 0) {
        return bad_request("tail must be >= 0");
    }
    let conn = match state.db.connect().await {
        Ok(c) => c,
        Err(e) => return internal("Database connection error", e),
    };
    match read_log(
        &conn,
        &id,
        query.stream,
        query.offset,
        query.limit,
        query.tail,
    )
    .await
    {
        Ok(slice) => (
            StatusCode::OK,
            [(header::CACHE_CONTROL, "no-store")],
            Json(slice),
        )
            .into_response(),
        Err(e) => db_error("Failed to read run log", e, "Run not found"),
    }
}

/// GET /api/v1/runs/:id/log/download — the whole stream as text/plain,
/// streamed 1 MiB at a time (never fully buffered in memory).
pub async fn download_run_log(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<DownloadQuery>,
) -> Response {
    let conn = match state.db.connect().await {
        Ok(c) => c,
        Err(e) => return internal("Database connection error", e),
    };
    // Validate existence up front so a missing run is a clean 404.
    let first = match read_log(&conn, &id, query.stream, Some(0), Some(MAX_LOG_LIMIT), None).await {
        Ok(s) => s,
        Err(e) => return db_error("Failed to read run log", e, "Run not found"),
    };

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(2);
    let stream_kind = query.stream;
    let run_id = id.clone();
    tokio::spawn(async move {
        let mut requested = 0i64;
        let mut slice = first;
        loop {
            if slice.offset > requested {
                let note = format!(
                    "\n[cron-rs] ... {} bytes omitted (output cap) ...\n",
                    slice.offset - requested
                );
                if tx.send(Ok(note.into_bytes())).await.is_err() {
                    return;
                }
            }
            if !slice.data.is_empty() && tx.send(Ok(slice.data.into_bytes())).await.is_err() {
                return;
            }
            if slice.next_offset >= slice.total_bytes || slice.next_offset <= requested {
                return;
            }
            requested = slice.next_offset;
            slice = match read_log(
                &conn,
                &run_id,
                stream_kind,
                Some(requested),
                Some(MAX_LOG_LIMIT),
                None,
            )
            .await
            {
                Ok(s) => s,
                Err(e) => {
                    let _ = tx.send(Err(std::io::Error::other(e.to_string()))).await;
                    return;
                }
            };
        }
    });

    let body = Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx));
    let filename = format!(
        "attachment; filename=\"run-{}-{}.log\"",
        id.chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect::<String>(),
        match stream_kind {
            LogStream::Stdout => "stdout",
            LogStream::Stderr => "stderr",
            LogStream::Combined => "combined",
        }
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::CONTENT_DISPOSITION, filename)
        .header(header::CACHE_CONTROL, "no-store")
        .body(body)
        .unwrap_or_else(|e| internal("Failed to build response", e))
}

/// GET /api/v1/runs/:id/hooks
pub async fn list_hook_runs(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let conn = match state.db.connect().await {
        Ok(c) => c,
        Err(e) => return internal("Database connection error", e),
    };
    if let Err(e) = db::runs::get_job_run_summary(&conn, &id).await {
        return db_error("Failed to get run", e, "Run not found");
    }
    match db::runs::list_hook_runs(&conn, &id).await {
        Ok(runs) => {
            let responses: Vec<HookRunResponse> =
                runs.into_iter().map(HookRunResponse::from).collect();
            (StatusCode::OK, Json(json!(responses))).into_response()
        }
        Err(e) => internal("Failed to list hook runs", e),
    }
}
