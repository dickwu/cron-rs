-- hook_runs.status declared DEFAULT 'running' but its CHECK did not allow
-- 'running', so the runner inserted a fake 'success' while a hook was still
-- executing. Rebuild the table with 'running' allowed. Rows whose job run or
-- hook no longer exists (foreign keys were not enforced before 0.2.0) are
-- dropped instead of copied, since they would violate the constraints now
-- that connections enable foreign_keys.
-- Runs of tasks that were deleted while foreign keys were off.
DELETE FROM job_runs WHERE task_id NOT IN (SELECT id FROM tasks);

CREATE TABLE hook_runs_new (
    id TEXT PRIMARY KEY,
    job_run_id TEXT NOT NULL REFERENCES job_runs(id) ON DELETE CASCADE,
    hook_id TEXT NOT NULL REFERENCES hooks(id) ON DELETE CASCADE,
    exit_code INTEGER,
    stdout TEXT NOT NULL DEFAULT '',
    stderr TEXT NOT NULL DEFAULT '',
    started_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%SZ', 'now')),
    finished_at TEXT,
    status TEXT NOT NULL DEFAULT 'running' CHECK (status IN ('running', 'success', 'failed', 'timeout'))
);

INSERT INTO hook_runs_new (id, job_run_id, hook_id, exit_code, stdout, stderr, started_at, finished_at, status)
SELECT id, job_run_id, hook_id, exit_code, stdout, stderr, started_at, finished_at, status
FROM hook_runs
WHERE job_run_id IN (SELECT id FROM job_runs)
  AND hook_id IN (SELECT id FROM hooks);

DROP TABLE hook_runs;
ALTER TABLE hook_runs_new RENAME TO hook_runs;

CREATE INDEX IF NOT EXISTS idx_hook_runs_job_run_id ON hook_runs(job_run_id);
CREATE INDEX IF NOT EXISTS idx_hook_runs_hook_id ON hook_runs(hook_id);
