use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};

/// Fallback handler for static file serving.
/// When the exported cron-rs-web dashboard is embedded via the `embed-web`
/// feature, serves the SPA. Otherwise returns a simple message pointing to the
/// separate web server.
pub async fn static_handler(request: Request) -> impl IntoResponse {
    let path = request.uri().path();

    // Don't interfere with API routes
    if path.starts_with("/api/") {
        return (StatusCode::NOT_FOUND, "Not Found").into_response();
    }

    if path == "/runtime-config.js" {
        return runtime_config_response(request.headers());
    }

    #[cfg(feature = "embed-web")]
    {
        use rust_embed::Embed;

        #[derive(Embed)]
        #[folder = "../cron-rs-web/out/"]
        struct WebAssets;

        if let Some(resp) =
            serve_spa_path::<WebAssets>(path.trim_start_matches('/'), request.headers())
        {
            return resp;
        }
    }

    // No embedded web assets — tell the user where the dashboard is
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .body(Body::from(
            "<html><body style='font-family:system-ui;padding:40px;text-align:center'>\
             <h2>cron-rs API</h2>\
             <p>API is running. The web dashboard is served separately.</p>\
             <p>Run <code>cron-rs-web-server</code> or visit <code>http://localhost:3000</code></p>\
             </body></html>",
        ))
        .unwrap_or_else(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Error").into_response())
}

fn runtime_config_response(headers: &HeaderMap) -> Response {
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.split(',').next().unwrap_or("").trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "http".to_string());

    let api_url = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .filter(|host| !host.trim().is_empty())
        .map(|host| format!("{}://{}", scheme, host.trim()))
        .unwrap_or_else(|| "http://localhost:9746".to_string());

    let body = format!(
        "window.__CRON_RS_CONFIG__ = {{ apiUrl: {} }};",
        serde_json::to_string(&api_url).unwrap_or_else(|_| "null".to_string())
    );

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/javascript; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(body))
        .unwrap_or_else(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Error").into_response())
}

#[cfg(feature = "embed-web")]
fn serve_spa_path<E: rust_embed::Embed>(path: &str, headers: &HeaderMap) -> Option<Response> {
    if let Some(resp) = serve_file::<E>(path, headers) {
        return Some(resp);
    }

    let html_path = if path.is_empty() {
        "index.html".to_string()
    } else {
        format!("{path}.html")
    };
    if let Some(resp) = serve_file::<E>(&html_path, headers) {
        return Some(resp);
    }

    let index_path = format!("{path}/index.html");
    if let Some(resp) = serve_file::<E>(&index_path, headers) {
        return Some(resp);
    }

    if !path.contains('.') {
        return serve_file::<E>("index.html", headers);
    }

    None
}

#[cfg(feature = "embed-web")]
fn serve_file<E: rust_embed::Embed>(path: &str, headers: &HeaderMap) -> Option<Response> {
    let file = E::get(path)?;
    let mime = mime_guess::from_path(path).first_or_octet_stream();
    let etag = etag_for(&file.metadata.sha256_hash());
    let cache_control = cache_control_for(path, mime.as_ref());
    let if_none_match = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok());
    let builder = Response::builder()
        .header(header::ETAG, &etag)
        .header(header::CACHE_CONTROL, cache_control);
    let response = if if_none_match.is_some_and(|inm| etag_matches(inm, &etag)) {
        builder.status(StatusCode::NOT_MODIFIED).body(Body::empty())
    } else {
        builder
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, mime.as_ref())
            .body(Body::from(file.data.into_owned()))
    };
    Some(response.unwrap_or_else(|_| {
        (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
    }))
}

/// Strong ETag from the embedded file's SHA-256 (first 16 bytes).
#[cfg_attr(not(feature = "embed-web"), allow(dead_code))]
fn etag_for(sha256: &[u8; 32]) -> String {
    format!("\"{}\"", hex::encode(&sha256[..16]))
}

/// `If-None-Match` handling: `*` or any listed tag (weak or strong) matches.
#[cfg_attr(not(feature = "embed-web"), allow(dead_code))]
fn etag_matches(if_none_match: &str, etag: &str) -> bool {
    if_none_match
        .split(',')
        .map(|t| t.trim().trim_start_matches("W/"))
        .any(|t| t == "*" || t == etag)
}

/// Next.js content-hashes everything under `_next/static/`, so those can be
/// cached forever; HTML must revalidate so new deployments show up; other
/// files (fonts, icons) get a short max-age plus the ETag.
#[cfg_attr(not(feature = "embed-web"), allow(dead_code))]
fn cache_control_for(path: &str, mime: &str) -> &'static str {
    if path.starts_with("_next/static/") {
        "public, max-age=31536000, immutable"
    } else if mime == "text/html" {
        "no-cache"
    } else {
        "public, max-age=3600"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn etag_and_cache_policy() {
        let etag = etag_for(&[0xab; 32]);
        assert_eq!(etag, format!("\"{}\"", "ab".repeat(16)));
        assert!(etag_matches(&etag, &etag));
        assert!(etag_matches(&format!("W/{etag}, \"x\""), &etag));
        assert!(etag_matches("*", &etag));
        assert!(!etag_matches("\"other\"", &etag));

        assert_eq!(
            cache_control_for("_next/static/chunks/a1b2.js", "text/javascript"),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(cache_control_for("index.html", "text/html"), "no-cache");
        assert_eq!(
            cache_control_for("fonts/x.woff2", "font/woff2"),
            "public, max-age=3600"
        );
    }
}
