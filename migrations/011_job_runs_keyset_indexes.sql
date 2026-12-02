-- Keyset pagination orders by (started_at DESC, id DESC). Composite indexes
-- that end in `id` let every list/dashboard query walk an index in order and
-- stop after LIMIT rows, without a temp B-tree sort or table scan.
CREATE INDEX IF NOT EXISTS idx_job_runs_started_id ON job_runs(started_at, id);
CREATE INDEX IF NOT EXISTS idx_job_runs_task_started_id ON job_runs(task_id, started_at, id);
CREATE INDEX IF NOT EXISTS idx_job_runs_status_started_id ON job_runs(status, started_at, id);

-- Superseded by the composites above (each is a prefix of a new index).
DROP INDEX IF EXISTS idx_job_runs_started_at;
DROP INDEX IF EXISTS idx_job_runs_task_id;
DROP INDEX IF EXISTS idx_job_runs_status_started;
