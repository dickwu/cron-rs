use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tokio::process::Command;
use tracing::{debug, info, warn};

use super::unit_gen;
use super::SystemdManager;
use crate::config::Config;
use crate::models::Task;

/// Real implementation of SystemdManager that calls `systemctl --user`.
pub struct Systemctl {
    /// Directory where unit files are written (e.g. ~/.config/systemd/user/).
    pub unit_dir: PathBuf,
    /// Resolved path to the cron-rs binary.
    pub binary_path: PathBuf,
    /// Database path string, passed into generated service units.
    pub db_path: String,
}

impl Systemctl {
    /// Create a new Systemctl instance from the application config.
    ///
    /// - Creates the unit_dir (~/.config/systemd/user/) if it doesn't exist.
    /// - Resolves binary_path via std::env::current_exe().
    /// - Verifies that `systemctl` is available in PATH (warns if missing).
    pub fn new(config: &Config) -> Result<Self> {
        let home = std::env::var("HOME").unwrap_or_else(|_| String::from("/root"));
        let unit_dir = PathBuf::from(&home)
            .join(".config")
            .join("systemd")
            .join("user");

        // Ensure the unit directory exists.
        std::fs::create_dir_all(&unit_dir).with_context(|| {
            format!(
                "failed to create systemd user unit directory: {}",
                unit_dir.display()
            )
        })?;

        // Resolve the current binary path.
        let binary_path =
            std::env::current_exe().context("failed to resolve current executable path")?;

        // Extract db_path as a string from config.
        let db_path = config.db_path.to_string_lossy().to_string();

        // Check that systemctl is available in PATH.
        match std::process::Command::new("which")
            .arg("systemctl")
            .output()
        {
            Ok(output) if output.status.success() => {
                debug!("systemctl found in PATH");
            }
            _ => {
                warn!("systemctl not found in PATH; systemd operations will fail");
            }
        }

        Ok(Self {
            unit_dir,
            binary_path,
            db_path,
        })
    }

    /// Run a `systemctl --user` command with the given arguments.
    /// Returns the command output. Logs the command and its stdout/stderr.
    /// Returns an error if the command exits with a non-zero status.
    async fn run_systemctl(&self, args: &[&str]) -> Result<std::process::Output> {
        let mut cmd = Command::new("systemctl");
        cmd.arg("--user");
        for arg in args {
            cmd.arg(arg);
        }

        info!("running: systemctl --user {}", args.join(" "));

        let output = cmd.output().await.context("failed to execute systemctl")?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        if !stdout.is_empty() {
            debug!("systemctl stdout: {}", stdout.trim());
        }
        if !stderr.is_empty() {
            debug!("systemctl stderr: {}", stderr.trim());
        }

        if !output.status.success() {
            anyhow::bail!(
                "systemctl --user {} failed with status {}: {}",
                args.join(" "),
                output.status,
                stderr.trim()
            );
        }

        Ok(output)
    }

    /// Write the oneshot service unit for `task` (only when its content
    /// changed) so a manual start always runs the current command, lock and
    /// sandbox settings. Returns true when the file was (re)written.
    async fn write_service_unit(&self, task: &Task) -> Result<bool> {
        let content = unit_gen::generate_service_for_task(
            task,
            &self.binary_path.to_string_lossy(),
            &self.db_path,
        );
        let path = self.unit_dir.join(unit_gen::service_filename(&task.name));
        if tokio::fs::read_to_string(&path).await.ok().as_deref() == Some(content.as_str()) {
            return Ok(false);
        }
        tokio::fs::write(&path, &content)
            .await
            .with_context(|| format!("failed to write service unit file: {}", path.display()))?;
        Ok(true)
    }

