//! Chunked run output storage (`run_output` table, migration 010).
//!
//! The runner appends only new bytes as `(seq, stream, offsets, data)` rows;
//! readers fetch byte ranges with `substr()` so neither side ever loads or
//! rewrites a whole log. Runs created before 0.1.6 still hold their output in
//! the legacy `job_runs.stdout/stderr` columns and are read from there lazily
//! until the daemon's background [`convert_legacy_batch`] pass chunks them.

use libsql::Connection;
use serde::{Deserialize, Serialize};

use crate::db::helpers::{now_timestamp, DbError};

/// Default per-stream cap on stored output (4 MiB). Override with
/// `CRON_RS_MAX_OUTPUT_BYTES`.
pub const DEFAULT_MAX_OUTPUT_BYTES: u64 = 4 * 1024 * 1024;
/// Smallest accepted cap, so head + tail always hold something useful.
pub const MIN_MAX_OUTPUT_BYTES: u64 = 4 * 1024;
/// Largest single `run_output` row. Bounds how far a retained region can
/// overshoot the cap (chunks are kept or dropped whole).
pub const MAX_CHUNK_BYTES: usize = 256 * 1024;
/// Default and maximum page size for [`read_log`].
pub const DEFAULT_LOG_LIMIT: i64 = 64 * 1024;
pub const MAX_LOG_LIMIT: i64 = 1024 * 1024;

/// Per-stream output cap from `CRON_RS_MAX_OUTPUT_BYTES` (plain bytes, or with
/// a `K`/`M`/`G` suffix). Invalid values fall back to the default.
pub fn max_output_bytes() -> u64 {
    std::env::var("CRON_RS_MAX_OUTPUT_BYTES")
        .ok()
        .and_then(|v| parse_byte_size(&v))
        .map(|v| v.max(MIN_MAX_OUTPUT_BYTES))
        .unwrap_or(DEFAULT_MAX_OUTPUT_BYTES)
}

/// Parse `1048576`, `512K`, `4M`, `1G` (case-insensitive, optional `B`/`iB`).
pub fn parse_byte_size(s: &str) -> Option<u64> {
    let s = s.trim().to_ascii_uppercase();
    let s = s
        .strip_suffix("IB")
        .or_else(|| s.strip_suffix('B'))
        .unwrap_or(&s);
    let (num, mult) = match s.chars().last()? {
        'K' => (&s[..s.len() - 1], 1024u64),
        'M' => (&s[..s.len() - 1], 1024 * 1024),
        'G' => (&s[..s.len() - 1], 1024 * 1024 * 1024),
        _ => (s, 1),
    };
    num.trim().parse::<u64>().ok()?.checked_mul(mult)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

impl OutputStream {
    pub fn as_str(self) -> &'static str {
        match self {
            OutputStream::Stdout => "stdout",
            OutputStream::Stderr => "stderr",
        }
    }

    fn idx(self) -> usize {
        match self {
            OutputStream::Stdout => 0,
            OutputStream::Stderr => 1,
        }
    }
}

/// Which stream a log read targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum LogStream {
    Stdout,
    Stderr,
    /// stdout and stderr interleaved in write order (chunk `seq`).
    #[default]
    Combined,
}

/// Appends output chunks for one run. One writer per run (the `cron-rs run`
/// process); offsets are tracked in memory so appends never read back.
pub struct OutputWriter {
    run_id: String,
    seq: i64,
    offsets: [i64; 2],
    combined: i64,
    truncated: bool,
    max_bytes: i64,
}

impl OutputWriter {
    pub fn new(run_id: &str, max_bytes: u64) -> Self {
        OutputWriter {
            run_id: run_id.to_string(),
            seq: 0,
            offsets: [0, 0],
            combined: 0,
            truncated: false,
            max_bytes: max_bytes.max(MIN_MAX_OUTPUT_BYTES) as i64,
        }
    }

    pub fn bytes(&self, stream: OutputStream) -> i64 {
        self.offsets[stream.idx()]
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }

