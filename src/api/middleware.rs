use axum::extract::Request;
use axum::http::header::AUTHORIZATION;
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use jsonwebtoken::{decode, Algorithm, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// JWT claims embedded in every issued token.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Claims {
    pub sub: String,
    pub exp: usize,
}

/// JWT authentication middleware.
/// Validates the Authorization: Bearer <token> header and injects claims
/// into request extensions.
pub async fn require_auth(request: Request, next: Next) -> Response {
    let jwt_secret = request
        .extensions()
        .get::<JwtSecret>()
        .map(|s| s.0.clone())
        .unwrap_or_default();
    // An empty HMAC key makes every token trivially forgeable.
    if jwt_secret.is_empty() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error": "Server misconfigured: CRON_RS_JWT_SECRET is empty"})),
        )
            .into_response();
    }

    let auth_header = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_string());

    let token = match auth_header {
        Some(header) if header.starts_with("Bearer ") => {
            header.strip_prefix("Bearer ").unwrap().to_string()
        }
        _ => {
            return (
                StatusCode::UNAUTHORIZED,
                axum::Json(json!({"error": "Missing or invalid Authorization header"})),
            )
                .into_response();
        }
    };

    let Ok(key) = DecodingKey::from_secret(jwt_secret.as_bytes()) else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error": "Server misconfigured: invalid CRON_RS_JWT_SECRET"})),
        )
            .into_response();
    };
    let validation = Validation::new(Algorithm::HS256);
    match decode::<Claims>(&token, &key, &validation) {
        Ok(_token_data) => next.run(request).await,
        Err(_) => (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"error": "Invalid or expired token"})),
        )
            .into_response(),
    }
}

/// Wrapper type to pass the JWT secret through request extensions.
#[derive(Clone)]
pub struct JwtSecret(pub String);
