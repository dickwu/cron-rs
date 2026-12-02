use crate::cli::client::{api_client, ensure_token, error_message, read_token};
use crate::cli::{TaskCommands, TaskCreateArgs, TaskEditArgs};
use crate::config::Config;
use crate::db;
use crate::models::Task;

/// Resolve a name_or_id to a task id. If it parses as UUID, use directly;
/// otherwise look up by name via the API. Falls back to DB if API is down.
async fn resolve_task_id(
    base_url: &str,
    client: &reqwest::Client,
    token: &str,
    name_or_id: &str,
    config: &Config,
) -> anyhow::Result<String> {
    // Check if it looks like a UUID
    if uuid::Uuid::parse_str(name_or_id).is_ok() {
        return Ok(name_or_id.to_string());
    }

    // Try API first
    let resp = client
        .get(format!("{}/api/v1/tasks", base_url))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await;

    match resp {
        Ok(r) if r.status().is_success() => {
            let tasks: Vec<serde_json::Value> = r.json().await?;
            for task in &tasks {
                if task.get("name").and_then(|n| n.as_str()) == Some(name_or_id) {
                    if let Some(id) = task.get("id").and_then(|i| i.as_str()) {
                        return Ok(id.to_string());
                    }
                }
            }
            anyhow::bail!("Task '{}' not found", name_or_id);
        }
        _ => {
            // Fallback to direct DB
            let database = db::Database::new(&config.db_path).await?;
            let conn = database.connect().await?;
            match db::tasks::get_by_name(&conn, name_or_id).await {
                Ok(task) => Ok(task.id),
                Err(_) => anyhow::bail!("Task '{}' not found", name_or_id),
            }
        }
    }
}