    /// Persist `chunks` (in write order) in one transaction: insert rows,
    /// bump the byte counters on `job_runs`, and enforce the head+tail cap.
    /// Adjacent same-stream pieces are coalesced up to [`MAX_CHUNK_BYTES`].
    pub async fn append(
        &mut self,
        conn: &Connection,
        chunks: &[(OutputStream, Vec<u8>)],
    ) -> Result<(), DbError> {
        let rows = coalesce(chunks);
        if rows.is_empty() {
            return Ok(());
        }
        let ts = now_timestamp();
        let tx = conn.transaction().await?;
        let mut touched = [false, false];
        for (stream, data) in rows {
            let i = stream.idx();
            let len = data.len() as i64;
            self.seq += 1;
            tx.execute(
                "INSERT INTO run_output (run_id, seq, stream, start_offset, end_offset, cstart, cend, ts, data)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                libsql::params![
                    self.run_id.clone(),
                    self.seq,
                    stream.as_str(),
                    self.offsets[i],
                    self.offsets[i] + len,
                    self.combined,
                    self.combined + len,
                    ts.clone(),
                    data
                ],
            )
            .await?;
            self.offsets[i] += len;
            self.combined += len;
            touched[i] = true;
        }

        // Head + tail cap: keep the first quarter and the last three quarters
        // of the budget, drop whole chunks in between.
        let head = self.max_bytes / 4;
        let tail = self.max_bytes - head;
        for stream in [OutputStream::Stdout, OutputStream::Stderr] {
            let total = self.offsets[stream.idx()];
            if !touched[stream.idx()] || total <= self.max_bytes {
                continue;
            }
            let dropped = tx
                .execute(
                    "DELETE FROM run_output
                     WHERE run_id = ?1 AND stream = ?2 AND start_offset >= ?3 AND end_offset <= ?4",
                    libsql::params![self.run_id.clone(), stream.as_str(), head, total - tail],
                )
                .await?;
            if dropped > 0 {
                self.truncated = true;
            }
        }

