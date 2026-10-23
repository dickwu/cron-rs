use std::path::PathBuf;

use crate::cli::service;
use crate::config::Config;
use crate::db;
use crate::sweeper;
use crate::systemd::{ctl as systemctl, unit_gen, Systemctl};

/// Run diagnostics on the cron-rs installation.
/// Checks: orphaned runs, unit file presence, binary path consistency.
pub async fn run_doctor() -> anyhow::Result<()> {
    let config = Config::load()?;

    println!("=== cron-rs doctor ===");
    println!();

    // 1. Open DB directly
    println!("Checking database at {} ...", config.db_path.display());
    let database = db::Database::new(&config.db_path).await?;
    let conn = database.connect().await?;
    println!("  Database connection: OK");

    // 2. Mark orphaned runs as crashed (only when the runner is provably gone)
    println!();
    println!("Checking for orphaned runs (status=running/retrying)...");
    let systemctl = Systemctl::new(&config)?;
    let orphaned_count =
        sweeper::sweep_once(&database, &systemctl, sweeper::SWEEP_GRACE_SECS).await?;
    if orphaned_count > 0 {
        println!("  Marked {} orphaned run(s) as crashed.", orphaned_count);
    } else {
        println!("  No orphaned runs found.");
    }

    // 3. Check unit files
    println!();
    println!("Checking systemd unit files...");
    let home = std::env::var("HOME").unwrap_or_else(|_| String::from("/root"));
    let unit_dir = PathBuf::from(&home)
        .join(".config")
        .join("systemd")
        .join("user");

    let tasks = db::tasks::list(&conn).await.unwrap_or_default();
    let mut missing_units = 0;
    let mut binary_mismatches = 0;
    let mut lock_warnings = 0;

    let current_binary = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "cron-rs".to_string());
    let db_path_str = config.db_path.to_string_lossy().to_string();

    for task in &tasks {
        let timer_path = unit_dir.join(unit_gen::timer_filename(&task.name));
        let service_path = unit_dir.join(unit_gen::service_filename(&task.name));

        if !timer_path.exists() {
            println!(
                "  WARNING: Timer file missing for task '{}': {}",
                task.name,
                timer_path.display()
            );
            missing_units += 1;
        }

        if !service_path.exists() {
            println!(
                "  WARNING: Service file missing for task '{}': {}",
                task.name,
                service_path.display()
            );
            missing_units += 1;
        } else {
            // Check binary path in service file
            if let Ok(content) = std::fs::read_to_string(&service_path) {
                if !content.contains(&current_binary) {
                    println!(
                        "  WARNING: Binary path mismatch in service for task '{}' (expected '{}')",
                        task.name, current_binary
                    );
                    binary_mismatches += 1;
                }
                if let Some(lock_key) = &task.lock_key {
                    let lock_path = unit_gen::quote_exec_arg(
                        &unit_gen::lock_path(lock_key, &db_path_str)
                            .display()
                            .to_string(),
                    );
                    if !content.contains("/usr/bin/flock") || !content.contains(&lock_path) {
                        println!(
                            "  WARNING: Lock key '{}' is set for task '{}' but its service is not flock-wrapped",
                            lock_key, task.name
                        );
                        lock_warnings += 1;
                    }
                }
                if let Some(profile) = &task.sandbox_profile {
                    if profile == unit_gen::STAFF_API_HYPERF_SANDBOX {
                        let working_dir = format!(
                            "WorkingDirectory={}",
                            unit_gen::sanitize_unit_text(&unit_gen::staff_api_dir())
                        );
                        for expected in [
                            working_dir.as_str(),
                            "NoNewPrivileges=true",
                            "ProtectSystem=strict",
                            "ReadWritePaths=",
                        ] {
                            if !content.contains(expected) {
                                println!(
                                    "  WARNING: Sandbox profile '{}' is set for task '{}' but generated service is missing '{}'",
                                    profile, task.name, expected
                                );
                                lock_warnings += 1;
                            }
                        }
                    } else {
                        println!(
                            "  WARNING: Task '{}' uses unsupported sandbox_profile '{}'",
                            task.name, profile
                        );
                        lock_warnings += 1;
                    }
                }
            }
        }

        if task.command.contains("bin/hyperf.php") && task.lock_key.is_none() {
            println!(
                "  WARNING: Hyperf task '{}' has no lock_key; set a shared lock key to avoid scan-cache races",
                task.name
            );
            lock_warnings += 1;
        }
        if task.command.contains("bin/hyperf.php") && task.sandbox_profile.is_none() {
            println!(
                "  WARNING: Hyperf task '{}' has no sandbox_profile; set '{}' to restrict filesystem writes",
                task.name,
                unit_gen::STAFF_API_HYPERF_SANDBOX
            );
            lock_warnings += 1;
        }
    }

    if missing_units == 0 && binary_mismatches == 0 && lock_warnings == 0 {
        println!("  All {} task(s) have valid unit files.", tasks.len());
    }

    let orphaned_units = systemctl::find_orphaned_units(&unit_dir, &tasks);
    for name in &orphaned_units {
        println!(
            "  WARNING: Orphaned unit {} does not belong to any task",
            unit_dir.join(name).display()
        );
    }

    if tasks
        .iter()
        .any(|task| task.lock_key.as_deref() == Some("staff-api-boot"))
    {
        let staff_api_unit = std::process::Command::new("systemctl")
            .arg("cat")
            .arg("staff-api.service")
            .output();
        match staff_api_unit {
            Ok(output) if output.status.success() => {
                let content = String::from_utf8_lossy(&output.stdout);
                let lock_path = unit_gen::lock_path("staff-api-boot", &db_path_str)
                    .display()
                    .to_string();
                if !content.contains("ExecStartPre=/usr/bin/flock") || !content.contains(&lock_path)
                {
                    println!(
                        "  WARNING: staff-api.service does not appear to have the staff-api-boot ExecStartPre flock"
                    );
                    lock_warnings += 1;
                }
            }
            _ => {
                println!(
                    "  WARNING: Could not inspect staff-api.service for staff-api-boot companion flock"
                );
                lock_warnings += 1;
            }
        }
    }

    // 4. Check systemctl availability
    println!();
    println!("Checking systemctl...");
    match std::process::Command::new("systemctl")
        .arg("--user")
        .arg("--version")
        .output()
    {
        Ok(output) if output.status.success() => {
            println!("  systemctl: OK");
        }
        _ => {
            println!("  WARNING: systemctl --user not available or not working");
        }
    }

    // 5. Lingering: without it the user manager (and all task timers) stops
    // at logout.
    println!();
    println!("Checking user lingering...");
    let linger_off = match service::linger_enabled() {
        Some(true) => {
            println!("  Linger: enabled");
            false
        }
        Some(false) => {
            println!("  WARNING: Linger is disabled; timers stop when you log out.");
            println!("           Fix: sudo loginctl enable-linger $USER");
            true
        }
        None => {
            println!("  WARNING: Could not query loginctl for linger state");
            false
        }
    };

    // 6. Summary
    println!();
    let mut issues = 0;
    if !orphaned_units.is_empty() {
        issues += 1;
    }
    if linger_off {
        issues += 1;
    }
    if orphaned_count > 0 {
        issues += 1;
    }
    if missing_units > 0 {
        issues += 1;
    }
    if binary_mismatches > 0 {
        issues += 1;
    }
    if lock_warnings > 0 {
        issues += 1;
    }

    if issues == 0 {
        println!("No issues found.");
    } else {
        println!(
            "Found {} issue(s). Run `cron-rs regenerate` to fix unit file problems.",
            issues
        );
    }

    Ok(())
}

