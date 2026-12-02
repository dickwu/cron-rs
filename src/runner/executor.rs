//! Spawn a task/hook command and capture its output.
//!
//! Output is read from pipes as it is produced. With an [`OutputSender`] the
//! bytes are streamed to the caller as [`OutputEvent::Chunk`]s (the runner
//! appends them to `run_output`); without one they are collected in memory,
//! keeping the last [`INLINE_OUTPUT_BYTES`] of each stream (used for hooks).
//! No temp files are written, so output never lands world-readable in /tmp.

use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;
use tokio::sync::{mpsc, oneshot};

pub use crate::db::output::OutputStream;

/// Result of executing a command.
pub struct CommandResult {
    pub exit_code: i32,
    /// Captured stdout (only when no [`OutputSender`] was given).
    pub stdout: String,
    /// Captured stderr (only when no [`OutputSender`] was given).
    pub stderr: String,
    pub duration_ms: i64,
    pub timed_out: bool,
}

/// In-memory capture cap per stream when not streaming (1 MiB tail).
pub const INLINE_OUTPUT_BYTES: usize = 1_048_576;

/// After the shell exits, keep draining pipes (held open by background
/// grandchildren) for at most this long.
const DRAIN_AFTER_EXIT: Duration = Duration::from_secs(2);

/// Grace period between SIGTERM and SIGKILL on timeout.
const KILL_GRACE: Duration = Duration::from_secs(5);

const READ_BUF: usize = 64 * 1024;

/// Messages sent to an output consumer.
#[derive(Debug)]
pub enum OutputEvent {
    /// Bytes read from one stream, in the order they were read.
    Chunk(OutputStream, Vec<u8>),
    /// Barrier: the consumer acks after persisting everything sent before it.
    Flush(oneshot::Sender<()>),
}

pub type OutputSender = mpsc::Sender<OutputEvent>;

/// Keeps the last `cap` bytes written to it.
struct TailBuffer {
    buf: Vec<u8>,
    cap: usize,
}

impl TailBuffer {
    fn new(cap: usize) -> Self {
        TailBuffer {
            buf: Vec::new(),
            cap,
        }
    }

    fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
        // Amortize: only shift once the buffer is 2x over.
        if self.buf.len() > self.cap * 2 {
            let excess = self.buf.len() - self.cap;
            self.buf.drain(..excess);
        }
    }

    fn into_string(mut self) -> String {
        if self.buf.len() > self.cap {
            let excess = self.buf.len() - self.cap;
            self.buf.drain(..excess);
        }
        String::from_utf8_lossy(&self.buf).into_owned()
    }
}

fn signal_group(pgid: Option<u32>, sig: libc::c_int) {
    if let Some(pgid) = pgid {
        if pgid > 1 {
            // Negative pid = the whole process group (sh plus every
            // descendant that did not create its own group).
            unsafe {
                libc::kill(-(pgid as i32), sig);
            }
        }
    }
}

/// Execute a command with `sh -c`.
/// If timeout_secs is Some(n) with n > 0, the command's process group gets
/// SIGTERM after n seconds and SIGKILL after a further grace period.
pub async fn execute_command(
    command: &str,
    timeout_secs: Option<i32>,
    output: Option<OutputSender>,
) -> anyhow::Result<CommandResult> {
    execute_command_with_env(command, timeout_secs, &[], output).await
}

/// Like [`execute_command`] with extra environment variables for the child.
pub async fn execute_command_with_env(
    command: &str,
    timeout_secs: Option<i32>,
    env: &[(String, String)],
    output: Option<OutputSender>,
) -> anyhow::Result<CommandResult> {
    let start = Instant::now();

    let mut child = tokio::process::Command::new("sh")
        .arg("-c")
        .arg(command)
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // Own process group so a timeout can signal grandchildren too.
        .process_group(0)
        .spawn()?;
    let pgid = child.id();

    let mut out_pipe = child.stdout.take().expect("piped stdout");
    let mut err_pipe = child.stderr.take().expect("piped stderr");
    let mut out_open = true;
    let mut err_open = true;
    let mut out_buf = vec![0u8; READ_BUF];
    let mut err_buf = vec![0u8; READ_BUF];
    let mut out_tail = TailBuffer::new(INLINE_OUTPUT_BYTES);
    let mut err_tail = TailBuffer::new(INLINE_OUTPUT_BYTES);
    let mut sink = output;

    let far = tokio::time::Instant::now() + Duration::from_secs(86_400 * 365);
    let timeout_at = match timeout_secs {
        Some(t) if t > 0 => Some(tokio::time::Instant::now() + Duration::from_secs(t as u64)),
        _ => None,
    };
    let mut kill_at: Option<tokio::time::Instant> = None;
    let mut drain_until: Option<tokio::time::Instant> = None;
    let mut status: Option<std::process::ExitStatus> = None;
    let mut timed_out = false;

    loop {
        if status.is_some() && !out_open && !err_open {
            break;
        }
        // Emitted after the select so the read buffers are no longer borrowed.
        let mut chunk: Option<(OutputStream, Vec<u8>)> = None;
        tokio::select! {
            r = out_pipe.read(&mut out_buf), if out_open => match r {
                Ok(0) | Err(_) => out_open = false,
                Ok(n) => chunk = Some((OutputStream::Stdout, out_buf[..n].to_vec())),
            },
            r = err_pipe.read(&mut err_buf), if err_open => match r {
                Ok(0) | Err(_) => err_open = false,
                Ok(n) => chunk = Some((OutputStream::Stderr, err_buf[..n].to_vec())),
            },
            st = child.wait(), if status.is_none() => {
                status = Some(st?);
                if timed_out {
                    // Leader is gone; make sure stragglers in its group are too.
                    signal_group(pgid, libc::SIGKILL);
                }
                drain_until = Some(tokio::time::Instant::now() + DRAIN_AFTER_EXIT);
            },
            _ = tokio::time::sleep_until(timeout_at.unwrap_or(far)),
                if status.is_none() && timeout_at.is_some() && !timed_out => {
                timed_out = true;
                signal_group(pgid, libc::SIGTERM);
                kill_at = Some(tokio::time::Instant::now() + KILL_GRACE);
            },
            _ = tokio::time::sleep_until(kill_at.unwrap_or(far)),
                if status.is_none() && kill_at.is_some() => {
                signal_group(pgid, libc::SIGKILL);
                kill_at = None;
            },
            _ = tokio::time::sleep_until(drain_until.unwrap_or(far)), if drain_until.is_some() => {
                // Background processes still hold the pipes; stop reading.
                break;
            },
        }
        if let Some((stream, data)) = chunk {
            match &sink {
                Some(tx) => {
                    if tx.send(OutputEvent::Chunk(stream, data)).await.is_err() {
                        sink = None; // consumer gone; keep draining so the child never blocks
                    }
                }
                None => match stream {
                    OutputStream::Stdout => out_tail.push(&data),
                    OutputStream::Stderr => err_tail.push(&data),
                },
            }
        }
    }

    let exit_code = if timed_out {
        -1
    } else {
        status.and_then(|s| s.code()).unwrap_or(-1)
    };

    Ok(CommandResult {
        exit_code,
        stdout: out_tail.into_string(),
        stderr: err_tail.into_string(),
        duration_ms: start.elapsed().as_millis() as i64,
        timed_out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tail_buffer_keeps_last_bytes() {
        let mut t = TailBuffer::new(4);
        t.push(b"abc");
        t.push(b"defgh");
        t.push(b"ij");
        assert_eq!(t.into_string(), "ghij");
    }
}
