use anyhow::{Context, Result, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use crate::icecast::{poll_icecast_stream, start_icecast_device_stream, stop_icecast_stream};
use crate::playback::{
    build_playbin_from_source, expand_playback_sources, resolve_effective_audio,
    validate_playback_source,
};
use crate::schedule::{
    count_schedule_entries, load_latest_schedule_entry_at_or_before,
    load_next_schedule_entry, load_next_schedule_entry_excluding, remove_schedule_entry,
    take_due_overlay_entries, validate_volume,
};
use crate::time_utils::{format_rfc3339, local_now, timestamp_millis};
use crate::types::{
    DEFAULT_FADE_IN_SECS, DEFAULT_FADE_OUT_SECS, EntryKind, FADE_TICK_MS, LiveOverrides,
    LiveVolumeFade, LiveVolumeFadeDirection, LiveVolumeFadeRequest, SERVICE_TICK_MS,
    ScheduleEntry, ServiceDirective, ServiceState,
};

const MAX_SERVICE_COMMAND_BYTES: usize = 1024;
const SERVICE_SOCKET_TIMEOUT: Duration = Duration::from_millis(100);
const MAX_SERVICE_COMMANDS_PER_TICK: usize = 8;
const ICECAST_RETRY_DELAY: Duration = Duration::from_secs(5);
const STALE_ENTRY_GRACE_MS: i64 = 5_000;
const NEXT_LOOKUP_INTERVAL: Duration = Duration::from_millis(100);
const QUEUE_REFRESH_INTERVAL: Duration = Duration::from_secs(1);
const STREAM_RETRY_MIN: Duration = Duration::from_millis(500);
const STREAM_RETRY_MAX: Duration = Duration::from_secs(10);
const STREAM_STABLE_AFTER: Duration = Duration::from_secs(5);
const OVERLAY_LOOKUP_INTERVAL: Duration = Duration::from_millis(100);
const OVERLAY_STALE_GRACE_MS: i64 = 5_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlaybackOutcome {
    Completed,
    Preempted,
    Skipped,
    StopAudio,
    StopService,
}

pub fn run_service(db_path: &Path, config_path: &Path, socket_path: &Path) -> Result<()> {
    gst::init().context("Failed to initialize GStreamer")?;
    let listener = bind_service_socket(socket_path)?;
    let mut overrides = LiveOverrides::default();
    let mut state = ServiceState::new();
    let mut icecast_stream = match start_icecast_device_stream(config_path) {
        Ok(stream) => stream,
        Err(error) => {
            eprintln!("Failed to start Icecast device stream: {error:#}");
            None
        }
    };
    let mut icecast_retry_at = Instant::now() + ICECAST_RETRY_DELAY;
    let mut allow_past_chain = false;
    let mut overlays = OverlayState::new();

    println!(
        "Service running. socket={} schedule_db={} config={}",
        socket_path.display(),
        db_path.display(),
        config_path.display()
    );

    'service: loop {
        if state.audio_enabled {
            overlays.poll(db_path);
        } else {
            overlays.stop_all();
        }
        poll_icecast_stream(&mut icecast_stream);
        if icecast_stream.is_none() && Instant::now() >= icecast_retry_at {
            match start_icecast_device_stream(config_path) {
                Ok(stream) => icecast_stream = stream,
                Err(error) => {
                    eprintln!(
                        "Failed to start Icecast device stream; retrying in {}s: {error:#}",
                        ICECAST_RETRY_DELAY.as_secs()
                    );
                }
            }
            icecast_retry_at = Instant::now() + ICECAST_RETRY_DELAY;
        }

        let queued_items = count_schedule_entries(db_path).unwrap_or(0);
        let directive = match process_pending_service_commands(
            &listener,
            &mut overrides,
            &mut state,
            queued_items,
        ) {
            Ok(directive) => directive,
            Err(error) => {
                eprintln!("Ignoring service control error: {error:#}");
                ServiceDirective::Continue
            }
        };
        match directive {
            ServiceDirective::StopService => {
                println!("Service shutdown requested.");
                overlays.stop_all();
                stop_icecast_stream(&mut icecast_stream);
                break 'service;
            }
            ServiceDirective::StopAudio => {
                overlays.stop_all();
                state.now_playing = None;
                state.now_playing_id = None;
            }
            _ => {}
        }

        if !state.audio_enabled {
            state.now_playing = None;
            state.now_playing_id = None;
            allow_past_chain = false;
            thread::sleep(Duration::from_millis(SERVICE_TICK_MS));
            continue;
        }

        let next_entry = match load_next_schedule_entry(db_path) {
            Ok(Some(entry)) => entry,
            Ok(None) => {
                state.now_playing = None;
                state.now_playing_id = None;
                allow_past_chain = false;
                thread::sleep(Duration::from_millis(SERVICE_TICK_MS));
                continue;
            }
            Err(error) => {
                eprintln!("Failed to load next timeline entry: {error:#}");
                thread::sleep(Duration::from_millis(SERVICE_TICK_MS));
                continue;
            }
        };

        let now = local_now();
        if next_entry.at > now {
            let wait = (next_entry.at - now).unsigned_abs();
            thread::sleep(wait.min(Duration::from_millis(SERVICE_TICK_MS)));
            continue;
        }

        let now_ms = timestamp_millis(now);
        let past_chain = allow_past_chain;
        allow_past_chain = false;
        match should_skip_stale_entry(&next_entry, now_ms, past_chain, db_path) {
            Ok(true) => {
                println!(
                    "Skipping stale timeline entry #{} at {} ({})",
                    next_entry.id,
                    format_rfc3339(next_entry.at),
                    next_entry.source
                );
                if let Err(error) = remove_schedule_entry(db_path, next_entry.id) {
                    eprintln!(
                        "Failed to remove stale timeline entry #{}: {error:#}",
                        next_entry.id
                    );
                }
                continue;
            }
            Ok(false) => {}
            Err(error) => eprintln!(
                "Failed to check stale timeline entry #{}: {error:#}",
                next_entry.id
            ),
        }

        state.now_playing = Some(next_entry.source.clone());
        state.now_playing_id = Some(next_entry.id);
        let mut context = ServicePlaybackContext {
            listener: &listener,
            overrides: &mut overrides,
            state: &mut state,
            db_path,
            queued_items,
            last_queue_refresh: Instant::now(),
            icecast_stream: &mut icecast_stream,
            overlays: &mut overlays,
        };
        let outcome = play_entry_with_service_control(&next_entry, &mut context);

        match outcome {
            Ok(PlaybackOutcome::Completed) => {
                allow_past_chain = true;
                if let Err(error) = remove_schedule_entry(db_path, next_entry.id) {
                    eprintln!(
                        "Failed to remove completed timeline entry #{}: {error:#}",
                        next_entry.id
                    );
                }
                println!("Completed and removed #{}", next_entry.id);
            }
            Ok(PlaybackOutcome::Preempted) => {
                if let Err(error) = remove_schedule_entry(db_path, next_entry.id) {
                    eprintln!(
                        "Failed to remove preempted timeline entry #{}: {error:#}",
                        next_entry.id
                    );
                }
                println!("Preempted and removed #{}", next_entry.id);
            }
            Ok(PlaybackOutcome::Skipped) => {
                if let Err(error) = remove_schedule_entry(db_path, next_entry.id) {
                    eprintln!(
                        "Failed to remove skipped timeline entry #{}: {error:#}",
                        next_entry.id
                    );
                }
            }
            Ok(PlaybackOutcome::StopAudio) => {
                if let Err(error) = remove_schedule_entry(db_path, next_entry.id) {
                    eprintln!(
                        "Failed to remove stopped timeline entry #{}: {error:#}",
                        next_entry.id
                    );
                }
                state.audio_enabled = false;
                println!("Playback stopped for #{}", next_entry.id);
            }
            Ok(PlaybackOutcome::StopService) => {
                println!("Service shutdown requested during playback.");
                overlays.stop_all();
                stop_icecast_stream(&mut icecast_stream);
                break 'service;
            }
            Err(error) => {
                eprintln!(
                    "Failed to play #{} {}: {error:#}. Removing failed timeline entry and continuing.",
                    next_entry.id, next_entry.source
                );
                if let Err(remove_error) = remove_schedule_entry(db_path, next_entry.id) {
                    eprintln!(
                        "Failed to remove failed timeline entry #{}: {remove_error:#}",
                        next_entry.id
                    );
                }
            }
        }

        state.now_playing = None;
        state.now_playing_id = None;
    }

    match fs::symlink_metadata(socket_path) {
        Ok(metadata) if metadata.file_type().is_socket() => {
            fs::remove_file(socket_path).with_context(|| {
                format!(
                    "Failed to remove service socket after shutdown: {}",
                    socket_path.display()
                )
            })?;
        }
        Ok(_) => eprintln!(
            "Refusing to remove non-socket path after service shutdown: {}",
            socket_path.display()
        ),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "Failed to inspect service socket path {} after shutdown",
                    socket_path.display()
                )
            });
        }
    }

    Ok(())
}