/// Regenerate all systemd unit files from the current DB state.
/// Also removes generated units that no longer belong to any task.
pub async fn run_regenerate() -> anyhow::Result<()> {
    let config = Config::load()?;

    println!("=== cron-rs regenerate ===");
    println!();

    // Open DB directly
    let database = db::Database::new(&config.db_path).await?;
    let conn = database.connect().await?;

    let tasks = db::tasks::list(&conn).await?;

    let systemctl = Systemctl::new(&config)?;
    let unit_dir = systemctl.unit_dir.clone();

    // Remove units left behind by renames/deletes before writing new ones.
    match systemctl.remove_orphaned_units(&tasks).await {
        Ok(removed) if removed.is_empty() => {}
        Ok(removed) => {
            for name in removed {
                println!("  Removed orphaned unit: {}", unit_dir.join(name).display());
            }
        }
        Err(e) => eprintln!("  WARNING: failed to remove orphaned units: {e:#}"),
    }

    if tasks.is_empty() {
        println!("No tasks found in database.");
        return Ok(());
    }

    let current_binary = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "cron-rs".to_string());
    let db_path_str = config.db_path.to_string_lossy().to_string();

    println!("Regenerating unit files for {} task(s)...", tasks.len());

    if tasks
        .iter()
        .any(|task| task.lock_key.is_some() || task.sandbox_profile.is_some())
    {
        unit_gen::ensure_lock_dir(&db_path_str)?;
    }

    // Spread every-minute tasks across distinct seconds so they never fire
    // simultaneously.
    let stagger = unit_gen::stagger_assignments(&tasks);

    for task in &tasks {
        let timer_content =
            unit_gen::generate_timer(&task.name, &task.schedule, stagger.get(&task.id).copied());
        let service_content =
            unit_gen::generate_service_for_task(task, &current_binary, &db_path_str);

        let timer_path = unit_dir.join(unit_gen::timer_filename(&task.name));
        let service_path = unit_dir.join(unit_gen::service_filename(&task.name));

        std::fs::write(&timer_path, &timer_content)?;
        std::fs::write(&service_path, &service_content)?;

        println!(
            "  Wrote: {} and {}",
            timer_path.display(),
            service_path.display()
        );
    }

    // Reload systemd daemon
    println!();
    println!("Reloading systemd daemon...");
    let output = std::process::Command::new("systemctl")
        .arg("--user")
        .arg("daemon-reload")
        .output();

    match output {
        Ok(o) if o.status.success() => {
            println!("  daemon-reload: OK");
        }
        Ok(o) => {
            let stderr = String::from_utf8_lossy(&o.stderr);
            eprintln!("  WARNING: daemon-reload failed: {}", stderr.trim());
        }
        Err(e) => {
            eprintln!("  WARNING: Could not run systemctl: {}", e);
        }
    }

    // Make systemd's enablement match the database. This matters after an
    // upgrade: tasks whose names were not unit-safe get a new unit name
    // (the old one was removed above as an orphan), and the new timer must
    // be enabled and started or the task would silently stop firing.
    println!("Syncing timer enablement with the database...");
    let mut sync_failures = 0;
    for task in &tasks {
        let timer = unit_gen::timer_filename(&task.name);
        let action = if task.enabled { "enable" } else { "disable" };
        match std::process::Command::new("systemctl")
            .args(["--user", action, "--now", &timer])
            .output()
        {
            Ok(o) if o.status.success() => {}
            Ok(o) => {
                sync_failures += 1;
                eprintln!(
                    "  WARNING: {action} --now {timer} failed: {}",
                    String::from_utf8_lossy(&o.stderr).trim()
                );
            }
            Err(e) => {
                sync_failures += 1;
                eprintln!("  WARNING: Could not run systemctl: {}", e);
            }
        }
    }
    if sync_failures == 0 {
        println!("  {} timer(s) synced: OK", tasks.len());
    }

    // daemon-reload alone does not make an active timer recompute its next
    // elapse from a rewritten OnCalendar; restart the active cron-rs timers
    // so regenerated schedules (e.g. stagger seconds) take effect now.
    // try-restart leaves disabled/stopped timers alone.
    println!("Restarting active cron-rs timers...");
    let output = std::process::Command::new("systemctl")
        .arg("--user")
        .arg("try-restart")
        .arg("cron-rs-*.timer")
        .output();

    match output {
        Ok(o) if o.status.success() => {
            println!("  try-restart: OK");
        }
        Ok(o) => {
            let stderr = String::from_utf8_lossy(&o.stderr);
            eprintln!("  WARNING: timer restart failed: {}", stderr.trim());
        }
        Err(e) => {
            eprintln!("  WARNING: Could not run systemctl: {}", e);
        }
    }

    println!();
    println!(
        "Regeneration complete. {} unit file(s) written.",
        tasks.len() * 2
    );

    Ok(())
}
