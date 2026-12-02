# Changelog

cron-rs and cron-rs-web share version numbers.

## 0.1.7 (unreleased)

### Added
- `cron-rs logout` deletes the saved token file (`~/.config/cron-rs/token`).
- `POST /api/v1/auth/login` also returns `expires_in` (seconds) and
  `expires_at` (RFC 3339). `cron-rs login` prints the expiry.

### Changed
- `cron-rs login --password-stdin` reads only the first line of stdin (with
  the trailing newline dropped), so both `printf '%s\n' "$PW" | ...` and
  `< password-file` work. The password is never taken from argv, echoed, or
  logged.
- **Token lifetime:** `CRON_RS_TOKEN_EXPIRY` defaults to `7d` (it was
  `24h`) and accepts a `d` suffix. Invalid or zero values fall back to
  `7d`, and values over `365d` are clamped. `.env` files written by older
  `cron-rs init` still say `24h`: edit that line and restart the daemon to
  get longer-lived tokens. There is no refresh token; log in again when a
  token expires. `cron-rs passwd --rotate-secret` revokes every issued
  token.
- When the saved token has expired or was rejected and stdin is not a TTY,
  CLI commands exit right away with a message saying so and suggesting
  `cron-rs login --username admin --password-stdin`. On a TTY they still
  re-prompt.

### Dependencies
- Major upgrades: argon2 0.6 (existing `$argon2id$` hashes still verify),
  jsonwebtoken 12 (rejects empty HMAC keys; existing tokens still verify),
  libsql 0.10.
- `cargo update` for everything else (tokio 1.54, uuid 1.29, clap 4.6.10,
  reqwest 0.13.5, tower-http 0.7.1, ...). `mime_guess` is now only pulled in
  by the `embed-web` feature.
- CI: checkout v7, setup-node v7, upload-artifact v7, download-artifact
  v8, action-gh-release v3; the dashboard is built on Node 24.

### Tests
- The sweeper's `/proc`-based tests run on Linux only (they failed on
  macOS).

## 0.1.6

Code-review fixes, chunked run output and log endpoints, keyset run
pagination, auth and CLI hardening (`login --password-stdin`,
`CRON_RS_TOKEN`, `--local`, `passwd`). See PR #2.
