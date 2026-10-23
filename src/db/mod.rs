pub mod helpers;
pub mod hooks;
pub mod output;
pub mod runs;
pub mod settings;
pub mod tasks;

use std::path::Path;
use std::sync::Arc;

use tracing::info;

/// Embedded migration SQL files.
const MIGRATIONS: &[(&str, &str)] = &[
    (
        "001_initial",
        include_str!("../../migrations/001_initial.sql"),
    ),
    (
        "002_task_tags",
        include_str!("../../migrations/002_task_tags.sql"),
    ),
    (
        "003_global_hooks",
        include_str!("../../migrations/003_global_hooks.sql"),
    ),
    (
        "004_settings",
        include_str!("../../migrations/004_settings.sql"),
    ),
    (
        "005_task_lock_key",
        include_str!("../../migrations/005_task_lock_key.sql"),
    ),
    (
        "006_task_sandbox_profile",
        include_str!("../../migrations/006_task_sandbox_profile.sql"),
    ),
    (
        "007_normalize_started_at",
        include_str!("../../migrations/007_normalize_started_at.sql"),
    ),
    (
        "008_job_runs_status_index",
        include_str!("../../migrations/008_job_runs_status_index.sql"),
    ),
    (
        "009_hook_runs_running_status",
        include_str!("../../migrations/009_hook_runs_running_status.sql"),
    ),
    (
        "010_run_output_chunks",
        include_str!("../../migrations/010_run_output_chunks.sql"),
    ),
    (
        "011_job_runs_keyset_indexes",
        include_str!("../../migrations/011_job_runs_keyset_indexes.sql"),
    ),
];

/// Run a PRAGMA (which may return a row) and discard its result.
async fn pragma(conn: &libsql::Connection, sql: &str) -> anyhow::Result<()> {
    let mut rows = conn.query(sql, ()).await?;
    while rows.next().await?.is_some() {}
    Ok(())
}

struct DatabaseInner {
    db: libsql::Database,
    /// A connection held open for the lifetime of the process once
    /// migrations have run. SQLite checkpoints the whole WAL under an
    /// exclusive lock when the *last* connection closes; with per-request
    /// connections that happened at random moments and, after a large write
    /// burst (upgrade conversion), blocked every reader for over a minute.
    /// Keeping one connection open leaves checkpointing to the non-blocking
    /// passive auto-checkpoint.
    keepalive: std::sync::OnceLock<libsql::Connection>,
}

#[derive(Clone)]
pub struct Database {
    inner: Arc<DatabaseInner>,
}

