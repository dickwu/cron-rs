use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{self, Request, StatusCode};
use http_body_util::BodyExt;
use tower::ServiceExt;

use cron_rs::api;
use cron_rs::config::Config;
use cron_rs::db;
use cron_rs::models::{HookRun, HookRunStatus, JobRun, JobRunStatus, Task};
use cron_rs::systemd::SystemdManager;

// --- MockSystemdManager ---

#[derive(Clone, Default)]
struct MockSystemdManager {
    calls: Arc<Mutex<Vec<String>>>,
    active_timers: Arc<Mutex<std::collections::HashSet<String>>>,
    invalid_schedules: Arc<Mutex<std::collections::HashSet<String>>>,
    install_failure: Arc<Mutex<Option<String>>>,
    active_services: Arc<Mutex<std::collections::HashSet<String>>>,
}

impl MockSystemdManager {
    fn new() -> Self {
        Self::default()
    }

    fn get_calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn set_timer_active(&self, unit_name: &str) {
        self.active_timers
            .lock()
            .unwrap()
            .insert(unit_name.to_string());
    }

    /// Make validate_calendar reject this exact schedule string.
    fn set_schedule_invalid(&self, schedule: &str) {
        self.invalid_schedules
            .lock()
            .unwrap()
            .insert(schedule.to_string());
    }

    /// Report the task's oneshot service as active (a run in progress).
    fn set_service_active(&self, task_name: &str) {
        self.active_services
            .lock()
            .unwrap()
            .insert(task_name.to_string());
    }

    /// Make install_task fail with the given message.
    fn set_install_failure(&self, msg: &str) {
        *self.install_failure.lock().unwrap() = Some(msg.to_string());
    }
}

#[async_trait::async_trait]
impl SystemdManager for MockSystemdManager {
    async fn install_task(&self, task: &Task, stagger_second: Option<u8>) -> anyhow::Result<()> {
        let suffix = stagger_second
            .map(|s| format!("@{}", s))
            .unwrap_or_default();
        self.calls
            .lock()
            .unwrap()
            .push(format!("install_task:{}{}", task.name, suffix));
        if let Some(msg) = self.install_failure.lock().unwrap().clone() {
            anyhow::bail!("{}", msg);
        }
        Ok(())
    }

    async fn remove_task(&self, task_name: &str) -> anyhow::Result<()> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("remove_task:{}", task_name));
        Ok(())
    }

    async fn enable_timer(&self, task_name: &str) -> anyhow::Result<()> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("enable_timer:{}", task_name));
        Ok(())
    }

    async fn disable_timer(&self, task_name: &str) -> anyhow::Result<()> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("disable_timer:{}", task_name));
        Ok(())
    }

    async fn stop_timer(&self, task_name: &str) -> anyhow::Result<()> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("stop_timer:{}", task_name));
        Ok(())
    }

    async fn daemon_reload(&self) -> anyhow::Result<()> {
        self.calls.lock().unwrap().push("daemon_reload".to_string());
        Ok(())
    }

    async fn is_service_active(&self, task_name: &str) -> anyhow::Result<bool> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("is_service_active:{}", task_name));
        Ok(self.active_services.lock().unwrap().contains(task_name))
    }

    async fn active_timer_names(&self) -> anyhow::Result<std::collections::HashSet<String>> {
        self.calls
            .lock()
            .unwrap()
            .push("active_timer_names".to_string());
        Ok(self.active_timers.lock().unwrap().clone())
    }

    async fn validate_calendar(&self, schedule: &str) -> anyhow::Result<()> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("validate_calendar:{}", schedule));
        if self.invalid_schedules.lock().unwrap().contains(schedule) {
            anyhow::bail!(
                "Failed to parse calendar specification '{}': Invalid argument",
                schedule
            );
        }
        Ok(())
    }

    async fn start_service(&self, task: &Task) -> anyhow::Result<()> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("start_service:{}", task.name));
        Ok(())
    }

    async fn preview_calendar(&self, schedule: &str, count: u32) -> anyhow::Result<Vec<String>> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("preview_calendar:{}:{}", schedule, count));
        if self.invalid_schedules.lock().unwrap().contains(schedule) {
            anyhow::bail!(
                "Failed to parse calendar specification '{}': Invalid argument",
                schedule
            );
        }
        Ok((0..count)
            .map(|i| format!("2030-01-{:02}T00:00:00Z", i + 1))
            .collect())
    }
}

// --- Test helpers ---

fn temp_db_path() -> PathBuf {
    let id = uuid::Uuid::new_v4();
    PathBuf::from(format!("/tmp/cron-rs-test-{}.db", id))
}

fn cleanup_db(path: &PathBuf) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(format!("{}-wal", path.display()));
    let _ = std::fs::remove_file(format!("{}-shm", path.display()));
}

/// Generate an argon2 password hash for "testpass123".
fn hash_test_password() -> String {
    use argon2::password_hash::rand_core::OsRng;
    use argon2::password_hash::SaltString;
    use argon2::{Argon2, PasswordHasher};

    let salt = SaltString::generate(&mut OsRng);
    let argon2 = Argon2::default();
    argon2
        .hash_password(b"testpass123", &salt)
        .unwrap()
        .to_string()
}

fn test_config(db_path: &Path) -> Config {
    Config {
        username: "admin".to_string(),
        password_hash: hash_test_password(),
        jwt_secret: "test-secret-key-for-jwt-signing-minimum-length".to_string(),
        host: "127.0.0.1".to_string(),
        port: 9746,
        db_path: db_path.to_path_buf(),
        token_expiry: "24h".to_string(),
        config_dir: PathBuf::from("/tmp"),
        timezone: String::new(),
        cors_origin: Vec::new(),
    }
}

async fn setup_app() -> (axum::Router, PathBuf, MockSystemdManager) {
    let db_path = temp_db_path();
    let database = db::Database::new(&db_path).await.unwrap();
    database.run_migrations().await.unwrap();

    let config = test_config(&db_path);
    let mock_systemd = MockSystemdManager::new();

    let state = api::AppState {
        db: Arc::new(database),
        systemd: Arc::new(mock_systemd.clone()),
        config: Arc::new(config),
        event_bus: cron_rs::event_bus::new(16),
        dashboard_cache: Arc::new(tokio::sync::RwLock::new(
            api::dashboard::DashboardCache::default(),
        )),
    };

    let app = api::router(state);
    (app, db_path, mock_systemd)
}