    /// Remove units generated for this task under the legacy naming scheme
    /// (see [`unit_gen::legacy_unit_name`]). Only files whose service
    /// references this task's id are touched, so another task that now owns
    /// that name is never affected.
    async fn remove_legacy_units(&self, task: &Task) {
        let legacy = unit_gen::legacy_unit_name(&task.name);
        if legacy == unit_gen::unit_name(&task.name) {
            return;
        }
        let service_path = self.unit_dir.join(format!("{legacy}.service"));
        let owned = tokio::fs::read_to_string(&service_path)
            .await
            .map(|content| service_belongs_to(&content, &task.id))
            .unwrap_or(false);
        if !owned {
            return;
        }
        let timer = format!("{legacy}.timer");
        let _ = self
            .run_systemctl_no_fail(&["disable", "--now", &timer])
            .await;
        let _ = tokio::fs::remove_file(self.unit_dir.join(&timer)).await;
        let _ = tokio::fs::remove_file(&service_path).await;
        info!(
            "removed legacy units {legacy}.{{timer,service}} for task '{}'",
            task.name
        );
    }

    /// Stop/disable and delete generated unit files that no longer belong to
    /// any task (see [`find_orphaned_units`]). Returns the removed file names.
    pub async fn remove_orphaned_units(&self, tasks: &[Task]) -> Result<Vec<String>> {
        let orphans = find_orphaned_units(&self.unit_dir, tasks);
        for name in &orphans {
            if name.ends_with(".timer") {
                let _ = self
                    .run_systemctl_no_fail(&["disable", "--now", name])
                    .await;
            }
            let path = self.unit_dir.join(name);
            tokio::fs::remove_file(&path)
                .await
                .with_context(|| format!("failed to remove orphaned unit: {}", path.display()))?;
            info!("removed orphaned unit {}", path.display());
        }
        if !orphans.is_empty() {
            self.daemon_reload().await?;
        }
        Ok(orphans)
    }

    /// Run a `systemctl --user` command, but do not fail if the exit code is non-zero.
    /// Returns the output regardless.
    async fn run_systemctl_no_fail(&self, args: &[&str]) -> Result<std::process::Output> {
        let mut cmd = Command::new("systemctl");
        cmd.arg("--user");
        for arg in args {
            cmd.arg(arg);
        }

        info!("running: systemctl --user {}", args.join(" "));

        let output = cmd.output().await.context("failed to execute systemctl")?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        if !stdout.is_empty() {
            debug!("systemctl stdout: {}", stdout.trim());
        }
        if !stderr.is_empty() {
            debug!("systemctl stderr: {}", stderr.trim());
        }

        Ok(output)
    }
}

/// True when a generated service unit runs the given task id.
fn service_belongs_to(content: &str, task_id: &str) -> bool {
    content.contains(&format!("--task-id {task_id} "))
        || content.contains(&format!("--task-id {} ", unit_gen::quote_exec_arg(task_id)))
}

/// List cron-rs generated unit files in `unit_dir` that do not belong to any
/// of `tasks` (e.g. left behind by renames, deletes while systemd was
/// unavailable, or the pre-0.1.6 naming scheme). Only files carrying the
/// generated `Description=cron-rs task:` / `cron-rs timer:` header are
/// considered, and the daemon unit is never returned.
pub fn find_orphaned_units(unit_dir: &Path, tasks: &[Task]) -> Vec<String> {
    let mut expected: HashSet<String> = HashSet::new();
    for task in tasks {
        expected.insert(unit_gen::timer_filename(&task.name));
        expected.insert(unit_gen::service_filename(&task.name));
    }
    expected.insert(unit_gen::daemon_service_filename().to_string());

    let Ok(entries) = std::fs::read_dir(unit_dir) else {
        return Vec::new();
    };
    let mut orphans: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with("cron-rs-"))
        .filter(|name| !expected.contains(name))
        .filter(|name| {
            let marker = if name.ends_with(".timer") {
                "Description=cron-rs timer:"
            } else if name.ends_with(".service") {
                "Description=cron-rs task:"
            } else {
                return false;
            };
            std::fs::read_to_string(unit_dir.join(name))
                .map(|content| content.contains(marker))
                .unwrap_or(false)
        })
        .collect();
    orphans.sort();
    orphans
}

