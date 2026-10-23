use std::sync::Arc;
use std::time::Duration;

use tracing::{info, warn};

use crate::db::{self, Database};

const PRUNE_INTERVAL: Duration = Duration::from_secs(86_400);

/// Spawn a background task that prunes old job_runs once on startup
/// and then daily, re-reading retention_days from the settings table
/// each tick so changes take effect without a daemon restart.
pub fn spawn(db: Arc<Database>) {
    tokio::spawn(async move { run(db).await });
}

/// Runs converted per batch by [`spawn_legacy_output_conversion`].
const LEGACY_BATCH: i64 = 50;

/// Background, incremental conversion of pre-0.1.6 inline run output into
/// `run_output` chunks (see [`db::output::convert_legacy_batch`]). Done in
/// small batches after startup instead of inside migration 010 so upgrading a
/// large database does not block the daemon for minutes; reads work the whole
/// time because unconverted runs are served from the legacy columns.
pub fn spawn_legacy_output_conversion(db: Arc<Database>) {
    tokio::spawn(async move {
        let mut total = 0usize;
        let mut failures = 0u32;
        // One connection for the whole conversion (reconnected only after an
        // error): closing the last connection to a WAL database checkpoints
        // it under an exclusive lock.
        let mut conn: Option<libsql::Connection> = None;
        loop {
            if conn.is_none() {
                conn = db.connect().await.map_err(|e| warn!("{e:#}")).ok();
            }
            let step = match &conn {
                Some(c) => db::output::convert_legacy_batch(c, LEGACY_BATCH)
                    .await
                    .map_err(anyhow::Error::from),
                None => Err(anyhow::anyhow!("cannot connect")),
            };
            if step.is_err() {
                conn = None;
            }
            match step {
                Ok(0) => break,
                Ok(n) => {
                    total += n;
                    failures = 0;
                }
                // Transient (e.g. "database is locked" under heavy writes):
                // back off and retry a few times before giving up until the
                // next daemon start.
                Err(e) if failures < 5 => {
                    failures += 1;
                    warn!("legacy output conversion: {:#}; retrying", e);
                    tokio::time::sleep(Duration::from_secs(5 * failures as u64)).await;
                    continue;
                }
                Err(e) => {
                    warn!("legacy output conversion stopped: {:#}", e);
                    break;
                }
            }
            // Leave room for API and runner writes between batches.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if total > 0 {
            info!("converted {} pre-0.1.6 run(s) to chunked output", total);
        }
    });
}

async fn run(db: Arc<Database>) {
    let mut interval = tokio::time::interval(PRUNE_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        interval.tick().await;
        prune_once(&db).await;
    }
}

async fn prune_once(db: &Database) {
    let conn = match db.connect().await {
        Ok(c) => c,
        Err(e) => {
            warn!("pruner: db connect failed: {e}");
            return;
        }
    };

    let days = match db::settings::get_retention_days(&conn).await {
        Ok(d) => d,
        Err(e) => {
            warn!("pruner: failed to read retention_days: {e}");
            return;
        }
    };

    match db::runs::prune_runs_older_than(&conn, days).await {
        Ok(0) => {}
        Ok(n) => info!("pruner: deleted {n} job_run(s) older than {days} day(s)"),
        Err(e) => warn!("pruner: prune failed: {e}"),
    }
}