fn should_skip_stale_entry(
    entry: &ScheduleEntry,
    now_ms: i64,
    allow_past_chain: bool,
    db_path: &Path,
) -> Result<bool> {
    match entry.kind {
        EntryKind::Stream => {
            let latest = load_latest_schedule_entry_at_or_before(db_path, now_ms)?;
            Ok(latest.is_none_or(|latest| latest.id != entry.id))
        }
        EntryKind::File => {
            if allow_past_chain {
                return Ok(false);
            }
            Ok(timestamp_millis(entry.at) < now_ms.saturating_sub(STALE_ENTRY_GRACE_MS))
        }
    }
}

pub fn send_service_command(socket_path: &Path, command: &str) -> Result<String> {
    let mut stream = UnixStream::connect(socket_path).with_context(|| {
        format!(
            "Failed to connect to service socket {}. Is `radio-fm service run` active?",
            socket_path.display()
        )
    })?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .context("Failed to set service command read timeout")?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .context("Failed to set service command write timeout")?;
    stream
        .write_all(format!("{command}\n").as_bytes())
        .context("Failed to send command to service")?;
    stream
        .shutdown(std::net::Shutdown::Write)
        .context("Failed to close service command write side")?;

    let mut response = String::new();
    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        let bytes = reader
            .read_line(&mut line)
            .context("Failed to read response from service")?;
        if bytes == 0 {
            break;
        }
        response.push_str(&line);
    }
    if response.is_empty() {
        response = "error: empty response from service\n".to_string();
    }
    Ok(response)
}

fn bind_service_socket(socket_path: &Path) -> Result<UnixListener> {
    if let Some(parent) = socket_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "Failed to create service socket directory {}",
                parent.display()
            )
        })?;
    }
    match fs::symlink_metadata(socket_path) {
        Ok(metadata) => {
            if !metadata.file_type().is_socket() {
                bail!(
                    "Refusing to remove non-socket path before binding service socket: {}",
                    socket_path.display()
                );
            }
            match UnixStream::connect(socket_path) {
                Ok(_) => bail!(
                    "A radio-fm service is already listening on {}",
                    socket_path.display()
                ),
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::ConnectionRefused | ErrorKind::NotFound
                    ) => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "Failed to determine whether service socket {} is active",
                            socket_path.display()
                        )
                    });
                }
            }
            fs::remove_file(socket_path).with_context(|| {
                format!(
                    "Failed to remove previous socket file {}",
                    socket_path.display()
                )
            })?;
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "Failed to inspect service socket path {}",
                    socket_path.display()
                )
            });
        }
    }
    let listener = UnixListener::bind(socket_path).with_context(|| {
        format!(
            "Failed to bind service control socket at {}",
            socket_path.display()
        )
    })?;
    listener
        .set_nonblocking(true)
        .context("Failed to set service socket non-blocking mode")?;
    fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600)).with_context(|| {
        format!(
            "Failed to restrict permissions on service socket {}",
            socket_path.display()
        )
    })?;
    Ok(listener)
}

