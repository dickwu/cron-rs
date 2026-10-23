# TODOS

## Done

### DB Retention Policy (0.2.0)
Runs, their chunked output and hook runs older than `retention_days` are pruned
by the daemon at startup and then daily. Retention is **not** an env var: it is
stored in the `settings` table (`retention_days`, default 30, `0` = keep
forever) and edited from the dashboard Settings page or `PUT /api/v1/settings`.

### OnCalendar Validation (0.2.0)
Task create/update validates schedules with `systemd-analyze calendar` and
returns 400 on invalid expressions. `GET /api/v1/schedule/preview?expr=...&count=N`
returns the next trigger times computed by systemd.

### Password Change Command (0.2.0)
`cron-rs passwd` (interactive, or `--password-stdin`) rewrites the Argon2 hash
in `<config-dir>/.env` (mode 0600); `--rotate-secret` also generates a new JWT
secret, invalidating all issued tokens. Restart the daemon to apply
(`cron-rs service restart`). `cron-rs init --force` re-runs setup over an
existing `.env` (new secret); without `--force` init refuses unless confirmed
at a TTY.

## Open

### Live config reload
`passwd` and `.env` edits require a daemon restart. Consider re-reading `.env`
on SIGHUP.

### Login limiter across restarts
The login rate limiter is in-memory per daemon process; a restart resets it.
Acceptable for a single-host admin tool, revisit if the API is exposed widely.

### Local-mode events
`task create/edit --local` writes directly to the DB; a running daemon emits SSE
events for it via its once-a-second DB poller. A future `delete/enable/disable
--local` would follow the same pattern.
