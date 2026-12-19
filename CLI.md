# radio-fm CLI

## Build and run

```bash
cd /home/projects/radio-rust
cargo build
```

Run commands with:

```bash
cargo run -- <COMMAND>
```

Or use the built binary directly:

```bash
./target/debug/radio-fm <COMMAND>
```

## Commands

### Global help

```bash
cargo run -- --help
```

### Scan audio files

Recursively scans a folder for supported audio files (symbolic links are not
followed):
`mp3`, `aac`, `flac`, `ogg`, `opus`, `wav`, `m4a`, `xspf`.

```bash
cargo run -- scan /path/to/music
```

JSON output:

```bash
cargo run -- scan /path/to/music --json
```

### Scheduler

The default schedule database is:

```text
$HOME/.config/radio-rust/schedule.sqlite
```

The public programs catalog is stored separately in:

```text
$HOME/.config/radio-rust/programs.sqlite
```

Use `--db /path/to/programs.sqlite` with `programs` commands to select another
catalog database.

You can override it with `--db /path/to/schedule.sqlite`.
App configuration is stored separately in:

```text
$HOME/.config/radio-rust/radio-rust.json
```

You can override it for config-aware commands with `--config /path/to/radio-rust.json`.
The program writes newly created or updated configuration files with owner-only
permissions (`0600`), because they can contain the Icecast password and hashed
MCP-token records.
The default scheduled fade duration is stored separately from playback volume
settings:

```json
{
  "fade": {
    "duration": 5
  },
  "playback": {
    "default_volume": 1.0,
    "default_mute": false
  },
  "mcp": {
    "enabled": false,
    "port": 3333,
    "tokens": []
  }
}
```
If a schedule database does not exist yet and a legacy JSON schedule file is present
beside it, the entries are imported once into SQLite.

#### Add scheduled song

```bash
cargo run -- schedule add "/path/to/song.mp3" --at "2026-05-10 22:30:00"
```

With custom fade/volume/mute:

```bash
cargo run -- schedule add "/path/to/song.mp3" \
  --at "2026-05-10T22:30:00+02:00" \
  --fade-in 5 \
  --fade-out 7 \
  --volume 0.4 \
  --mute
```

XSPF playlists can be scheduled too. Local relative entries inside the playlist are resolved
relative to the playlist file:

```bash
cargo run -- schedule add "/path/to/playlist.xspf" --at "2026-05-10 22:45:00"
```

#### List schedule

```bash
cargo run -- schedule list
```

Show one local calendar day:

```bash
cargo run -- schedule list --day today
cargo run -- schedule list --day 2026-05-10
```

Show a local date range:

```bash
cargo run -- schedule list --from 2026-05-10 --to 2026-05-12
```

JSON output:

```bash
cargo run -- schedule list --json
cargo run -- schedule list --day today --json
cargo run -- schedule list --from 2026-05-10 --to 2026-05-12 --json
```

#### Run scheduler

Starts a loop that:
1. waits for the next schedule time
2. plays the track with its fade/volume/mute settings
3. removes it from the schedule database

```bash
cargo run -- schedule run
```

### Cron schedules

Cron schedules use the same five fields as a Linux crontab:

```text
minute hour day-of-month month day-of-week
```

Supported field forms include `*`, comma lists, ranges, and steps such as
`*/15`, `1,2,5`, `mon-fri`, and `9-17/2`. Month and weekday names are accepted.

Add the Bizkaia stream every Monday and Tuesday at 13:00:

```bash
cargo run -- cron add "https://server12.mediasector.es/listen/bizkaia_irratia/bizkaiairratia.mp3" \
  --expr "0 13 * * mon-tue"
```

List cron schedules:

```bash
cargo run -- cron list
```

Remove a cron schedule:

```bash
cargo run -- cron remove 1
```

Cron schedules are stored in the same SQLite database. The service materializes the
next matching cron occurrence into the normal one-shot schedule queue, so
scheduled replacement/fade behavior stays the same.

### Planner

The planner builds a continuous music schedule and keeps the schedule queue
populated automatically while `service run` is active. It indexes the music
folder, measures audio durations, writes daily escaletas and M3U8/XSPF
playlists, and inserts one schedule entry per song with fades.

Configure the music library, output folder, and planner timezone (the index is
stored in `$HOME/.config/radio-rust/planner.sqlite`):