fn process_pending_service_commands(
    listener: &UnixListener,
    overrides: &mut LiveOverrides,
    state: &mut ServiceState,
    queued_items: usize,
) -> Result<ServiceDirective> {
    let mut aggregate = ServiceDirective::Continue;
    let mut processed = 0usize;

    loop {
        if processed == MAX_SERVICE_COMMANDS_PER_TICK {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                processed += 1;
                let directive = match handle_service_stream(stream, overrides, state, queued_items)
                {
                    Ok(directive) => directive,
                    Err(error) => {
                        eprintln!("Ignoring service command connection error: {error:#}");
                        continue;
                    }
                };
                aggregate = merge_service_directive(aggregate, directive);
            }
            Err(error) if error.kind() == ErrorKind::WouldBlock => break,
            Err(error) => {
                eprintln!("Service socket accept error: {error:#}");
                break;
            }
        }
    }

    Ok(aggregate)
}

fn merge_service_directive(
    aggregate: ServiceDirective,
    directive: ServiceDirective,
) -> ServiceDirective {
    match (aggregate, directive) {
        (_, ServiceDirective::StopService) | (ServiceDirective::StopService, _) => {
            ServiceDirective::StopService
        }
        (_, ServiceDirective::StopAudio) | (ServiceDirective::StopAudio, _) => {
            ServiceDirective::StopAudio
        }
        (_, ServiceDirective::ReplaceCurrent) | (ServiceDirective::ReplaceCurrent, _) => {
            ServiceDirective::ReplaceCurrent
        }
        (_, ServiceDirective::SkipCurrent) | (ServiceDirective::SkipCurrent, _) => {
            ServiceDirective::SkipCurrent
        }
        _ => ServiceDirective::Continue,
    }
}

fn handle_service_stream(
    mut stream: UnixStream,
    overrides: &mut LiveOverrides,
    state: &mut ServiceState,
    queued_items: usize,
) -> Result<ServiceDirective> {
    stream
        .set_read_timeout(Some(SERVICE_SOCKET_TIMEOUT))
        .context("Failed to set service socket read timeout")?;
    stream
        .set_write_timeout(Some(SERVICE_SOCKET_TIMEOUT))
        .context("Failed to set service socket write timeout")?;
    let mut reader = BufReader::new(
        stream
            .try_clone()
            .context("Failed to clone service stream for reading")?,
    );
    let command = match read_limited_service_command(&mut reader) {
        Ok(command) => command,
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::InvalidData
            ) =>
        {
            return Ok(ServiceDirective::Continue);
        }
        Err(error) => return Err(error).context("Failed reading service command"),
    };

    let (response, directive) =
        handle_service_command(command.trim(), overrides, state, queued_items)?;
    let write_result = stream
        .write_all(response.as_bytes())
        .and_then(|_| stream.flush());
    if let Err(error) = write_result {
        eprintln!("Ignoring service response write error: {error}");
    }
    Ok(directive)
}

fn read_limited_service_command(reader: &mut BufReader<UnixStream>) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            break;
        }
        let take = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |position| position + 1);
        if bytes.len() + take > MAX_SERVICE_COMMAND_BYTES {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "service command is too large",
            ));
        }
        bytes.extend_from_slice(&available[..take]);
        reader.consume(take);
        if bytes.last() == Some(&b'\n') {
            break;
        }
    }
    String::from_utf8(bytes)
        .map_err(|_| std::io::Error::new(ErrorKind::InvalidData, "service command is not UTF-8"))
}