        tx.execute(
            "UPDATE job_runs SET stdout_bytes = ?2, stderr_bytes = ?3, output_truncated = ?4
             WHERE id = ?1",
            libsql::params![
                self.run_id.clone(),
                self.offsets[0],
                self.offsets[1],
                self.truncated as i64
            ],
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

fn coalesce(chunks: &[(OutputStream, Vec<u8>)]) -> Vec<(OutputStream, Vec<u8>)> {
    let mut out: Vec<(OutputStream, Vec<u8>)> = Vec::new();
    for (stream, data) in chunks {
        let mut rest: &[u8] = data;
        while !rest.is_empty() {
            match out.last_mut() {
                Some((s, buf)) if *s == *stream && buf.len() < MAX_CHUNK_BYTES => {
                    let take = (MAX_CHUNK_BYTES - buf.len()).min(rest.len());
                    buf.extend_from_slice(&rest[..take]);
                    rest = &rest[take..];
                }
                _ => {
                    let take = MAX_CHUNK_BYTES.min(rest.len());
                    out.push((*stream, rest[..take].to_vec()));
                    rest = &rest[take..];
                }
            }
        }
    }
    out
}

/// One page of a run's log, as returned by `GET /api/v1/runs/{id}/log`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LogSlice {
    /// UTF-8 text (lossy). Never splits a multi-byte character.
    pub data: String,
    /// Byte offset of the first byte of `data`. Can be greater than the
    /// requested offset when the requested range was dropped by the cap.
    pub offset: i64,
    /// Offset to request next to continue reading.
    pub next_offset: i64,
    /// Total bytes the run wrote to this stream (including dropped bytes).
    pub total_bytes: i64,
    /// True when the run's output for this stream was cut by the output cap.
    pub truncated: bool,
    /// True when the run has finished and `next_offset` reached the end.
    pub complete: bool,
}

struct RunOutputMeta {
    finished: bool,
    stdout_bytes: i64,
    stderr_bytes: i64,
    truncated: bool,
    chunked: bool,
}

async fn load_meta(conn: &Connection, run_id: &str) -> Result<RunOutputMeta, DbError> {
    let mut rows = conn
        .query(
            "SELECT status, stdout_bytes, stderr_bytes, output_truncated, output_chunked
             FROM job_runs WHERE id = ?1",
            [run_id],
        )
        .await?;
    let row = rows.next().await?.ok_or(DbError::NotFound)?;
    let status = row.get::<String>(0)?;
    Ok(RunOutputMeta {
        finished: !matches!(status.as_str(), "running" | "retrying"),
        stdout_bytes: row.get::<i64>(1)?,
        stderr_bytes: row.get::<i64>(2)?,
        truncated: row.get::<i64>(3)? != 0,
        chunked: row.get::<i64>(4)? != 0,
    })
}

/// Read a byte range of a run's output.
///
/// * `offset` — first byte wanted (default 0).
/// * `limit` — max bytes (clamped to `1..=MAX_LOG_LIMIT`).
/// * `tail` — when set, overrides `offset`: return the last
///   `min(tail, limit)` bytes.
pub async fn read_log(
    conn: &Connection,
    run_id: &str,
    stream: LogStream,
    offset: Option<i64>,
    limit: Option<i64>,
    tail: Option<i64>,
) -> Result<LogSlice, DbError> {
    let meta = load_meta(conn, run_id).await?;
    let total = match stream {
        LogStream::Stdout => meta.stdout_bytes,
        LogStream::Stderr => meta.stderr_bytes,
        LogStream::Combined => meta.stdout_bytes + meta.stderr_bytes,
    };
    let limit = limit.unwrap_or(DEFAULT_LOG_LIMIT).clamp(1, MAX_LOG_LIMIT);
    let start = match tail {
        Some(t) => total - t.clamp(0, limit),
        None => offset.unwrap_or(0),
    }
    .clamp(0, total);

    let (first, bytes) = if meta.chunked {
        read_chunks(conn, run_id, stream, start, limit).await?
    } else {
        read_legacy(conn, run_id, stream, start, limit).await?
    };

    // Avoid splitting UTF-8 sequences at either edge of the page.
    let mut lo = 0usize;
    if first > 0 {
        while lo < bytes.len().min(3) && (bytes[lo] & 0xC0) == 0x80 {
            lo += 1;
        }
    }
    let mut hi = bytes.len();
    let at_end = first + bytes.len() as i64 >= total;
    if !at_end {
        let cut = incomplete_utf8_suffix(&bytes[lo..]);
        if cut < hi - lo {
            hi -= cut;
        }
    }
    let page = &bytes[lo..hi];
    let data_offset = first + lo as i64;
    let next_offset = data_offset + page.len() as i64;
    Ok(LogSlice {
        data: String::from_utf8_lossy(page).into_owned(),
        offset: data_offset,
        next_offset,
        total_bytes: total,
        truncated: meta.truncated,
        complete: meta.finished && next_offset >= total,
    })
}

/// Length of an incomplete UTF-8 sequence at the end of `b` (0 if complete).
fn incomplete_utf8_suffix(b: &[u8]) -> usize {
    for back in 1..=b.len().min(4) {
        let c = b[b.len() - back];
        if (c & 0xC0) == 0x80 {
            continue; // continuation byte, keep looking for the lead
        }
        let need = if c & 0x80 == 0 {
            1
        } else if c & 0xE0 == 0xC0 {
            2
        } else if c & 0xF0 == 0xE0 {
            3
        } else if c & 0xF8 == 0xF0 {
            4
        } else {
            1 // invalid lead; let lossy decoding handle it
        };
        return if need > back { back } else { 0 };
    }
    0
}

/// Returns `(offset_of_first_byte, bytes)`; skips over gaps left by the cap.
async fn read_chunks(
    conn: &Connection,
    run_id: &str,
    stream: LogStream,
    start: i64,
    limit: i64,
) -> Result<(i64, Vec<u8>), DbError> {
    let (s_col, e_col, filter) = match stream {
        LogStream::Stdout => ("start_offset", "end_offset", " AND stream = 'stdout'"),
        LogStream::Stderr => ("start_offset", "end_offset", " AND stream = 'stderr'"),
        LogStream::Combined => ("cstart", "cend", ""),
    };

    // If `start` falls in a dropped region, jump to the next retained chunk.
    let sql = format!(
        "SELECT {s_col} FROM run_output WHERE run_id = ?1{filter} AND {e_col} > ?2
         ORDER BY {e_col} LIMIT 1"
    );
    let mut rows = conn.query(&sql, libsql::params![run_id, start]).await?;
    let first_start = match rows.next().await? {
        Some(row) => row.get::<i64>(0)?,
        None => return Ok((start, Vec::new())),
    };
    drop(rows);
    let begin = start.max(first_start);
    let end = begin + limit;

    // Fetch only the overlapping slice of each chunk.
    let sql = format!(
        "SELECT MAX({s_col}, ?2), substr(data, MAX(?2 - {s_col}, 0) + 1, MIN({e_col}, ?3) - MAX({s_col}, ?2))
         FROM run_output WHERE run_id = ?1{filter} AND {e_col} > ?2 AND {s_col} < ?3
         ORDER BY {e_col}"
    );
    let mut rows = conn
        .query(&sql, libsql::params![run_id, begin, end])
        .await?;
    let mut out = Vec::new();
    let mut pos = begin;
    while let Some(row) = rows.next().await? {
        let piece_start = row.get::<i64>(0)?;
        if piece_start != pos {
            break; // gap inside the window: stop; the next read skips it
        }
        let piece = row.get::<Vec<u8>>(1)?;
        pos += piece.len() as i64;
        out.extend_from_slice(&piece);
    }
    Ok((begin, out))
}

/// Convert up to `batch` finished pre-0.1.6 runs from the legacy inline
/// `job_runs.stdout/stderr` columns into `run_output` chunks, one transaction
/// per run. Returns how many runs were converted (0 = nothing left).
///
/// Why: SQLite stores those (up to 1 MiB) values inline, so every summary
/// column that comes after them (`status`, `stdout_bytes`, …) costs a walk of
/// the overflow-page chain. Until converted, list queries over old runs stay
/// O(output size). Running/retrying runs are skipped: an older runner may
/// still be writing their legacy columns. "combined" is stdout followed by
/// stderr, matching [`read_legacy`].
pub async fn convert_legacy_batch(conn: &Connection, batch: i64) -> Result<usize, DbError> {
    let mut rows = conn
        .query(
            "SELECT id FROM job_runs
             WHERE output_chunked = 0 AND status NOT IN ('running', 'retrying')
             LIMIT ?1",
            [batch.max(1)],
        )
        .await?;
    let mut ids = Vec::new();
    while let Some(row) = rows.next().await? {
        ids.push(row.get::<String>(0)?);
    }
    drop(rows);

    for id in &ids {
        let tx = conn.transaction().await?;
        let mut rows = tx
            .query(
                "SELECT CAST(stdout AS BLOB), CAST(stderr AS BLOB), started_at FROM job_runs
                 WHERE id = ?1 AND output_chunked = 0 AND status NOT IN ('running', 'retrying')",
                [id.as_str()],
            )
            .await?;
        let Some(row) = rows.next().await? else {
            continue; // pruned or started meanwhile; tx rolls back on drop
        };
        let stdout = row.get::<Option<Vec<u8>>>(0)?.unwrap_or_default();
        let stderr = row.get::<Option<Vec<u8>>>(1)?.unwrap_or_default();
        let ts = row.get::<String>(2)?;
        drop(rows);

        let mut seq = 0i64;
        let mut combined = 0i64;
        for (stream, data) in [
            (OutputStream::Stdout, &stdout),
            (OutputStream::Stderr, &stderr),
        ] {
            let mut offset = 0i64;
            for piece in data.chunks(MAX_CHUNK_BYTES) {
                let len = piece.len() as i64;
                tx.execute(
                    "INSERT INTO run_output (run_id, seq, stream, start_offset, end_offset, cstart, cend, ts, data)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    libsql::params![
                        id.as_str(),
                        seq,
                        stream.as_str(),
                        offset,
                        offset + len,
                        combined,
                        combined + len,
                        ts.as_str(),
                        piece.to_vec()
                    ],
                )
                .await?;
                seq += 1;
                offset += len;
                combined += len;
            }
        }
        tx.execute(
            "UPDATE job_runs SET stdout = '', stderr = '', output_chunked = 1,
                 stdout_bytes = ?2, stderr_bytes = ?3
             WHERE id = ?1",
            libsql::params![id.as_str(), stdout.len() as i64, stderr.len() as i64],
        )
        .await?;
        tx.commit().await?;
    }
    Ok(ids.len())
}

