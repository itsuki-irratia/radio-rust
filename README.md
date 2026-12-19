# radio-fm

`radio-fm` is a Rust audio scheduler for local audio files, XSPF playlists, and remote streams.
It can run one-shot scheduled playback, recurring cron-style radio programming, and a foreground
service with CLI controls for play, stop, mute, volume, and skip.

## Features

- Schedule local audio files, XSPF playlists, and HTTP/HTTPS streams.
- Maintain an independent public programs calendar and export monthly JSON for a website.
- Store schedules and cron rules in SQLite under `$HOME/.config/radio-rust`.
- Store the separate public-program catalog in `programs.sqlite` under the same directory.
- Store app configuration, named streams, fade defaults, and playback defaults in `radio-rust.json`.
- Fade out the currently playing item before scheduled replacement and fade in the new item.
- Fade the running service volume in or out from its current volume.
- Start late scheduled local audio from the calculated playback position.
- Use Linux-style cron expressions for recurring programming.
- Plan and publish a continuous 24 h music schedule with automatic horizon
  refill, track-duration indexing, escaletas and M3U8/XSPF playlists, with
  configurable folder groups, timetable, ratios, and timezone.
- Play a configurable Greenwich time signal at minute 00 of each hour.
- Capture the radio output device and publish it to an Icecast server.
- Control a running service through a Unix socket.
- Expose least-privilege radio controls to local AI agents through MCP; see
  [MCP.md](MCP.md).

## Requirements

- Rust toolchain with Cargo.
- GStreamer runtime and plugins.

Debian/Ubuntu:

```bash
sudo apt update
sudo apt install --yes \
  build-essential git curl pkg-config clang cmake meson ninja-build \
  libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev \
  gstreamer1.0-tools gstreamer1.0-plugins-base gstreamer1.0-plugins-good \
  gstreamer1.0-plugins-bad gstreamer1.0-plugins-ugly gstreamer1.0-libav \
  gstreamer1.0-pipewire \
  pipewire pipewire-pulse libasound2-dev \
  sqlite3 libsqlite3-dev libssl-dev jq
```

Manjaro/Arch:

```bash
sudo pacman -S --needed \
  base-devel git rustup pkgconf clang cmake meson ninja \
  gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad \
  gst-plugins-ugly gst-libav gst-plugin-pipewire \
  pipewire pipewire-pulse alsa-lib \
  sqlite openssl curl jq
```

## Build

Requires Rust 1.89 or newer.

```bash
cargo build
```

For an optimized binary:

```bash
cargo build --release
```

Run commands during development with:

```bash
cargo run -- <COMMAND>
```

Or use the built binary directly:

```bash
./target/debug/radio-fm <COMMAND>
./target/release/radio-fm <COMMAND>
```

## Schedule Playback

Add a one-shot item:

```bash
cargo run -- schedule add "/path/to/song.mp3" --at "2026-05-10 22:30"
```

Schedule a remote stream:

```bash
cargo run -- schedule add "https://server12.mediasector.es/listen/bizkaia_irratia/bizkaiairratia.mp3" --at "19:00"
```

Schedule an XSPF playlist:

```bash
cargo run -- schedule add "/path/to/playlist.xspf" --at "19:14"
```

List scheduled items:

```bash
cargo run -- schedule list
```

## Streams

Add named streams to `radio-rust.json`:

```bash
cargo run -- streams add itsuki-irratia "Itsuki Irratia" "https://irratia.itsuki.freemyip.com/itsuki.opus"
```

List named streams:

```bash
cargo run -- streams list
```

## Greenwich Time Signal

Set the audio used for the hourly time signal:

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
cargo run -- time-signal streams true
cargo run -- time-signal streams false
```

Check the current setting:

```bash
cargo run -- time-signal status
```

## Icecast

Configure an Icecast server in `radio-rust.json`:

```bash
cargo run -- icecast configure \
  --server http://example.org:8000 \
  --mount /radio.ogg \
  --username source \
  --password hackme \
  --name "Radio FM" \
  --genre "Radio"
```

Check the stored settings or test basic TCP connectivity:

```bash
cargo run -- icecast status
cargo run -- icecast test
```

Pick the monitor source for the output device used by the radio, then start
publishing that output to the configured mount:

```bash
cargo run -- icecast devices
cargo run -- icecast set-device alsa_output.name.monitor
cargo run -- icecast start
```

When `radio-fm service run` starts and Icecast is enabled with a device set, the
service starts this device-to-Icecast pipeline automatically.

## Cron Playback

Cron expressions use five Linux crontab-style fields:

```text
minute hour day-of-month month day-of-week
```

Add the Bizkaia stream every Monday and Tuesday at 13:00:

```bash
cargo run -- cron add "https://server12.mediasector.es/listen/bizkaia_irratia/bizkaiairratia.mp3" --expr "0 13 * * mon-tue"
```

Add an XSPF playlist every day at 19:27:

```bash
cargo run -- cron add "/home/zital/the-old-ways.xspf" --expr "27 19 * * *"
```

List cron rules:

```bash
cargo run -- cron list
```

Remove a cron rule:

```bash
cargo run -- cron remove 1
```

## Service Mode

Start the scheduler service:

```bash
cargo run -- service run
```

Control it from another terminal:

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

By default, the app uses `$HOME/.config/radio-rust/schedule.sqlite` for schedules and
`$HOME/.config/radio-rust/radio-rust.json` for configuration. The default control socket is
`$XDG_RUNTIME_DIR/radio-fm.sock`, falling back to
`$HOME/.config/radio-rust/radio-fm.sock` when no XDG runtime directory is
available. These can be changed with `--db`, `--config`, and `--socket`.

## More CLI Details

See `CLI.md` for the fuller command reference, accepted datetime formats, and a systemd user
service example.

## License

This project is licensed under the GNU General Public License version 3.0 only. See `LICENSE`.

## Planner musical

El planner de `radio-rust` mantiene la programación musical 24 h y el schedule
de emisión. Índice y configuración se guardan en `~/.config/radio-rust`; el
detalle de comandos y del esquema de `planner.plan` está en `CLI.md`. La
parrilla y los grupos de carpetas por defecto reproducen la programación
habitual de Itsuki Irratia (de lunes a jueves, de 17:00 a 20:00, el 80 % del
tiempo del bloque se elige de `planner.musiketan_dir` y el 20 % restante del
grupo 03), pero pueden sustituirse con un plan personalizado y una zona horaria
IANA (`planner.timezone`). La selección de carpetas se reparte por rondas
equilibradas: no hay dos pistas seguidas de la misma carpeta y todas las
carpetas no vacías tienen presencia regular. Por defecto
(`planner.plan.keep_full_tracks: true`), cada canción se emite completa hasta su
EOS natural aunque cruce un límite nominal de bloque o de día. Solo un programa
fijo de la parrilla (archivo fuera de la biblioteca musical) o un stream externo
puede interrumpir la canción actual, siempre con fade out elegante de 5 s por
defecto; los rellenos musicales manuales tampoco se cortan.

El plan por defecto incluye una excepción de fechas del **24/12/2026 00:00 al
06/01/2027 23:59** (Europe/Madrid): emite solo la carpeta `GABONAK` en un
bloque `gabonak-24h` (sin exclusión de repetición entre días; el 07/01 vuelve
la parrilla normal). El **26/12/2026 a las 18:00** hay una excepción manual:
`21- IÑAKIGAZ BERBETAN - PEDRO LASPIUR SAN PEDRO.mp3`, seguida de GABONAK
hasta retomar la lista normal.
