//! `--local` mode for `task create` / `task edit`: run the daemon's own
//! request handlers in-process against the database and the user's systemd
//! manager, bypassing HTTP and authentication. Meant for the account that
//! owns the cron-rs database (e.g. root on the box, or the daemon user);
//! filesystem permissions on the DB (0600) are the access control.
//!
//! Using the same handlers keeps validation (task name, schedule via
//! `systemd-analyze`, numeric bounds), tag normalisation, timer staggering
//! and unit installation identical to the API. A running daemon picks the
//! change up through its DB poller (SSE `task_*` events).

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::response::IntoResponse;
use axum::Json;
use http_body_util::BodyExt;

use crate::api::{self, AppState};
use crate::config::Config;
use crate::db;
use crate::systemd::{Systemctl, SystemdManager};

async fn local_state(config: &Config) -> anyhow::Result<AppState> {
    let database = db::Database::new(&config.db_path).await.map_err(|e| {
        anyhow::anyhow!(
            "--local: cannot open database {}: {} (run as the user that owns it)",
            config.db_path.display(),
            e
        )
    })?;
    database.run_migrations().await?;
    let systemd: Arc<dyn SystemdManager> = Arc::new(Systemctl::new(config)?);
    Ok(state_with(database, systemd, config.clone()))
}

pub fn state_with(
    database: db::Database,
    systemd: Arc<dyn SystemdManager>,
    config: Config,
) -> AppState {
    AppState {
        db: Arc::new(database),
        systemd,
        config: Arc::new(config),
        event_bus: crate::event_bus::new(16),
        dashboard_cache: Arc::new(tokio::sync::RwLock::new(
            api::dashboard::DashboardCache::default(),
        )),
    }
}

async fn into_result(resp: axum::response::Response) -> anyhow::Result<serde_json::Value> {
    let status = resp.status();
    let bytes = resp.into_body().collect().await?.to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!(
            "{}",
            body.get("error")
                .and_then(|e| e.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| format!("HTTP {}", status))
        );
    }
    Ok(body)
}

/// Create a task with the API's POST handler.
pub async fn create_task_with(
    state: AppState,
    body: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    let req: api::tasks::CreateTaskRequest = serde_json::from_value(body)?;
    into_result(
        api::tasks::create_task(State(state), Json(req))
            .await
            .into_response(),
    )
    .await
    .map_err(|e| anyhow::anyhow!("Failed to create task: {}", e))
}

/// Update a task (by name or id) with the API's PUT handler.
pub async fn update_task_with(
    state: AppState,
    name_or_id: &str,
    body: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    let conn = state.db.connect().await?;
    let id = match db::tasks::get_by_name(&conn, name_or_id).await {
        Ok(task) => task.id,
        Err(_) => db::tasks::get_by_id(&conn, name_or_id)
            .await
            .map(|t| t.id)
            .map_err(|_| anyhow::anyhow!("Task '{}' not found", name_or_id))?,
    };
    drop(conn);
    let req: api::tasks::UpdateTaskRequest = serde_json::from_value(body)?;
    into_result(
        api::tasks::update_task(State(state), Path(id), Json(req))
            .await
            .into_response(),
    )
    .await
    .map_err(|e| anyhow::anyhow!("Failed to update task: {}", e))
}

pub async fn create_task(
    config: &Config,
    body: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    create_task_with(local_state(config).await?, body).await
}

pub async fn update_task(
    config: &Config,
    name_or_id: &str,
    body: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    update_task_with(local_state(config).await?, name_or_id, body).await
}