```bash
cargo run -- planner configure \
  --music-dir "/media/itsuki/KAMARIE/DANA/MUSIKE" \
  --musiketan-dir "/mnt/witsuki/emisiorako-prest/MUSIKE_PROGRAMAK/MUSIKETAN" \
  --lists-dir "/media/itsuki/KAMARIE/DANA/LISTEK" \
  --horizon-days 2 --repeat-days 7 \
  --timezone Europe/Madrid
```

`planner.timezone` accepts an IANA timezone and defaults to
`Europe/Madrid`. It is used consistently for day boundaries, slot timestamps,
DST handling, and the escaleta header.

`--musiketan-dir` is optional. When configured, its audio files are indexed
separately (source `musiketan`) and are not mixed into the normal main source.
The MP4 files in `MUSIKETAN` are ignored because radio-rust only indexes its
supported audio extensions.

All group selections rotate folders in balanced rounds instead of drawing the
whole block from one large folder: consecutive tracks do not come from the same
folder, and each non-empty folder is represented evenly. This applies to every
balanced group, ratio selection, priority mix, and the segment pools of a
multi-segment block.

#### Custom planner plans

The built-in default plan reproduces the station's weekly grid. Folder groups,
slot timetable, weekday applicability, segment timing, and selection ratios
can be overridden through the optional `planner.plan` object in
`radio-rust.json`. `planner plan show` prints the merged effective plan, including a top-level
`timezone` field, and can be used as a starting template:

```bash
cargo run -- planner plan show --config /path/to/radio-rust.json > plan.json
cargo run -- planner configure --plan-file plan.json
cargo run -- planner configure --timezone UTC
cargo run -- planner validate
```

When importing a plan file, its top-level `timezone` is applied unless the
explicit `--timezone` argument is also given.

Plan fields:

- `folder_groups`: map of group names to arrays of top-level folder names
  relative to `music_dir` (or `musiketan_dir` for the Musiketan source).
- `slots`: ordered list of slot definitions. Each has `id`, `name`, `start`,
  `end`, `days` (`mon`–`sun`), optional `requires_source` or `without_source`
  (`main` or `musiketan`), and one or more `segments`.
- Each segment has `share` (segments must total `1.0`), `source`, and a
  `selection`:
  - `{"type":"balanced","groups":["group1"]}` or
    `{"type":"balanced","all_folders":true}`
  - `{"type":"priority_mix","priority":["..."],"other":["..."],"priority_count":3,"cycle_length":4}`
  - `{"type":"ratio","primary":["euskera"],"primary_ratio":0.4,"secondary":["group2_other"]}`
- `language_group`: optional folder group used for the escaleta language label.
  The built-in default plan uses `euskera`; custom plans can set it or omit it
  (omitting or setting `null` disables the label).
- `date_overrides`: optional list of date-range overrides with `from`/`to`
  (`YYYY-MM-DD`, inclusive), `ignore_repeat_days` (boolean), and `slots` using
  the same slot schema. Overrides replace the normal grid on matching dates.
  The built-in default plan has the Gabonak override described below.
- `keep_full_tracks` (boolean, default `true`): keeps every selected song
  complete. A track may cross a nominal slot/segment boundary; the next
  selection starts when the current track ends, and the schedule carries the
  actual track end across slots and days. In this mode planner entries use
  `fade_in_secs=0`/`fade_out_secs=0`; the service lets every normal music
  track play to natural EOS (no scheduled-time cut), even across block and
  midnight boundaries. Only a fixed scheduled programme file (outside the
  music library) or an external stream entry may interrupt the current song,
  using an elegant fade-out (`fade_in_secs` of the incoming fixed entry, 5 s
  by default). Manually inserted music fillers are treated as normal music
  and are never cut. Set `false` only to restore the old fixed-boundary
  cutting behaviour.
- A plan file produced by `planner plan show` also includes `timezone`; that
  value is imported unless `--timezone` overrides it.

Plan validation rejects duplicate slot IDs, overlapping active slots, overlapping
date overrides, invalid times/dates, missing group/source references, invalid
ratios/shares, and malformed condition fields. `planner validate` checks the
effective config, and config loads/saves validate the planner plan and timezone.
Escaleta weekday names and column headings remain Spanish; slot display names
are configurable.

Scan or refresh the library index. MP3 files use a fast header/Xing duration
parser; other supported audio formats fall back to `ffprobe`:

```bash
cargo run -- planner scan
cargo run -- planner scan --force
```

Enable or disable automatic planner synchronization:

