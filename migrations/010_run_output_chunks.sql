-- Run output moves out of job_runs.stdout/stderr into append-only chunks so
-- the runner appends only new bytes (instead of rewriting a 1 MB tail every
-- second) and readers can fetch byte ranges without loading whole blobs.
--
-- Offsets are logical byte positions in the original stream. When a stream
-- exceeds CRON_RS_MAX_OUTPUT_BYTES the runner deletes middle chunks (keeping
-- head + tail), leaving a gap in the offsets. `cstart`/`cend` are positions in
-- the interleaved stdout+stderr ("combined") stream, ordered by `seq`.
CREATE TABLE IF NOT EXISTS run_output (
    run_id TEXT NOT NULL REFERENCES job_runs(id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    stream TEXT NOT NULL CHECK (stream IN ('stdout', 'stderr')),
    start_offset INTEGER NOT NULL,
    end_offset INTEGER NOT NULL,
    cstart INTEGER NOT NULL,
    cend INTEGER NOT NULL,
    ts TEXT NOT NULL,
    data BLOB NOT NULL,
    PRIMARY KEY (run_id, seq)
);

CREATE INDEX IF NOT EXISTS idx_run_output_stream ON run_output(run_id, stream, end_offset);
CREATE INDEX IF NOT EXISTS idx_run_output_combined ON run_output(run_id, cend);

-- Byte counts are stored so list endpoints can report sizes without touching
-- any output. `output_chunked` = 1 for runs written by >= 0.1.6; older runs
-- keep their output in the legacy stdout/stderr columns, read lazily.
ALTER TABLE job_runs ADD COLUMN stdout_bytes INTEGER NOT NULL DEFAULT 0;
ALTER TABLE job_runs ADD COLUMN stderr_bytes INTEGER NOT NULL DEFAULT 0;
ALTER TABLE job_runs ADD COLUMN output_truncated INTEGER NOT NULL DEFAULT 0;
ALTER TABLE job_runs ADD COLUMN output_chunked INTEGER NOT NULL DEFAULT 0;

UPDATE job_runs
SET stdout_bytes = length(CAST(stdout AS BLOB)),
    stderr_bytes = length(CAST(stderr AS BLOB));
