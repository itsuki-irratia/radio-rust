# radio-fm — Agent Guide

Repository context for coding agents working in `radio-rust`.

## Project overview

`radio-fm` is a minimal timeline audio player and radio service. The core
understands only two entry kinds:

- `file`: a local audio file or XSPF playlist.
- `stream`: an HTTP/HTTPS audio stream.

Every entry has an exact `at` timestamp plus optional transition parameters
(`fade_in_ms`, `fade_out_ms`, `hard`, `overlay`, `volume`, `mute`, `key`). The core does
not know about station folders, programme grids, ratios, programmes, promos,
seasonal overrides, named streams, cron, or time signals. All station-specific
programming belongs to an external skill that writes the timeline through the
CLI or MCP.

- Language: Rust 2024 edition, MSRV 1.89
- Crate/package: `radio-fm` (binary)
- License: GPL-3.0-only
- Repo: `https://github.com/itsuki-irratia/radio-rust`
- Main branch: `master`
- Docs: `README.md`, `CLI.md` (full command reference), `MCP.md` (agent API),
  `SECURITY_AUDIT.md` (hardening history and expectations)

## Build and test

Requires Rust and GStreamer development/runtime plugins (see `README.md` for
Debian/Ubuntu and Manjaro package lists).

```bash
cargo build
cargo build --release
cargo run -- <COMMAND>
cargo test
cargo fmt --check
cargo clippy --all-targets
```

There is no custom test harness; unit tests live inline in `src/*.rs` under
`#[cfg(test)]` and use temporary SQLite databases/directories.

## Architecture and file map

Single crate with modules declared in `src/main.rs`:

| Path | Role |
| --- | --- |
| `src/main.rs` | CLI dispatch from clap commands to module entry points; normalizes fade/playback options. |
| `src/cli.rs` | All clap command/subcommand definitions and arguments. |
| `src/types.rs` | Shared config/domain types, entry kinds, timeline/schedule rows, service state, MCP token scopes. |
| `src/config.rs` | Config paths, bounded reads, atomic `0600` config writes, exclusive locking, validation. |
| `src/schedule.rs` | Timeline SQLite schema/migration, add/list/remove/clear/import/replace, source validation, media scanning, service queries. |
| `src/playback.rs` | GStreamer `playbin` creation, source validation/canonicalization, XSPF expansion, live-audio override helper. |
| `src/service.rs` | Core playback loop, smooth millisecond fades, exact preemption, stream reconnect backoff, Unix-socket command server/control client, live overrides. |
| `src/icecast.rs` | Optional Icecast config/status/TCP test, monitor discovery, GStreamer shout2send pipeline lifecycle. |
| `src/mcp.rs` | Local Streamable HTTP MCP server, bearer-token auth/scopes, generic CLI tool dispatch, request/time/output limits. |
| `src/time_utils.rs` | Shared date/time parsing and formatting helpers. |
| `dist/` | Historical release tarballs/checksums. |
| `Cargo.toml` / `Cargo.lock` | Dependency manifest and locked graph. |

## Persistent data and defaults

Default config directory: `$HOME/.config/radio-rust`.

| File | Purpose |
| --- | --- |
| `radio-rust.json` | Core config: fade default duration (seconds, used for new CLI entries), playback defaults, Icecast, MCP port/token hashes. Unknown legacy sections are preserved verbatim in `extra` but never interpreted by the core. Contains secrets; written atomically with `0600`. |
| `schedule.sqlite` | Minimal timeline queue (`schedule_entries`). Uses WAL where supported, busy timeout, and transactional writes. |
| `radio-fm.sock` | Service control socket; defaults to `$XDG_RUNTIME_DIR/radio-fm.sock`, falling back to the config directory. Mode `0600`. |

Time zone is the host's local timezone. Timestamps are stored as absolute Unix
milliseconds plus RFC3339 text, so local DST changes do not shift scheduled
instant times. Timeline JSON and CLI accept RFC3339 or local datetime forms.

## Schedule schema and migration

`schedule_entries` keeps legacy columns for backward compatibility but the core
reads/writes:

- `file` (exposed in JSON as `source`)
- `at_unix_ms` / `at_rfc3339`
- `kind` (`file` or `stream`)
- `hard` (exact start that may interrupt current audio)
- `fade_in_ms` / `fade_out_ms`
- `overlay` (local file played on top of current audio without replacing it)
- `volume`, `mute`, `entry_key`

Legacy DB migration runs idempotently on open:

- HTTP/HTTPS rows become `stream`.
- Legacy planner rows (`planner_key` present) stay normal continuous files.
- Explicit legacy rows without `planner_key` and streams become `hard`.
- Second-based fades become milliseconds.
- The `overlay` column defaults to `0` for existing entries.