/// Pre-0.1.6 runs: output lives in job_runs.stdout/stderr (each already capped
/// at 1 MiB by the old runner). "combined" is stdout followed by stderr since
/// the interleaving was never recorded.
async fn read_legacy(
    conn: &Connection,
    run_id: &str,
    stream: LogStream,
    start: i64,
    limit: i64,
) -> Result<(i64, Vec<u8>), DbError> {
    let mut rows = conn
        .query(
            "SELECT CAST(stdout AS BLOB), CAST(stderr AS BLOB) FROM job_runs WHERE id = ?1",
            [run_id],
        )
        .await?;
    let row = rows.next().await?.ok_or(DbError::NotFound)?;
    let stdout = row.get::<Vec<u8>>(0)?;
    let stderr = row.get::<Vec<u8>>(1)?;
    let all = match stream {
        LogStream::Stdout => stdout,
        LogStream::Stderr => stderr,
        LogStream::Combined => {
            let mut v = stdout;
            v.extend_from_slice(&stderr);
            v
        }
    };
    let s = (start.max(0) as usize).min(all.len());
    let e = (s + limit as usize).min(all.len());
    Ok((s as i64, all[s..e].to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_byte_sizes() {
        assert_eq!(parse_byte_size("1024"), Some(1024));
        assert_eq!(parse_byte_size("4M"), Some(4 * 1024 * 1024));
        assert_eq!(parse_byte_size("512kb"), Some(512 * 1024));
        assert_eq!(parse_byte_size("1GiB"), Some(1024 * 1024 * 1024));
        assert_eq!(parse_byte_size("x"), None);
        assert_eq!(parse_byte_size(""), None);
    }

    #[test]
    fn coalesces_same_stream_and_splits_large() {
        let big = vec![b'a'; MAX_CHUNK_BYTES + 10];
        let rows = coalesce(&[
            (OutputStream::Stdout, b"ab".to_vec()),
            (OutputStream::Stdout, b"cd".to_vec()),
            (OutputStream::Stderr, b"e".to_vec()),
            (OutputStream::Stdout, big),
        ]);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].1, b"abcd");
        assert_eq!(rows[1], (OutputStream::Stderr, b"e".to_vec()));
        assert_eq!(rows[2].1.len(), MAX_CHUNK_BYTES);
        assert_eq!(rows[3].1.len(), 10);
    }

    #[test]
    fn utf8_suffix_detection() {
        assert_eq!(incomplete_utf8_suffix(b"abc"), 0);
        let s = "aé".as_bytes(); // 61 C3 A9
        assert_eq!(incomplete_utf8_suffix(s), 0);
        assert_eq!(incomplete_utf8_suffix(&s[..2]), 1);
        let euro = "€".as_bytes(); // E2 82 AC
        assert_eq!(incomplete_utf8_suffix(&euro[..2]), 2);
        assert_eq!(incomplete_utf8_suffix(euro), 0);
    }
}