fn handle_service_command(
    command: &str,
    overrides: &mut LiveOverrides,
    state: &mut ServiceState,
    queued_items: usize,
) -> Result<(String, ServiceDirective)> {
    if command.is_empty() {
        return Ok((
            "error: empty command\n".to_string(),
            ServiceDirective::Continue,
        ));
    }

    let mut parts = command.split_whitespace();
    let Some(name) = parts.next() else {
        return Ok((
            "error: empty command\n".to_string(),
            ServiceDirective::Continue,
        ));
    };

    match name {
        "status" => {
            let now_playing = state.now_playing.as_deref().unwrap_or("none");
            let now_id = state
                .now_playing_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| "none".to_string());
            let override_volume = overrides
                .volume
                .map(|value| format!("{value:.2}"))
                .unwrap_or_else(|| "none".to_string());
            let override_mute = overrides
                .mute
                .map(|value| value.to_string())
                .unwrap_or_else(|| "none".to_string());
            let live_fade = overrides
                .active_fade
                .map(|fade| {
                    format!(
                        "{:.2}->{:.2}/{}s",
                        fade.from_volume,
                        fade.to_volume,
                        fade.duration.as_secs()
                    )
                })
                .unwrap_or_else(|| "none".to_string());
            let audio = if state.audio_enabled {
                "enabled"
            } else {
                "stopped"
            };
            let response = format!(
                "ok: running audio={audio} now_playing_id={now_id} now_playing={now_playing} queued_items={queued_items} override_volume={override_volume} override_mute={override_mute} live_fade={live_fade}\n"
            );
            Ok((response, ServiceDirective::Continue))
        }
        "play" => {
            state.audio_enabled = true;
            Ok((
                "ok: audio playback enabled\n".to_string(),
                ServiceDirective::Continue,
            ))
        }
        "set-volume" => {
            let Some(value_text) = parts.next() else {
                return Ok((
                    "error: missing value. usage: set-volume <0.0..1.0>\n".to_string(),
                    ServiceDirective::Continue,
                ));
            };
            let value: f64 = match value_text.parse() {
                Ok(value) => value,
                Err(_) => {
                    return Ok((
                        "error: invalid volume value\n".to_string(),
                        ServiceDirective::Continue,
                    ));
                }
            };
            if validate_volume(value).is_err() {
                return Ok((
                    "error: volume must be between 0.0 and 1.0\n".to_string(),
                    ServiceDirective::Continue,
                ));
            }
            overrides.volume = Some(value);
            overrides.active_fade = None;
            overrides.fade_request = None;
            if value > 0.0 {
                overrides.fade_return_volume = Some(value);
            }
            Ok((
                format!("ok: override volume set to {value:.2}\n"),
                ServiceDirective::Continue,
            ))
        }
        "fade-in" | "fade-out" => {
            let default_seconds = if name == "fade-in" {
                DEFAULT_FADE_IN_SECS
            } else {
                DEFAULT_FADE_OUT_SECS
            };
            let duration = match parse_live_fade_duration(parts.next(), default_seconds) {
                Ok(duration) => duration,
                Err(message) => return Ok((message, ServiceDirective::Continue)),
            };
            if state.now_playing.is_none() {
                return Ok((
                    "error: no current audio to fade\n".to_string(),
                    ServiceDirective::Continue,
                ));
            }
            let direction = if name == "fade-in" {
                LiveVolumeFadeDirection::In
            } else {
                LiveVolumeFadeDirection::Out
            };
            overrides.fade_request = Some(LiveVolumeFadeRequest {
                direction,
                duration,
            });
            Ok((
                format!("ok: {name} requested over {}s\n", duration.as_secs()),
                ServiceDirective::Continue,
            ))
        }
        "mute" => {
            let mode = parts.next().unwrap_or("on");
            let value = match mode {
                "on" | "true" | "1" => true,
                "off" | "false" | "0" => false,
                _ => {
                    return Ok((
                        "error: usage mute [on|off]\n".to_string(),
                        ServiceDirective::Continue,
                    ));
                }
            };
            overrides.mute = Some(value);
            overrides.active_fade = None;
            overrides.fade_request = None;
            Ok((
                format!("ok: override mute set to {value}\n"),
                ServiceDirective::Continue,
            ))
        }
        "skip" => Ok((
            "ok: skip requested\n".to_string(),
            ServiceDirective::SkipCurrent,
        )),
        "stop" => {
            state.audio_enabled = false;
            overrides.active_fade = None;
            overrides.fade_request = None;
            Ok((
                "ok: audio playback stopped\n".to_string(),
                ServiceDirective::StopAudio,
            ))
        }
        "shutdown" => Ok((
            "ok: service shutdown requested\n".to_string(),
            ServiceDirective::StopService,
        )),
        "help" => Ok((
            "ok: commands: status | play | stop | set-volume <0.0..1.0> | fade-in [seconds] | fade-out [seconds] | mute [on|off] | skip | shutdown\n"
                .to_string(),
            ServiceDirective::Continue,
        )),
        _ => Ok((
            "error: unknown command. use: status | play | stop | set-volume <0.0..1.0> | fade-in [seconds] | fade-out [seconds] | mute [on|off] | skip | shutdown\n".to_string(),
            ServiceDirective::Continue,
        )),
    }
}

fn parse_live_fade_duration(
    value: Option<&str>,
    default_seconds: u64,
) -> std::result::Result<Duration, String> {
    let Some(value) = value else {
        return Ok(Duration::from_secs(default_seconds));
    };
    let seconds = value
        .parse::<u64>()
        .map_err(|_| "error: usage fade-in [seconds] | fade-out [seconds]\n".to_string())?;
    Ok(Duration::from_secs(seconds))
}

struct ActiveOverlay {
    id: u64,
    source: String,
    volume: f64,
    mute: bool,
    fade_in_ms: u64,
    fade_out_ms: u64,
    playbin: gst::Element,
    started_at: Instant,
}

struct OverlayState {
    active: Vec<ActiveOverlay>,
    last_lookup: Option<Instant>,
}

impl OverlayState {
    fn new() -> Self {
        Self {
            active: Vec::new(),
            last_lookup: None,
        }
    }

    fn poll(&mut self, db_path: &Path) {
        self.active.retain_mut(poll_active_overlay);
        if self
            .last_lookup
            .is_none_or(|at| at.elapsed() >= OVERLAY_LOOKUP_INTERVAL)
        {
            self.last_lookup = Some(Instant::now());
            let now_ms = timestamp_millis(local_now());
            match take_due_overlay_entries(db_path, now_ms, OVERLAY_STALE_GRACE_MS) {
                Ok((entries, skipped_stale)) => {
                    if skipped_stale > 0 {
                        eprintln!(
                            "Skipped {skipped_stale} stale overlay entry(ies) after restart/catch-up"
                        );
                    }
                    for entry in entries {
                        match start_overlay_pipeline(&entry) {
                            Ok(overlay) => {
                                println!(
                                    "Starting overlay #{} {} on top of current audio",
                                    entry.id, entry.source
                                );
                                self.active.push(overlay);
                            }
                            Err(error) => eprintln!(
                                "Failed to start overlay #{} {}: {error:#}. Main audio continues.",
                                entry.id, entry.source
                            ),
                        }
                    }
                }
                Err(error) => eprintln!("Failed to query overlay entries: {error:#}"),
            }
        }
    }

    fn stop_all(&mut self) {
        for overlay in self.active.drain(..) {
            let _ = overlay.playbin.set_state(gst::State::Null);
        }
    }
}