/// Format a list of tasks as a table.
fn print_task_table(tasks: &[serde_json::Value]) {
    if tasks.is_empty() {
        println!("No tasks found.");
        return;
    }

    println!(
        "{:<36}  {:<20}  {:<8}  {:<25}  UPDATED",
        "ID", "NAME", "ENABLED", "SCHEDULE"
    );
    println!("{}", "-".repeat(105));

    for task in tasks {
        let id = task.get("id").and_then(|v| v.as_str()).unwrap_or("-");
        let name = task.get("name").and_then(|v| v.as_str()).unwrap_or("-");
        let enabled = task
            .get("enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let schedule = task.get("schedule").and_then(|v| v.as_str()).unwrap_or("-");
        let updated_at = task
            .get("updated_at")
            .and_then(|v| v.as_str())
            .unwrap_or("-");

        let enabled_str = if enabled { "yes" } else { "no" };

        println!(
            "{:<36}  {:<20}  {:<8}  {:<25}  {}",
            id, name, enabled_str, schedule, updated_at
        );
    }
}

/// Format a single task for detailed display.
fn print_task_detail(task: &serde_json::Value) {
    println!("Task Details:");
    println!(
        "  ID:                 {}",
        task.get("id").and_then(|v| v.as_str()).unwrap_or("-")
    );
    println!(
        "  Name:               {}",
        task.get("name").and_then(|v| v.as_str()).unwrap_or("-")
    );
    println!(
        "  Command:            {}",
        task.get("command").and_then(|v| v.as_str()).unwrap_or("-")
    );
    println!(
        "  Schedule:           {}",
        task.get("schedule").and_then(|v| v.as_str()).unwrap_or("-")
    );
    println!(
        "  Description:        {}",
        task.get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("-")
    );
    let tags: Vec<&str> = task
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|t| t.as_str()).collect())
        .unwrap_or_default();
    println!(
        "  Tags:               {}",
        if tags.is_empty() {
            "-".to_string()
        } else {
            tags.join(", ")
        }
    );
    println!(
        "  Enabled:            {}",
        task.get("enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    );
    println!(
        "  Max Retries:        {}",
        task.get("max_retries")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
    );
    println!(
        "  Retry Delay (s):    {}",
        task.get("retry_delay_secs")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
    );
    let timeout = task.get("timeout_secs").and_then(|v| v.as_i64());
    println!(
        "  Timeout (s):        {}",
        timeout
            .map(|v| v.to_string())
            .unwrap_or_else(|| "none".to_string())
    );
    println!(
        "  Concurrency Policy: {}",
        task.get("concurrency_policy")
            .and_then(|v| v.as_str())
            .unwrap_or("-")
    );
    println!(
        "  Lock Key:           {}",
        task.get("lock_key")
            .and_then(|v| v.as_str())
            .unwrap_or("none")
    );
    println!(
        "  Sandbox Profile:    {}",
        task.get("sandbox_profile")
            .and_then(|v| v.as_str())
            .unwrap_or("none")
    );
    println!(
        "  Created At:         {}",
        task.get("created_at")
            .and_then(|v| v.as_str())
            .unwrap_or("-")
    );
    println!(
        "  Updated At:         {}",
        task.get("updated_at")
            .and_then(|v| v.as_str())
            .unwrap_or("-")
    );
}

/// Convert a DB Task to a serde_json::Value for uniform display.
fn task_to_json(task: &Task) -> serde_json::Value {
    serde_json::json!({
        "id": task.id,
        "name": task.name,
        "command": task.command,
        "schedule": task.schedule,
        "description": task.description,
        "tags": task.tags,
        "enabled": task.enabled,
        "max_retries": task.max_retries,
        "retry_delay_secs": task.retry_delay_secs,
        "timeout_secs": task.timeout_secs,
        "concurrency_policy": task.concurrency_policy.to_string(),
        "lock_key": task.lock_key,
        "sandbox_profile": task.sandbox_profile,
        "created_at": task.created_at,
        "updated_at": task.updated_at,
    })
}

/// Dispatch task subcommands.
pub async fn handle_task_command(cmd: TaskCommands) -> anyhow::Result<()> {
    let config = Config::load()?;

    match cmd {
        TaskCommands::List => task_list(&config).await,
        TaskCommands::Create(args) => task_create(&config, &args).await,
        TaskCommands::Show { name_or_id } => task_show(&config, &name_or_id).await,
        TaskCommands::Edit(args) => task_edit(&config, &args).await,
        TaskCommands::Delete { name_or_id } => task_delete(&config, &name_or_id).await,
        TaskCommands::Enable { name_or_id } => task_enable(&config, &name_or_id).await,
        TaskCommands::Disable { name_or_id } => task_disable(&config, &name_or_id).await,
        TaskCommands::Trigger { name_or_id } => task_trigger(&config, &name_or_id).await,
    }
}

/// GET /tasks — list all tasks. Falls back to direct DB read if API is down.
async fn task_list(config: &Config) -> anyhow::Result<()> {
    let (base_url, client) = api_client(config);

    // Try API first
    let token = read_token().unwrap_or_default();
    let resp = client
        .get(format!("{}/api/v1/tasks", base_url))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await;

    match resp {
        Ok(r) if r.status().is_success() => {
            let tasks: Vec<serde_json::Value> = r.json().await?;
            print_task_table(&tasks);
            Ok(())
        }
        Ok(r) if r.status() == reqwest::StatusCode::UNAUTHORIZED => {
            // Need to login
            let token = ensure_token(&base_url, &client).await?;
            let resp = client
                .get(format!("{}/api/v1/tasks", base_url))
                .header("Authorization", format!("Bearer {}", token))
                .send()
                .await?;
            if resp.status().is_success() {
                let tasks: Vec<serde_json::Value> = resp.json().await?;
                print_task_table(&tasks);
            } else {
                let body: serde_json::Value = resp.json().await.unwrap_or_default();
                eprintln!(
                    "Error: {}",
                    body.get("error")
                        .and_then(|e| e.as_str())
                        .unwrap_or("unknown error")
                );
            }
            Ok(())
        }
        _ => {
            // Fallback to direct DB read
            eprintln!("(daemon not reachable, reading directly from database)");
            let database = db::Database::new(&config.db_path).await?;
            let conn = database.connect().await?;
            let tasks = db::tasks::list(&conn).await?;
            let json_tasks: Vec<serde_json::Value> = tasks.iter().map(task_to_json).collect();
            print_task_table(&json_tasks);
            Ok(())
        }
    }
}

/// POST /tasks — create a new task (or write it directly with `--local`).
async fn task_create(config: &Config, args: &TaskCreateArgs) -> anyhow::Result<()> {
    let body = args.to_body();
    let task = if args.local {
        crate::cli::local::create_task(config, body).await?
    } else {
        let (base_url, client) = api_client(config);
        let token = ensure_token(&base_url, &client).await?;
        let resp = client
            .post(format!("{}/api/v1/tasks", base_url))
            .bearer_auth(&token)
            .json(&body)
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!("Failed to create task: {}", error_message(resp).await);
        }
        resp.json().await?
    };
    println!("Task created successfully.");
    print_task_detail(&task);
    Ok(())
}

