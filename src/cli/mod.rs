pub mod client;
pub mod doctor;
pub mod hook;
pub mod import;
pub mod init;
pub mod local;
pub mod runs;
pub mod service;
pub mod task;

use clap::{Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(name = "cron-rs", version, about = "Systemd timer management platform")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Start the daemon (API server)
    Daemon {
        /// Bind address for this daemon process
        #[arg(long)]
        host: Option<String>,
        /// Bind port for this daemon process
        #[arg(long)]
        port: Option<u16>,
    },

    /// Interactive first-time setup
    Init {
        /// Admin username to write to config
        #[arg(long)]
        username: Option<String>,
        /// Admin password (deprecated: visible in `ps` and shell history;
        /// prefer the prompt or --password-stdin)
        #[arg(long, conflicts_with = "password_stdin")]
        password: Option<String>,
        /// Read the admin password from stdin (no confirmation prompt)
        #[arg(long)]
        password_stdin: bool,
        /// Overwrite an existing .env without asking (new JWT secret: all
        /// issued tokens become invalid)
        #[arg(long)]
        force: bool,
        /// API bind address to write to config, e.g. 0.0.0.0 for SSH-hosted use
        #[arg(long)]
        host: Option<String>,
        /// API bind port to write to config
        #[arg(long)]
        port: Option<u16>,
        /// Config directory to write, defaults to ~/cron-rs
        #[arg(long)]
        config_dir: Option<String>,
        /// Database path to write, defaults to <config-dir>/cron-rs.db
        #[arg(long)]
        db_path: Option<String>,
    },

    /// Log in to the daemon and save the token (~/.config/cron-rs/token, mode 0600)
    Login {
        /// Username (defaults to CRON_RS_USERNAME / admin)
        #[arg(long)]
        username: Option<String>,
        /// Read the password from the first line of stdin instead of
        /// prompting (never pass it as an argument)
        #[arg(long)]
        password_stdin: bool,
    },

    /// Delete the saved token (~/.config/cron-rs/token)
    Logout,

    /// Change the admin password stored in <config-dir>/.env
    Passwd {
        /// Read the new password from stdin instead of prompting
        #[arg(long)]
        password_stdin: bool,
        /// Also generate a new JWT secret, invalidating every issued token
        #[arg(long)]
        rotate_secret: bool,
    },

    /// Import existing crontab and systemd timer entries into cron-rs
    Import {
        /// Source to import from
        #[arg(long, value_enum, default_value_t = ImportSource::All)]
        source: ImportSource,
        /// Also inspect system-wide systemd timers (`systemctl list-unit-files --type=timer`)
        #[arg(long)]
        include_system: bool,
        /// Print what would be imported without changing the database
        #[arg(long)]
        dry_run: bool,
        /// Enable imported tasks and install cron-rs timers immediately
        #[arg(long)]
        enable: bool,
    },

    /// Manage the cron-rs daemon user systemd service
    Service {
        #[command(subcommand)]
        command: ServiceCommands,
    },

    /// Manage tasks
    Task {
        #[command(subcommand)]
        command: TaskCommands,
    },

    /// Manage hooks
    Hook {
        #[command(subcommand)]
        command: HookCommands,
    },

    /// View job runs
    Runs {
        #[command(subcommand)]
        command: RunsCommands,
    },

    /// Show status of all tasks
    Status,

    /// Diagnose common issues
    Doctor,

    /// Regenerate systemd units from DB and remove orphaned cron-rs units
    Regenerate {
        /// Deprecated and ignored (regenerate always rewrites every unit);
        /// still accepted so existing scripts keep working.
        #[arg(long, hide = true)]
        rewrite_all: bool,
    },

    /// Internal: run a task (called by systemd service units)
    Run {
        #[arg(long)]
        task_id: String,
        #[arg(long)]
        task_name: String,
        #[arg(long)]
        db_path: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ImportSource {
    All,
    Crontab,
    Systemd,
}

#[derive(Debug, Subcommand)]
pub enum ServiceCommands {
    /// Install or update the user systemd service
    Install {
        /// Bind address for the daemon service
        #[arg(long)]
        host: Option<String>,
        /// Bind port for the daemon service
        #[arg(long)]
        port: Option<u16>,
        /// Start or restart the service after installing it
        #[arg(long)]
        start: bool,
    },
    /// Remove the user systemd service
    Uninstall,
    /// Start the user systemd service
    Start,
    /// Stop the user systemd service
    Stop,
    /// Restart the user systemd service
    Restart,
    /// Show the user systemd service status
    Status,
}

#[derive(Debug, Subcommand)]
pub enum TaskCommands {
    /// List all tasks
    List,
    /// Create a new task
    Create(TaskCreateArgs),
    /// Show a task by name or id
    Show { name_or_id: String },
    /// Edit a task
    Edit(TaskEditArgs),
    /// Delete a task
    Delete { name_or_id: String },
    /// Enable a task
    Enable { name_or_id: String },
    /// Disable a task
    Disable { name_or_id: String },
    /// Trigger a task to run immediately
    Trigger { name_or_id: String },
}

/// Tag flags shared by `task create` / `task edit`. `--tag` is repeatable and
/// `--tags` takes a comma-separated list; both may be combined.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct TagArgs {
    /// Add a tag (repeatable)
    #[arg(long = "tag", value_name = "TAG")]
    pub tag: Vec<String>,
    /// Comma-separated tags, e.g. --tags backup,nightly
    #[arg(long, value_name = "A,B", value_delimiter = ',')]
    pub tags: Vec<String>,
}

impl TagArgs {
    /// Combined, trimmed tag list; None when no tag flag was given.
    pub fn collect(&self) -> Option<Vec<String>> {
        if self.tag.is_empty() && self.tags.is_empty() {
            return None;
        }
        Some(
            self.tag
                .iter()
                .chain(self.tags.iter())
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect(),
        )
    }
}

#[derive(Debug, Clone, clap::Args)]
pub struct TaskCreateArgs {
    /// Task name
    pub name: String,
    #[arg(long)]
    pub command: String,
    #[arg(long)]
    pub schedule: String,
    #[arg(long)]
    pub description: Option<String>,
    #[command(flatten)]
    pub tags: TagArgs,
    #[arg(long)]
    pub max_retries: Option<i32>,
    #[arg(long)]
    pub retry_delay_secs: Option<i32>,
    #[arg(long)]
    pub timeout_secs: Option<i32>,
    #[arg(long)]
    pub concurrency_policy: Option<String>,
    #[arg(long)]
    pub lock_key: Option<String>,
    #[arg(long)]
    pub sandbox_profile: Option<String>,
    /// Skip the daemon: write the DB and systemd units directly, exactly as
    /// the daemon would. Run as the daemon's user; no credentials needed.
    #[arg(long)]
    pub local: bool,
}

#[derive(Debug, Clone, clap::Args)]
pub struct TaskEditArgs {
    pub name_or_id: String,
    /// Rename the task
    #[arg(long)]
    pub name: Option<String>,
    #[arg(long)]
    pub command: Option<String>,
    #[arg(long)]
    pub schedule: Option<String>,
    #[arg(long)]
    pub description: Option<String>,
    /// Replace the task's tags with these (see also --clear-tags)
    #[command(flatten)]
    pub tags: TagArgs,
    /// Remove all tags
    #[arg(long, conflicts_with_all = ["tag", "tags"])]
    pub clear_tags: bool,
    #[arg(long)]
    pub max_retries: Option<i32>,
    #[arg(long)]
    pub retry_delay_secs: Option<i32>,
    #[arg(long, conflicts_with = "no_timeout")]
    pub timeout_secs: Option<i32>,
    /// Remove the timeout
    #[arg(long)]
    pub no_timeout: bool,
    #[arg(long)]
    pub concurrency_policy: Option<String>,
    #[arg(long, conflicts_with = "no_lock_key")]
    pub lock_key: Option<String>,
    #[arg(long)]
    pub no_lock_key: bool,
    #[arg(long, conflicts_with = "no_sandbox_profile")]
    pub sandbox_profile: Option<String>,
    #[arg(long)]
    pub no_sandbox_profile: bool,
    /// Skip the daemon: write the DB and systemd units directly, exactly as
    /// the daemon would. Run as the daemon's user; no credentials needed.
    #[arg(long)]
    pub local: bool,
}

impl TaskCreateArgs {
    /// JSON body for POST /api/v1/tasks.
    pub fn to_body(&self) -> serde_json::Value {
        let mut body = serde_json::json!({
            "name": self.name,
            "command": self.command,
            "schedule": self.schedule,
        });
        let b = body.as_object_mut().unwrap();
        if let Some(v) = &self.description {
            b.insert("description".into(), v.clone().into());
        }
        if let Some(tags) = self.tags.collect() {
            b.insert("tags".into(), tags.into());
        }
        if let Some(v) = self.max_retries {
            b.insert("max_retries".into(), v.into());
        }
        if let Some(v) = self.retry_delay_secs {
            b.insert("retry_delay_secs".into(), v.into());
        }
        if let Some(v) = self.timeout_secs {
            b.insert("timeout_secs".into(), v.into());
        }
        if let Some(v) = &self.concurrency_policy {
            b.insert("concurrency_policy".into(), v.clone().into());
        }
        if let Some(v) = &self.lock_key {
            b.insert("lock_key".into(), v.clone().into());
        }
        if let Some(v) = &self.sandbox_profile {
            b.insert("sandbox_profile".into(), v.clone().into());
        }
        body
    }
}

impl TaskEditArgs {
    /// JSON body for PUT /api/v1/tasks/{id}: absent flags stay absent
    /// (keep), `--no-*` flags send null (clear).
    pub fn to_body(&self) -> serde_json::Value {
        use serde_json::Value;
        let mut b = serde_json::Map::new();
        if let Some(v) = &self.name {
            b.insert("name".into(), v.clone().into());
        }
        if let Some(v) = &self.command {
            b.insert("command".into(), v.clone().into());
        }
        if let Some(v) = &self.schedule {
            b.insert("schedule".into(), v.clone().into());
        }
        if let Some(v) = &self.description {
            b.insert("description".into(), v.clone().into());
        }
        if self.clear_tags {
            b.insert("tags".into(), Value::Array(Vec::new()));
        } else if let Some(tags) = self.tags.collect() {
            b.insert("tags".into(), tags.into());
        }
        if let Some(v) = self.max_retries {
            b.insert("max_retries".into(), v.into());
        }
        if let Some(v) = self.retry_delay_secs {
            b.insert("retry_delay_secs".into(), v.into());
        }
        if self.no_timeout {
            b.insert("timeout_secs".into(), Value::Null);
        } else if let Some(v) = self.timeout_secs {
            b.insert("timeout_secs".into(), v.into());
        }
        if let Some(v) = &self.concurrency_policy {
            b.insert("concurrency_policy".into(), v.clone().into());
        }
        if self.no_lock_key {
            b.insert("lock_key".into(), Value::Null);
        } else if let Some(v) = &self.lock_key {
            b.insert("lock_key".into(), v.clone().into());
        }
        if self.no_sandbox_profile {
            b.insert("sandbox_profile".into(), Value::Null);
        } else if let Some(v) = &self.sandbox_profile {
            b.insert("sandbox_profile".into(), v.clone().into());
        }
        Value::Object(b)
    }
}

#[derive(Debug, Subcommand)]
pub enum HookCommands {
    /// Add a hook to a task
    Add {
        /// Task name or id
        task: String,
        /// Hook type: on_failure, on_success, on_retry_exhausted
        #[arg(long, value_name = "TYPE")]
        on: String,
        /// Command to execute
        #[arg(long)]
        command: String,
        #[arg(long)]
        timeout_secs: Option<i32>,
        #[arg(long)]
        run_order: Option<i32>,
    },
    /// List hooks for a task
    List {
        /// Task name or id
        task: String,
    },
    /// Remove a hook
    Remove {
        /// Hook id
        id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum RunsCommands {
    /// List recent runs
    List {
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        status: Option<String>,
        #[arg(long, default_value = "20")]
        limit: i64,
    },
    /// Show details of a specific run
    Show { id: String },
}
