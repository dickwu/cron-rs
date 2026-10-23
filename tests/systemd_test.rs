use cron_rs::models::task::ConcurrencyPolicy;
use cron_rs::models::Task;
use cron_rs::systemd::unit_gen;

fn make_test_task(name: &str, schedule: &str) -> Task {
    Task {
        id: "abc-123-def-456".to_string(),
        name: name.to_string(),
        command: "echo hello".to_string(),
        schedule: schedule.to_string(),
        tags: Vec::new(),
        description: "test task".to_string(),
        enabled: true,
        max_retries: 0,
        retry_delay_secs: 5,
        timeout_secs: None,
        concurrency_policy: ConcurrencyPolicy::Skip,
        lock_key: None,
        sandbox_profile: None,
        created_at: "2024-01-01 00:00:00".to_string(),
        updated_at: "2024-01-01 00:00:00".to_string(),
    }
}

// T15: Timer file generated with correct OnCalendar
#[test]
fn t15_timer_has_correct_on_calendar() {
    let task = make_test_task("backup", "*-*-* 02:00:00");
    let content = unit_gen::generate_timer(&task.name, &task.schedule, None);

    assert!(
        content.contains("OnCalendar=*-*-* 02:00:00"),
        "Timer should contain OnCalendar with the task schedule. Got:\n{}",
        content
    );
    assert!(
        content.contains("[Timer]"),
        "Timer should contain [Timer] section"
    );
    assert!(
        content.contains("Persistent=true"),
        "Timer should have Persistent=true"
    );
    assert!(
        content.contains("[Install]"),
        "Timer should contain [Install] section"
    );
    assert!(
        content.contains("WantedBy=timers.target"),
        "Timer should be wanted by timers.target"
    );
}

// Test with various schedule expressions
#[test]
fn timer_with_minutely_schedule() {
    let content = unit_gen::generate_timer("minutely-task", "*-*-* *:*:00", None);
    assert!(content.contains("OnCalendar=*-*-* *:*:00"));
}

#[test]
fn timer_with_minutely_schedule_staggered() {
    let content = unit_gen::generate_timer("minutely-task", "*-*-* *:*:00", Some(41));
    assert!(content.contains("OnCalendar=*-*-* *:*:41"));
    assert!(content.contains("AccuracySec=1s"));
}

#[test]
fn timer_with_daily_schedule() {
    let content = unit_gen::generate_timer("daily-task", "*-*-* 00:00:00", None);
    assert!(content.contains("OnCalendar=*-*-* 00:00:00"));
}

// T16: Service file has TimeoutStartSec=infinity
#[test]
fn t16_service_has_timeout_start_sec_infinity() {
    let task = make_test_task("long-task", "*-*-* *:00:00");
    let content =
        unit_gen::generate_service_for_task(&task, "/usr/bin/cron-rs", "/home/user/cron-rs.db");

    assert!(
        content.contains("TimeoutStartSec=infinity"),
        "Service should have TimeoutStartSec=infinity. Got:\n{}",
        content
    );
}

// T17: Service file has correct binary path + task args
#[test]
fn t17_service_has_correct_exec_start() {
    let content = unit_gen::generate_service_with_options(
        "my-task",
        "abc-123",
        "/usr/local/bin/cron-rs",
        "/home/user/cron-rs.db",
        None,
        None,
    );

    assert!(
        content.contains("ExecStart=/usr/local/bin/cron-rs run --task-id abc-123 --task-name my-task --db-path /home/user/cron-rs.db"),
        "Service ExecStart should have correct binary path and args. Got:\n{}",
        content
    );

    assert!(
        content.contains("Type=oneshot"),
        "Service should be Type=oneshot"
    );

    assert!(
        content.contains("Environment=CRON_RS_DB=/home/user/cron-rs.db"),
        "Service should set CRON_RS_DB environment variable"
    );
}

// T18: Unit file names sanitized (special chars) and collision-free
#[test]
fn t18_unit_names_sanitized() {
    // Already clean names keep the historical form.
    assert_eq!(unit_gen::unit_name("clean-name"), "cron-rs-clean-name");
    assert_eq!(unit_gen::unit_name("task_name"), "cron-rs-task_name");

    // Unsafe names are sanitized and suffixed with a hash of the original.
    let spaced = unit_gen::unit_name("my task");
    assert!(spaced.starts_with("cron-rs-my-task-"), "{spaced}");
    assert_eq!(spaced.len(), "cron-rs-my-task-".len() + 8);
    let complex = unit_gen::unit_name("my task (v2) @daily!");
    assert!(
        complex.starts_with("cron-rs-my-task--v2---daily-"),
        "{complex}"
    );

    // Leading/trailing dashes no longer collapse onto another task's unit.
    assert_ne!(unit_gen::unit_name("--task--"), unit_gen::unit_name("task"));
}

