# cron-rs

A systemd timer management platform with a REST API, CLI, hooks, retry logic, and real-time event streaming.

## Architecture

```
                        +-----------------------+
                        |    cron-rs daemon      |
                        |    (REST API + SSE)    |
                        |    :9746               |
                        +----------+------------+
                                   |
                    +--------------+--------------+
                    |                             |
          +---------v--------+         +---------v--------+
          |  systemd timers  |         |  SQLite (libsql) |
          |  .timer + .service|        |  ~/.cron-rs/     |
          +--------+---------+         +------------------+
                   |
          +--------v---------+
          |   task runner     |
          |   (cron-rs run)   |
          |   retries, hooks, |
          |   output capture  |
          +-------------------+
```

The **daemon** exposes the API and manages systemd unit files. When a timer fires, systemd invokes the **task runner** (`cron-rs run`), which executes the command, handles retries with backoff, fires hooks, captures output, and writes results to the **SQLite** database.

## Features

- **REST API** -- full CRUD for tasks, hooks, and runs
- **CLI** -- manage everything from the terminal
- **JWT authentication** -- token-based auth with configurable expiry
- **Hooks** -- `on_failure`, `on_success`, `on_retry_exhausted` per task
- **Embedded web dashboard** -- serve the management UI from the daemon on the same host/port
- **Retry with backoff** -- configurable max retries and delay
- **Concurrency control** -- skip, queue, or allow parallel runs
- **Every-minute stagger** -- tasks that run every minute are automatically spread across distinct seconds so they never fire simultaneously
- **Shared lock keys** -- optional `flock` guards for tasks that must not overlap app boot/cache generation
- **Systemd sandbox profiles** -- optional hardening for tasks that should only write approved paths
- **SQLite via libsql** -- zero-config embedded database
- **SSE real-time events** -- stream task and run state changes to clients
- **Schedule preview** -- validate OnCalendar expressions via `systemd-analyze`

## Quick Start

```bash
# 1. Initialize (creates config, DB, and admin credentials)
cron-rs init

# Or initialize from a non-interactive SSH session (password on stdin, never argv)
printf '%s' "$ADMIN_PASSWORD" | cron-rs init \
  --username admin \
  --password-stdin \
  --host 0.0.0.0 \
  --port 9746

# 2. Import existing user crontab and user systemd timers into cron-rs
cron-rs import

# 3. Install and start the daemon as a user systemd service
#    (and keep user timers running after you log out)
cron-rs service install --host 0.0.0.0 --start
sudo loginctl enable-linger "$USER"

# 4. Create a task
cron-rs task create my-backup \
  --command "/usr/local/bin/backup.sh" \
  --schedule "*-*-* 02:00:00" \
  --tags backup,nightly

# 5. Check status
cron-rs status
```

## Installation

**From releases:**