/// Parse `systemd-analyze calendar --iterations=N` output into RFC3339 UTC
/// timestamps. On hosts whose local zone is not UTC every elapse line is
/// followed by `(in UTC): <Day> YYYY-MM-DD HH:MM:SS UTC`; on UTC hosts that
/// line is omitted and the `Next elapse:` / `Iteration #N:` lines themselves
/// end in `UTC`.
pub fn parse_calendar_iterations(output: &str) -> Vec<String> {
    fn parse_utc(rest: &str) -> Option<String> {
        let parts: Vec<&str> = rest.split_whitespace().collect();
        // [Day, date, time, "UTC"]
        match parts.as_slice() {
            [_, date, time, "UTC"] => chrono::NaiveDateTime::parse_from_str(
                &format!("{date} {time}"),
                "%Y-%m-%d %H:%M:%S",
            )
            .ok()
            .map(|dt| {
                dt.and_utc()
                    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
            }),
            _ => None,
        }
    }

    let in_utc: Vec<String> = output
        .lines()
        .filter_map(|line| line.trim().strip_prefix("(in UTC):"))
        .filter_map(parse_utc)
        .collect();
    if !in_utc.is_empty() {
        return in_utc;
    }
    output
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            if let Some(rest) = line.strip_prefix("Next elapse:") {
                return Some(rest);
            }
            line.strip_prefix("Iteration #")
                .and_then(|rest| rest.split_once(':'))
                .map(|(_, rest)| rest)
        })
        .filter_map(parse_utc)
        .collect()
}

#[async_trait::async_trait]
impl SystemdManager for Systemctl {
    async fn install_task(&self, task: &Task, stagger_second: Option<u8>) -> Result<()> {
        if task.lock_key.is_some() || task.sandbox_profile.is_some() {
            unit_gen::ensure_lock_dir(&self.db_path)
                .context("failed to prepare cron-rs lock directory")?;
        }

        // Generate unit file contents.
        let timer_content = unit_gen::generate_timer(&task.name, &task.schedule, stagger_second);
        let service_content = unit_gen::generate_service_for_task(
            task,
            &self.binary_path.to_string_lossy(),
            &self.db_path,
        );

        // Write unit files.
        let timer_path = self.unit_dir.join(unit_gen::timer_filename(&task.name));
        let service_path = self.unit_dir.join(unit_gen::service_filename(&task.name));

        tokio::fs::write(&timer_path, &timer_content)
            .await
            .with_context(|| {
                format!("failed to write timer unit file: {}", timer_path.display())
            })?;
        info!("wrote timer unit: {}", timer_path.display());

        tokio::fs::write(&service_path, &service_content)
            .await
            .with_context(|| {
                format!(
                    "failed to write service unit file: {}",
                    service_path.display()
                )
            })?;
        info!("wrote service unit: {}", service_path.display());

        // Units written under the pre-0.1.6 naming scheme for this very task
        // (identified by its id) would otherwise keep firing alongside the
        // new ones.
        self.remove_legacy_units(task).await;

        // Reload daemon to pick up new files, then enable and restart the
        // timer. Restart (not start) so an already-active timer recomputes
        // its next elapse from a rewritten OnCalendar, e.g. after the
        // every-minute stagger offsets are respread.
        self.daemon_reload().await?;
        self.enable_timer(&task.name).await?;
        let timer = unit_gen::timer_filename(&task.name);
        self.run_systemctl(&["restart", &timer]).await?;

        info!("installed and started timer for task '{}'", task.name);
        Ok(())
    }