/// GET /tasks/:id — show a task. Falls back to DB if API is down.
async fn task_show(config: &Config, name_or_id: &str) -> anyhow::Result<()> {
    let (base_url, client) = api_client(config);
    let token_str = read_token().unwrap_or_default();

    // Try to resolve the id
    let task_id = match resolve_task_id(&base_url, &client, &token_str, name_or_id, config).await {
        Ok(id) => id,
        Err(e) => {
            return Err(e);
        }
    };

    // Try API first
    let resp = client
        .get(format!("{}/api/v1/tasks/{}", base_url, task_id))
        .header("Authorization", format!("Bearer {}", token_str))
        .send()
        .await;

    match resp {
        Ok(r) if r.status().is_success() => {
            let task: serde_json::Value = r.json().await?;
            print_task_detail(&task);
            Ok(())
        }
        Ok(r) if r.status() == reqwest::StatusCode::UNAUTHORIZED => {
            let token = ensure_token(&base_url, &client).await?;
            let resp = client
                .get(format!("{}/api/v1/tasks/{}", base_url, task_id))
                .header("Authorization", format!("Bearer {}", token))
                .send()
                .await?;
            if resp.status().is_success() {
                let task: serde_json::Value = resp.json().await?;
                print_task_detail(&task);
            } else {
                let body: serde_json::Value = resp.json().await.unwrap_or_default();
                anyhow::bail!(
                    "Error: {}",
                    body.get("error")
                        .and_then(|e| e.as_str())
                        .unwrap_or("unknown error")
                );
            }
            Ok(())
        }
        _ => {
            // Fallback to direct DB
            eprintln!("(daemon not reachable, reading directly from database)");
            let database = db::Database::new(&config.db_path).await?;
            let conn = database.connect().await?;
            let task = if uuid::Uuid::parse_str(&task_id).is_ok() {
                db::tasks::get_by_id(&conn, &task_id).await
            } else {
                db::tasks::get_by_name(&conn, name_or_id).await
            };
            match task {
                Ok(t) => {
                    let json_task = task_to_json(&t);
                    print_task_detail(&json_task);
                    Ok(())
                }
                Err(db::helpers::DbError::NotFound) => {
                    anyhow::bail!("Task '{}' not found", name_or_id)
                }
                Err(e) => Err(e.into()),
            }
        }
    }
}

/// PUT /tasks/:id — edit a task (or write it directly with `--local`).
async fn task_edit(config: &Config, args: &TaskEditArgs) -> anyhow::Result<()> {
    let body = args.to_body();
    if body.as_object().is_some_and(|b| b.is_empty()) {
        anyhow::bail!(
            "nothing to change; pass at least one field flag (see `cron-rs task edit --help`)"
        );
    }
    let task = if args.local {
        crate::cli::local::update_task(config, &args.name_or_id, body).await?
    } else {
        let (base_url, client) = api_client(config);
        let token = ensure_token(&base_url, &client).await?;
        let task_id = resolve_task_id(&base_url, &client, &token, &args.name_or_id, config).await?;
        let resp = client
            .put(format!("{}/api/v1/tasks/{}", base_url, task_id))
            .bearer_auth(&token)
            .json(&body)
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!("Failed to update task: {}", error_message(resp).await);
        }
        resp.json().await?
    };
    println!("Task updated successfully.");
    print_task_detail(&task);
    Ok(())
}

/// DELETE /tasks/:id — delete a task.
async fn task_delete(config: &Config, name_or_id: &str) -> anyhow::Result<()> {
    let (base_url, client) = api_client(config);
    let token = ensure_token(&base_url, &client).await?;
    let task_id = resolve_task_id(&base_url, &client, &token, name_or_id, config).await?;

    let resp = client
        .delete(format!("{}/api/v1/tasks/{}", base_url, task_id))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;

    if resp.status().is_success() || resp.status() == reqwest::StatusCode::NO_CONTENT {
        println!("Task '{}' deleted.", name_or_id);
    } else {
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        anyhow::bail!(
            "Failed to delete task: {}",
            body.get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("unknown error")
        );
    }

    Ok(())
}

/// POST /tasks/:id/enable — enable a task.
async fn task_enable(config: &Config, name_or_id: &str) -> anyhow::Result<()> {
    let (base_url, client) = api_client(config);
    let token = ensure_token(&base_url, &client).await?;
    let task_id = resolve_task_id(&base_url, &client, &token, name_or_id, config).await?;

    let resp = client
        .post(format!("{}/api/v1/tasks/{}/enable", base_url, task_id))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;

    if resp.status().is_success() {
        println!("Task '{}' enabled.", name_or_id);
    } else {
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        anyhow::bail!(
            "Failed to enable task: {}",
            body.get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("unknown error")
        );
    }

    Ok(())
}