Download the latest binary from [GitHub Releases](https://github.com/dickwu/cron-rs/releases).

**From source:**

```bash
cargo install --git https://github.com/dickwu/cron-rs
```

## CLI Reference

| Command | Description |
|---------|-------------|
| `cron-rs init` | Interactive first-time setup |
| `cron-rs init --username <u> --password-stdin --host 0.0.0.0` | Non-interactive SSH/server setup (password read from stdin) |
| `cron-rs init --force` | Overwrite an existing `.env` (new JWT secret: all tokens become invalid) |
| `cron-rs passwd [--password-stdin] [--rotate-secret]` | Change the admin password in `.env` (optionally rotate the JWT secret) |
| `cron-rs login [--username <u>] [--password-stdin]` | Log in and save the token to `~/.config/cron-rs/token` (mode 0600). `--password-stdin` reads the first line of stdin; without it the password is prompted with no echo (TTY only) |
| `cron-rs logout` | Delete the saved token file |
| `cron-rs daemon` | Start the API server in the foreground |
| `cron-rs daemon --host 0.0.0.0 --port 9746` | Start the API server with runtime bind overrides |
| `cron-rs service install --host 0.0.0.0 --start` | Install and start the daemon with `systemctl --user` |
| `cron-rs service restart` | Restart the user systemd daemon service |
| `cron-rs service status` | Show `systemctl --user status cron-rs-daemon.service` |
| `cron-rs service uninstall` | Disable and remove the user systemd daemon service |
| `cron-rs import` | Import user crontab and user systemd timers into cron-rs as disabled tasks |
| `cron-rs import --include-system` | Also inspect system-wide systemd timers |
| `cron-rs import --enable` | Enable imported tasks and install cron-rs timers immediately |
| `cron-rs import --dry-run` | Preview import candidates without changing the DB |
| `cron-rs status` | Show status of all tasks |
| `cron-rs doctor` | Diagnose common issues |
| `cron-rs regenerate` | Regenerate systemd units from DB and remove orphaned cron-rs units |
| `cron-rs regenerate --rewrite-all` | Deprecated alias: `regenerate` always rewrites every unit |
| `cron-rs task list` | List all tasks |
| `cron-rs task create <name>` | Create a task (`--command`, `--schedule`, `--tag`/`--tags`, `--local`) |
| `cron-rs task show <name\|id>` | Show task details |
| `cron-rs task edit <name\|id>` | Edit a task (`--name`, `--tag`/`--tags`, `--clear-tags`, `--no-timeout`, `--no-lock-key`, `--no-sandbox-profile`, `--local`) |
| `cron-rs task delete <name\|id>` | Delete a task |
| `cron-rs task enable <name\|id>` | Enable a task |
| `cron-rs task disable <name\|id>` | Disable a task |
| `cron-rs task trigger <name\|id>` | Trigger an immediate run |
| `cron-rs hook add <task>` | Add a hook (`--on`, `--command`) |
| `cron-rs hook list <task>` | List hooks for a task |
| `cron-rs hook remove <id>` | Remove a hook |
| `cron-rs runs list` | List recent runs (`--task`, `--status`, `--limit`) |
| `cron-rs runs show <id>` | Show run details |

### Tags

`task create` and `task edit` accept `--tag <t>` (repeatable) and/or
`--tags a,b`; both are merged (trimmed, de-duplicated, order preserved) into
the API's `tags` field. On `edit`, passing any tag flag replaces the task's
tags; `--clear-tags` removes them all; omitting them leaves tags unchanged.

```bash
cron-rs task create db-backup --command /usr/local/bin/backup.sh \
  --schedule '*-*-* 02:00:00' --tag backup --tag nightly
cron-rs task edit db-backup --tags backup,critical
```

### Non-interactive use (automation, CI, SSH scripts)

CLI commands that talk to the daemon resolve credentials in this order:

1. `CRON_RS_TOKEN` environment variable (a JWT from `POST /api/v1/auth/login`
   or `cron-rs login`; never written to disk).
2. `~/.config/cron-rs/token`, written with mode `0600` by `cron-rs login`
   (or after a successful interactive prompt).
3. An interactive username/password prompt -- **only when stdin is a TTY**.

When stdin is not a terminal the CLI never prompts; it exits non-zero with a
message naming these options (and says so when the saved token was rejected
because it expired or the JWT secret changed):

```bash
# a) Token in the environment
export CRON_RS_TOKEN="$(curl -s -X POST http://127.0.0.1:9746/api/v1/auth/login \
  -H 'content-type: application/json' \
  -d '{"username":"admin","password":"..."}' | jq -r .token)"

# b) Log in once, token saved 0600 (valid for CRON_RS_TOKEN_EXPIRY, default 7d)
printf '%s\n' "$ADMIN_PASSWORD" | cron-rs login --username admin --password-stdin
#    e.g. from a root-only password file:
cron-rs login --username admin --password-stdin < /root/.config/cron-rs/password

# c) Local mode: no daemon, no credentials
cron-rs task create nightly-report --command /opt/report.sh \
  --schedule '*-*-* 03:00:00' --tags reports --local
cron-rs task edit nightly-report --schedule '*-*-* 04:00:00' --local
```

`--password-stdin` reads one line from stdin and drops the trailing newline. The
password is never taken from argv, echoed, or logged. `cron-rs login` prints
when the token expires; `POST /api/v1/auth/login` returns
`{"token", "expires_in", "expires_at"}`. Tokens are stateless JWTs, so
`cron-rs logout` only deletes the local file; to revoke every issued token run
`cron-rs passwd --rotate-secret` and restart the daemon. There is no refresh
endpoint: when a token expires, log in again.

`--local` (on `task create` / `task edit`) skips HTTP entirely: it opens the
database from `<config-dir>/.env` (`CRON_RS_DB`) and runs the *same* handler
code the daemon uses, writing the systemd units with `systemctl --user` --
identical validation, stagger, and unit generation. Requirements: run as the
same OS user as the daemon (so you can read the 0600 DB and reach that user's
systemd manager; for a root-installed daemon that means root). The running
daemon picks the change up from the database (its SSE poller emits the usual
`task_created` / `task_updated` events).

The CLI connects to `CRON_RS_HOST:CRON_RS_PORT` from the config (a wildcard
bind such as `0.0.0.0` is mapped to `127.0.0.1`).

## API Endpoints

All endpoints under `/api/v1/` require JWT auth (`Authorization: Bearer <token>`) unless noted.

| Method | Endpoint | Description |
|--------|----------|-------------|
| POST | `/api/v1/auth/login` | Login (public) |
| GET | `/api/v1/health` | Health check (public) |
| GET | `/api/v1/status` | System status overview |
| GET | `/api/v1/tasks` | List tasks |
| POST | `/api/v1/tasks` | Create task |
| GET | `/api/v1/tasks/{id}` | Get task |
| PUT | `/api/v1/tasks/{id}` | Update task |
| DELETE | `/api/v1/tasks/{id}` | Delete task |
| POST | `/api/v1/tasks/{id}/enable` | Enable task |
| POST | `/api/v1/tasks/{id}/disable` | Disable task |
| POST | `/api/v1/tasks/{id}/trigger` | Trigger immediate run |
| GET | `/api/v1/hooks` | List all configured hooks |
| GET | `/api/v1/tasks/{id}/hooks` | List hooks for task |
| POST | `/api/v1/tasks/{id}/hooks` | Create hook |
| PUT | `/api/v1/hooks/{id}` | Update hook |
| DELETE | `/api/v1/hooks/{id}` | Delete hook |
| GET | `/api/v1/tasks/{id}/detail` | Task + hooks + recent runs in one call |
| GET | `/api/v1/hooks/global` | List global hooks |
| POST | `/api/v1/hooks/global` | Create global hook |
| GET | `/api/v1/runs` | List runs: `{runs, next_cursor}`; `?task_id=&status=&since=24h&limit=50&before=<next_cursor>` (keyset, max 500) |
| GET | `/api/v1/runs/{id}` | Run summary (no output; `?include_output=true` inlines the last 1 MiB) |
| GET | `/api/v1/runs/{id}/log` | Paged output: `?stream=stdout\|stderr\|combined&offset=&limit=` (default 64 KiB, max 1 MiB) or `&tail=N` |
| GET | `/api/v1/runs/{id}/log/download` | Full stored output as a streamed attachment (`?stream=`) |
| GET | `/api/v1/runs/{id}/hooks` | List hook runs for a run |
| GET | `/api/v1/tasks/{id}/runs` | List runs for task (same paging as `/runs`) |
| GET | `/api/v1/dashboard/{summary,runs,activity,heatmap,task-activity}` | Dashboard aggregates |
| GET/PUT | `/api/v1/settings` | Settings (e.g. `retention_days`, default 30; `0` keeps runs forever) |
| GET | `/api/v1/schedule/preview` | Validate an OnCalendar expression via `systemd-analyze` and return the next times (`?expr=...&count=5`) |
| GET | `/api/v1/events` | SSE event stream, polled from the DB once a second. Events: `task_created`, `task_updated`, `task_deleted`, `task_enabled`, `task_disabled` (`{task}` / `{task_id}`); `run_started`, `run_completed`, `run_failed`, `run_updated` (`{run}` summary, never output); `run_output` (`{run_id, task_id, stdout_bytes, stderr_bytes, next_offset}`, fetch the bytes from `/runs/{id}/log`); `hook_fired` (`{hook_run}`); `heartbeat` |

`PUT /api/v1/tasks/{id}` is a partial update: an absent field keeps its
value, an explicit `null` clears nullable fields (`timeout_secs`, `lock_key`,
`sandbox_profile`, `description`). `/api/v1/status` includes the configured
`timezone`. `POST /tasks/{id}/trigger` starts the task's systemd service (so
locks, sandboxing and hooks apply exactly as for timer runs). The legacy bare
array from `/runs` is still available with `?format=array&offset=` (deprecated).