/// Helper to get a JWT token by logging in.
async fn login(app: &axum::Router) -> String {
    let body = serde_json::json!({
        "username": "admin",
        "password": "testpass123"
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri("/api/v1/auth/login")
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    json["token"].as_str().unwrap().to_string()
}

fn auth_header(token: &str) -> String {
    format!("Bearer {}", token)
}

// --- Tests ---

#[tokio::test]
async fn root_serves_management_page_fallback() {
    let (app, path, _mock) = setup_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri("/")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(
        body.contains("cron-rs"),
        "root route should serve the management page or dashboard fallback"
    );

    cleanup_db(&path);
}

#[tokio::test]
async fn runtime_config_uses_request_host_for_embedded_dashboard() {
    let (app, path, _mock) = setup_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri("/runtime-config.js")
                .header(http::header::HOST, "10.101.0.18:9746")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(body.contains(r#""http://10.101.0.18:9746""#));

    cleanup_db(&path);
}

#[cfg(feature = "embed-web")]
#[tokio::test]
async fn login_route_serves_exported_login_page() {
    let (app, path, _mock) = setup_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri("/login")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8(bytes.to_vec()).unwrap();
    // Case-insensitive: the web export's copy has changed between "Sign In"/"Sign in".
    assert!(body.to_lowercase().contains("sign in"));

    cleanup_db(&path);
}

#[cfg(feature = "embed-web")]
#[tokio::test]
async fn embedded_assets_have_etag_and_honor_if_none_match() {
    let (app, path, _mock) = setup_app().await;

    let first = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/login")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(first.headers()[http::header::CACHE_CONTROL], "no-cache");
    let etag = first.headers()[http::header::ETAG]
        .to_str()
        .unwrap()
        .to_string();
    assert!(etag.starts_with('"') && etag.len() > 10);

    let second = app
        .oneshot(
            Request::builder()
                .uri("/login")
                .header(http::header::IF_NONE_MATCH, &etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::NOT_MODIFIED);
    let bytes = second.into_body().collect().await.unwrap().to_bytes();
    assert!(bytes.is_empty());

    cleanup_db(&path);
}

// T20: POST /auth/login -> valid JWT
#[tokio::test]
async fn t20_login_returns_valid_jwt() {
    let (app, path, _mock) = setup_app().await;

    let body = serde_json::json!({
        "username": "admin",
        "password": "testpass123"
    });

    let response = app
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri("/api/v1/auth/login")
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        json.get("token").is_some(),
        "Response should contain a token"
    );
    let token = json["token"].as_str().unwrap();
    assert!(!token.is_empty(), "Token should not be empty");
    let expires_in = json["expires_in"].as_u64().expect("expires_in");
    assert!(expires_in > 0);
    let expires_at = json["expires_at"].as_str().expect("expires_at");
    let expires_at = chrono::DateTime::parse_from_rfc3339(expires_at).unwrap();
    let delta = expires_at.timestamp() - chrono::Utc::now().timestamp();
    assert!((delta - expires_in as i64).abs() <= 5);

    cleanup_db(&path);
}

// T21: Invalid credentials -> 401
#[tokio::test]
async fn t21_invalid_credentials_returns_401() {
    let (app, path, _mock) = setup_app().await;

    // Wrong password
    let body = serde_json::json!({
        "username": "admin",
        "password": "wrong_password"
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri("/api/v1/auth/login")
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // Wrong username
    let body = serde_json::json!({
        "username": "wrong_user",
        "password": "testpass123"
    });

    let response = app
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri("/api/v1/auth/login")
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    cleanup_db(&path);
}

// T23: CRUD tasks (create -> list -> get -> update -> delete)
#[tokio::test]
async fn t23_crud_tasks() {
    let (app, path, mock) = setup_app().await;
    let token = login(&app).await;

    // --- CREATE ---
    let create_body = serde_json::json!({
        "name": "test-task",
        "command": "echo hello",
        "schedule": "*-*-* *:00:00",
        "description": "A test task",
        "max_retries": 2,
        "retry_delay_secs": 10,
        "lock_key": " staff-api-boot ",
        "sandbox_profile": "staff-api-hyperf"
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri("/api/v1/tasks")
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::from(serde_json::to_string(&create_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let created: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let task_id = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["name"].as_str().unwrap(), "test-task");
    assert_eq!(created["command"].as_str().unwrap(), "echo hello");
    assert_eq!(created["max_retries"].as_i64().unwrap(), 2);
    assert_eq!(created["lock_key"].as_str().unwrap(), "staff-api-boot");
    assert_eq!(
        created["sandbox_profile"].as_str().unwrap(),
        "staff-api-hyperf"
    );

    // Verify systemd install was called
    let calls = mock.get_calls();
    assert!(
        calls.iter().any(|c| c.starts_with("install_task:")),
        "install_task should have been called. Calls: {:?}",
        calls
    );

    // --- LIST ---
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri("/api/v1/tasks")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let tasks: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["name"].as_str().unwrap(), "test-task");
    // The web task list shows the command, so summaries carry it.
    assert!(tasks[0].get("command").is_some());
    assert!(tasks[0].get("description").is_none());

    // --- GET ---
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri(format!("/api/v1/tasks/{}", task_id))
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let fetched: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(fetched["id"].as_str().unwrap(), &task_id);

    // --- DETAIL ---
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri(format!("/api/v1/tasks/{}/detail", task_id))
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let detail: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(detail["task"]["id"].as_str().unwrap(), &task_id);
    assert!(detail["hooks"].as_array().unwrap().is_empty());
    assert!(detail["runs"].as_array().unwrap().is_empty());

    // --- UPDATE ---
    let update_body = serde_json::json!({
        "command": "echo updated",
        "description": "Updated description",
        "lock_key": null,
        "sandbox_profile": null
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::PUT)
                .uri(format!("/api/v1/tasks/{}", task_id))
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::from(serde_json::to_string(&update_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let updated: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(updated["command"].as_str().unwrap(), "echo updated");
    assert_eq!(
        updated["description"].as_str().unwrap(),
        "Updated description"
    );
    assert!(updated["lock_key"].is_null());
    assert!(updated["sandbox_profile"].is_null());
    // Name should be unchanged
    assert_eq!(updated["name"].as_str().unwrap(), "test-task");

    // --- DELETE ---
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::DELETE)
                .uri(format!("/api/v1/tasks/{}", task_id))
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    // Verify systemd remove was called
    let calls = mock.get_calls();
    assert!(
        calls.iter().any(|c| c.starts_with("remove_task:")),
        "remove_task should have been called. Calls: {:?}",
        calls
    );

    // Verify task is gone
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri(format!("/api/v1/tasks/{}", task_id))
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    cleanup_db(&path);
}

#[tokio::test]
async fn update_task_put_toggles_enabled() {
    let (app, db_path, mock) = setup_app().await;
    let token = login(&app).await;

    // Created enabled and installed.
    let id = create_enabled_task(&app, &token, "toggle-me").await;

    // PUT enabled=false: persists disabled and stops/disables the timer.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::PUT)
                .uri(format!("/api/v1/tasks/{}", id))
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::from(
                    serde_json::to_string(&serde_json::json!({ "enabled": false })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let task: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(task["enabled"], serde_json::json!(false));

    let calls = mock.get_calls();
    assert!(
        calls.contains(&"disable_timer:toggle-me".to_string()),
        "expected disable_timer, got {:?}",
        calls
    );
    assert!(
        calls.contains(&"stop_timer:toggle-me".to_string()),
        "expected stop_timer, got {:?}",
        calls
    );
    let disable_idx = calls
        .iter()
        .position(|c| c == "disable_timer:toggle-me")
        .unwrap();

    // Persisted as disabled.
    let fetched = get_json(&app, &token, &format!("/api/v1/tasks/{}", id)).await;
    assert_eq!(fetched["enabled"], serde_json::json!(false));

    // PUT enabled=true: re-installs (and thus re-enables) the timer.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::PUT)
                .uri(format!("/api/v1/tasks/{}", id))
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::from(
                    serde_json::to_string(&serde_json::json!({ "enabled": true })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let task: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(task["enabled"], serde_json::json!(true));

    // The reinstall happened after the disable (i.e. it's from the re-enable,
    // not the initial create).
    assert!(
        mock.get_calls()
            .iter()
            .skip(disable_idx)
            .any(|c| c.starts_with("install_task:toggle-me")),
        "expected install_task after re-enable, got {:?}",
        mock.get_calls()
    );

    cleanup_db(&db_path);
}

#[tokio::test]
async fn tasks_accept_and_persist_tags() {
    let (app, path, _mock) = setup_app().await;
    let token = login(&app).await;

    let create_body = serde_json::json!({
        "name": "tagged-task",
        "command": "echo hello",
        "schedule": "*-*-* 02:00:00",
        "tags": ["prod", " backup ", "PROD", ""]
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri("/api/v1/tasks")
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::from(serde_json::to_string(&create_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let created: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let task_id = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["tags"][0].as_str().unwrap(), "prod");
    assert_eq!(created["tags"][1].as_str().unwrap(), "backup");
    assert_eq!(created["tags"].as_array().unwrap().len(), 2);

    let update_body = serde_json::json!({
        "tags": ["ops", "nightly"]
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::PUT)
                .uri(format!("/api/v1/tasks/{}", task_id))
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::from(serde_json::to_string(&update_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let updated: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(updated["tags"][0].as_str().unwrap(), "ops");
    assert_eq!(updated["tags"][1].as_str().unwrap(), "nightly");

    let response = app
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri("/api/v1/tasks")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let tasks: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(tasks[0]["tags"][0].as_str().unwrap(), "ops");
    assert_eq!(tasks[0]["tags"][1].as_str().unwrap(), "nightly");

    cleanup_db(&path);
}

// T28: CRUD hooks
#[tokio::test]
async fn t28_crud_hooks() {
    let (app, path, _mock) = setup_app().await;
    let token = login(&app).await;

    // Create a task first
    let create_task = serde_json::json!({
        "name": "hook-task",
        "command": "echo hello",
        "schedule": "*-*-* *:00:00"
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri("/api/v1/tasks")
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::from(serde_json::to_string(&create_task).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let task: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let task_id = task["id"].as_str().unwrap();

    // --- CREATE HOOK ---
    let create_hook = serde_json::json!({
        "hook_type": "on_failure",
        "command": "curl http://alert",
        "timeout_secs": 30,
        "run_order": 1
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri(format!("/api/v1/tasks/{}/hooks", task_id))
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::from(serde_json::to_string(&create_hook).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let hook: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let hook_id = hook["id"].as_str().unwrap().to_string();
    assert_eq!(hook["hook_type"].as_str().unwrap(), "on_failure");
    assert_eq!(hook["command"].as_str().unwrap(), "curl http://alert");
    assert_eq!(hook["run_order"].as_i64().unwrap(), 1);

    // --- LIST HOOKS ---
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri(format!("/api/v1/tasks/{}/hooks", task_id))
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let hooks: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(hooks.len(), 1);

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri("/api/v1/hooks")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let all_hooks: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(all_hooks.len(), 1);
    assert_eq!(all_hooks[0]["task_id"].as_str().unwrap(), task_id);

    // --- UPDATE HOOK ---
    let update_hook = serde_json::json!({
        "command": "curl http://new-alert",
        "run_order": 2
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::PUT)
                .uri(format!("/api/v1/hooks/{}", hook_id))
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::from(serde_json::to_string(&update_hook).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let updated: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        updated["command"].as_str().unwrap(),
        "curl http://new-alert"
    );
    assert_eq!(updated["run_order"].as_i64().unwrap(), 2);

    // --- DELETE HOOK ---
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::DELETE)
                .uri(format!("/api/v1/hooks/{}", hook_id))
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    // Verify hook is gone
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri(format!("/api/v1/tasks/{}/hooks", task_id))
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let hooks: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
    assert!(hooks.is_empty());

    cleanup_db(&path);
}

#[tokio::test]
async fn global_hooks_api_crud() {
    let (app, path, _mock) = setup_app().await;
    let token = login(&app).await;

    let create_hook = serde_json::json!({
        "hook_type": "on_success",
        "command": "echo global-success",
        "timeout_secs": 20,
        "run_order": 2
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri("/api/v1/hooks/global")
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::from(serde_json::to_string(&create_hook).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let hook: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let hook_id = hook["id"].as_str().unwrap().to_string();
    assert!(hook["task_id"].is_null());

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri("/api/v1/hooks/global")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let hooks: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(hooks.len(), 1);
    assert!(hooks[0]["task_id"].is_null());

    let update_hook = serde_json::json!({
        "command": "echo global-updated"
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::PUT)
                .uri(format!("/api/v1/hooks/{}", hook_id))
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::from(serde_json::to_string(&update_hook).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let updated: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(updated["command"].as_str().unwrap(), "echo global-updated");
    assert!(updated["task_id"].is_null());

    cleanup_db(&path);
}

// T29: Runs list with filters
#[tokio::test]
async fn t29_runs_list_with_filters() {
    let (app, path, _mock) = setup_app().await;
    let token = login(&app).await;

    // Create a task via API
    let create_task = serde_json::json!({
        "name": "runs-test",
        "command": "echo hello",
        "schedule": "*-*-* *:00:00"
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri("/api/v1/tasks")
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::from(serde_json::to_string(&create_task).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let task: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let task_id = task["id"].as_str().unwrap().to_string();

    // Insert runs directly into DB for testing filters
    let db_path = path.clone();
    let database = db::Database::new(&db_path).await.unwrap();
    let conn = database.connect().await.unwrap();

    for status in [
        cron_rs::models::JobRunStatus::Success,
        cron_rs::models::JobRunStatus::Failed,
    ] {
        let run = cron_rs::models::JobRun {
            id: String::new(),
            task_id: task_id.clone(),
            started_at: String::new(),
            finished_at: Some("2024-01-01 12:00:00".to_string()),
            exit_code: Some(0),
            stdout: "large stdout payload".to_string(),
            stderr: "large stderr payload".to_string(),
            status,
            attempt: 1,
            duration_ms: Some(100),
        };
        db::runs::create_job_run(&conn, &run).await.unwrap();
    }

    // List all runs: paged object, never any output.
    let page = get_json(&app, &token, "/api/v1/runs").await;
    let runs = page["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 2);
    assert!(page["next_cursor"].is_null());
    for r in runs {
        assert!(r.get("stdout").is_none());
        assert!(r.get("stderr").is_none());
        assert_eq!(
            r["stdout_bytes"].as_i64(),
            Some("large stdout payload".len() as i64)
        );
        assert_eq!(
            r["stderr_bytes"].as_i64(),
            Some("large stderr payload".len() as i64)
        );
    }

    // include_output no longer inflates list responses.
    let page = get_json(&app, &token, "/api/v1/runs?include_output=true").await;
    assert!(page["runs"][0].get("stdout").is_none());

    // Legacy bare-array shape behind format=array.
    let legacy = get_json(&app, &token, "/api/v1/runs?format=array").await;
    let legacy = legacy.as_array().unwrap();
    assert_eq!(legacy.len(), 2);
    assert!(legacy[0].get("stdout").is_none());

    // Filter by task_id
    let page = get_json(&app, &token, &format!("/api/v1/runs?task_id={}", task_id)).await;
    assert_eq!(page["runs"].as_array().unwrap().len(), 2);

    // Filter by status
    let page = get_json(&app, &token, "/api/v1/runs?status=failed").await;
    let runs = page["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["status"].as_str().unwrap(), "failed");

    // List task-specific runs
    let page = get_json(&app, &token, &format!("/api/v1/tasks/{}/runs", task_id)).await;
    let runs = page["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 2);
    assert!(runs[0].get("stdout").is_none());

    // Detail is metadata-only by default; include_output=true restores output.
    let run_id = runs[0]["id"].as_str().unwrap();
    let detail = get_json(&app, &token, &format!("/api/v1/runs/{run_id}")).await;
    assert!(detail.get("stdout").is_none());
    assert_eq!(detail["stdout_bytes"].as_i64(), Some(20));
    let detail = get_json(
        &app,
        &token,
        &format!("/api/v1/runs/{run_id}?include_output=true"),
    )
    .await;
    assert_eq!(detail["stdout"].as_str(), Some("large stdout payload"));
    assert_eq!(detail["stderr"].as_str(), Some("large stderr payload"));
    assert_eq!(detail["output_capped"].as_bool(), Some(false));

    // Bad filters are 400s, not silently ignored.
    for uri in [
        "/api/v1/runs?status=bogus",
        "/api/v1/runs?since=yesterday-ish",
        "/api/v1/runs?before=no-such-run",
        "/api/v1/runs?limit=0",
        "/api/v1/runs?format=xml",
        "/api/v1/runs?offset=10",
    ] {
        let (status, _) = get_status(&app, &token, uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
    }

    cleanup_db(&path);
}

async fn get_status(app: &axum::Router, token: &str, uri: &str) -> (StatusCode, serde_json::Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri(uri)
                .header(http::header::AUTHORIZATION, auth_header(token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

#[tokio::test]
async fn runs_keyset_pagination_walks_all_pages_without_overlap() {
    let (app, path, _mock) = setup_app().await;
    let token = login(&app).await;
    let task_id = create_enabled_task(&app, &token, "page-task").await;
    let database = db::Database::new(&path).await.unwrap();
    let conn = database.connect().await.unwrap();

    // 7 runs, two pairs sharing the same started_at (tie broken by id).
    let base = chrono::Utc::now() - chrono::Duration::hours(1);
    for i in 0..7i64 {
        let ts = base + chrono::Duration::seconds(i / 2);
        seed_run(&conn, &task_id, JobRunStatus::Success, ts).await;
    }

    let mut seen = Vec::new();
    let mut uri = "/api/v1/runs?limit=3".to_string();
    let mut pages = 0;
    loop {
        let page = get_json(&app, &token, &uri).await;
        pages += 1;
        let runs = page["runs"].as_array().unwrap();
        assert!(runs.len() <= 3);
        for r in runs {
            seen.push((
                r["started_at"].as_str().unwrap().to_string(),
                r["id"].as_str().unwrap().to_string(),
            ));
        }
        match page["next_cursor"].as_str() {
            Some(c) => uri = format!("/api/v1/runs?limit=3&before={c}"),
            None => break,
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(seen.len(), 7);
    let mut sorted = seen.clone();
    sorted.sort();
    sorted.reverse();
    assert_eq!(seen, sorted, "pages must be in (started_at, id) DESC order");
    sorted.dedup();
    assert_eq!(sorted.len(), 7, "no run may appear twice");

    // A timestamp cursor returns runs strictly older than it.
    let cutoff =
        (base + chrono::Duration::seconds(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let page = get_json(&app, &token, &format!("/api/v1/runs?before={cutoff}")).await;
    assert_eq!(page["runs"].as_array().unwrap().len(), 2);

    // Limits: max 500, default 50.
    let page = get_json(&app, &token, "/api/v1/runs?limit=100000").await;
    assert_eq!(page["runs"].as_array().unwrap().len(), 7);

    // since filters by start time.
    let page = get_json(&app, &token, "/api/v1/runs?since=1m").await;
    assert_eq!(page["runs"].as_array().unwrap().len(), 0);

    cleanup_db(&path);
}

#[tokio::test]
async fn run_log_endpoint_supports_offset_tail_and_limits() {
    let (app, path, _mock) = setup_app().await;
    let token = login(&app).await;
    let task_id = create_enabled_task(&app, &token, "log-task").await;
    let database = db::Database::new(&path).await.unwrap();
    let conn = database.connect().await.unwrap();

    let run = db::runs::create_job_run(
        &conn,
        &JobRun {
            id: String::new(),
            task_id: task_id.clone(),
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
    let mut writer = db::output::OutputWriter::new(&run.id, 64 << 20);
    use db::output::OutputStream::{Stderr, Stdout};
    writer
        .append(
            &conn,
            &[
                (Stdout, b"0123456789".to_vec()),
                (Stderr, b"ERR1\n".to_vec()),
            ],
        )
        .await
        .unwrap();
    writer
        .append(&conn, &[(Stdout, b"abcdef".to_vec())])
        .await
        .unwrap();

    let base = format!("/api/v1/runs/{}/log", run.id);

    // Combined (default) is in write order across streams.
    let all = get_json(&app, &token, &base).await;
    assert_eq!(all["data"], "0123456789ERR1\nabcdef");
    assert_eq!(all["total_bytes"], 21);
    assert_eq!(all["next_offset"], 21);
    assert_eq!(all["complete"], false, "run still running");

    // offset + limit pages through stdout.
    let p1 = get_json(
        &app,
        &token,
        &format!("{base}?stream=stdout&offset=0&limit=4"),
    )
    .await;
    assert_eq!(p1["data"], "0123");
    assert_eq!(p1["offset"], 0);
    assert_eq!(p1["next_offset"], 4);
    let p2 = get_json(
        &app,
        &token,
        &format!("{base}?stream=stdout&offset=8&limit=4"),
    )
    .await;
    assert_eq!(p2["data"], "89ab", "page spans two chunks");
    assert_eq!(p2["next_offset"], 12);

    // offset past the end is an empty page at the end.
    let end = get_json(&app, &token, &format!("{base}?stream=stdout&offset=999")).await;
    assert_eq!(end["data"], "");
    assert_eq!(end["offset"], 16);

    // tail returns the last N bytes.
    let tail = get_json(&app, &token, &format!("{base}?stream=stdout&tail=3")).await;
    assert_eq!(tail["data"], "def");
    assert_eq!(tail["offset"], 13);
    let stderr = get_json(&app, &token, &format!("{base}?stream=stderr")).await;
    assert_eq!(stderr["data"], "ERR1\n");

    // Invalid params.
    for q in ["offset=-1", "limit=0", "tail=-5", "stream=both"] {
        let (status, _) = get_status(&app, &token, &format!("{base}?{q}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{q}");
    }
    let (status, _) = get_status(&app, &token, "/api/v1/runs/nope/log").await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // limit is capped at 1 MiB.
    let big = vec![b'x'; 1_500_000];
    writer.append(&conn, &[(Stdout, big)]).await.unwrap();
    let capped = get_json(
        &app,
        &token,
        &format!("{base}?stream=stdout&limit=99999999"),
    )
    .await;
    assert_eq!(capped["data"].as_str().unwrap().len(), 1_048_576);
    assert_eq!(capped["next_offset"], 1_048_576);
    let default = get_json(&app, &token, &format!("{base}?stream=stdout")).await;
    assert_eq!(default["data"].as_str().unwrap().len(), 65_536);

    // Finish the run: reading to the end is now `complete`.
    let mut finished = db::runs::get_job_run_by_id(&conn, &run.id).await.unwrap();
    finished.status = JobRunStatus::Success;
    finished.finished_at = Some(chrono::Utc::now().to_rfc3339());
    db::runs::update_job_run(&conn, &finished).await.unwrap();
    let last = get_json(&app, &token, &format!("{base}?stream=stdout&tail=10")).await;
    assert_eq!(last["complete"], true);

    // Download streams the whole thing as text/plain.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("{base}/download?stream=stdout"))
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers()[http::header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .starts_with("text/plain"));
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(bytes.len(), 16 + 1_500_000);
    assert!(bytes.starts_with(b"0123456789abcdef"));

    cleanup_db(&path);
}

#[tokio::test]
async fn run_log_reads_legacy_inline_output() {
    let (app, path, _mock) = setup_app().await;
    let token = login(&app).await;
    let task_id = create_enabled_task(&app, &token, "legacy-task").await;
    let database = db::Database::new(&path).await.unwrap();
    let conn = database.connect().await.unwrap();
    // Pre-0.1.6 rows kept output inline in job_runs.
    let run = db::runs::create_job_run(
        &conn,
        &JobRun {
            id: String::new(),
            task_id,
            started_at: String::new(),
            finished_at: Some(chrono::Utc::now().to_rfc3339()),
            exit_code: Some(0),
            stdout: "héllo wörld".to_string(),
            stderr: "warn\n".to_string(),
            status: JobRunStatus::Success,
            attempt: 1,
            duration_ms: Some(1),
        },
    )
    .await
    .unwrap();
    let base = format!("/api/v1/runs/{}/log", run.id);
    let all = get_json(&app, &token, &base).await;
    assert_eq!(all["data"], "héllo wörldwarn\n");
    assert_eq!(all["complete"], true);
    // A page boundary inside a multi-byte char never yields U+FFFD.
    let p = get_json(&app, &token, &format!("{base}?stream=stdout&limit=2")).await;
    assert_eq!(p["data"], "h");
    assert_eq!(p["next_offset"], 1);
    let p = get_json(
        &app,
        &token,
        &format!("{base}?stream=stdout&offset=1&limit=2"),
    )
    .await;
    assert_eq!(p["data"], "é");
    cleanup_db(&path);
}

#[tokio::test]
async fn legacy_inline_output_is_converted_to_chunks() {
    let (app, path, _mock) = setup_app().await;
    let token = login(&app).await;
    let task_id = create_enabled_task(&app, &token, "legacy-convert").await;
    let database = db::Database::new(&path).await.unwrap();
    let conn = database.connect().await.unwrap();
    let legacy = |stdout: String, status: JobRunStatus| JobRun {
        id: String::new(),
        task_id: task_id.clone(),
        started_at: String::new(),
        finished_at: Some(chrono::Utc::now().to_rfc3339()),
        exit_code: Some(0),
        stdout,
        stderr: "warn\n".to_string(),
        status,
        attempt: 1,
        duration_ms: Some(1),
    };
    // > MAX_CHUNK_BYTES so it splits into several chunks.
    let big: String = (0..700_000)
        .map(|i| (b'a' + (i % 26) as u8) as char)
        .collect();
    let done = db::runs::create_job_run(&conn, &legacy(big.clone(), JobRunStatus::Success))
        .await
        .unwrap();
    let running = db::runs::create_job_run(&conn, &legacy("x".into(), JobRunStatus::Running))
        .await
        .unwrap();

    let base = format!("/api/v1/runs/{}/log", done.id);
    let urls = [
        format!("{base}?stream=stdout&offset=262140&limit=20"),
        format!("{base}?stream=combined&tail=10"),
        format!("{base}?stream=stderr"),
    ];
    let mut before = Vec::new();
    for u in &urls {
        before.push(get_json(&app, &token, u).await);
    }

    assert_eq!(
        db::output::convert_legacy_batch(&conn, 10).await.unwrap(),
        1
    );
    assert_eq!(
        db::output::convert_legacy_batch(&conn, 10).await.unwrap(),
        0
    );

    for (u, b) in urls.iter().zip(&before) {
        assert_eq!(&get_json(&app, &token, u).await, b, "{u}");
    }
    let mut rows = conn
        .query(
            "SELECT output_chunked, length(stdout), stdout_bytes,
                    (SELECT COUNT(*) FROM run_output WHERE run_id = job_runs.id)
             FROM job_runs WHERE id = ?1",
            [done.id.as_str()],
        )
        .await
        .unwrap();
    let row = rows.next().await.unwrap().unwrap();
    assert_eq!(row.get::<i64>(0).unwrap(), 1);
    assert_eq!(row.get::<i64>(1).unwrap(), 0, "inline output cleared");
    assert_eq!(row.get::<i64>(2).unwrap(), 700_000);
    assert_eq!(
        row.get::<i64>(3).unwrap(),
        3 + 1,
        "3 stdout chunks + stderr"
    );
    drop(rows);

    // A run an old runner may still be writing is left alone.
    let mut rows = conn
        .query(
            "SELECT output_chunked FROM job_runs WHERE id = ?1",
            [running.id.as_str()],
        )
        .await
        .unwrap();
    assert_eq!(
        rows.next().await.unwrap().unwrap().get::<i64>(0).unwrap(),
        0
    );

    cleanup_db(&path);
}

#[tokio::test]
async fn run_hook_runs_route_returns_hook_runs() {
    let (app, path, _mock) = setup_app().await;
    let token = login(&app).await;

    let create_task = serde_json::json!({
        "name": "hook-run-task",
        "command": "echo hello",
        "schedule": "*-*-* *:00:00"
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri("/api/v1/tasks")
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::from(serde_json::to_string(&create_task).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let task: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let task_id = task["id"].as_str().unwrap().to_string();

    let create_hook = serde_json::json!({
        "hook_type": "on_failure",
        "command": "echo alert",
        "timeout_secs": 30,
        "run_order": 0
    });

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri(format!("/api/v1/tasks/{}/hooks", task_id))
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::from(serde_json::to_string(&create_hook).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let hook: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let hook_id = hook["id"].as_str().unwrap().to_string();

    let database = db::Database::new(&path).await.unwrap();
    let conn = database.connect().await.unwrap();
    let run = db::runs::create_job_run(
        &conn,
        &JobRun {
            id: String::new(),
            task_id: task_id.clone(),
            started_at: String::new(),
            finished_at: Some("2026-04-28 12:00:05".to_string()),
            exit_code: Some(1),
            stdout: "stdout".to_string(),
            stderr: "stderr".to_string(),
            status: JobRunStatus::Failed,
            attempt: 1,
            duration_ms: Some(5000),
        },
    )
    .await
    .unwrap();

    db::runs::create_hook_run(
        &conn,
        &HookRun {
            id: String::new(),
            job_run_id: run.id.clone(),
            hook_id: hook_id.clone(),
            exit_code: Some(0),
            stdout: "hook stdout".to_string(),
            stderr: String::new(),
            started_at: String::new(),
            finished_at: Some("2026-04-28 12:00:06".to_string()),
            status: HookRunStatus::Success,
        },
    )
    .await
    .unwrap();

    let response = app
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri(format!("/api/v1/runs/{}/hooks", run.id))
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let runs: Vec<serde_json::Value> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["hook_id"].as_str().unwrap(), hook_id);
    assert_eq!(runs[0]["status"].as_str().unwrap(), "success");

    cleanup_db(&path);
}

// T30: Health endpoint returns ok
#[tokio::test]
async fn t30_health_endpoint_returns_ok() {
    let (app, path, _mock) = setup_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri("/api/v1/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(json["status"].as_str().unwrap(), "ok");

    cleanup_db(&path);
}

#[tokio::test]
async fn events_route_returns_sse_headers() {
    let (app, path, _mock) = setup_app().await;
    let token = login(&app).await;

    let response = app
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri("/api/v1/events")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get(http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    assert!(content_type.starts_with("text/event-stream"));

    cleanup_db(&path);
}

// Auth middleware: request without token -> 401
#[tokio::test]
async fn auth_middleware_no_token_returns_401() {
    let (app, path, _mock) = setup_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri("/api/v1/tasks")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    cleanup_db(&path);
}

// Auth middleware: request with invalid token -> 401
#[tokio::test]
async fn auth_middleware_invalid_token_returns_401() {
    let (app, path, _mock) = setup_app().await;

    let response = app
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri("/api/v1/tasks")
                .header(http::header::AUTHORIZATION, "Bearer invalid-token-xyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    cleanup_db(&path);
}

// Task not found -> 404
#[tokio::test]
async fn task_not_found_returns_404() {
    let (app, path, _mock) = setup_app().await;
    let token = login(&app).await;

    let response = app
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri("/api/v1/tasks/nonexistent-task-id")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    cleanup_db(&path);
}

// Duplicate task name -> 409 conflict
#[tokio::test]
async fn duplicate_task_name_returns_409() {
    let (app, path, _mock) = setup_app().await;
    let token = login(&app).await;

    let body = serde_json::json!({
        "name": "dup-task",
        "command": "echo 1",
        "schedule": "*-*-* *:00:00"
    });

    // First creation
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri("/api/v1/tasks")
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    // Second creation with same name
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri("/api/v1/tasks")
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);

    cleanup_db(&path);
}

// --- Dashboard aggregation tests ---

async fn seed_run(
    conn: &libsql::Connection,
    task_id: &str,
    status: cron_rs::models::JobRunStatus,
    started_at: chrono::DateTime<chrono::Utc>,
) {
    let run = JobRun {
        id: String::new(),
        task_id: task_id.to_string(),
        started_at: started_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        finished_at: None,
        exit_code: None,
        stdout: String::new(),
        stderr: String::new(),
        status,
        attempt: 1,
        duration_ms: Some(10),
    };
    db::runs::create_job_run(conn, &run).await.unwrap();
}

async fn create_enabled_task(app: &axum::Router, token: &str, name: &str) -> String {
    let body = serde_json::json!({
        "name": name,
        "command": "/bin/true",
        "schedule": "*-*-* 03:00:00",
    });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri("/api/v1/tasks")
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(token))
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let task: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let id = task["id"].as_str().unwrap().to_string();

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri(format!("/api/v1/tasks/{}/enable", id))
                .header(http::header::AUTHORIZATION, auth_header(token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    id
}

async fn get_json(app: &axum::Router, token: &str, uri: &str) -> serde_json::Value {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri(uri)
                .header(http::header::AUTHORIZATION, auth_header(token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "GET {} failed", uri);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn dashboard_summary_counts_exactly_and_batches_timer_lookup() {
    let (app, path, mock) = setup_app().await;
    let token = login(&app).await;

    let task_id = create_enabled_task(&app, &token, "summary-task").await;
    mock.set_timer_active("cron-rs-summary-task.timer");

    let database = db::Database::new(&path).await.unwrap();
    let conn = database.connect().await.unwrap();
    let now = chrono::Utc::now();
    use cron_rs::models::JobRunStatus as S;
    for _ in 0..3 {
        seed_run(
            &conn,
            &task_id,
            S::Success,
            now - chrono::Duration::hours(1),
        )
        .await;
    }
    seed_run(&conn, &task_id, S::Failed, now - chrono::Duration::hours(2)).await;
    seed_run(
        &conn,
        &task_id,
        S::Timeout,
        now - chrono::Duration::hours(2),
    )
    .await;
    // Outside the 24h window: must not be counted.
    seed_run(
        &conn,
        &task_id,
        S::Success,
        now - chrono::Duration::hours(30),
    )
    .await;

    let summary = get_json(&app, &token, "/api/v1/dashboard/summary").await;
    assert_eq!(summary["runs_24h"], 5);
    assert_eq!(summary["recent_failures_24h"], 2);
    assert_eq!(summary["task_count"], 1);
    assert_eq!(summary["active_timers"], 1);
    assert!((summary["success_rate"].as_f64().unwrap() - 60.0).abs() < 0.001);

    // The timer state must come from one batched call, not one per task.
    let calls = mock.get_calls();
    assert!(calls.contains(&"active_timer_names".to_string()));

    cleanup_db(&path);
}

#[tokio::test]
async fn dashboard_heatmap_aggregates_daily_counts() {
    let (app, path, _mock) = setup_app().await;
    let token = login(&app).await;
    let task_id = create_enabled_task(&app, &token, "heatmap-task").await;

    let database = db::Database::new(&path).await.unwrap();
    let conn = database.connect().await.unwrap();
    use cron_rs::models::JobRunStatus as S;
    let recent = chrono::Utc::now() - chrono::Duration::hours(1);
    let earlier = chrono::Utc::now() - chrono::Duration::hours(26);
    seed_run(&conn, &task_id, S::Success, recent).await;
    seed_run(&conn, &task_id, S::Success, recent).await;
    seed_run(&conn, &task_id, S::Failed, recent).await;
    seed_run(&conn, &task_id, S::Timeout, earlier).await;

    let heatmap = get_json(&app, &token, "/api/v1/dashboard/heatmap").await;
    assert_eq!(heatmap["days"], 365);
    let buckets = heatmap["buckets"].as_array().unwrap();
    assert_eq!(buckets.len(), 2);

    let earlier_date = earlier.format("%Y-%m-%d").to_string();
    let recent_date = recent.format("%Y-%m-%d").to_string();
    assert_eq!(buckets[0]["date"], earlier_date);
    assert_eq!(buckets[0]["total"], 1);
    assert_eq!(buckets[0]["failed"], 1);
    assert_eq!(buckets[1]["date"], recent_date);
    assert_eq!(buckets[1]["total"], 3);
    assert_eq!(buckets[1]["failed"], 1);

    cleanup_db(&path);
}

#[tokio::test]
async fn dashboard_task_activity_returns_per_task_daily_rows() {
    let (app, path, _mock) = setup_app().await;
    let token = login(&app).await;
    let task_a = create_enabled_task(&app, &token, "activity-a").await;
    let task_b = create_enabled_task(&app, &token, "activity-b").await;

    let database = db::Database::new(&path).await.unwrap();
    let conn = database.connect().await.unwrap();
    use cron_rs::models::JobRunStatus as S;
    let at = chrono::Utc::now() - chrono::Duration::hours(1);
    seed_run(&conn, &task_a, S::Success, at).await;
    seed_run(&conn, &task_a, S::Success, at).await;
    seed_run(&conn, &task_b, S::Failed, at).await;

    let activity = get_json(&app, &token, "/api/v1/dashboard/task-activity?days=7").await;
    assert_eq!(activity["days"], 7);
    let rows = activity["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);

    let date = at.format("%Y-%m-%d").to_string();
    let row_a = rows
        .iter()
        .find(|r| r["task_id"] == task_a.as_str())
        .expect("row for task a");
    assert_eq!(row_a["date"], date);
    assert_eq!(row_a["counts"]["success"], 2);
    let row_b = rows
        .iter()
        .find(|r| r["task_id"] == task_b.as_str())
        .expect("row for task b");
    assert_eq!(row_b["counts"]["failed"], 1);

    cleanup_db(&path);
}

// Every-minute tasks must never fire on the same second: each create
// respreads the group across distinct stagger seconds, and other schedules
// stay unstaggered.
#[tokio::test]
async fn every_minute_tasks_get_distinct_stagger_seconds() {
    let (app, path, mock) = setup_app().await;
    let token = login(&app).await;

    let create = |name: &str, schedule: &str| {
        let body = serde_json::json!({
            "name": name,
            "command": "echo hi",
            "schedule": schedule,
        });
        let request = Request::builder()
            .method(http::Method::POST)
            .uri("/api/v1/tasks")
            .header(http::header::CONTENT_TYPE, "application/json")
            .header(http::header::AUTHORIZATION, auth_header(&token))
            .body(Body::from(serde_json::to_string(&body).unwrap()))
            .unwrap();
        app.clone().oneshot(request)
    };

    // A lone every-minute task sits in the middle of the minute: (2*0+1)*30/1.
    let response = create("em-a", "*-*-* *:*:00").await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert!(
        mock.get_calls()
            .contains(&"install_task:em-a@30".to_string()),
        "single every-minute task should land on second 30. Calls: {:?}",
        mock.get_calls()
    );

    // A second member respreads the group to seconds 15 and 45 (id order
    // decides which task gets which slot).
    let response = create("em-b", "minutely").await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    // An hourly task is never staggered.
    let response = create("hourly-c", "*-*-* *:00:00").await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    let calls = mock.get_calls();
    let last_stagger = |name: &str| -> Option<u8> {
        let prefix = format!("install_task:{}@", name);
        calls
            .iter()
            .rev()
            .find_map(|c| c.strip_prefix(&prefix))
            .map(|s| s.parse().unwrap())
    };

    let second_a = last_stagger("em-a").expect("em-a should be staggered");
    let second_b = last_stagger("em-b").expect("em-b should be staggered");
    assert_ne!(
        second_a, second_b,
        "every-minute tasks must not share a second"
    );
    let mut seconds = [second_a, second_b];
    seconds.sort_unstable();
    assert_eq!(seconds, [15, 45], "two tasks should be evenly spread");
    assert!(
        calls.contains(&"install_task:hourly-c".to_string()),
        "hourly task should install without a stagger second. Calls: {:?}",
        calls
    );

    cleanup_db(&path);
}

// --- Schedule validation & systemd failure surfacing ---

/// POST /tasks with a schedule systemd cannot parse must be rejected up
/// front: 400, nothing persisted, nothing installed.
#[tokio::test]
async fn create_task_rejects_invalid_schedule() {
    let (app, path, mock) = setup_app().await;
    let token = login(&app).await;
    mock.set_schedule_invalid("*-*-* *:*/2:00");

    let body = serde_json::json!({
        "name": "bad-schedule-task",
        "command": "echo hello",
        "schedule": "*-*-* *:*/2:00"
    });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri("/api/v1/tasks")
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let error = json["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("invalid schedule"),
        "error should say the schedule is invalid, got: {}",
        error
    );

    // Nothing persisted, nothing installed.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri("/api/v1/tasks")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let tasks: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(tasks.as_array().unwrap().len(), 0, "task must not be saved");
    assert!(
        !mock
            .get_calls()
            .iter()
            .any(|c| c.starts_with("install_task:")),
        "install_task must not be called for a rejected schedule"
    );

    cleanup_db(&path);
}

/// PUT /tasks/:id with an invalid schedule must be rejected and leave the
/// stored task untouched.
#[tokio::test]
async fn update_task_rejects_invalid_schedule() {
    let (app, path, mock) = setup_app().await;
    let token = login(&app).await;
    mock.set_schedule_invalid("*-*-* *:*/2:00");

    let body = serde_json::json!({
        "name": "sync-task",
        "command": "echo hello",
        "schedule": "*-*-* 02:00:00"
    });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri("/api/v1/tasks")
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let created: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let id = created["id"].as_str().unwrap().to_string();

    let update = serde_json::json!({ "schedule": "*-*-* *:*/2:00" });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::PUT)
                .uri(format!("/api/v1/tasks/{}", id))
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::from(serde_json::to_string(&update).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(
        json["error"]
            .as_str()
            .unwrap_or_default()
            .contains("invalid schedule"),
        "error should say the schedule is invalid, got: {}",
        json["error"]
    );

    // Stored schedule unchanged.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri(format!("/api/v1/tasks/{}", id))
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let task: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(task["schedule"], serde_json::json!("*-*-* 02:00:00"));

    cleanup_db(&path);
}

/// When systemd unit installation fails on create, the client must be told
/// (500 with a message) instead of a silent 201.
#[tokio::test]
async fn create_task_surfaces_systemd_install_failure() {
    let (app, path, mock) = setup_app().await;
    let token = login(&app).await;
    mock.set_install_failure("simulated systemctl failure");

    let body = serde_json::json!({
        "name": "install-fails",
        "command": "echo hello",
        "schedule": "*-*-* 02:00:00"
    });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri("/api/v1/tasks")
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let error = json["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("systemd") && error.contains("simulated systemctl failure"),
        "error should describe the systemd failure, got: {}",
        error
    );

    // The task row itself was saved; the error is about scheduling only.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri("/api/v1/tasks")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let tasks: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(tasks.as_array().unwrap().len(), 1);

    cleanup_db(&path);
}

/// When systemd unit reinstall fails on update, the client must be told
/// (500 with a message) instead of a silent 200.
#[tokio::test]
async fn update_task_surfaces_systemd_install_failure() {
    let (app, path, mock) = setup_app().await;
    let token = login(&app).await;

    let body = serde_json::json!({
        "name": "update-install-fails",
        "command": "echo hello",
        "schedule": "*-*-* 02:00:00"
    });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri("/api/v1/tasks")
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let created: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let id = created["id"].as_str().unwrap().to_string();

    mock.set_install_failure("simulated systemctl failure");
    let update = serde_json::json!({ "command": "echo updated" });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::PUT)
                .uri(format!("/api/v1/tasks/{}", id))
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::from(serde_json::to_string(&update).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let error = json["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("systemd") && error.contains("simulated systemctl failure"),
        "error should describe the systemd failure, got: {}",
        error
    );

    // The DB update itself went through.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::GET)
                .uri(format!("/api/v1/tasks/{}", id))
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let task: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(task["command"], serde_json::json!("echo updated"));

    cleanup_db(&path);
}

/// When systemd install fails on enable, the client must be told (500).
#[tokio::test]
async fn enable_task_surfaces_systemd_install_failure() {
    let (app, path, mock) = setup_app().await;
    let token = login(&app).await;

    let body = serde_json::json!({
        "name": "enable-install-fails",
        "command": "echo hello",
        "schedule": "*-*-* 02:00:00"
    });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri("/api/v1/tasks")
                .header(http::header::CONTENT_TYPE, "application/json")
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::from(serde_json::to_string(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let created: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let id = created["id"].as_str().unwrap().to_string();

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri(format!("/api/v1/tasks/{}/disable", id))
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    mock.set_install_failure("simulated systemctl failure");
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri(format!("/api/v1/tasks/{}/enable", id))
                .header(http::header::AUTHORIZATION, auth_header(&token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let error = json["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("systemd") && error.contains("simulated systemctl failure"),
        "error should describe the systemd failure, got: {}",
        error
    );

    cleanup_db(&path);
}

/// Send a JSON request and return (status, parsed body or Null).
async fn send_json(
    app: &axum::Router,
    token: &str,
    method: http::Method,
    uri: &str,
    body: Option<serde_json::Value>,
) -> (StatusCode, serde_json::Value) {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header(http::header::AUTHORIZATION, auth_header(token));
    let body = match body {
        Some(b) => {
            req = req.header(http::header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_string(&b).unwrap())
        }
        None => Body::empty(),
    };
    let response = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, json)
}

#[tokio::test]
async fn trigger_starts_systemd_service_and_rejects_active_runs() {
    let (app, path, mock) = setup_app().await;
    let token = login(&app).await;
    let id = create_enabled_task(&app, &token, "trigger-me").await;

    let uri = format!("/api/v1/tasks/{id}/trigger");
    let (status, _) = send_json(&app, &token, http::Method::POST, &uri, None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(mock
        .get_calls()
        .contains(&"start_service:trigger-me".to_string()));

    mock.set_service_active("trigger-me");
    let (status, body) = send_json(&app, &token, http::Method::POST, &uri, None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body["error"].as_str().unwrap().contains("already running"));
    let starts = mock
        .get_calls()
        .iter()
        .filter(|c| c.starts_with("start_service:"))
        .count();
    assert_eq!(starts, 1, "a running task must not be started again");

    cleanup_db(&path);
}

#[tokio::test]
async fn schedule_preview_returns_next_runs_and_validates() {
    let (app, path, mock) = setup_app().await;
    let token = login(&app).await;

    let body = get_json(
        &app,
        &token,
        "/api/v1/schedule/preview?schedule=daily&count=3",
    )
    .await;
    assert_eq!(body["next_runs"].as_array().unwrap().len(), 3);
    assert!(mock
        .get_calls()
        .contains(&"preview_calendar:daily:3".to_string()));

    mock.set_schedule_invalid("bogus");
    for uri in [
        "/api/v1/schedule/preview?schedule=bogus",
        "/api/v1/schedule/preview",
        "/api/v1/schedule/preview?schedule=daily&count=0",
        "/api/v1/schedule/preview?schedule=daily&count=1000",
    ] {
        let (status, _) = send_json(&app, &token, http::Method::GET, uri, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
    }

    cleanup_db(&path);
}

#[tokio::test]
async fn task_put_null_clears_and_absent_keeps() {
    let (app, path, _mock) = setup_app().await;
    let token = login(&app).await;

    let (status, task) = send_json(
        &app,
        &token,
        http::Method::POST,
        "/api/v1/tasks",
        Some(serde_json::json!({
            "name": "tri-state",
            "command": "echo hi",
            "schedule": "daily",
            "description": "desc",
            "timeout_secs": 30,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(task["retry_delay_secs"], 60, "default retry delay is 60");
    let uri = format!("/api/v1/tasks/{}", task["id"].as_str().unwrap());

    // Absent fields are kept.
    let (status, t) = send_json(
        &app,
        &token,
        http::Method::PUT,
        &uri,
        Some(serde_json::json!({"command": "echo changed"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(t["timeout_secs"], 30);
    assert_eq!(t["description"], "desc");

    // Explicit null clears.
    let (status, t) = send_json(
        &app,
        &token,
        http::Method::PUT,
        &uri,
        Some(serde_json::json!({"timeout_secs": null, "description": null})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(t["timeout_secs"].is_null());
    assert_eq!(t["description"], "");

    // Bad numbers / names are rejected.
    for body in [
        serde_json::json!({"timeout_secs": 0}),
        serde_json::json!({"max_retries": -1}),
        serde_json::json!({"name": "   "}),
        serde_json::json!({"name": "bad\nname"}),
    ] {
        let (status, _) =
            send_json(&app, &token, http::Method::PUT, &uri, Some(body.clone())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }

    // Summaries include the command.
    let list = get_json(&app, &token, "/api/v1/tasks").await;
    assert_eq!(list[0]["command"], "echo changed");

    cleanup_db(&path);
}

#[tokio::test]
async fn hook_put_null_clears_timeout() {
    let (app, path, _mock) = setup_app().await;
    let token = login(&app).await;
    let task_id = create_enabled_task(&app, &token, "hook-null").await;

    let (status, hook) = send_json(
        &app,
        &token,
        http::Method::POST,
        &format!("/api/v1/tasks/{task_id}/hooks"),
        Some(serde_json::json!({"hook_type": "on_failure", "command": "true", "timeout_secs": 10})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let uri = format!("/api/v1/hooks/{}", hook["id"].as_str().unwrap());

    let (_, h) = send_json(
        &app,
        &token,
        http::Method::PUT,
        &uri,
        Some(serde_json::json!({"command": "false"})),
    )
    .await;
    assert_eq!(h["timeout_secs"], 10);
    let (_, h) = send_json(
        &app,
        &token,
        http::Method::PUT,
        &uri,
        Some(serde_json::json!({"timeout_secs": null})),
    )
    .await;
    assert!(h["timeout_secs"].is_null());

    cleanup_db(&path);
}

#[tokio::test]
async fn renaming_disabled_task_removes_old_units() {
    let (app, path, mock) = setup_app().await;
    let token = login(&app).await;
    let id = create_enabled_task(&app, &token, "old-name").await;
    let (status, _) = send_json(
        &app,
        &token,
        http::Method::POST,
        &format!("/api/v1/tasks/{id}/disable"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = send_json(
        &app,
        &token,
        http::Method::PUT,
        &format!("/api/v1/tasks/{id}"),
        Some(serde_json::json!({"name": "new-name"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(mock
        .get_calls()
        .contains(&"remove_task:old-name".to_string()));

    cleanup_db(&path);
}

#[tokio::test]
async fn status_reports_timezone() {
    let (app, path, _mock) = setup_app().await;
    let token = login(&app).await;
    let body = get_json(&app, &token, "/api/v1/status").await;
    assert!(body["timezone"].as_str().is_some_and(|tz| !tz.is_empty()));
    assert!(body["task_count"].is_number());
    cleanup_db(&path);
}

async fn setup_app_with(config: Config) -> (axum::Router, PathBuf) {
    let db_path = config.db_path.clone();
    let database = db::Database::new(&db_path).await.unwrap();
    database.run_migrations().await.unwrap();
    let state = api::AppState {
        db: Arc::new(database),
        systemd: Arc::new(MockSystemdManager::new()),
        config: Arc::new(config),
        event_bus: cron_rs::event_bus::new(16),
        dashboard_cache: Arc::new(tokio::sync::RwLock::new(
            api::dashboard::DashboardCache::default(),
        )),
    };
    (api::router(state), db_path)
}

async fn try_login(app: &axum::Router, password: &str) -> axum::response::Response {
    let body = serde_json::json!({"username": "admin", "password": password});
    app.clone()
        .oneshot(
            Request::builder()
                .method(http::Method::POST)
                .uri("/api/v1/auth/login")
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn login_is_rate_limited_after_repeated_failures() {
    let (app, path, _mock) = setup_app().await;
    for _ in 0..api::auth::LOGIN_MAX_FAILURES {
        assert_eq!(
            try_login(&app, "nope").await.status(),
            StatusCode::UNAUTHORIZED
        );
    }
    // Even the right password is refused while locked out.
    let response = try_login(&app, "testpass123").await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(response.headers().contains_key(http::header::RETRY_AFTER));
    cleanup_db(&path);
}

#[tokio::test]
async fn empty_jwt_secret_is_rejected() {
    let db_path = temp_db_path();
    let mut config = test_config(&db_path);
    config.jwt_secret = String::new();
    assert!(config.validate_for_daemon().is_err());

    // Even if the daemon were started anyway, protected routes refuse to
    // accept tokens signed with an empty key.
    let (app, path) = setup_app_with(config).await;
    let forged = jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &serde_json::json!({"sub": "admin", "exp": 4_000_000_000u64}),
        &jsonwebtoken::EncodingKey::from_secret(b""),
    )
    .unwrap();
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/tasks")
                .header(http::header::AUTHORIZATION, auth_header(&forged))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_ne!(response.status(), StatusCode::OK);
    cleanup_db(&path);
}

async fn preflight(app: &axum::Router, origin: &str) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method(http::Method::OPTIONS)
                .uri("/api/v1/tasks")
                .header(http::header::ORIGIN, origin)
                .header(http::header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn cors_origin_env_restricts_allowed_origins() {
    let db_path = temp_db_path();
    let mut config = test_config(&db_path);
    config.cors_origin = Config::parse_cors_origin("http://dash.example:3000/, http://other");
    let (app, path) = setup_app_with(config).await;

    let ok = preflight(&app, "http://dash.example:3000").await;
    assert_eq!(
        ok.headers()
            .get(http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .unwrap(),
        "http://dash.example:3000"
    );
    let denied = preflight(&app, "http://evil.example").await;
    assert!(denied
        .headers()
        .get(http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .is_none());
    cleanup_db(&path);

    // Unset keeps the previous any-origin behaviour.
    let (app, path, _mock) = setup_app().await;
    let any = preflight(&app, "http://evil.example").await;
    assert_eq!(
        any.headers()
            .get(http::header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .unwrap(),
        "*"
    );
    cleanup_db(&path);
}

// --- CLI: tags, --local, non-interactive auth ---

fn parse_cli(args: &[&str]) -> cron_rs::cli::Commands {
    use clap::Parser;
    cron_rs::cli::Cli::try_parse_from(args).unwrap().command
}

#[test]
fn task_cli_tag_flags_build_api_bodies() {
    use cron_rs::cli::{Commands, TaskCommands};
    let Commands::Task {
        command: TaskCommands::Create(args),
    } = parse_cli(&[
        "cron-rs",
        "task",
        "create",
        "t",
        "--command",
        "echo",
        "--schedule",
        "daily",
        "--tag",
        "a",
        "--tag",
        "b",
        "--tags",
        "c, d",
    ])
    else {
        panic!("expected task create");
    };
    assert_eq!(
        args.to_body()["tags"],
        serde_json::json!(["a", "b", "c", "d"])
    );

    let Commands::Task {
        command: TaskCommands::Edit(args),
    } = parse_cli(&[
        "cron-rs",
        "task",
        "edit",
        "t",
        "--clear-tags",
        "--no-timeout",
        "--local",
    ])
    else {
        panic!("expected task edit");
    };
    assert!(args.local);
    let body = args.to_body();
    assert_eq!(body["tags"], serde_json::json!([]));
    assert!(body["timeout_secs"].is_null());
    assert!(body.get("command").is_none());

    use clap::Parser;
    assert!(cron_rs::cli::Cli::try_parse_from([
        "cron-rs",
        "task",
        "edit",
        "t",
        "--clear-tags",
        "--tag",
        "x"
    ])
    .is_err());
}

#[tokio::test]
async fn local_create_and_edit_go_through_api_handlers() {
    let db_path = temp_db_path();
    let database = db::Database::new(&db_path).await.unwrap();
    database.run_migrations().await.unwrap();
    let mock = MockSystemdManager::new();
    let state = || {
        cron_rs::cli::local::state_with(
            database.clone(),
            Arc::new(mock.clone()),
            test_config(&db_path),
        )
    };

    let created = cron_rs::cli::local::create_task_with(
        state(),
        serde_json::json!({"name": "local-job", "command": "echo hi",
            "schedule": "daily", "tags": ["b", "a", "a"], "timeout_secs": 30}),
    )
    .await
    .unwrap();
    assert_eq!(created["name"], "local-job");
    assert_eq!(created["tags"].as_array().unwrap().len(), 2);
    assert!(mock
        .get_calls()
        .iter()
        .any(|c| c.starts_with("install_task:local-job")));

    // Same validation as the API.
    mock.invalid_schedules
        .lock()
        .unwrap()
        .insert("bogus".to_string());
    let err = cron_rs::cli::local::create_task_with(
        state(),
        serde_json::json!({"name": "bad", "command": "x", "schedule": "bogus"}),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("invalid schedule"), "{err}");

    let updated = cron_rs::cli::local::update_task_with(
        state(),
        "local-job",
        serde_json::json!({"tags": [], "timeout_secs": null}),
    )
    .await
    .unwrap();
    assert_eq!(updated["tags"], serde_json::json!([]));
    assert!(updated["timeout_secs"].is_null());

    assert!(cron_rs::cli::local::update_task_with(
        state(),
        "missing",
        serde_json::json!({"command": "x"})
    )
    .await
    .is_err());
    cleanup_db(&db_path);
}

struct CliEnv {
    dir: PathBuf,
    port: u16,
}

impl CliEnv {
    fn new(port: u16) -> Self {
        let dir = std::env::temp_dir().join(format!("cron-rs-cli-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        CliEnv { dir, port }
    }

    fn command(&self, args: &[&str]) -> std::process::Command {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_cron-rs"));
        cmd.args(args)
            .current_dir(&self.dir)
            .env("HOME", &self.dir)
            .env("CRON_RS_CONFIG_DIR", self.dir.join("cfg"))
            .env("CRON_RS_HOST", "127.0.0.1")
            .env("CRON_RS_PORT", self.port.to_string())
            .env("CRON_RS_DB", self.dir.join("cli.db"))
            .env_remove("CRON_RS_TOKEN")
            .env_remove("CRON_RS_USERNAME")
            .env_remove("CRON_RS_PASSWORD")
            .env_remove("CRON_RS_JWT_SECRET")
            .stdin(std::process::Stdio::null());
        cmd
    }

    fn run_with_stdin(&self, args: &[&str], input: &str) -> std::process::Output {
        use std::io::Write;
        let mut child = self
            .command(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }
}

impl Drop for CliEnv {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn file_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_login_token_env_and_no_tty_errors() {
    let (app, path, _mock) = setup_app().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });

    let env = CliEnv::new(port);
    let out = tokio::task::spawn_blocking({
        let env_dir = env.dir.clone();
        move || {
            let env = CliEnv { dir: env_dir, port };
            let r = (
                // 1. No token, stdin not a TTY: fail fast with guidance.
                env.command(&[
                    "task",
                    "create",
                    "x",
                    "--command",
                    "true",
                    "--schedule",
                    "daily",
                ])
                .output()
                .unwrap(),
                // 2. Login via stdin saves a 0600 token.
                env.run_with_stdin(
                    &["login", "--username", "admin", "--password-stdin"],
                    "testpass123\n",
                ),
            );
            std::mem::forget(env); // the outer CliEnv owns cleanup
            r
        }
    })
    .await
    .unwrap();

    let (no_tty, login) = out;
    assert!(!no_tty.status.success());
    let stderr = String::from_utf8_lossy(&no_tty.stderr);
    for needle in ["CRON_RS_TOKEN", "--password-stdin", "--local"] {
        assert!(stderr.contains(needle), "missing {needle} in: {stderr}");
    }

    assert!(
        login.status.success(),
        "{}",
        String::from_utf8_lossy(&login.stderr)
    );
    let token_file = env.dir.join(".config/cron-rs/token");
    assert_eq!(file_mode(&token_file), 0o600);
    let token = std::fs::read_to_string(&token_file).unwrap();

    // 3. CRON_RS_TOKEN works with no token file; tags reach the API.
    std::fs::remove_file(&token_file).unwrap();
    let create = tokio::task::spawn_blocking({
        let env_dir = env.dir.clone();
        let token = token.clone();
        move || {
            let env = CliEnv { dir: env_dir, port };
            let out = env
                .command(&[
                    "task",
                    "create",
                    "tagged",
                    "--command",
                    "true",
                    "--schedule",
                    "daily",
                    "--tag",
                    "ops",
                    "--tags",
                    "nightly,backup",
                ])
                .env("CRON_RS_TOKEN", token)
                .output()
                .unwrap();
            std::mem::forget(env);
            out
        }
    })
    .await
    .unwrap();
    let stdout = String::from_utf8_lossy(&create.stdout);
    assert!(
        create.status.success(),
        "{}",
        String::from_utf8_lossy(&create.stderr)
    );
    assert!(stdout.contains("ops, nightly, backup"), "{stdout}");
    cleanup_db(&path);
}

#[test]
fn init_and_passwd_are_non_interactive_and_private() {
    use argon2::{PasswordHash, PasswordVerifier};
    let env = CliEnv::new(1);
    let cfg = env.dir.join("cfg");
    let cfg_s = cfg.to_string_lossy().to_string();

    let out = env.run_with_stdin(
        &["init", "--config-dir", &cfg_s, "--password-stdin"],
        "pw-one\n",
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let env_file = cfg.join(".env");
    assert_eq!(file_mode(&env_file), 0o600);
    let first = std::fs::read_to_string(&env_file).unwrap();

    // Never silently overwrite.
    let again = env.run_with_stdin(
        &["init", "--config-dir", &cfg_s, "--password-stdin"],
        "pw-two\n",
    );
    assert!(!again.status.success());
    assert!(String::from_utf8_lossy(&again.stderr).contains("--force"));
    assert_eq!(std::fs::read_to_string(&env_file).unwrap(), first);

    // No password and no TTY: refuse rather than block on a prompt.
    let no_pw = env
        .command(&["init", "--config-dir", &cfg_s, "--force"])
        .output()
        .unwrap();
    assert!(!no_pw.status.success());
    assert!(String::from_utf8_lossy(&no_pw.stderr).contains("--password-stdin"));

    // The argv flag still works but warns.
    let argv = env
        .command(&[
            "init",
            "--config-dir",
            &cfg_s,
            "--force",
            "--password",
            "pw-argv",
        ])
        .output()
        .unwrap();
    assert!(argv.status.success());
    assert!(String::from_utf8_lossy(&argv.stderr).contains("warning: --password"));

    let out = env.run_with_stdin(&["passwd", "--password-stdin"], "pw-new\n");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(file_mode(&env_file), 0o600);
    let vars: std::collections::HashMap<String, String> = dotenvy::from_path_iter(&env_file)
        .unwrap()
        .map(|r| r.unwrap())
        .collect();
    let hash = PasswordHash::new(&vars["CRON_RS_PASSWORD"]).unwrap();
    assert!(argon2::Argon2::default()
        .verify_password(b"pw-new", &hash)
        .is_ok());
    assert_eq!(vars["CRON_RS_USERNAME"], "admin");
}