/// POST /tasks/:id/disable — disable a task.
async fn task_disable(config: &Config, name_or_id: &str) -> anyhow::Result<()> {
    let (base_url, client) = api_client(config);
    let token = ensure_token(&base_url, &client).await?;
    let task_id = resolve_task_id(&base_url, &client, &token, name_or_id, config).await?;

    let resp = client
        .post(format!("{}/api/v1/tasks/{}/disable", base_url, task_id))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;

    if resp.status().is_success() {
        println!("Task '{}' disabled.", name_or_id);
    } else {
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        anyhow::bail!(
            "Failed to disable task: {}",
            body.get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("unknown error")
        );
    }

    Ok(())
}

/// POST /tasks/:id/trigger — trigger a task to run immediately.
async fn task_trigger(config: &Config, name_or_id: &str) -> anyhow::Result<()> {
    let (base_url, client) = api_client(config);
    let token = ensure_token(&base_url, &client).await?;
    let task_id = resolve_task_id(&base_url, &client, &token, name_or_id, config).await?;

    let resp = client
        .post(format!("{}/api/v1/tasks/{}/trigger", base_url, task_id))
        .header("Authorization", format!("Bearer {}", token))
        .send()
        .await?;

    if resp.status().is_success() || resp.status() == reqwest::StatusCode::ACCEPTED {
        println!("Task '{}' triggered.", name_or_id);
    } else {
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        anyhow::bail!(
            "Failed to trigger task: {}",
            body.get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("unknown error")
        );
    }

    Ok(())
}

/// GET /status — show system status. Falls back to DB if API is down.
pub async fn show_status(config: &Config) -> anyhow::Result<()> {
    let (base_url, client) = api_client(config);
    let token_str = read_token().unwrap_or_default();

    let resp = client
        .get(format!("{}/api/v1/status", base_url))
        .header("Authorization", format!("Bearer {}", token_str))
        .send()
        .await;

    match resp {
        Ok(r) if r.status().is_success() => {
            let status: serde_json::Value = r.json().await?;
            println!("=== cron-rs status ===");
            println!(
                "  Tasks:              {}",
                status
                    .get("task_count")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0)
            );
            println!(
                "  Active Timers:      {}",
                status
                    .get("active_timers")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0)
            );
            println!(
                "  Failures (24h):     {}",
                status
                    .get("recent_failures_24h")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0)
            );
            Ok(())
        }
        Ok(r) if r.status() == reqwest::StatusCode::UNAUTHORIZED => {
            let token = ensure_token(&base_url, &client).await?;
            let resp = client
                .get(format!("{}/api/v1/status", base_url))
                .header("Authorization", format!("Bearer {}", token))
                .send()
                .await?;
            if resp.status().is_success() {
                let status: serde_json::Value = resp.json().await?;
                println!("=== cron-rs status ===");
                println!(
                    "  Tasks:              {}",
                    status
                        .get("task_count")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0)
                );
                println!(
                    "  Active Timers:      {}",
                    status
                        .get("active_timers")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0)
                );
                println!(
                    "  Failures (24h):     {}",
                    status
                        .get("recent_failures_24h")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0)
                );
            } else {
                eprintln!("Failed to get status from API");
            }
            Ok(())
        }
        _ => {
            // Fallback to direct DB read
            eprintln!("(daemon not reachable, reading directly from database)");
            let database = db::Database::new(&config.db_path).await?;
            let conn = database.connect().await?;

            let tasks = db::tasks::list(&conn).await.unwrap_or_default();
            let enabled_count = tasks.iter().filter(|t| t.enabled).count();

            // started_at is RFC 3339 (UTC, `Z`), so compare in that format.
            let cutoff = chrono::Utc::now() - chrono::Duration::hours(24);
            let cutoff_str = cutoff.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            let recent_failures: i64 = db::runs::status_counts_since(&conn, Some(&cutoff_str))
                .await
                .unwrap_or_default()
                .iter()
                .filter(|(s, _)| matches!(s.as_str(), "failed" | "timeout" | "crashed"))
                .map(|(_, n)| n)
                .sum();

            println!("=== cron-rs status ===");
            println!("  Tasks:              {}", tasks.len());
            println!("  Enabled Tasks:      {}", enabled_count);
            println!("  Failures (24h):     {}", recent_failures);
            println!("  (daemon offline, timer status unavailable)");
            Ok(())
        }
    }
}