Run output is stored in chunks per stream, capped at `CRON_RS_MAX_OUTPUT_BYTES`
per stream (default 4M; the head and tail are kept and the middle elided).
Responses are gzip/br-compressed when the client accepts it.

## Configuration

Configuration is stored in `~/cron-rs/.env` (created by `cron-rs init`).

| Variable | Default | Description |
|----------|---------|-------------|
| `CRON_RS_USERNAME` | `admin` | Login username |
| `CRON_RS_PASSWORD` | -- | Login password (set by init) |
| `CRON_RS_JWT_SECRET` | -- | JWT signing secret (set by init) |
| `CRON_RS_HOST` | `127.0.0.1` | Bind address |
| `CRON_RS_PORT` | `9746` | Bind port |
| `CRON_RS_DB` | `~/cron-rs/cron-rs.db` | Database path |
| `CRON_RS_TOKEN_EXPIRY` | `7d` | Lifetime of newly issued JWTs: `<n>d`, `<n>h`, `<n>m`, `<n>s` or plain seconds. Invalid values fall back to `7d`; values above `365d` are clamped. `.env` files written by older `init` versions contain `24h` -- edit it and restart the daemon to get longer-lived CLI tokens |
| `CRON_RS_CONFIG_DIR` | `~/cron-rs` | Config directory |
| `CRON_RS_CORS_ORIGIN` | -- (any origin) | Comma-separated allowed origins, e.g. `http://10.0.0.5:3000`; `none` = same-origin only. See Security. |
| `CRON_RS_TOKEN` | -- | CLI only: bearer token used instead of the saved token / prompt |
| `CRON_RS_MAX_OUTPUT_BYTES` | `4M` | Per-stream stored output cap (`K`/`M`/`G` suffixes, min 4K) |
| `CRON_RS_LOCK_DIR` | see description | Directory for shared `lock_key` flock files. Default: `/run/cron-rs/locks` as root, otherwise `$XDG_RUNTIME_DIR/cron-rs/locks`, else `<db dir>/locks` |
| `CRON_RS_STAFF_API_DIR` | `/server/staff-api` | Application root used by the `staff-api-hyperf` sandbox profile (`<dir>/runtime` is writable) |
| `CRON_RS_TIMEZONE` | -- | IANA zone (e.g. `America/Vancouver`) appended to every generated `OnCalendar=` so timers fire in that zone instead of the host system zone. Run `cron-rs regenerate` after changing. |

