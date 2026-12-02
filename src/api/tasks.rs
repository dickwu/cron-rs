use std::collections::HashSet;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::{error, info};

use super::patch::Patch;
use super::{hooks::HookResponse, AppState};
use crate::db;
use crate::db::helpers::DbError;
use crate::models::task::ConcurrencyPolicy;
use crate::models::Task;
use crate::systemd::unit_gen;

// --- Request/Response types ---

#[derive(Debug, Deserialize)]
pub struct CreateTaskRequest {
    pub name: String,
    pub command: String,
    pub schedule: String,
    pub tags: Option<Vec<String>>,
    pub description: Option<String>,
    pub max_retries: Option<i32>,
    pub retry_delay_secs: Option<i32>,
    pub timeout_secs: Option<i32>,
    pub concurrency_policy: Option<String>,
    pub lock_key: Option<String>,
    pub sandbox_profile: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateTaskRequest {
    pub name: Option<String>,
    pub command: Option<String>,
    pub schedule: Option<String>,
    pub tags: Option<Vec<String>>,
    /// Absent keeps the description; `null` clears it to "".
    #[serde(default)]
    pub description: Patch<String>,
    pub max_retries: Option<i32>,
    pub retry_delay_secs: Option<i32>,
    /// Absent keeps the timeout; `null` removes it.
    #[serde(default)]
    pub timeout_secs: Patch<i32>,
    pub concurrency_policy: Option<String>,
    pub enabled: Option<bool>,
    #[serde(default)]
    pub lock_key: Patch<String>,
    #[serde(default)]
    pub sandbox_profile: Patch<String>,
}

#[derive(Debug, Serialize)]
pub struct TaskResponse {
    pub id: String,
    pub name: String,
    pub command: String,
    pub schedule: String,
    pub tags: Vec<String>,
    pub description: String,
    pub enabled: bool,
    pub max_retries: i32,
    pub retry_delay_secs: i32,
    pub timeout_secs: Option<i32>,
    pub concurrency_policy: ConcurrencyPolicy,
    pub lock_key: Option<String>,
    pub sandbox_profile: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl From<Task> for TaskResponse {
    fn from(t: Task) -> Self {
        TaskResponse {
            id: t.id,
            name: t.name,
            command: t.command,
            schedule: t.schedule,
            tags: t.tags,
            description: t.description,
            enabled: t.enabled,
            max_retries: t.max_retries,
            retry_delay_secs: t.retry_delay_secs,
            timeout_secs: t.timeout_secs,
            concurrency_policy: t.concurrency_policy,
            lock_key: t.lock_key,
            sandbox_profile: t.sandbox_profile,
            created_at: t.created_at,
            updated_at: t.updated_at,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct TaskSummaryResponse {
    pub id: String,
    pub name: String,
    pub command: String,
    pub schedule: String,
    pub tags: Vec<String>,
    pub enabled: bool,
    pub updated_at: String,
}

impl From<Task> for TaskSummaryResponse {
    fn from(t: Task) -> Self {
        TaskSummaryResponse {
            id: t.id,
            name: t.name,
            command: t.command,
            schedule: t.schedule,
            tags: t.tags,
            enabled: t.enabled,
            updated_at: t.updated_at,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct TaskDetailResponse {
    pub task: TaskResponse,
    pub hooks: Vec<HookResponse>,
    pub runs: Vec<crate::models::JobRunSummary>,
}

const TASK_DETAIL_RUN_LIMIT: i64 = 50;

/// Default delay between retries, shared by the API, CLI, import and the
/// DB column default (migration 001) so every entry point agrees.
pub const DEFAULT_RETRY_DELAY_SECS: i32 = crate::models::task::DEFAULT_RETRY_DELAY_SECS;

fn validate_numbers(
    max_retries: Option<i32>,
    retry_delay_secs: Option<i32>,
    timeout_secs: Option<i32>,
) -> Result<(), String> {
    if max_retries.is_some_and(|v| v < 0) {
        return Err("max_retries must be >= 0".into());
    }
    if retry_delay_secs.is_some_and(|v| v < 0) {
        return Err("retry_delay_secs must be >= 0".into());
    }
    if timeout_secs.is_some_and(|v| v <= 0) {
        return Err("timeout_secs must be > 0 (use null for no timeout)".into());
    }
    Ok(())
}

// --- Helpers ---

fn db_error_to_response(err: DbError) -> (StatusCode, Json<serde_json::Value>) {
    match err {
        DbError::NotFound => (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Task not found"})),
        ),
        DbError::Conflict(msg) => (StatusCode::CONFLICT, Json(json!({"error": msg}))),
        other => {
            error!("Database error: {}", other);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal server error"})),
            )
        }
    }
}

fn normalize_tags(tags: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut normalized = Vec::new();

    for tag in tags {
        let trimmed = tag.trim();
        if trimmed.is_empty() {
            continue;
        }

        if seen.insert(trimmed.to_ascii_lowercase()) {
            normalized.push(trimmed.to_string());
        }
    }

    normalized
}

fn normalize_lock_key(lock_key: Option<String>) -> Option<String> {
    lock_key
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
}

fn normalize_sandbox_profile(profile: Option<String>) -> Result<Option<String>, String> {
    match profile
        .map(|profile| profile.trim().to_string())
        .filter(|profile| !profile.is_empty())
    {
        Some(profile) if unit_gen::is_supported_sandbox_profile(&profile) => Ok(Some(profile)),
        Some(profile) => Err(format!("unsupported sandbox_profile: {profile}")),
        None => Ok(None),
    }
}

fn parse_optional_string_update(
    value: Patch<String>,
    field: &str,
) -> Result<Option<Option<String>>, String> {
    match value {
        Patch::Missing => Ok(None),
        Patch::Null => Ok(Some(None)),
        Patch::Value(value) => {
            let normalized = normalize_lock_key(Some(value))
                .ok_or_else(|| format!("{field} cannot be empty"))?;
            Ok(Some(Some(normalized)))
        }
    }
}

// --- Handlers ---

/// Compute the stagger second for one task from the full task set, so
/// every-minute tasks land on distinct seconds. None for other schedules
/// (or when the task list cannot be read — installing unstaggered beats
/// not installing at all).
async fn stagger_second_for_task(state: &AppState, task_id: &str) -> Option<u8> {
    let conn = match state.db.connect().await {
        Ok(c) => c,
        Err(e) => {
            error!("Failed to connect to DB for stagger computation: {}", e);
            return None;
        }
    };
    match db::tasks::list(&conn).await {
        Ok(tasks) => unit_gen::stagger_second_for(&tasks, task_id),
        Err(e) => {
            error!("Failed to list tasks for stagger computation: {}", e);
            None
        }
    }
}

/// Reinstall every enabled every-minute task so the group's second offsets
/// stay evenly spread after its membership changes (task created, deleted,
/// or schedule moved in/out of the every-minute group). Errors are logged
/// per task, matching how single-task install failures are handled.
async fn resync_every_minute_timers(state: &AppState) {
    let conn = match state.db.connect().await {
        Ok(c) => c,
        Err(e) => {
            error!("Failed to connect to DB for every-minute resync: {}", e);
            return;
        }
    };
    let tasks = match db::tasks::list(&conn).await {
        Ok(t) => t,
        Err(e) => {
            error!("Failed to list tasks for every-minute resync: {}", e);
            return;
        }
    };
    let assignments = unit_gen::stagger_assignments(&tasks);
    for task in &tasks {
        let Some(second) = assignments.get(&task.id).copied() else {
            continue;
        };
        if !task.enabled {
            continue;
        }
        if let Err(e) = state.systemd.install_task(task, Some(second)).await {
            error!(
                "Failed to restagger systemd timer for task '{}': {}",
                task.name, e
            );
        }
    }
}

/// GET /api/v1/tasks
pub async fn list_tasks(State(state): State<AppState>) -> impl IntoResponse {
    let conn = match state.db.connect().await {
        Ok(c) => c,
        Err(e) => {
            error!("Database connection error: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal server error"})),
            )
                .into_response();
        }
    };

    match db::tasks::list(&conn).await {
        Ok(tasks) => {
            let responses: Vec<TaskSummaryResponse> =
                tasks.into_iter().map(TaskSummaryResponse::from).collect();
            (StatusCode::OK, Json(json!(responses))).into_response()
        }
        Err(e) => {
            error!("Failed to list tasks: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal server error"})),
            )
                .into_response()
        }
    }
}

/// POST /api/v1/tasks
pub async fn create_task(
    State(state): State<AppState>,
    Json(body): Json<CreateTaskRequest>,
) -> impl IntoResponse {
    if let Err(e) = unit_gen::validate_task_name(&body.name) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response();
    }
    if let Err(e) = validate_numbers(body.max_retries, body.retry_delay_secs, body.timeout_secs) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response();
    }
    // Reject schedules systemd cannot parse before anything is persisted;
    // otherwise the task would be saved with a timer that can never fire.
    if let Err(e) = state.systemd.validate_calendar(&body.schedule).await {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("invalid schedule: {:#}", e)})),
        )
            .into_response();
    }

    let concurrency_policy = match &body.concurrency_policy {
        Some(cp) => match cp.parse::<ConcurrencyPolicy>() {
            Ok(p) => p,
            Err(e) => {
                return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response();
            }
        },
        None => ConcurrencyPolicy::Skip,
    };

    let task = Task {
        id: String::new(),
        name: body.name,
        command: body.command,
        schedule: body.schedule,
        tags: normalize_tags(body.tags.unwrap_or_default()),
        description: body.description.unwrap_or_default(),
        enabled: true,
        max_retries: body.max_retries.unwrap_or(0),
        retry_delay_secs: body.retry_delay_secs.unwrap_or(DEFAULT_RETRY_DELAY_SECS),
        timeout_secs: body.timeout_secs,
        concurrency_policy,
        lock_key: normalize_lock_key(body.lock_key),
        sandbox_profile: match normalize_sandbox_profile(body.sandbox_profile) {
            Ok(profile) => profile,
            Err(e) => {
                return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response();
            }
        },
        created_at: String::new(),
        updated_at: String::new(),
    };

    let conn = match state.db.connect().await {
        Ok(c) => c,
        Err(e) => {
            error!("Database connection error: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal server error"})),
            )
                .into_response();
        }
    };

    let created = match db::tasks::create(&conn, &task).await {
        Ok(t) => t,
        Err(e) => {
            let (status, body) = db_error_to_response(e);
            return (status, body).into_response();
        }
    };

    // Install systemd units if the task is enabled. A new every-minute task
    // changes the group's stagger spread, so reinstall the whole group (the
    // new task included); other tasks install standalone.
    if unit_gen::is_every_minute_schedule(&created.schedule) {
        resync_every_minute_timers(&state).await;
    } else if created.enabled {
        if let Err(e) = state.systemd.install_task(&created, None).await {
            error!(
                "Failed to install systemd units for task '{}': {}",
                created.name, e
            );
            // The task row exists, but its timer is not scheduled — that must
            // be visible to the caller, not a silent 201.
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!(
                    "Task '{}' was created, but installing its systemd units failed: {:#}",
                    created.name, e
                )})),
            )
                .into_response();
        }
    }

    info!("Created task '{}' (id: {})", created.name, created.id);
    (
        StatusCode::CREATED,
        Json(json!(TaskResponse::from(created))),
    )
        .into_response()
}