Keep new SQLite columns idempotent (`ALTER TABLE ... ADD COLUMN` guarded by
`PRAGMA table_info`) and cover migrations with unit tests. Do not add station
folder names, programme names, ratios, or schedule defaults to the core.

## Playback behaviour worth preserving

- **Normal files never cut each other.** A `file` with `hard: false` plays to
  natural EOS; `fade_out_ms` fades only the final milliseconds without trimming
  duration, and the next file starts with its `fade_in_ms`.
- **Exact entries** (`kind: stream` or `hard: true` file) start at their `at`.
  Current audio fades out over its own `fade_out_ms` ending at that timestamp,
  then the exact entry starts with its `fade_in_ms`.
- **Overlay entries** (`overlay: true`, local non-XSPF file only) are excluded
  from the main timeline and claimed separately when due. The service starts a
  second GStreamer playbin mixed by the system audio server on top of current
  music/stream; the main pipeline is untouched. Overlays finish at natural EOS,
  errors are logged and ignored, stale overlays older than 5 s are skipped on
  catch-up, and manual stop/skip/shutdown stops active overlays. Never add
  station-specific pips logic to the core; the skill generates overlay entries.
- **Streams** play until the next timeline entry's `at`, then fade and hand over.
  If a stream errors/EOS, the service reconnects with bounded backoff
  (0.5 s → 10 s), continuing to process controls and honouring the next
  timeline event.
- **Errors never kill the service.** Missing/corrupt files and failed pipeline
  starts are logged, the entry is removed, and the next timeline entry is
  processed. Socket client errors/accept transient errors are logged and
  ignored.
- **Restart/cold start:** stale past files older than the grace period are
  skipped; a past stream is resumed only when it is the latest timeline entry at
  or before now. Late files always start at offset 0, never seek into the track.
- **Hot reload:** the playback loop checks SQLite for the next entry at a short
  interval; timeline edits take effect without restarting the service.
- **Manual controls take priority:** `service stop/play/mute/set-volume/skip`
  and live fades act immediately and timeline logic must not override them.
- **No automatic station subsystems in the service:** no planner sync, cron
  materialization, station time-signal rules, programme catalogue, named-stream
  lookup, or path-based heuristics. Entry kind/`hard`/`overlay` are explicit
  metadata; generic overlay entries are handled without station semantics.
- Fade precision uses `FADE_TICK_MS = 20` and per-entry millisecond values.

## CLI/MCP surface

Core commands: `scan`, `schedule` (`add`, `list`, `remove`, `clear`, `import`,
`replace`), `service`, `icecast`, `mcp`. Old commands for planner/cron/
programmes/streams/time-signal were removed in the 0.1 core redesign. Timeline
mutations are transactional; `replace` accepts `--dry-run` and validates all
entries before deleting anything.

MCP exposes only the generic `radio_fm_command` tool wrapping the CLI:

- `read`: `schedule list`, `service status`, `icecast status`, `mcp status`.
- `control`: schedule timeline mutations, service controls, Icecast operations.
- `admin`: all non-long-running commands, including MCP token management.
- Long-running commands (`service run`, `icecast start`, `icecast stream`,
  `mcp run`) are refused through MCP; start them on the host.
- `schedule add` receives the server config path automatically; tool calls may
  never pass `--config`.

Keep `CLI.md` and `MCP.md` in sync when changing commands, scopes or schemas.

## Security invariants

Preserve the hardening documented in `SECURITY_AUDIT.md` when editing:

- Config updates must be locked, validated, bounded, and atomically written
  with owner-only permissions because config can contain Icecast passwords and
  MCP token hashes. Never log secrets or bearer tokens.
- MCP tokens are stored only as SHA-256 hashes; new tokens print once. Enforce
  `read`/`control`/`admin` scopes on the server and reject config-path overrides
  supplied by tool calls. Legacy records without a scope intentionally map to
  `admin`.
- Validate and bound untrusted input: MCP HTTP request lines/headers/bodies,
  CLI args via MCP, child output capture, timeline JSON file size/entry count,
  XSPF file size/track count, directory scans, config/import files, and socket
  commands.
- Keep playback sources validated before passing them to GStreamer. Icecast
  accepts HTTP only (no silent HTTPS downgrade carelessness); validate endpoints
  and mount/device values.
- Avoid symlink traversal and stack exhaustion in recursive media walks.

## Working conventions

- Source code, identifiers, comments, CLI output, and docs are in English;
  station-specific terms appear only in external skill/plugin config, never as
  core defaults or folder names.
- Check `git status` before editing. Avoid committing generated `target/`,
  runtime databases/config, credentials, or release artifacts unless a release
  task explicitly requires them.
- When adding a persisted field, use serde defaults and preserve backwards
  compatibility; preserve unknown config sections in `AppConfig.extra`.
- Keep `cargo test` green and add tests for timeline validation/transactions,
  migrations, service control/socket safety, and MCP scope/config injection.