```bash
cargo run -- planner enable
cargo run -- planner disable
```

Inspect planner configuration and index status:

```bash
cargo run -- planner status
cargo run -- planner status --json
```

Generate and preview one day without writing schedule or history changes:

```bash
cargo run -- planner generate --date 2026-12-18 --dry-run
```

Generate and publish one day immediately:

```bash
cargo run -- planner generate --date 2026-12-18
```

Run the same horizon check manually (the service runs this every 30 seconds):

```bash
cargo run -- planner sync
```

Default built-in weekly grid (Europe/Madrid):

| Time | Content |
|---|---|
| 00:00–01:00 | Group 01 calm night |
| 01:00–07:00 | Group 01, prioritizing BANDAS SONORAS, MUSICA CLASICA and JAZZ |
| 07:00–13:00 | Group 02, 40 % EUSKAL MUSIKA / 60 % other styles, counting songs and rounding |
| Mon–Thu 13:00–15:07 | Reserved for Bizkaia Irratia stream (external cron rule) |
| Fri–Sun 13:00–15:07 | Group 02 |
| Mon–Thu 15:07–17:00 | Sobremesa: SIESTODROMUE, TRANKI, TERCERA EDAD |
| Mon–Thu 17:00–20:00 | Musiketan mix: 80 % of the block time from `musiketan_dir`, 20 % Group 03 |
| Mon–Thu 20:00–22:00 | Group 03 |
| Fri–Sun 15:07–17:07 | Sobremesa: SIESTODROMUE, TRANKI, TERCERA EDAD |
| Fri–Sun 17:07–22:00 | Group 03 |
| 22:00–24:00 | Group 01 calm night |

On Monday–Thursday when `musiketan_dir` is not configured, the default
without-source slots fill the normal 15:07–17:07 Sobremesa and 17:07–22:00 Group
03 blocks instead.

In the Musiketan block the split is calculated on the actual block start/end
(80 % from `MUSIKETAN`, 20 % from Group 03). Tracks from `MUSIKETAN` are
scheduled first; if a long mix runs past the 80 % boundary, the first Group 03
track starts at the boundary and replaces it with the normal fade.

Recorded programs, cuñas and live directos are intentionally not generated yet.
Planner-created schedule entries carry a unique `planner_key`; the daily
escaleta is written as `<lists-dir>/<YYYY-MM-DD>/escaleta.md` with one
`<slot>.m3u8` and `<slot>.xspf` playlist per block.

### Especial Gabonak (2026-12-24 00:00 → 2027-01-06 24:00)

The built-in default plan has a configurable date override for this season:
`date_overrides` with `from: "2026-12-24"`, `to: "2027-01-06"`,
`ignore_repeat_days: true`, and a single all-day `gabonak-24h` slot selecting
the `gabonak` folder group (`GABONAK`):

- Every day from **2026-12-24 00:00** through **2027-01-06 23:59:59**
  (Europe/Madrid) is a single `gabonak-24h` block using only the `GABONAK`
  folder from the main music library. On 2027-01-07 the normal grid resumes.
- Because `GABONAK` has 3.326 tracks / about 112.3 h, the holiday override
  ignores the cross-day `repeat_days` exclusion (there are no duplicates within
  the same day). Do not try to fill 14 days with a 7-day exclusion window.
- One-off exception applied in `schedule.sqlite`: **2026-12-26 18:00:00**,
  `21- IÑAKIGAZ BERBETAN - PEDRO LASPIUR SAN PEDRO.mp3` from
  `PROGRAMAK/3- IÑAKIGAZ BERBETAN` (duration 5.699,4 s, ends 19:34:59.4;
  manual entry `planner_key=NULL`, followed by GABONAK filler at 19:34:59.4
  and the normal GABONAK entry at 19:35:19.456). This manual exception is not
  encoded in `plan_day`; regenerating 2026-12-26 overwrites it.
- If the effective plan uses the `musiketan` source on a date but
  `musiketan_dir` is unavailable or its index is empty, the planner logs a
  warning and falls back to that day's without-source slots instead of failing
  the whole day. On 2026-12-21..23 the CIFS host `192.168.1.99` was down, so
  those days were generated with Group 03 in the 17:00–22:00 range; regenerate
  them once the MUSIKETAN share is back if the 80 % block is required.

### Public programs calendar