/// GET /api/v1/tasks/:id/detail
pub async fn get_task_detail(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let conn = match state.db.connect().await {
        Ok(c) => c,
        Err(e) => {
            error!("Database connection error: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal server error"})),
            )
                .into_response();
        }
    };

    let task = match db::tasks::get_by_id(&conn, &id).await {
        Ok(task) => task,
        Err(e) => {
            let (status, body) = db_error_to_response(e);
            return (status, body).into_response();
        }
    };

    let hooks = match db::hooks::list_for_task(&conn, &id).await {
        Ok(hooks) => hooks.into_iter().map(HookResponse::from).collect(),
        Err(e) => {
            error!("Failed to list task hooks: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal server error"})),
            )
                .into_response();
        }
    };

    let runs = match db::runs::list_job_run_summaries(
        &conn,
        Some(&id),
        None,
        None,
        Some(TASK_DETAIL_RUN_LIMIT),
        Some(0),
    )
    .await
    {
        Ok(runs) => runs,
        Err(e) => {
            error!("Failed to list task runs: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal server error"})),
            )
                .into_response();
        }
    };

    (
        StatusCode::OK,
        Json(json!(TaskDetailResponse {
            task: TaskResponse::from(task),
            hooks,
            runs,
        })),
    )
        .into_response()
}