Run retention is a database setting (`retention_days`, default 30, editable in
the dashboard's Settings page or `PUT /api/v1/settings`); the daemon prunes
older runs, their output and hook runs at startup and then daily.

## Security

- `.env`, the SQLite database, and `~/.config/cron-rs/token` are written with
  mode `0600` (directories `0700`); an existing database file is tightened to
  `0600` when opened.
- The daemon refuses to start with an empty `CRON_RS_JWT_SECRET` (and
  authenticated routes return 500 rather than accepting tokens signed with an
  empty key). It warns when the secret is shorter than 32 bytes.
- Login is rate-limited per client IP: after 5 failures within 5 minutes the
  endpoint returns `429` with `Retry-After`. Password checks are
  constant-time (Argon2 or constant-time compare).
- Passwords are never needed on the command line: use the interactive prompt,
  `--password-stdin`, `CRON_RS_TOKEN`, or `--local`. `init --password` still
  works but warns (it is visible in `ps` and shell history).
- CORS: by default any origin may call the API. This is safe-by-design because
  auth is a bearer token in the `Authorization` header (no cookies), so a
  foreign page cannot ride on a user's session; it keeps the standalone
  `cron-rs-web` dev server (`:3000`) working. Set `CRON_RS_CORS_ORIGIN` to a
  comma-separated allow-list to restrict it, or `none` when you only use the
  embedded dashboard.
- Bind to `127.0.0.1` (the default) unless you need remote access, and put a
  TLS-terminating proxy in front when exposing it beyond a trusted network.

## Importing Existing Schedules

`cron-rs import` reads the current user's crontab (`crontab -l`) and user
systemd timers (`systemctl --user list-unit-files --type=timer`) into the
cron-rs database. Imported tasks are disabled by default so the original
crontab/timer and cron-rs do not both run the same command. Use
`cron-rs import --enable` only when you are ready for cron-rs to install and
start its own timers.

Cron lines with both day-of-month and day-of-week restrictions are skipped
because cron treats those fields as an OR, while one systemd `OnCalendar`
expression cannot preserve that behavior safely.

## Every-Minute Task Staggering

Every-minute schedules (`*-*-* *:*:00`, the `minutely` shorthand, or
hour-restricted forms like `*-*-* 7..21:*:00`) would all fire at second 0 of
each minute -- and systemd's default 1-minute `AccuracySec` coalesces those
wakeups into the same instant. cron-rs prevents the pile-up automatically:

- Each every-minute task gets its own second of the minute in the generated
  `OnCalendar` (slot `i` of `n` tasks is `(2i+1)*30/n`, e.g. 8 tasks land on
  seconds 3, 11, 18, 26, 33, 41, 48, 56). Offsets stay distinct for up to 60
  tasks and avoid second 0, where hourly and every-N-minute timers fire.
- Generated timers set `AccuracySec=1s` so systemd honors the offsets.
- Slots are assigned in task-id order and disabled tasks keep theirs, so
  enabling or disabling a task never reshuffles the others. The group is
  respread when membership changes: task create/update/delete via API or
  dashboard, `cron-rs import`, and `cron-rs regenerate`.

The schedule stored in the database is untouched -- staggering only affects
the rendered unit files. On an existing install, run `cron-rs regenerate`
once to apply offsets to already-installed timers (it restarts active
cron-rs timers so the new schedules take effect immediately).

## PHP/Hyperf Integration Notes

Hyperf writes `runtime/container/` scan-cache files during boot. Older Hyperf
versions write these files non-atomically, so a long-running Swoole service and
a cron-rs PHP oneshot can race during cold boot. Set the same `lock_key` on all
Hyperf-related tasks so generated units use a shared `flock`:

```bash
cron-rs task edit staff-api-sync-patient-increment --lock-key staff-api-boot
cron-rs task edit staff-api-sync-patient-increment --sandbox-profile staff-api-hyperf
cron-rs regenerate
```

With a lock key set, the generated service wraps `cron-rs run`:

```ini
ExecStart=/usr/bin/flock --exclusive --wait 120 /run/cron-rs/locks/staff-api-boot.lock \
          /path/to/cron-rs run --task-id ... --task-name ... --db-path ...
```

The daemon creates the lock directory on startup (`/run/cron-rs/locks` when
running as root, `$XDG_RUNTIME_DIR/cron-rs/locks` for a user daemon; override
with `CRON_RS_LOCK_DIR`, and point the companion service below at the same path). The directory is volatile
and only stores zero-byte lock sentinels.

For Hyperf tasks, `--sandbox-profile staff-api-hyperf` adds systemd hardening to
the generated service. It keeps the service read-only by default while allowing
writes to:

- the cron-rs database directory, for run records and concurrency locks
- `/run/cron-rs/locks`, for shared boot locks
- `/server/staff-api/runtime`, for Hyperf's runtime/cache files (set
  `CRON_RS_STAFF_API_DIR` in the daemon's `.env` if the app lives elsewhere,
  then `cron-rs regenerate`)