fn start_overlay_pipeline(entry: &ScheduleEntry) -> Result<ActiveOverlay> {
    validate_volume(entry.volume)?;
    validate_playback_source(&entry.source)?;
    let playbin = build_playbin_from_source(&entry.source)?;
    let (volume, mute) = (entry.volume, entry.mute);
    playbin.set_property("mute", mute);
    let initial_gain = if entry.fade_in_ms > 0 && !mute {
        0.0
    } else {
        1.0
    };
    playbin.set_property(
        "volume",
        if mute {
            0.0
        } else {
            (volume * initial_gain).clamp(0.0, 1.0)
        },
    );
    if let Err(error) = playbin.set_state(gst::State::Playing) {
        let _ = playbin.set_state(gst::State::Null);
        return Err(error).context("Failed to set overlay playback state to Playing");
    }
    Ok(ActiveOverlay {
        id: entry.id,
        source: entry.source.clone(),
        volume,
        mute,
        fade_in_ms: entry.fade_in_ms,
        fade_out_ms: entry.fade_out_ms,
        playbin,
        started_at: Instant::now(),
    })
}

fn poll_active_overlay(overlay: &mut ActiveOverlay) -> bool {
    let Some(bus) = overlay.playbin.bus() else {
        let _ = overlay.playbin.set_state(gst::State::Null);
        eprintln!(
            "Stopping overlay #{} {} because it has no message bus",
            overlay.id, overlay.source
        );
        return false;
    };

    let mut keep = true;
    let mut messages = 0;
    while messages < 8 {
        let Some(message) = bus.timed_pop(gst::ClockTime::ZERO) else {
            break;
        };
        messages += 1;
        use gst::MessageView;
        match message.view() {
            MessageView::Eos(..) => {
                let _ = overlay.playbin.set_state(gst::State::Null);
                println!("Completed overlay #{} {}", overlay.id, overlay.source);
                keep = false;
                break;
            }
            MessageView::Error(err) => {
                let src = err
                    .src()
                    .map(|s| s.path_string().to_string())
                    .unwrap_or_else(|| "unknown".to_string());
                let _ = overlay.playbin.set_state(gst::State::Null);
                eprintln!(
                    "Overlay #{} {} error from {src}: {}. Main audio continues.",
                    overlay.id,
                    overlay.source,
                    err.error()
                );
                keep = false;
                break;
            }
            _ => {}
        }
    }

    if keep {
        let mut gain: f64 = 1.0;
        if overlay.fade_in_ms > 0 {
            let elapsed_ms = overlay.started_at.elapsed().as_millis() as f64;
            gain = gain.min((elapsed_ms / overlay.fade_in_ms as f64).min(1.0));
        }
        if overlay.fade_out_ms > 0 {
            if let (Some(duration), Some(position)) = (
                overlay.playbin.query_duration::<gst::ClockTime>(),
                overlay.playbin.query_position::<gst::ClockTime>(),
            ) {
                let duration_ns = duration.nseconds();
                let position_ns = position.nseconds();
                if duration_ns > position_ns {
                    let remaining_ms = (duration_ns - position_ns) as f64 / 1_000_000.0;
                    if remaining_ms < overlay.fade_out_ms as f64 {
                        gain = gain.min((remaining_ms / overlay.fade_out_ms as f64).max(0.0));
                    }
                }
            }
        }
        overlay.playbin.set_property("mute", overlay.mute);
        let target = if overlay.mute {
            0.0
        } else {
            (overlay.volume * gain).clamp(0.0, 1.0)
        };
        overlay.playbin.set_property("volume", target);
    }
    keep
}

struct ServicePlaybackContext<'a> {
    listener: &'a UnixListener,
    overrides: &'a mut LiveOverrides,
    state: &'a mut ServiceState,
    db_path: &'a Path,
    queued_items: usize,
    last_queue_refresh: Instant,
    icecast_stream: &'a mut Option<crate::icecast::IcecastStream>,
    overlays: &'a mut OverlayState,
}

impl ServicePlaybackContext<'_> {
    fn poll_runtime(&mut self) {
        self.overlays.poll(self.db_path);
        poll_icecast_stream(self.icecast_stream);
        if self.last_queue_refresh.elapsed() >= QUEUE_REFRESH_INTERVAL {
            self.queued_items = count_schedule_entries(self.db_path).unwrap_or(self.queued_items);
            self.last_queue_refresh = Instant::now();
        }
    }

    fn process_controls(
        &mut self,
        playbin: Option<&gst::Element>,
        label: &str,
    ) -> Result<Option<PlaybackOutcome>> {
        let directive = match process_pending_service_commands(
            self.listener,
            self.overrides,
            self.state,
            self.queued_items,
        ) {
            Ok(directive) => directive,
            Err(error) => {
                eprintln!("Ignoring service control error: {error:#}");
                ServiceDirective::Continue
            }
        };
        match directive {
            ServiceDirective::Continue | ServiceDirective::ReplaceCurrent => Ok(None),
            ServiceDirective::SkipCurrent => {
                if let Some(playbin) = playbin {
                    let _ = playbin.set_state(gst::State::Null);
                }
                self.overlays.stop_all();
                println!("Skip requested for {}", label);
                Ok(Some(PlaybackOutcome::Skipped))
            }
            ServiceDirective::StopAudio => {
                if let Some(playbin) = playbin {
                    let _ = playbin.set_state(gst::State::Null);
                }
                self.overlays.stop_all();
                println!("Stop requested for {}", label);
                Ok(Some(PlaybackOutcome::StopAudio))
            }
            ServiceDirective::StopService => {
                if let Some(playbin) = playbin {
                    let _ = playbin.set_state(gst::State::Null);
                }
                self.overlays.stop_all();
                Ok(Some(PlaybackOutcome::StopService))
            }
        }
    }
}