/// GET /api/v1/tasks/:id
pub async fn get_task(State(state): State<AppState>, Path(id): Path<String>) -> impl IntoResponse {
    let conn = match state.db.connect().await {
        Ok(c) => c,
        Err(e) => {
            error!("Database connection error: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal server error"})),
            )
                .into_response();
        }
    };

    match db::tasks::get_by_id(&conn, &id).await {
        Ok(task) => (StatusCode::OK, Json(json!(TaskResponse::from(task)))).into_response(),
        Err(e) => {
            let (status, body) = db_error_to_response(e);
            (status, body).into_response()
        }
    }
}

/// PUT /api/v1/tasks/:id
pub async fn update_task(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<UpdateTaskRequest>,
) -> impl IntoResponse {
    if let Some(name) = &body.name {
        if let Err(e) = unit_gen::validate_task_name(name) {
            return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response();
        }
    }
    let new_timeout = match &body.timeout_secs {
        Patch::Value(t) => Some(*t),
        _ => None,
    };
    if let Err(e) = validate_numbers(body.max_retries, body.retry_delay_secs, new_timeout) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response();
    }
    // Reject schedules systemd cannot parse before touching the DB.
    if let Some(schedule) = &body.schedule {
        if let Err(e) = state.systemd.validate_calendar(schedule).await {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": format!("invalid schedule: {:#}", e)})),
            )
                .into_response();
        }
    }

    let conn = match state.db.connect().await {
        Ok(c) => c,
        Err(e) => {
            error!("Database connection error: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal server error"})),
            )
                .into_response();
        }
    };

    // Fetch existing task
    let existing = match db::tasks::get_by_id(&conn, &id).await {
        Ok(t) => t,
        Err(e) => {
            let (status, body) = db_error_to_response(e);
            return (status, body).into_response();
        }
    };

    // Parse concurrency policy if provided
    let concurrency_policy = match &body.concurrency_policy {
        Some(cp) => match cp.parse::<ConcurrencyPolicy>() {
            Ok(p) => p,
            Err(e) => {
                return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response();
            }
        },
        None => existing.concurrency_policy.clone(),
    };

    let was_every_minute = unit_gen::is_every_minute_schedule(&existing.schedule);

    let updated_task = Task {
        id: existing.id.clone(),
        name: body.name.unwrap_or(existing.name.clone()),
        command: body.command.unwrap_or(existing.command),
        schedule: body.schedule.unwrap_or(existing.schedule),
        tags: body.tags.map(normalize_tags).unwrap_or(existing.tags),
        description: match body.description {
            Patch::Missing => existing.description,
            Patch::Null => String::new(),
            Patch::Value(d) => d,
        },
        enabled: body.enabled.unwrap_or(existing.enabled),
        max_retries: body.max_retries.unwrap_or(existing.max_retries),
        retry_delay_secs: body.retry_delay_secs.unwrap_or(existing.retry_delay_secs),
        timeout_secs: body.timeout_secs.apply(existing.timeout_secs),
        concurrency_policy,
        lock_key: match parse_optional_string_update(body.lock_key, "lock_key") {
            Ok(Some(lock_key)) => lock_key,
            Ok(None) => existing.lock_key,
            Err(e) => {
                return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response();
            }
        },
        sandbox_profile: match parse_optional_string_update(body.sandbox_profile, "sandbox_profile")
        {
            Ok(Some(profile)) => match normalize_sandbox_profile(profile) {
                Ok(profile) => profile,
                Err(e) => {
                    return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response();
                }
            },
            Ok(None) => existing.sandbox_profile,
            Err(e) => {
                return (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response();
            }
        },
        created_at: existing.created_at,
        updated_at: String::new(), // will be set by db::tasks::update
    };

    let saved = match db::tasks::update(&conn, &updated_task).await {
        Ok(t) => t,
        Err(e) => {
            let (status, body) = db_error_to_response(e);
            return (status, body).into_response();
        }
    };

    // Sync systemd units to the (possibly changed) enabled state.
    let group_membership_changed =
        was_every_minute != unit_gen::is_every_minute_schedule(&saved.schedule);
    if saved.enabled {
        // Enabled (or staying enabled with edits): reinstall fresh units.
        // Remove old units first (using old name in case the task was renamed).
        let _ = state.systemd.remove_task(&existing.name).await;
        let stagger = stagger_second_for_task(&state, &saved.id).await;
        if let Err(e) = state.systemd.install_task(&saved, stagger).await {
            error!(
                "Failed to reinstall systemd units for task '{}': {}",
                saved.name, e
            );
            // The DB update went through, but the timer is not scheduled —
            // report it instead of pretending the update fully succeeded.
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": format!(
                    "Task '{}' was updated, but installing its systemd units failed: {:#}",
                    saved.name, e
                )})),
            )
                .into_response();
        }
    } else if existing.name != saved.name {
        // Renamed while (or into) disabled: the old units would be orphaned
        // under the old name. Drop them; enable/trigger reinstall fresh ones.
        if let Err(e) = state.systemd.remove_task(&existing.name).await {
            error!(
                "Failed to remove old systemd units for renamed task '{}': {}",
                existing.name, e
            );
        }
    } else if existing.enabled {
        // Transitioning enabled -> disabled: stop and disable the timer so it
        // won't fire (mirrors disable_task). Operate on the old name in case
        // this update also renamed the task.
        if let Err(e) = state.systemd.disable_timer(&existing.name).await {
            error!(
                "Failed to disable systemd timer for task '{}': {}",
                saved.name, e
            );
        }
        if let Err(e) = state.systemd.stop_timer(&existing.name).await {
            error!(
                "Failed to stop systemd timer for task '{}': {}",
                saved.name, e
            );
        }
    }
    // A schedule moving in or out of the every-minute group changes every
    // member's stagger offset; respread them.
    if group_membership_changed {
        resync_every_minute_timers(&state).await;
    }

    info!("Updated task '{}' (id: {})", saved.name, saved.id);
    (StatusCode::OK, Json(json!(TaskResponse::from(saved)))).into_response()
}