The profile also enables settings such as `NoNewPrivileges=true`,
`PrivateTmp=true`, `PrivateDevices=true`, and `ProtectSystem=strict`.

The Swoole master service is outside cron-rs, so it must participate in the
same lock once:

```ini
# /etc/systemd/system/staff-api.service
[Service]
ExecStartPre=/usr/bin/flock --exclusive --wait 120 \
             /run/cron-rs/locks/staff-api-boot.lock \
             /usr/bin/php /server/staff-api/bin/hyperf.php list >/dev/null
ExecStart=/usr/bin/php /server/staff-api/bin/hyperf.php start
```

`bin/hyperf.php list` warms the scan cache while holding the lock. The actual
Swoole `ExecStart` then boots against a hot cache. `cron-rs doctor` warns when
Hyperf-looking tasks do not have a lock key, and when the `staff-api-boot`
companion service lock is missing.

## Web Dashboard

The daemon can serve the exported management dashboard directly on the same
host and port as the API when built with the `embed-web` feature. The embedded
UI includes the dashboard, task list/detail views, a read-only hooks catalog at
`/hooks`, and a settings screen at `/settings`. Hook add/edit/delete stays on
the task detail page so each hook remains scoped to its task.

```bash
# Build the static dashboard from the sibling cron-rs-web checkout
cd ../cron-rs-web
npm ci
npm run build

# Build and install a daemon binary that embeds the dashboard
cd ../cron-rs
cargo build --release --features embed-web
./target/release/cron-rs service install --host 0.0.0.0 --port 9746 --start

# Open the management page
open http://10.101.0.18:9746/
```

Release binaries are published in two flavours: `cron-rs-<target>.tar.gz`
(API only) and `cron-rs-web-<target>.tar.gz` (dashboard embedded).

Embedded assets are served with a content-hash `ETag` (conditional requests
get `304`), `Cache-Control: no-cache` for HTML, and
`public, max-age=31536000, immutable` for the content-hashed `_next/static/`
files.

The API remains available under `/api/v1/*`, and all other browser routes fall
back to the dashboard. This is the simplest way to expose a single management
entry point from an SSH-hosted Linux server.

## License

MIT