fn play_entry_with_service_control(
    entry: &ScheduleEntry,
    context: &mut ServicePlaybackContext<'_>,
) -> Result<PlaybackOutcome> {
    validate_volume(entry.volume)?;
    match entry.kind {
        EntryKind::Stream => play_stream_with_service_control(entry, context),
        EntryKind::File => {
            let sources = expand_playback_sources(&entry.source)?;
            for (index, source) in sources.iter().enumerate() {
                context.state.now_playing = Some(source.clone());
                let fade_in_ms = if index == 0 { entry.fade_in_ms } else { 0 };
                let fade_out_ms = if index + 1 == sources.len() {
                    entry.fade_out_ms
                } else {
                    0
                };
                let outcome = play_file_source_with_service_control(
                    entry,
                    source,
                    fade_in_ms,
                    fade_out_ms,
                    context,
                )?;
                if outcome != PlaybackOutcome::Completed {
                    return Ok(outcome);
                }
            }
            Ok(PlaybackOutcome::Completed)
        }
    }
}

fn play_file_source_with_service_control(
    entry: &ScheduleEntry,
    source: &str,
    fade_in_ms: u64,
    fade_out_ms: u64,
    context: &mut ServicePlaybackContext<'_>,
) -> Result<PlaybackOutcome> {
    validate_playback_source(source)?;
    let playbin = build_playbin_from_source(source)?;
    set_initial_audio(&playbin, entry, *context.overrides, fade_in_ms);
    playbin
        .set_state(gst::State::Playing)
        .context("Failed to set file playback state to Playing")?;
    let started_at = Instant::now();
    let label = format!("#{}", entry.id);
    println!(
        "Playing {} file {} (fade-in {}ms, fade-out {}ms, volume {:.2}, mute {})",
        label, source, fade_in_ms, fade_out_ms, entry.volume, entry.mute
    );

    let bus = playbin.bus().context("Pipeline has no message bus")?;
    let tick = gst::ClockTime::from_mseconds(FADE_TICK_MS);
    let mut next_lookup_at = Instant::now();
    let mut next_preempt: Option<ScheduleEntry> = None;

    loop {
        context.poll_runtime();
        if let Some(outcome) = context.process_controls(Some(&playbin), &label)? {
            return Ok(outcome);
        }

        if Instant::now() >= next_lookup_at {
            next_preempt = load_next_schedule_entry_excluding(context.db_path, entry.id)
                .ok()
                .flatten()
                .filter(|next| next.kind == EntryKind::Stream || next.hard);
            next_lookup_at = Instant::now() + NEXT_LOOKUP_INTERVAL;
        }
        let now_ms = timestamp_millis(local_now());
        let preempt_remaining_ms = next_preempt.as_ref().and_then(|next| {
            let remaining = timestamp_millis(next.at) - now_ms;
            if remaining <= 0 {
                Some(0)
            } else if remaining <= entry.fade_out_ms as i64 {
                Some(remaining)
            } else {
                None
            }
        });
        if next_preempt
            .as_ref()
            .is_some_and(|next| timestamp_millis(next.at) <= now_ms)
        {
            let _ = playbin.set_state(gst::State::Null);
            println!(
                "Preempting {} for exact timeline entry at {}",
                label,
                format_rfc3339(next_preempt.as_ref().expect("checked next entry").at)
            );
            return Ok(PlaybackOutcome::Preempted);
        }

        if let Some(message) = bus.timed_pop(tick) {
            use gst::MessageView;
            match message.view() {
                MessageView::Eos(..) => {
                    let _ = playbin.set_state(gst::State::Null);
                    return Ok(PlaybackOutcome::Completed);
                }
                MessageView::Error(err) => {
                    let src = err
                        .src()
                        .map(|s| s.path_string().to_string())
                        .unwrap_or_else(|| "unknown".to_string());
                    let _ = playbin.set_state(gst::State::Null);
                    bail!("Playback error from {src}: {}", err.error());
                }
                _ => {}
            }
        }

        let mut gain: f64 = 1.0;
        if fade_in_ms > 0 {
            let elapsed_ms = started_at.elapsed().as_millis() as f64;
            gain = gain.min((elapsed_ms / fade_in_ms as f64).min(1.0));
        }
        if fade_out_ms > 0 {
            if let (Some(duration), Some(position)) = (
                playbin.query_duration::<gst::ClockTime>(),
                playbin.query_position::<gst::ClockTime>(),
            ) {
                let duration_ns = duration.nseconds();
                let position_ns = position.nseconds();
                if duration_ns > position_ns {
                    let remaining_ms = (duration_ns - position_ns) as f64 / 1_000_000.0;
                    if remaining_ms < fade_out_ms as f64 {
                        gain = gain.min((remaining_ms / fade_out_ms as f64).max(0.0));
                    }
                }
            }
        }
        if let Some(remaining_ms) = preempt_remaining_ms {
            let preempt_gain = if entry.fade_out_ms == 0 {
                0.0
            } else {
                (remaining_ms.max(0) as f64 / entry.fade_out_ms as f64).min(1.0)
            };
            gain = gain.min(preempt_gain);
        }
        set_playback_volume(&playbin, entry, context.overrides, gain);
    }
}

fn play_stream_with_service_control(
    entry: &ScheduleEntry,
    context: &mut ServicePlaybackContext<'_>,
) -> Result<PlaybackOutcome> {
    let mut retry_delay = STREAM_RETRY_MIN;
    loop {
        let attempt_started = Instant::now();
        match play_stream_once(entry, context) {
            Ok(outcome) => return Ok(outcome),
            Err(error) => {
                eprintln!(
                    "Stream #{} {} failed: {error:#}; reconnecting",
                    entry.id, entry.source
                );
                if attempt_started.elapsed() >= STREAM_STABLE_AFTER {
                    retry_delay = STREAM_RETRY_MIN;
                }
                if let Some(outcome) =
                    wait_before_stream_retry(entry, context, retry_delay)?
                {
                    return Ok(outcome);
                }
                retry_delay = (retry_delay * 2).min(STREAM_RETRY_MAX);
            }
        }
    }
}

