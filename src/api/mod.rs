pub mod auth;
pub mod dashboard;
pub mod events;
pub mod hooks;
pub mod middleware;
pub mod patch;
pub mod runs;
pub mod settings;
pub mod static_files;
pub mod tasks;

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use serde_json::json;
use tokio::sync::RwLock;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{AllowOrigin, Any, CorsLayer};
use tower_http::trace::TraceLayer;
use tracing::error;

use crate::config::Config;
use crate::db::Database;
use crate::systemd::SystemdManager;

use self::middleware::JwtSecret;

/// Shared application state passed to all handlers.
#[derive(Clone)]
pub struct AppState {
    pub db: Arc<Database>,
    pub systemd: Arc<dyn SystemdManager>,
    pub config: Arc<Config>,
    pub event_bus: crate::event_bus::EventBus,
    pub dashboard_cache: Arc<RwLock<dashboard::DashboardCache>>,
}

/// Build the Axum router with all routes.
pub fn router(state: AppState) -> Router {
    let jwt_secret = state.config.jwt_secret.clone();
    let cors = cors_layer(&state.config.cors_origin);
    let login_limiter = Arc::new(auth::LoginLimiter::default());

    // Public routes (no auth required)
    let public_routes = Router::new()
        .route("/api/v1/auth/login", post(auth::login))
        .layer(axum::Extension(login_limiter))
        .route("/api/v1/health", get(health));

    // Protected routes (auth required)
    let protected_routes = Router::new()
        // Tasks
        .route("/api/v1/tasks", get(tasks::list_tasks))
        .route("/api/v1/tasks", post(tasks::create_task))
        .route("/api/v1/tasks/{id}/detail", get(tasks::get_task_detail))
        .route("/api/v1/tasks/{id}", get(tasks::get_task))
        .route("/api/v1/tasks/{id}", put(tasks::update_task))
        .route("/api/v1/tasks/{id}", delete(tasks::delete_task))
        .route("/api/v1/tasks/{id}/enable", post(tasks::enable_task))
        .route("/api/v1/tasks/{id}/disable", post(tasks::disable_task))
        .route("/api/v1/tasks/{id}/trigger", post(tasks::trigger_task))
        .route("/api/v1/schedule/preview", get(tasks::preview_schedule))
        // Hooks
        .route("/api/v1/hooks", get(hooks::list_all_hooks))
        .route("/api/v1/hooks/global", get(hooks::list_global_hooks))
        .route("/api/v1/hooks/global", post(hooks::create_global_hook))
        .route("/api/v1/tasks/{id}/hooks", get(hooks::list_hooks))
        .route("/api/v1/tasks/{id}/hooks", post(hooks::create_hook))
        .route("/api/v1/hooks/{id}", put(hooks::update_hook))
        .route("/api/v1/hooks/{id}", delete(hooks::delete_hook))
        // Runs
        .route("/api/v1/runs", get(runs::list_runs))
        .route("/api/v1/runs/{id}", get(runs::get_run))
        .route("/api/v1/runs/{id}/hooks", get(runs::list_hook_runs))
        .route("/api/v1/runs/{id}/log", get(runs::get_run_log))
        .route(
            "/api/v1/runs/{id}/log/download",
            get(runs::download_run_log),
        )
        .route("/api/v1/tasks/{id}/runs", get(runs::list_task_runs))
        // Dashboard
        .route("/api/v1/dashboard/summary", get(dashboard::summary))
        .route("/api/v1/dashboard/runs", get(dashboard::recent_runs))
        .route("/api/v1/dashboard/activity", get(dashboard::activity))
        .route("/api/v1/dashboard/heatmap", get(dashboard::heatmap))
        .route(
            "/api/v1/dashboard/task-activity",
            get(dashboard::task_activity),
        )
        // Settings
        .route("/api/v1/settings", get(settings::get_settings))
        .route("/api/v1/settings", put(settings::update_settings))
        // Status
        .route("/api/v1/status", get(status))
        .route("/api/v1/events", get(events::events))
        // Apply auth middleware to all protected routes
        .layer(axum::middleware::from_fn(middleware::require_auth));

    Router::new()
        .merge(public_routes)
        .merge(protected_routes)
        .fallback(static_files::static_handler)
        .layer(axum::Extension(JwtSecret(jwt_secret)))
        // gzip/br for JSON and static assets. The default predicate skips
        // tiny bodies, images and `text/event-stream`, so SSE keeps flushing
        // event-by-event.
        .layer(CompressionLayer::new())
        .layer(TraceLayer::new_for_http())
        .layer(cors)
        .with_state(state)
}

/// CORS from `CRON_RS_CORS_ORIGIN`: unset → any origin (bearer tokens, no
/// cookies, so this is not a CSRF vector); `none` → no CORS headers
/// (same-origin only); otherwise the listed origins.
fn cors_layer(origins: &[String]) -> CorsLayer {
    let base = CorsLayer::new().allow_methods(Any).allow_headers(Any);
    if origins.is_empty() || origins.iter().any(|o| o == "*") {
        return base.allow_origin(Any);
    }
    if origins.iter().any(|o| o.eq_ignore_ascii_case("none")) {
        return CorsLayer::new();
    }
    let values: Vec<axum::http::HeaderValue> = origins
        .iter()
        .filter_map(|o| match o.parse() {
            Ok(v) => Some(v),
            Err(_) => {
                tracing::warn!("ignoring invalid CRON_RS_CORS_ORIGIN entry '{}'", o);
                None
            }
        })
        .collect();
    base.allow_origin(AllowOrigin::list(values))
}

/// GET /api/v1/health — unauthenticated health check
async fn health() -> impl IntoResponse {
    (StatusCode::OK, Json(json!({"status": "ok"})))
}

/// GET /api/v1/status — authenticated status overview
async fn status(State(state): State<AppState>) -> impl IntoResponse {
    match dashboard::summary_data(&state).await {
        Ok(summary) => {
            let mut body = serde_json::to_value(summary).unwrap_or_else(|_| json!({}));
            let (timezone, source) = effective_timezone(&state.config.timezone);
            body["timezone"] = json!(timezone);
            body["timezone_source"] = json!(source);
            body["version"] = json!(env!("CARGO_PKG_VERSION"));
            (StatusCode::OK, Json(body)).into_response()
        }
        Err(e) => {
            error!("Failed to load status: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Internal server error"})),
            )
                .into_response()
        }
    }
}

/// The zone schedules are evaluated in: `CRON_RS_TIMEZONE` when set (it is
/// appended to every OnCalendar expression), otherwise the host's zone.
fn effective_timezone(configured: &str) -> (String, &'static str) {
    if !configured.trim().is_empty() {
        return (configured.trim().to_string(), "CRON_RS_TIMEZONE");
    }
    if let Ok(tz) = std::env::var("TZ") {
        let tz = tz.trim_start_matches(':').trim();
        if !tz.is_empty() {
            return (tz.to_string(), "host");
        }
    }
    if let Ok(target) = std::fs::read_link("/etc/localtime") {
        let target = target.to_string_lossy();
        if let Some((_, zone)) = target.split_once("zoneinfo/") {
            return (zone.to_string(), "host");
        }
    }
    if let Ok(zone) = std::fs::read_to_string("/etc/timezone") {
        let zone = zone.trim();
        if !zone.is_empty() {
            return (zone.to_string(), "host");
        }
    }
    ("UTC".to_string(), "host")
}