Recurring program listings are stored in a separate `programs.sqlite` database;
the playback service does not read this catalog. Times use the machine's local
timezone. Add a weekly live program, list it, and record a one-date cancellation
or time/name override:

```bash
cargo run -- programs add good-morning-vietnam "GOOD MORNING VIETNAM" \
  --days mon-thu --start 09:09 --end 11:00 --platform "External live"
cargo run -- programs list --json
cargo run -- programs update good-morning-vietnam --platform "External live" --url "https://example.org/live"
cargo run -- programs exception set good-morning-vietnam --date 2026-10-05 --cancel
cargo run -- programs exception set good-morning-vietnam --date 2026-10-06 \
  --start 10:00 --end 12:00 --name "GOOD MORNING VIETNAM (SPECIAL)"
cargo run -- programs exception list --json
cargo run -- programs exception remove good-morning-vietnam 2026-10-06
```

Use `programs special add` for a one-off program on a date not covered by a
weekly recurrence. Exceptions and special programs can also be listed or removed
with their respective subcommands:

```bash
cargo run -- programs special add saturday-special "Saturday Special" \
  --date 2026-10-10 --start 12:00 --end 13:30
cargo run -- programs special list --json
cargo run -- programs special remove saturday-special 2026-10-10
```

An empty quoted value in `programs update` clears optional metadata, for example
`--url ""`.

Export inclusive full calendar months as one JSON file per month. For example,
October through December 2026 produces `2026-10.json`, `2026-11.json`, and
`2026-12.json` in the output directory:

```bash
cargo run -- programs export --from-month 2026-10 --to-month 2026-12 \
  --output-dir /path/to/web/schedule
```

The export expands recurring programs, applies date exceptions, and adds
one-off programs. Event timestamps are RFC3339 values with the local UTC offset.
The exported `origin` is `external_live`, `kind` identifies `recurring`,
`exception`, or `special` entries, and `cancelled` marks cancelled occurrences.
The website can derive upcoming/current/past status from the timestamps.

### Streams

Named streams are stored in `radio-rust.json`, not in the schedule database.

Add or update a stream:

```bash
cargo run -- streams add itsuki-irratia "Itsuki Irratia" "https://irratia.itsuki.freemyip.com/itsuki.opus"
```

List streams:

```bash
cargo run -- streams list
```

JSON output:

```bash
cargo run -- streams list --json
```

### Greenwich time signal

The service can play a configured audio source at minute 00 of each hour. The
source and stream playback behavior are stored in `radio-rust.json`.

Set the signal audio:

```bash
cargo run -- time-signal set-audio "/path/to/pips.mp3"
```

Enable or disable the hourly signal:

```bash
cargo run -- time-signal enable
cargo run -- time-signal disable
```

Disable or re-enable the signal while a remote stream is playing:

```bash
cargo run -- time-signal disable-during-streams
cargo run -- time-signal enable-during-streams
```

Set the same behavior directly. When `streams` is `true`, the time signal plays
over remote streams; when `false`, it is skipped while a remote stream is playing.

```bash
cargo run -- time-signal streams true
cargo run -- time-signal streams false
```

Show the current setting:

```bash
cargo run -- time-signal status
cargo run -- time-signal status --json
```

The aliases `greenwich` and `greenwitch` also work for the top-level command.

### MCP server