fn play_stream_once(
    entry: &ScheduleEntry,
    context: &mut ServicePlaybackContext<'_>,
) -> Result<PlaybackOutcome> {
    validate_playback_source(&entry.source)?;
    let playbin = build_playbin_from_source(&entry.source)?;
    set_initial_audio(&playbin, entry, *context.overrides, entry.fade_in_ms);
    playbin
        .set_state(gst::State::Playing)
        .context("Failed to set stream playback state to Playing")?;
    let started_at = Instant::now();
    let label = format!("#{}", entry.id);
    println!(
        "Playing {} stream {} (fade-in {}ms, fade-out {}ms, volume {:.2}, mute {})",
        label, entry.source, entry.fade_in_ms, entry.fade_out_ms, entry.volume, entry.mute
    );

    let bus = playbin.bus().context("Pipeline has no message bus")?;
    let tick = gst::ClockTime::from_mseconds(FADE_TICK_MS);
    let mut next_lookup_at = Instant::now();
    let mut next_entry: Option<ScheduleEntry> = None;

    loop {
        context.poll_runtime();
        if let Some(outcome) = context.process_controls(Some(&playbin), &label)? {
            return Ok(outcome);
        }

        if Instant::now() >= next_lookup_at {
            next_entry = load_next_schedule_entry_excluding(context.db_path, entry.id)
                .ok()
                .flatten();
            next_lookup_at = Instant::now() + NEXT_LOOKUP_INTERVAL;
        }
        let now_ms = timestamp_millis(local_now());
        let next_remaining_ms = next_entry.as_ref().map(|next| timestamp_millis(next.at) - now_ms);
        if next_remaining_ms.is_some_and(|remaining| remaining <= 0) {
            let _ = playbin.set_state(gst::State::Null);
            println!("Preempting stream {} for next timeline entry", label);
            return Ok(PlaybackOutcome::Preempted);
        }

        if let Some(message) = bus.timed_pop(tick) {
            use gst::MessageView;
            match message.view() {
                MessageView::Eos(..) => {
                    let _ = playbin.set_state(gst::State::Null);
                    bail!("stream ended");
                }
                MessageView::Error(err) => {
                    let src = err
                        .src()
                        .map(|s| s.path_string().to_string())
                        .unwrap_or_else(|| "unknown".to_string());
                    let _ = playbin.set_state(gst::State::Null);
                    bail!("playback error from {src}: {}", err.error());
                }
                _ => {}
            }
        }

        let mut gain: f64 = 1.0;
        if entry.fade_in_ms > 0 {
            let elapsed_ms = started_at.elapsed().as_millis() as f64;
            gain = gain.min((elapsed_ms / entry.fade_in_ms as f64).min(1.0));
        }
        if let Some(remaining_ms) = next_remaining_ms {
            if remaining_ms <= entry.fade_out_ms as i64 {
                let preempt_gain = if entry.fade_out_ms == 0 {
                    0.0
                } else {
                    (remaining_ms.max(0) as f64 / entry.fade_out_ms as f64).min(1.0)
                };
                gain = gain.min(preempt_gain);
            }
        }
        set_playback_volume(&playbin, entry, context.overrides, gain);
    }
}

fn wait_before_stream_retry(
    entry: &ScheduleEntry,
    context: &mut ServicePlaybackContext<'_>,
    delay: Duration,
) -> Result<Option<PlaybackOutcome>> {
    let label = format!("#{}", entry.id);
    let wait_until = Instant::now() + delay;
    let mut next_lookup_at = Instant::now();
    loop {
        context.poll_runtime();
        if let Some(outcome) = context.process_controls(None, &label)? {
            return Ok(Some(outcome));
        }
        if Instant::now() >= next_lookup_at {
            let now_ms = timestamp_millis(local_now());
            if let Some(next) = load_next_schedule_entry_excluding(context.db_path, entry.id)
                .ok()
                .flatten()
                && timestamp_millis(next.at) <= now_ms
            {
                return Ok(Some(PlaybackOutcome::Preempted));
            }
            next_lookup_at = Instant::now() + NEXT_LOOKUP_INTERVAL;
        }
        let now = Instant::now();
        if now >= wait_until {
            return Ok(None);
        }
        thread::sleep(
            wait_until
                .saturating_duration_since(now)
                .min(Duration::from_millis(SERVICE_TICK_MS)),
        );
    }
}

fn set_initial_audio(
    playbin: &gst::Element,
    entry: &ScheduleEntry,
    overrides: LiveOverrides,
    fade_in_ms: u64,
) {
    let (volume, mute) = resolve_effective_audio(entry.volume, entry.mute, overrides);
    playbin.set_property("mute", mute);
    let gain = if fade_in_ms > 0 && !mute { 0.0 } else { 1.0 };
    let target = if mute {
        0.0
    } else {
        (volume * gain).clamp(0.0, 1.0)
    };
    playbin.set_property("volume", target);
}