    async fn remove_task(&self, task_name: &str) -> Result<()> {
        // Stop and disable the timer first (ignore errors if already stopped/disabled).
        self.stop_timer(task_name).await.ok();
        self.disable_timer(task_name).await.ok();

        // Delete the unit files.
        let timer_path = self.unit_dir.join(unit_gen::timer_filename(task_name));
        let service_path = self.unit_dir.join(unit_gen::service_filename(task_name));

        if timer_path.exists() {
            tokio::fs::remove_file(&timer_path).await.with_context(|| {
                format!("failed to remove timer unit: {}", timer_path.display())
            })?;
            info!("removed timer unit: {}", timer_path.display());
        }

        if service_path.exists() {
            tokio::fs::remove_file(&service_path)
                .await
                .with_context(|| {
                    format!("failed to remove service unit: {}", service_path.display())
                })?;
            info!("removed service unit: {}", service_path.display());
        }

        // Reload daemon to reflect removed files.
        self.daemon_reload().await?;

        info!("removed all units for task '{}'", task_name);
        Ok(())
    }

    async fn enable_timer(&self, task_name: &str) -> Result<()> {
        let timer = unit_gen::timer_filename(task_name);
        self.run_systemctl(&["enable", &timer]).await?;
        Ok(())
    }

    async fn disable_timer(&self, task_name: &str) -> Result<()> {
        let timer = unit_gen::timer_filename(task_name);
        self.run_systemctl(&["disable", &timer]).await?;
        Ok(())
    }

    async fn stop_timer(&self, task_name: &str) -> Result<()> {
        let timer = unit_gen::timer_filename(task_name);
        self.run_systemctl(&["stop", &timer]).await?;
        Ok(())
    }

    async fn daemon_reload(&self) -> Result<()> {
        self.run_systemctl(&["daemon-reload"]).await?;
        Ok(())
    }

    async fn is_service_active(&self, task_name: &str) -> Result<bool> {
        let service = unit_gen::service_filename(task_name);
        let output = self.run_systemctl_no_fail(&["is-active", &service]).await?;
        Ok(output.status.success())
    }

    async fn validate_calendar(&self, schedule: &str) -> Result<()> {
        // Validate what will actually be rendered into OnCalendar=, i.e.
        // with any CRON_RS_TIMEZONE suffix applied.
        let rendered = unit_gen::apply_timezone(schedule);
        let output = match Command::new("systemd-analyze")
            .arg("calendar")
            .arg("--")
            .arg(&rendered)
            .output()
            .await
        {
            Ok(output) => output,
            Err(e) => {
                // Fail open: hosts without systemd-analyze can still manage
                // tasks; systemd itself remains the backstop at install time.
                warn!("cannot run systemd-analyze to validate schedule: {}", e);
                return Ok(());
            }
        };

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let reason = match stderr.trim() {
                "" => "not a valid calendar expression",
                s => s,
            };
            anyhow::bail!(
                "systemd rejects calendar expression '{}': {}",
                rendered,
                reason
            );
        }
        Ok(())
    }

    async fn active_timer_names(&self) -> Result<std::collections::HashSet<String>> {
        let output = self
            .run_systemctl_no_fail(&[
                "list-units",
                "--type=timer",
                "--state=active",
                "--no-legend",
                "--plain",
                "cron-rs-*.timer",
            ])
            .await?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(stdout
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .filter(|unit| unit.ends_with(".timer"))
            .map(|unit| unit.to_string())
            .collect())
    }

    async fn start_service(&self, task: &Task) -> Result<()> {
        if task.lock_key.is_some() || task.sandbox_profile.is_some() {
            unit_gen::ensure_lock_dir(&self.db_path)
                .context("failed to prepare cron-rs lock directory")?;
        }
        if self.write_service_unit(task).await? {
            self.daemon_reload().await?;
        }
        let service = unit_gen::service_filename(&task.name);
        // --no-block: the oneshot service only reaches "active" once the run
        // finishes; the API must not wait for that.
        self.run_systemctl(&["start", "--no-block", &service])
            .await?;
        info!("started service {} for task '{}'", service, task.name);
        Ok(())
    }

    async fn preview_calendar(&self, schedule: &str, count: u32) -> Result<Vec<String>> {
        let rendered = unit_gen::apply_timezone(schedule);
        let output = Command::new("systemd-analyze")
            .arg("calendar")
            .arg(format!("--iterations={}", count.max(1)))
            .arg("--")
            .arg(&rendered)
            .env("LC_ALL", "C")
            .output()
            .await
            .map_err(|e| anyhow::Error::new(CalendarPreviewUnavailable(e.to_string())))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let reason = match stderr.trim() {
                "" => "not a valid calendar expression",
                s => s,
            };
            anyhow::bail!(
                "systemd rejects calendar expression '{}': {}",
                rendered,
                reason
            );
        }
        let mut runs = parse_calendar_iterations(&String::from_utf8_lossy(&output.stdout));
        runs.truncate(count as usize);
        Ok(runs)
    }
}

