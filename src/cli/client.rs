//! Shared HTTP client + authentication for the CLI subcommands.
//!
//! Token resolution order:
//! 1. `CRON_RS_TOKEN` environment variable (never written to disk)
//! 2. `~/.config/cron-rs/token` (written 0600 by `cron-rs login` or after an
//!    interactive prompt)
//! 3. Interactive prompt — only when stdin is a TTY. Otherwise fail with a
//!    message naming the non-interactive options.

use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::path::PathBuf;

use crate::config::Config;

pub const TOKEN_ENV: &str = "CRON_RS_TOKEN";

pub const NON_INTERACTIVE_HELP: &str = "cron-rs needs credentials but stdin is not a terminal, so it will not prompt.\n\
Use one of:\n  \
  - export CRON_RS_TOKEN=<jwt>                        (token from POST /api/v1/auth/login)\n  \
  - printf '%s' \"$PASSWORD\" | cron-rs login --username <user> --password-stdin   (saves ~/.config/cron-rs/token, mode 0600)\n  \
  - cron-rs task create|edit ... --local              (same user as the daemon, writes via the DB + systemd directly)";

/// Base URL and a reqwest client for the configured daemon.
pub fn api_client(config: &Config) -> (String, reqwest::Client) {
    // A wildcard bind address is not something to connect to.
    let host = match config.host.as_str() {
        "0.0.0.0" | "" => "127.0.0.1",
        "::" | "[::]" => "[::1]",
        h => h,
    };
    let base_url = format!("http://{}:{}", host, config.port);
    (base_url, reqwest::Client::new())
}

pub fn token_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| String::from("/root"));
    PathBuf::from(home)
        .join(".config")
        .join("cron-rs")
        .join("token")
}

fn env_token() -> Option<String> {
    std::env::var(TOKEN_ENV)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Best available token without prompting (env var first, then the file).
pub fn read_token() -> Option<String> {
    env_token().or_else(|| {
        std::fs::read_to_string(token_path())
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    })
}

/// Save a token to `~/.config/cron-rs/token` with mode 0600.
pub fn save_token(token: &str) -> anyhow::Result<PathBuf> {
    let path = token_path();
    if let Some(parent) = path.parent() {
        crate::fsutil::create_private_dir(parent)?;
    }
    crate::fsutil::write_private(&path, token.as_bytes())?;
    Ok(path)
}

pub fn stdin_is_tty() -> bool {
    io::stdin().is_terminal()
}

/// Read a secret from all of stdin, dropping one trailing newline.
pub fn read_secret_from_stdin() -> anyhow::Result<String> {
    let mut buf = String::new();
    io::stdin().read_to_string(&mut buf)?;
    let secret = buf
        .strip_suffix('\n')
        .map(|s| s.strip_suffix('\r').unwrap_or(s))
        .unwrap_or(&buf)
        .to_string();
    if secret.is_empty() {
        anyhow::bail!("no password received on stdin");
    }
    Ok(secret)
}

/// Prompt for a password without echo. Errors (never blocks) without a TTY.
pub fn prompt_password(label: &str) -> anyhow::Result<String> {
    if !stdin_is_tty() {
        anyhow::bail!("{}", NON_INTERACTIVE_HELP);
    }
    Ok(rpassword::prompt_password(format!("{label}: "))?)
}

/// Prompt for a visible line of input. Errors without a TTY.
pub fn prompt_line(label: &str) -> anyhow::Result<String> {
    if !stdin_is_tty() {
        anyhow::bail!("{}", NON_INTERACTIVE_HELP);
    }
    print!("{label}: ");
    io::stdout().flush()?;
    let mut value = String::new();
    io::stdin().lock().read_line(&mut value)?;
    Ok(value.trim().to_string())
}

/// Extract `{"error": ...}` from a failed response.
pub async fn error_message(resp: reqwest::Response) -> String {
    let status = resp.status();
    let body: serde_json::Value = resp.json().await.unwrap_or_default();
    body.get("error")
        .and_then(|e| e.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| format!("HTTP {}", status))
}

/// POST /api/v1/auth/login and return the token.
pub async fn login_request(
    base_url: &str,
    client: &reqwest::Client,
    username: &str,
    password: &str,
) -> anyhow::Result<String> {
    let resp = client
        .post(format!("{}/api/v1/auth/login", base_url))
        .json(&serde_json::json!({ "username": username, "password": password }))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("cannot reach the cron-rs daemon at {}: {}", base_url, e))?;
    if !resp.status().is_success() {
        anyhow::bail!("Login failed: {}", error_message(resp).await);
    }
    let body: serde_json::Value = resp.json().await?;
    body.get("token")
        .and_then(|t| t.as_str())
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("No token in login response"))
}

/// Return a usable token, prompting (TTY only) when none is available.
pub async fn ensure_token(base_url: &str, client: &reqwest::Client) -> anyhow::Result<String> {
    if let Some(token) = env_token() {
        // An explicit token is used as-is; a bad one surfaces as a 401.
        return Ok(token);
    }
    if let Some(token) = read_token() {
        let resp = client
            .get(format!("{}/api/v1/status", base_url))
            .bearer_auth(&token)
            .send()
            .await;
        if !matches!(&resp, Ok(r) if r.status() == reqwest::StatusCode::UNAUTHORIZED) {
            return Ok(token);
        }
    }
    if !stdin_is_tty() {
        anyhow::bail!("{}", NON_INTERACTIVE_HELP);
    }
    let username = prompt_line("Username")?;
    let password = prompt_password("Password")?;
    let token = login_request(base_url, client, &username, &password).await?;
    save_token(&token)?;
    Ok(token)
}

/// `cron-rs login`
pub async fn run_login(username: Option<String>, password_stdin: bool) -> anyhow::Result<()> {
    let config = Config::load()?;
    let (base_url, client) = api_client(&config);
    let username = match username {
        Some(u) => u,
        None if password_stdin || !stdin_is_tty() => config.username.clone(),
        None => {
            let u = prompt_line(&format!("Username [{}]", config.username))?;
            if u.is_empty() {
                config.username.clone()
            } else {
                u
            }
        }
    };
    let password = if password_stdin {
        read_secret_from_stdin()?
    } else {
        prompt_password("Password")?
    };
    let token = login_request(&base_url, &client, &username, &password).await?;
    let path = save_token(&token)?;
    println!(
        "Logged in as {}; token saved to {} (mode 0600).",
        username,
        path.display()
    );
    Ok(())
}