/// DELETE /api/v1/tasks/:id
pub async fn delete_task(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let conn = match state.db.connect().await {
        Ok(c) => c,
        Err(e) => {
            error!("Database connection error: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal server error"})),
            )
                .into_response();
        }
    };

    // Get task to know its name for systemd cleanup
    let task = match db::tasks::get_by_id(&conn, &id).await {
        Ok(t) => t,
        Err(e) => {
            let (status, body) = db_error_to_response(e);
            return (status, body).into_response();
        }
    };

    // Remove systemd units
    if let Err(e) = state.systemd.remove_task(&task.name).await {
        error!(
            "Failed to remove systemd units for task '{}': {}",
            task.name, e
        );
    }

    // Delete from DB
    match db::tasks::delete(&conn, &id).await {
        Ok(()) => {
            // Removing an every-minute member changes the group's spread.
            if unit_gen::is_every_minute_schedule(&task.schedule) {
                resync_every_minute_timers(&state).await;
            }
            info!("Deleted task '{}' (id: {})", task.name, id);
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => {
            let (status, body) = db_error_to_response(e);
            (status, body).into_response()
        }
    }
}

/// POST /api/v1/tasks/:id/enable
pub async fn enable_task(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let conn = match state.db.connect().await {
        Ok(c) => c,
        Err(e) => {
            error!("Database connection error: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal server error"})),
            )
                .into_response();
        }
    };

    let mut task = match db::tasks::get_by_id(&conn, &id).await {
        Ok(t) => t,
        Err(e) => {
            let (status, body) = db_error_to_response(e);
            return (status, body).into_response();
        }
    };

    task.enabled = true;
    let saved = match db::tasks::update(&conn, &task).await {
        Ok(t) => t,
        Err(e) => {
            let (status, body) = db_error_to_response(e);
            return (status, body).into_response();
        }
    };

    // Install and enable systemd timer. Disabled tasks keep their stagger
    // slot, so enabling never reshuffles the other every-minute timers.
    let stagger = stagger_second_for_task(&state, &saved.id).await;
    if let Err(e) = state.systemd.install_task(&saved, stagger).await {
        error!(
            "Failed to enable systemd timer for task '{}': {}",
            saved.name, e
        );
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!(
                "Task '{}' was enabled, but installing its systemd units failed: {:#}",
                saved.name, e
            )})),
        )
            .into_response();
    }

    info!("Enabled task '{}' (id: {})", saved.name, saved.id);
    (StatusCode::OK, Json(json!(TaskResponse::from(saved)))).into_response()
}