/// Error marker: `systemd-analyze` could not be executed, so schedule
/// previews are unavailable on this host.
#[derive(Debug)]
pub struct CalendarPreviewUnavailable(pub String);

impl std::fmt::Display for CalendarPreviewUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "systemd-analyze is not available: {}", self.0)
    }
}

impl std::error::Error for CalendarPreviewUnavailable {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_calendar_iterations() {
        let out = "  Original form: *-*-* 20:15:00\n\
Normalized form: *-*-* 20:15:00\n\
    Next elapse: Fri 2026-10-23 15:15:00 CDT\n\
       (in UTC): Fri 2026-10-23 20:15:00 UTC\n\
       From now: 1h left\n\
   Iteration #2: Sat 2026-10-24 15:15:00 CDT\n\
       (in UTC): Sat 2026-10-24 20:15:00 UTC\n\
       From now: 1 day left\n";
        assert_eq!(
            parse_calendar_iterations(out),
            vec!["2026-10-23T20:15:00Z", "2026-10-24T20:15:00Z"]
        );
    }

    #[test]
    fn parses_calendar_iterations_on_utc_host() {
        let out = "  Original form: daily\n\
Normalized form: *-*-* 00:00:00\n\
    Next elapse: Sat 2026-10-24 00:00:00 UTC\n\
       From now: 3h 45min left\n\
   Iteration #2: Sun 2026-10-25 00:00:00 UTC\n\
       From now: 1 day 3h left\n";
        assert_eq!(
            parse_calendar_iterations(out),
            vec!["2026-10-24T00:00:00Z", "2026-10-25T00:00:00Z"]
        );
    }

    #[test]
    fn finds_only_generated_orphans() {
        let dir = std::env::temp_dir().join(format!("cron-rs-orphans-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, content: &str| std::fs::write(dir.join(name), content).unwrap();
        write("cron-rs-keep.timer", "Description=cron-rs timer: keep\n");
        write("cron-rs-keep.service", "Description=cron-rs task: keep\n");
        write("cron-rs-gone.timer", "Description=cron-rs timer: gone\n");
        write("cron-rs-gone.service", "Description=cron-rs task: gone\n");
        write("cron-rs-daemon.service", "Description=cron-rs daemon\n");
        write("cron-rs-handmade.service", "Description=something else\n");

        let mut task = crate::models::Task {
            id: "id".into(),
            name: "keep".into(),
            command: "true".into(),
            schedule: "daily".into(),
            tags: Vec::new(),
            description: String::new(),
            enabled: true,
            max_retries: 0,
            retry_delay_secs: 60,
            timeout_secs: None,
            concurrency_policy: crate::models::ConcurrencyPolicy::Skip,
            lock_key: None,
            sandbox_profile: None,
            created_at: String::new(),
            updated_at: String::new(),
        };
        let orphans = find_orphaned_units(&dir, std::slice::from_ref(&task));
        assert_eq!(orphans, vec!["cron-rs-gone.service", "cron-rs-gone.timer"]);

        task.name = "gone".into();
        let orphans = find_orphaned_units(&dir, &[task]);
        assert_eq!(orphans, vec!["cron-rs-keep.service", "cron-rs-keep.timer"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn service_ownership_matches_task_id() {
        let content = "ExecStart=/bin/cron-rs run --task-id abc --task-name x --db-path /d\n";
        assert!(service_belongs_to(content, "abc"));
        assert!(!service_belongs_to(content, "ab"));
    }
}