fn set_playback_volume(
    playbin: &gst::Element,
    entry: &ScheduleEntry,
    overrides: &mut LiveOverrides,
    gain: f64,
) {
    let gain = gain.clamp(0.0, 1.0);
    let (base_volume, base_mute) = resolve_effective_audio(entry.volume, entry.mute, *overrides);
    let current_actual = playbin
        .property::<f64>("volume")
        .clamp(0.0, 1.0);

    if let Some(request) = overrides.fade_request.take() {
        let effective_gain = gain.max(0.0001);
        let from_volume = (current_actual / effective_gain).clamp(0.0, 1.0);
        let to_volume = match request.direction {
            LiveVolumeFadeDirection::In => {
                overrides.mute = Some(false);
                overrides
                    .fade_return_volume
                    .or_else(|| overrides.volume.filter(|volume| *volume > 0.0))
                    .unwrap_or(base_volume)
            }
            LiveVolumeFadeDirection::Out => {
                let (effective_volume, effective_mute) =
                    resolve_effective_audio(entry.volume, entry.mute, *overrides);
                if !effective_mute && effective_volume > 0.0 {
                    overrides.fade_return_volume = Some(effective_volume);
                }
                0.0
            }
        };
        overrides.active_fade = Some(LiveVolumeFade {
            started_at: Instant::now(),
            duration: request.duration,
            from_volume,
            to_volume,
        });
    }

    let _ = base_mute;
    let effective_volume = update_live_volume_fade(overrides).unwrap_or(base_volume);
    let (_, effective_mute) = resolve_effective_audio(entry.volume, entry.mute, *overrides);
    playbin.set_property("mute", effective_mute);
    let volume = if effective_mute {
        0.0
    } else {
        (effective_volume * gain).clamp(0.0, 1.0)
    };
    playbin.set_property("volume", volume);
}

fn update_live_volume_fade(overrides: &mut LiveOverrides) -> Option<f64> {
    let fade = overrides.active_fade?;
    let ratio = if fade.duration.is_zero() {
        1.0
    } else {
        (fade.started_at.elapsed().as_secs_f64() / fade.duration.as_secs_f64()).min(1.0)
    };
    let volume = fade.from_volume + ((fade.to_volume - fade.from_volume) * ratio);

    if ratio >= 1.0 {
        overrides.active_fade = None;
        overrides.volume = Some(fade.to_volume);
        if fade.to_volume > 0.0 {
            overrides.fade_return_volume = Some(fade.to_volume);
        }
    }

    Some(volume)
}

#[cfg(test)]
mod tests {
    use super::{bind_service_socket, handle_service_command, should_skip_stale_entry};
    use crate::types::{LiveOverrides, ServiceState};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;

    fn unique_socket_path() -> PathBuf {
        std::env::temp_dir().join(format!(
            "radio-fm-service-socket-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock is after UNIX epoch")
                .as_nanos()
        ))
    }

    #[test]
    fn streams_are_resumed_only_when_they_are_the_latest_past_entry() {
        let path = std::env::temp_dir().join(format!(
            "radio-fm-service-stale-test-{}-{}.sqlite",
            std::process::id(),
            time::OffsetDateTime::now_utc().unix_timestamp_nanos()
        ));
        let now = time::OffsetDateTime::now_utc();
        let conn = crate::schedule::open_schedule_db(&path).expect("open schedule db");
        conn.execute_batch(&format!(
            "INSERT INTO schedule_entries
                (file, at_unix_ms, at_rfc3339, fade_in_secs, fade_out_secs, volume, mute, kind, hard)
             VALUES
                ('https://example.invalid/live.ogg', {}, '{}', 0, 0, 1.0, 0, 'stream', 1),
                ('/tmp/song.mp3', {}, '{}', 0, 0, 1.0, 0, 'file', 0);",
            crate::time_utils::timestamp_millis(now) - 10_000,
            crate::time_utils::format_rfc3339(now - time::Duration::seconds(10)),
            crate::time_utils::timestamp_millis(now) - 5_000,
            crate::time_utils::format_rfc3339(now - time::Duration::seconds(5)),
        ))
        .expect("insert entries");
        drop(conn);

        let entries = crate::schedule::load_schedule(&path).expect("load schedule");
        let stream = entries.entries[0].clone();
        let file = entries.entries[1].clone();
        let now_ms = crate::time_utils::timestamp_millis(now);
        assert!(should_skip_stale_entry(&stream, now_ms, false, &path).expect("check stream"));
        assert!(!should_skip_stale_entry(&file, now_ms, false, &path).expect("check file in grace"));
        assert!(should_skip_stale_entry(&file, now_ms + 10_000, false, &path).expect("check stale file"));

        let conn = crate::schedule::open_schedule_db(&path).expect("reopen schedule db");
        conn.execute("DELETE FROM schedule_entries WHERE kind = 'file'", [])
            .expect("remove file entry");
        drop(conn);
        assert!(!should_skip_stale_entry(&stream, now_ms, false, &path).expect("resume active stream"));
        assert!(!should_skip_stale_entry(&file, now_ms, true, &path).expect("allow past chain"));

        std::fs::remove_file(path).expect("remove test db");
    }

    #[test]
    fn socket_status_and_validation_commands_respond() {
        let mut overrides = LiveOverrides::default();
        let mut state = ServiceState::new();
        let (response, _) = handle_service_command("status", &mut overrides, &mut state, 3)
            .expect("status command");
        assert!(response.contains("queued_items=3"));
        let (response, _) = handle_service_command("set-volume 2", &mut overrides, &mut state, 0)
            .expect("invalid volume");
        assert!(response.contains("error:"));
        let (response, directive) = handle_service_command("skip", &mut overrides, &mut state, 0)
            .expect("skip command");
        assert!(response.contains("skip"));
        assert_eq!(directive, crate::types::ServiceDirective::SkipCurrent);
    }

    #[test]
    fn refuses_to_replace_an_active_service_socket() {
        let path = unique_socket_path();
        let listener = UnixListener::bind(&path).expect("bind active test socket");

        assert!(bind_service_socket(&path).is_err());
        assert!(UnixStream::connect(&path).is_ok());

        drop(listener);
        std::fs::remove_file(path).expect("remove active test socket");
    }

    #[test]
    fn replaces_a_stale_service_socket() {
        let path = unique_socket_path();
        let stale_listener = UnixListener::bind(&path).expect("bind stale test socket");
        drop(stale_listener);

        let listener = bind_service_socket(&path).expect("replace stale test socket");
        assert!(UnixStream::connect(&path).is_ok());

        drop(listener);
        std::fs::remove_file(path).expect("remove replacement test socket");
    }
}
