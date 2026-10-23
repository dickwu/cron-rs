use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, State};
use axum::http::{header, Extensions, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use jsonwebtoken::{encode, EncodingKey, Header};
use serde::Deserialize;
use serde_json::json;
use tracing::warn;

use super::middleware::Claims;
use super::AppState;

#[derive(Debug, Deserialize)]
pub struct LoginRequest {
    pub username: String,
    pub password: String,
}

/// Failed logins allowed per client within [`LOGIN_WINDOW`].
pub const LOGIN_MAX_FAILURES: u32 = 5;
const LOGIN_WINDOW: Duration = Duration::from_secs(300);
/// Bound on tracked clients so a spray of source addresses cannot grow memory.
const LOGIN_MAX_TRACKED: usize = 4096;

/// Per-client failed-login counter (fixed window). One instance per router.
#[derive(Default)]
pub struct LoginLimiter {
    entries: Mutex<HashMap<String, (u32, Instant)>>,
}

impl LoginLimiter {
    /// Seconds until `key` may try again, or None when allowed.
    fn blocked_for(&self, key: &str) -> Option<u64> {
        let entries = self.entries.lock().unwrap();
        let (failures, since) = entries.get(key)?;
        let elapsed = since.elapsed();
        if *failures >= LOGIN_MAX_FAILURES && elapsed < LOGIN_WINDOW {
            Some((LOGIN_WINDOW - elapsed).as_secs().max(1))
        } else {
            None
        }
    }

    fn record_failure(&self, key: &str) {
        let mut entries = self.entries.lock().unwrap();
        if entries.len() >= LOGIN_MAX_TRACKED {
            entries.retain(|_, (_, since)| since.elapsed() < LOGIN_WINDOW);
        }
        if entries.len() >= LOGIN_MAX_TRACKED {
            // Still full of live entries: forget the oldest one.
            if let Some(oldest) = entries
                .iter()
                .min_by_key(|(_, (_, since))| *since)
                .map(|(k, _)| k.clone())
            {
                entries.remove(&oldest);
            }
        }
        let entry = entries
            .entry(key.to_string())
            .or_insert((0, Instant::now()));
        if entry.1.elapsed() >= LOGIN_WINDOW {
            *entry = (0, Instant::now());
        }
        entry.0 += 1;
    }

    fn record_success(&self, key: &str) {
        self.entries.lock().unwrap().remove(key);
    }
}

/// Constant-time byte comparison (length is not secret).
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"error": "Invalid credentials"})),
    )
        .into_response()
}

/// POST /api/v1/auth/login
pub async fn login(
    State(state): State<AppState>,
    Extension(limiter): Extension<Arc<LoginLimiter>>,
    extensions: Extensions,
    Json(body): Json<LoginRequest>,
) -> Response {
    let client = extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip().to_string())
        .unwrap_or_else(|| "local".to_string());

    if let Some(retry_after) = limiter.blocked_for(&client) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, retry_after.to_string())],
            Json(json!({"error": "Too many failed logins; try again later"})),
        )
            .into_response();
    }

    let password_hash = &state.config.password_hash;
    if password_hash.is_empty() {
        limiter.record_failure(&client);
        return unauthorized();
    }
    if argon2::PasswordHash::new(password_hash).is_err() {
        {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "Server configuration error"})),
            )
                .into_response();
        }
    }

    // Always verify the password, even for a wrong username, so response
    // time does not reveal which part was wrong.
    let username_ok = ct_eq(body.username.as_bytes(), state.config.username.as_bytes());
    let password = body.password;
    let hash = password_hash.clone();
    let password_ok = tokio::task::spawn_blocking(move || {
        use argon2::PasswordVerifier;
        argon2::PasswordHash::new(&hash)
            .map(|parsed| {
                argon2::Argon2::default()
                    .verify_password(password.as_bytes(), &parsed)
                    .is_ok()
            })
            .unwrap_or(false)
    })
    .await
    .unwrap_or(false);

    if !(username_ok && password_ok) {
        limiter.record_failure(&client);
        warn!("failed login for user '{}' from {}", body.username, client);
        return unauthorized();
    }
    limiter.record_success(&client);

    let expiry_secs = parse_expiry(&state.config.token_expiry).unwrap_or(24 * 3600);
    let exp = (chrono::Utc::now().timestamp() as usize) + expiry_secs;
    let claims = Claims {
        sub: body.username,
        exp,
    };

    match encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(state.config.jwt_secret.as_bytes()),
    ) {
        Ok(token) => (StatusCode::OK, Json(json!({"token": token}))).into_response(),
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "Failed to generate token"})),
        )
            .into_response(),
    }
}

/// Parse an expiry string like "24h", "1h", "30m", "3600s" into seconds.
fn parse_expiry(s: &str) -> Option<usize> {
    let s = s.trim();
    if let Some(stripped) = s.strip_suffix('h') {
        stripped.parse::<usize>().ok().map(|h| h * 3600)
    } else if let Some(stripped) = s.strip_suffix('m') {
        stripped.parse::<usize>().ok().map(|m| m * 60)
    } else if let Some(stripped) = s.strip_suffix('s') {
        stripped.parse::<usize>().ok()
    } else {
        s.parse::<usize>().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ct_eq_matches_only_equal_inputs() {
        assert!(ct_eq(b"admin", b"admin"));
        assert!(!ct_eq(b"admin", b"admim"));
        assert!(!ct_eq(b"admin", b"admin2"));
    }

    #[test]
    fn limiter_blocks_after_max_failures_and_resets_on_success() {
        let l = LoginLimiter::default();
        for _ in 0..LOGIN_MAX_FAILURES {
            assert!(l.blocked_for("a").is_none());
            l.record_failure("a");
        }
        assert!(l.blocked_for("a").is_some());
        assert!(l.blocked_for("b").is_none());
        l.record_success("a");
        assert!(l.blocked_for("a").is_none());
    }
}