`radio-fm` can expose its CLI to an AI agent through a local [Model Context
Protocol (MCP)](https://modelcontextprotocol.io/) Streamable HTTP server.

See [MCP.md](MCP.md) for complete setup, authentication, token scopes, MCP
requests, every supported agent operation, limits, and safety guidance.

### Service controls

Start the foreground scheduler service:

```bash
cargo run -- service run
```

Control the running service through its Unix socket:

```bash
cargo run -- service status
cargo run -- service play
cargo run -- service stop
cargo run -- service set-volume 0.50
cargo run -- service fade-out 5
cargo run -- service fade-in 5
cargo run -- service mute
cargo run -- service unmute
cargo run -- service skip
cargo run -- service shutdown
```

`fade-out` ramps the active playback from its current audible volume to silence.
`fade-in` ramps back from the current audible volume to the previous non-zero
live volume, or to the current scheduled/default volume when there is no previous
live fade target. Both commands default to 5 seconds when no duration is passed.

### Icecast

Icecast connection settings are stored in `radio-rust.json` under the `icecast`
key. The intended production path is to capture the monitor source of the output
device used by the radio and publish that audio to Icecast.
Only `http://` Icecast endpoints (or a bare host and port) are supported by the
current GStreamer pipeline. It rejects `https://` rather than silently sending
the source password without TLS; use a trusted TLS-terminating proxy if HTTPS is
required. Supply only a host and optional port: paths and credentials embedded
in the server URL are rejected.

Configure Icecast:

```bash
cargo run -- icecast configure \
  --server http://example.org:8000 \
  --mount /radio.ogg \
  --username source \
  --password hackme \
  --device alsa_output.name.monitor \
  --name "Radio FM" \
  --description "Scheduled radio output" \
  --genre "Radio" \
  --public
```

Show status:

```bash
cargo run -- icecast status
cargo run -- icecast status --json
```

Enable, disable, or test connectivity:

```bash
cargo run -- icecast enable
cargo run -- icecast disable
cargo run -- icecast test
```

List available monitor sources and set the device to capture:

```bash
cargo run -- icecast devices
cargo run -- icecast set-device alsa_output.name.monitor
```

Start publishing the selected output device to the configured Icecast mount. The
command runs until stopped.

```bash
cargo run -- icecast start
```

When `service run` starts and Icecast is enabled with a device set, the service
starts the same device capture automatically. The `icecast stream <source>`
command is also available for testing a single file or remote URL directly.

### Service mode (recommended for background use)

`service run` keeps a daemon process running and lets you control it from other terminals.

Default socket path:

```text
$XDG_RUNTIME_DIR/radio-fm.sock
```

If `XDG_RUNTIME_DIR` is unavailable, it falls back to
`$HOME/.config/radio-rust/radio-fm.sock`. Pass `--socket` to override either
location.

Start service in foreground:

```bash
cargo run -- service run
```

Start service with custom schedule database and socket:

```bash
cargo run -- service run --db /path/to/schedule.sqlite --config /path/to/radio-rust.json --socket /tmp/radio-fm-custom.sock
```

Service status:

```bash
cargo run -- service status
```

Enable scheduled audio playback in the running service:

```bash
cargo run -- service play
```

The service only plays scheduled items. If playback was stopped and a scheduled item is due,
`service play` starts it from the schedule.

Set live output volume (applies to current and next tracks while service is running):

```bash
cargo run -- service set-volume 0.50
```

Mute and unmute live output:

```bash
cargo run -- service mute
cargo run -- service unmute
```

Skip current track:

```bash
cargo run -- service skip
```

Stop audio playback while keeping the service running:

```bash
cargo run -- service stop
```

Stopped audio stays stopped until `service play`; scheduled items remain in the schedule.

Shut down the service process:

```bash
cargo run -- service shutdown
```

Use a custom socket with control commands:

```bash
cargo run -- service status --socket /tmp/radio-fm-custom.sock
```

When service mode is active, you can still use normal schedule commands from another terminal:

```bash
cargo run -- schedule add "/path/to/song.mp3" --at "2026-05-10 23:00:00"
cargo run -- schedule list
```

The running service reloads the schedule database continuously, so new entries are picked up automatically.

#### Run as a background systemd user service

Build release binary first:

```bash
cargo build --release
```

Create `~/.config/systemd/user/radio-fm.service`:

```ini
[Unit]
Description=radio-fm scheduler service
After=default.target

[Service]
Type=simple
WorkingDirectory=/home/zital/projects/radio-rust
ExecStart=/home/zital/projects/radio-rust/target/release/radio-fm service run --socket /tmp/radio-fm.sock
Restart=always
RestartSec=2

[Install]
WantedBy=default.target
```

Enable and start:

```bash
systemctl --user daemon-reload
systemctl --user enable --now radio-fm.service
```

Check logs:

```bash
journalctl --user -u radio-fm.service -f
```

Stop:

```bash
systemctl --user stop radio-fm.service
```

## Datetime formats for `--at`

Accepted formats:

- RFC3339:
  - `2026-05-10T22:30:00+02:00`
- Local datetime:
  - `2026-05-10 22:30:00`
  - `2026-05-10 22:30`
  - `2026-05-10T22:30:00`
  - `2026-05-10T22:30`

For local datetimes, your machine timezone is used.

## Tips

- Paths with spaces should be quoted:
  - `"/home/zital/The Old Ways (Nights from the Alhambra Live) [3rztcvAlfFw].mp3"`
- Show help for any subcommand:
  - `cargo run -- schedule --help`
  - `cargo run -- schedule add --help`
  - `cargo run -- service --help`