impl Database {
    /// Create a new Database instance from a file path.
    /// Creates parent directories if they don't exist.
    pub async fn new(path: &Path) -> anyhow::Result<Self> {
        // Create parent directories if needed
        if let Some(parent) = path.parent() {
            if !parent.exists() {
                std::fs::create_dir_all(parent)?;
            }
        }

        let path_str = path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("Invalid database path"))?;
        // Run output and commands can hold secrets: keep the DB (and the
        // -wal/-shm files SQLite creates with the same mode) owner-only.
        if path_str != ":memory:" {
            if let Err(e) = crate::fsutil::ensure_private_file(path) {
                tracing::warn!("could not restrict {} to 0600: {}", path.display(), e);
            }
        }
        let db = libsql::Builder::new_local(path_str).build().await?;
        Ok(Database {
            inner: Arc::new(DatabaseInner {
                db,
                keepalive: std::sync::OnceLock::new(),
            }),
        })
    }

    /// Get a connection to the database.
    /// Enables WAL mode, sets busy_timeout=5000ms and turns on foreign key
    /// enforcement (SQLite defaults it to off per connection, which silently
    /// disabled every `ON DELETE CASCADE` in the schema).
    pub async fn connect(&self) -> anyhow::Result<libsql::Connection> {
        let conn = self.inner.db.connect()?;
        // Use query for PRAGMAs that return rows (libsql execute() errors on statements
        // that return rows). Consume result rows to complete each statement.
        // busy_timeout first: `journal_mode=WAL` needs a lock, and without a
        // timeout it fails immediately with "database is locked" when another
        // connection (e.g. a sibling background task at startup) is writing.
        pragma(&conn, "PRAGMA busy_timeout=5000").await?;
        pragma(&conn, "PRAGMA journal_mode=WAL").await?;
        pragma(&conn, "PRAGMA foreign_keys=ON").await?;
        // Truncate the -wal file back to 64 MiB whenever it is reset, so a
        // one-off burst (migration, legacy conversion) does not leave a
        // multi-GB file behind.
        pragma(&conn, "PRAGMA journal_size_limit=67108864").await?;
        Ok(conn)
    }

    /// Run all pending migrations.
    /// Creates the _migrations tracking table if it doesn't exist, then
    /// applies any migrations that haven't been run yet.
    pub async fn run_migrations(&self) -> anyhow::Result<()> {
        let conn = self.connect().await?;

        // A brand-new database gets incremental auto-vacuum so the pruner can
        // hand freed pages (deleted run output) back to the filesystem. This
        // must be set before the first table is created; existing databases
        // keep their mode and simply reuse freed pages.
        let mut rows = conn.query("SELECT COUNT(*) FROM sqlite_master", ()).await?;
        let table_count = match rows.next().await? {
            Some(row) => row.get::<i64>(0)?,
            None => 0,
        };
        drop(rows);
        if table_count == 0 {
            pragma(&conn, "PRAGMA auto_vacuum=INCREMENTAL").await?;
        }

        // Ensure the _migrations table exists
        conn.execute(
            "CREATE TABLE IF NOT EXISTS _migrations (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL UNIQUE,
                applied_at TEXT NOT NULL DEFAULT (datetime('now'))
            )",
            (),
        )
        .await?;

        let mut applied_any = false;
        for (name, sql) in MIGRATIONS {
            // Check if this migration has already been applied
            let mut rows = conn
                .query("SELECT COUNT(*) FROM _migrations WHERE name = ?1", [*name])
                .await?;

            let already_applied = if let Some(row) = rows.next().await? {
                row.get::<i64>(0)? > 0
            } else {
                false
            };
            drop(rows);

            if already_applied {
                info!("Migration '{}' already applied, skipping", name);
                continue;
            }

            info!("Applying migration '{}'...", name);
            // Table rebuilds need foreign keys off (the PRAGMA is a no-op
            // inside a transaction, so toggle it around the transaction), and
            // each migration plus its _migrations row commits atomically so a
            // failure halfway can never leave a half-applied schema behind.
            pragma(&conn, "PRAGMA foreign_keys=OFF").await?;
            let result = apply_migration(&conn, name, sql).await;
            pragma(&conn, "PRAGMA foreign_keys=ON").await?;
            result?;
            applied_any = true;

            info!("Migration '{}' applied successfully", name);
        }

        // A table-rebuilding migration on a large database leaves a WAL as
        // big as the table. Fold it back now, before the daemon serves
        // requests; otherwise the checkpoint happens whenever the last
        // connection closes and blocks readers ("database is locked") for as
        // long as it takes to copy gigabytes.
        if applied_any {
            pragma(&conn, "PRAGMA wal_checkpoint(TRUNCATE)").await?;
        }

        if self.inner.keepalive.get().is_none() {
            let keep = self.connect().await?;
            // A read puts the connection into WAL mode (shared lock held).
            pragma(&keep, "SELECT 1 FROM sqlite_master LIMIT 1").await?;
            let _ = self.inner.keepalive.set(keep);
        }

        Ok(())
    }
}

async fn apply_migration(conn: &libsql::Connection, name: &str, sql: &str) -> anyhow::Result<()> {
    conn.execute("BEGIN IMMEDIATE", ()).await?;
    let result: anyhow::Result<()> = async {
        conn.execute_batch(sql).await?;
        conn.execute("INSERT INTO _migrations (name) VALUES (?1)", [name])
            .await?;
        // Refuse to commit a migration that leaves dangling references.
        // Only enforced from 009 on: earlier migrations ran on databases
        // where foreign keys were never enforced and may hold orphans that
        // 009 cleans up.
        if name < "009" {
            return Ok(());
        }
        let mut rows = conn.query("PRAGMA foreign_key_check", ()).await?;
        if let Some(row) = rows.next().await? {
            let table = row.get::<String>(0).unwrap_or_default();
            anyhow::bail!("migration {name} left foreign key violations in {table}");
        }
        Ok(())
    }
    .await;
    match result {
        Ok(()) => {
            conn.execute("COMMIT", ()).await?;
            Ok(())
        }
        Err(e) => {
            let _ = conn.execute("ROLLBACK", ()).await;
            Err(e.context(format!("migration {name} failed and was rolled back")))
        }
    }
}