#[test]
fn unit_names_do_not_collide() {
    let names = ["a b", "a.b", "a-b", "a_b", "a/b", "a  b"];
    let mut units: Vec<String> = names.iter().map(|n| unit_gen::unit_name(n)).collect();
    units.sort();
    units.dedup();
    assert_eq!(units.len(), names.len(), "{units:?}");
}

#[test]
fn all_symbol_names_get_a_real_unit_name() {
    let unit = unit_gen::unit_name("!!!");
    assert_ne!(unit, "cron-rs-");
    assert!(unit.len() > "cron-rs-".len());
    assert_ne!(unit_gen::unit_name("!!!"), unit_gen::unit_name("???"));
}

#[test]
fn task_name_validation() {
    assert!(unit_gen::validate_task_name("backup").is_ok());
    assert!(unit_gen::validate_task_name("my task").is_ok());
    assert!(unit_gen::validate_task_name("").is_err());
    assert!(unit_gen::validate_task_name("   ").is_err());
    assert!(unit_gen::validate_task_name(" padded").is_err());
    assert!(unit_gen::validate_task_name("line\nbreak").is_err());
    assert!(unit_gen::validate_task_name(&"x".repeat(129)).is_err());
    assert!(unit_gen::validate_task_name("daemon").is_err());
}

#[test]
fn service_quotes_unsafe_task_names() {
    let content = unit_gen::generate_service_with_options(
        "nightly backup 100% $HOME",
        "abc-123",
        "/usr/bin/cron-rs",
        "/home/user/my dbs/cron-rs.db",
        None,
        None,
    );
    assert!(
        content.contains(
            "ExecStart=/usr/bin/cron-rs run --task-id abc-123 --task-name \"nightly backup 100%% $$HOME\" --db-path \"/home/user/my dbs/cron-rs.db\""
        ),
        "{content}"
    );
    assert!(content.contains("Environment=\"CRON_RS_DB=/home/user/my dbs/cron-rs.db\""));
    assert!(content.contains("Description=cron-rs task: nightly backup 100%% $HOME"));
}

#[test]
fn newlines_cannot_inject_directives() {
    let name = "evil\nExecStartPre=/bin/rm -rf /";
    let service = unit_gen::generate_service_with_options(
        name,
        "abc-123",
        "/usr/bin/cron-rs",
        "/tmp/cron-rs.db",
        None,
        None,
    );
    let timer = unit_gen::generate_timer(name, "daily", None);
    for content in [service, timer] {
        assert!(
            !content.lines().any(|l| l.starts_with("ExecStartPre=")),
            "{content}"
        );
    }
}

// Timer description includes task name
#[test]
fn timer_description_includes_task_name() {
    let content = unit_gen::generate_timer("my-backup", "*-*-* 02:00:00", None);
    assert!(content.contains("Description=cron-rs timer: my-backup"));
}

// Service description includes task name
#[test]
fn service_description_includes_task_name() {
    let content = unit_gen::generate_service_with_options(
        "my-backup",
        "id-123",
        "/usr/bin/cron-rs",
        "/home/user/db.sqlite",
        None,
        None,
    );
    assert!(content.contains("Description=cron-rs task: my-backup"));
}

#[test]
fn daemon_service_runs_daemon_with_bind_args() {
    let content = unit_gen::generate_daemon_service(
        "/usr/local/bin/cron-rs",
        "0.0.0.0",
        9746,
        "/home/user/cron-rs",
        "/home/user/cron-rs/cron-rs.db",
    );

    assert!(content.contains("Description=cron-rs daemon"));
    assert!(content.contains("ExecStart=/usr/local/bin/cron-rs daemon --host 0.0.0.0 --port 9746"));
    assert!(content.contains("Environment=CRON_RS_CONFIG_DIR=/home/user/cron-rs"));
    assert!(content.contains("Environment=CRON_RS_DB=/home/user/cron-rs/cron-rs.db"));
    assert!(content.contains("Restart=on-failure"));
    assert!(content.contains("WantedBy=default.target"));
}

// Systemctl::validate_calendar must agree with `systemd-analyze calendar`,
// the authority on what OnCalendar= will accept.
#[tokio::test]
async fn validate_calendar_matches_systemd_analyze() {
    use cron_rs::systemd::{Systemctl, SystemdManager};

    // Skip on hosts without systemd (the real impl fails open there).
    let available = std::process::Command::new("systemd-analyze")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !available {
        eprintln!("systemd-analyze not available; skipping");
        return;
    }

    let ctl = Systemctl {
        unit_dir: std::env::temp_dir(),
        binary_path: std::path::PathBuf::from("/usr/bin/true"),
        db_path: String::new(),
    };

    ctl.validate_calendar("*-*-* *:0/2:00")
        .await
        .expect("every-2-minutes spec with '0/2' base must be accepted");

    let err = ctl
        .validate_calendar("*-*-* *:*/2:00")
        .await
        .expect_err("'*/2' (step with '*' base) is rejected by systemd and must fail validation");
    assert!(
        format!("{err:#}").to_lowercase().contains("calendar"),
        "error should carry the systemd-analyze diagnostic, got: {err:#}"
    );
}