/// POST /api/v1/tasks/:id/disable
pub async fn disable_task(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let conn = match state.db.connect().await {
        Ok(c) => c,
        Err(e) => {
            error!("Database connection error: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal server error"})),
            )
                .into_response();
        }
    };

    let mut task = match db::tasks::get_by_id(&conn, &id).await {
        Ok(t) => t,
        Err(e) => {
            let (status, body) = db_error_to_response(e);
            return (status, body).into_response();
        }
    };

    task.enabled = false;
    let saved = match db::tasks::update(&conn, &task).await {
        Ok(t) => t,
        Err(e) => {
            let (status, body) = db_error_to_response(e);
            return (status, body).into_response();
        }
    };

    // Disable systemd timer
    if let Err(e) = state.systemd.disable_timer(&saved.name).await {
        error!(
            "Failed to disable systemd timer for task '{}': {}",
            saved.name, e
        );
    }
    // Also stop the timer
    if let Err(e) = state.systemd.stop_timer(&saved.name).await {
        error!(
            "Failed to stop systemd timer for task '{}': {}",
            saved.name, e
        );
    }

    info!("Disabled task '{}' (id: {})", saved.name, saved.id);
    (StatusCode::OK, Json(json!(TaskResponse::from(saved)))).into_response()
}

/// POST /api/v1/tasks/:id/trigger
pub async fn trigger_task(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let conn = match state.db.connect().await {
        Ok(c) => c,
        Err(e) => {
            error!("Database connection error: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal server error"})),
            )
                .into_response();
        }
    };

    let task = match db::tasks::get_by_id(&conn, &id).await {
        Ok(t) => t,
        Err(e) => {
            let (status, body) = db_error_to_response(e);
            return (status, body).into_response();
        }
    };

    // Start the task's systemd oneshot service rather than spawning the
    // runner from the daemon: scheduled and manual runs then share the same
    // lock_key flock, sandbox profile and cgroup.
    match state.systemd.is_service_active(&task.name).await {
        Ok(true) => {
            return (
                StatusCode::CONFLICT,
                Json(json!({"error": format!("Task '{}' is already running", task.name)})),
            )
                .into_response();
        }
        Ok(false) => {}
        Err(e) => {
            // Not fatal: the runner's own concurrency policy still applies.
            error!("Failed to query service state for '{}': {:#}", task.name, e);
        }
    }

    if let Err(e) = state.systemd.start_service(&task).await {
        error!("Failed to start service for task '{}': {:#}", task.name, e);
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": format!("Failed to start task '{}': {:#}", task.name, e)})),
        )
            .into_response();
    }
    let task_name = task.name.clone();
    let task_id = task.id.clone();

    info!("Triggered task '{}' (id: {})", task_name, task_id);
    (
        StatusCode::ACCEPTED,
        Json(json!({"message": "Task triggered", "task_id": task_id})),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
pub struct PreviewQuery {
    pub schedule: Option<String>,
    pub count: Option<u32>,
}

const DEFAULT_PREVIEW_COUNT: u32 = 5;
const MAX_PREVIEW_COUNT: u32 = 50;

/// GET /api/v1/schedule/preview?schedule=<OnCalendar>&count=N
///
/// `{ "next_runs": [RFC3339 UTC, ...] }` computed by `systemd-analyze
/// calendar` with CRON_RS_TIMEZONE applied, exactly as the timer will see it.
/// 400 for an invalid schedule or count, 503 when systemd-analyze is missing.
pub async fn preview_schedule(
    State(state): State<AppState>,
    axum::extract::Query(q): axum::extract::Query<PreviewQuery>,
) -> impl IntoResponse {
    let schedule = match q.schedule.as_deref().map(str::trim) {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "schedule is required"})),
            )
                .into_response();
        }
    };
    let count = q.count.unwrap_or(DEFAULT_PREVIEW_COUNT);
    if count == 0 || count > MAX_PREVIEW_COUNT {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("count must be between 1 and {MAX_PREVIEW_COUNT}")})),
        )
            .into_response();
    }
    match state.systemd.preview_calendar(&schedule, count).await {
        Ok(next_runs) => (StatusCode::OK, Json(json!({ "next_runs": next_runs }))).into_response(),
        Err(e)
            if e.downcast_ref::<crate::systemd::CalendarPreviewUnavailable>()
                .is_some() =>
        {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"error": format!("{:#}", e)})),
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": format!("invalid schedule: {:#}", e)})),
        )
            .into_response(),
    }
}
