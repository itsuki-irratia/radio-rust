# radio-fm — Agent Guide

Repository context for coding agents working in `radio-rust`.

## Project overview

`radio-fm` is a single-binary Rust audio scheduler and radio automation service.
It plays local audio, XSPF playlists, and remote streams through GStreamer,
supports one-shot schedules, cron-style recurring programming, a continuous
music planner, hourly Greenwich time signals, Icecast publishing, and local
service controls over a Unix socket. It also exposes a least-privilege MCP
Streamable HTTP server for local AI agents.

- Language: Rust 2024 edition, MSRV 1.89
- Crate/package: `radio-fm` (binary), current version `0.0.13`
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
`#[cfg(test)]` and mostly use temporary SQLite databases/directories. The CI
workflow in `.github/workflows/security-audit.yml` runs `cargo audit` on pushes
to `master`, pull requests, and weekly.

## Architecture and file map

Single crate with modules declared in `src/main.rs`:

| Path | Role |
| --- | --- |
| `src/main.rs` | CLI dispatch from clap commands to module entry points; normalizes playback options. |
| `src/cli.rs` | All clap command/subcommand definitions and arguments. |
| `src/types.rs` | Shared config/domain types, defaults, serde migration logic, MCP token scopes, service state. |
| `src/config.rs` | Config paths, bounded reads, atomic `0600` config writes, exclusive locking, validation. |
| `src/schedule.rs` | One-shot schedule queue in SQLite, legacy JSON import, tests/scan, `schedule run` loop. |
| `src/cron.rs` | Five-field crontab parsing/matching, cron rules, occurrence materialization into the schedule queue. |
| `src/programs.rs` | Separate public programs calendar: recurring programs, exceptions, one-off specials, monthly JSON export. |
| `src/planner.rs` | Continuous 24-hour music planner: library scan/index/duration parsing, configured plan execution, balanced folder selection, schedule publishing, escaleta/M3U8/XSPF output. |
| `src/planner_plan.rs` | Planner plan schema/defaults (folder groups, slots, segments, selection rules, source conditions), IANA timezone parsing, and plan validation. |
| `src/playback.rs` | GStreamer `playbin` creation, source validation/canonicalization, XSPF expansion, seeking for late starts. |
| `src/service.rs` | Foreground scheduler/service loop, Unix-socket command server/control client, fades, skip, live overrides. |
| `src/time_signal.rs` | Hourly time-signal configuration and playback scheduling. |
| `src/icecast.rs` | Icecast config/status/TCP test, PulseAudio/PipeWire monitor discovery, GStreamer shout2send pipeline lifecycle. |
| `src/mcp.rs` | Local Streamable HTTP MCP server, bearer-token auth/scopes, tool dispatch to CLI subprocesses, request/time/output limits. |
| `src/streams.rs` | Named stream add/list helpers stored in app config. |
| `src/time_utils.rs` | Shared date/time parsing and formatting helpers. |
| `dist/` | Release tarballs/checksums for Linux x86_64, arm64, armhf, riscv64, plus `dist/README.txt`. |
| `Cargo.toml` / `Cargo.lock` | Dependency manifest and locked graph. |

## Persistent data and defaults

Default config directory: `$HOME/.config/radio-rust`.

| File | Purpose |
| --- | --- |
| `radio-rust.json` | App config: fade/playback defaults, named streams, time signal, Icecast, MCP port/token hashes, planner settings including timezone and optional custom plan. Contains secrets; written atomically with `0600`. |
| `schedule.sqlite` | One-shot queue and cron tables (`schedule_entries`, `cron_entries`, `cron_runs`). Legacy JSON schedules are imported once. |
| `programs.sqlite` | Independent public programs catalog (`programs`, `program_exceptions`, `special_programs`); not read by playback. |
| `planner.sqlite` | Planner media index (`tracks` with `main`/`musiketan` sources) and recent selection history. |
| `radio-fm.sock` | Service control socket; defaults to `$XDG_RUNTIME_DIR/radio-fm.sock`, falling back to the config directory. Mode `0600`. |

Most commands accept overrides: `--config`, `--db` (schedule DB), programs
commands use `--db` for `programs.sqlite`, and `--socket`. Planner-generated
schedule rows carry a unique `planner_key`; automatic horizon sync runs inside
the service. Planner output defaults to a `LISTEK` directory configured by the
operator, writing daily `escaleta.md` and M3U8/XSPF playlists.

Schedule entries in SQLite are the single queue consumed by both one-shot
commands and the service. Cron rules and planner output are materialized into
that queue so fade/playback behavior stays consistent. Cron materialization and
queue insertion must remain transactional.

## Behavior notes worth preserving

- Planner uses explicit `planner.timezone` (IANA name, default `Europe/Madrid`) for day boundaries, slot timestamps, DST handling, and escaleta headers; other features use machine-local times (program exports include local UTC offsets).
- XSPF entries with relative local paths resolve relative to the playlist file.
- Supported extensions are defined in `src/types.rs` (`mp3`, `aac`, `flac`,
  `ogg`, `opus`, `wav`, `m4a`, `xspf`). Scanning does not follow symlinks.
- Planner folder grouping, slots, source conditions, segments, ratios, priority cycles, and date overrides are driven by `planner.plan`; when absent, built-in defaults reproduce the station profile, including the 2026-12-24..2027-01-06 GABONAK override. Validate plans on config load/save and keep listener defaults backward compatible.
- Planner folder rotation is intentionally balanced: consecutive tracks avoid the same folder and every non-empty folder is represented regularly. A multi-segment slot calculates each boundary from the block's actual start/end, so a long track crossing a boundary can overlap the next segment's start and is replaced with a normal fade.
- Planner language classification is derived from the configured `language_group` at library load, not from the persisted `tracks.euskera` column.
- `service run` is a foreground loop; control commands talk to it via the Unix
  socket. MCP deliberately refuses long-running commands (`service run`,
  `schedule run`, `icecast start`, `icecast stream`, `mcp run`).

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
  CLI args via MCP, child output capture, XSPF file size/track count, directory
  scans, config/import files, and socket commands.
- Keep playback sources validated before passing them to GStreamer. Icecast
  accepts HTTP only (no silent HTTPS downgrade carelessness); validate endpoints
  and mount/device values.
- Avoid symlink traversal and stack exhaustion in recursive media walks.

## Working conventions

- Source code, identifiers, comments, CLI output, and docs are in English;
  Basque/Spanish terms appear only as domain content (e.g. `LISTEK`,
  `escaleta`, `MUSIKETAN`, program names).
- Keep CLI behavior documented in `CLI.md` and MCP behavior/scopes in `MCP.md`
  in sync with code changes.
- When adding a persisted field, use serde defaults and preserve backwards
  compatibility; add SQLite columns idempotently (see existing
  `ALTER TABLE ... ADD COLUMN` migrations in `schedule.rs` and `planner.rs`) and
  cover migrations with unit tests.
- Check `git status` before editing. Avoid committing generated `target/`,
  runtime databases/config, credentials, or release artifacts unless a release
  task explicitly requires them.
