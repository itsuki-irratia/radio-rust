use anyhow::{Context, Result, bail};
use rusqlite::{OptionalExtension, params};
use gstreamer as gst;
use gstreamer::prelude::*;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};
use time::SignedDuration;

use crate::cron::sync_cron_schedule;
use crate::icecast::{poll_icecast_stream, start_icecast_device_stream, stop_icecast_stream};
use crate::planner::sync_planner_schedule;
use crate::playback::{
    PlaybackStart, apply_live_audio_state, build_playbin_from_source, expand_playback_sources,
    is_remote_media_source, resolve_effective_audio, start_playbin_at_offset,
    validate_playback_source,
};
use crate::schedule::{
    count_schedule_entries, load_next_schedule_entry, open_schedule_db, remove_schedule_entry,
    validate_volume,
};
use crate::time_signal::{due_time_signal_tick, load_time_signal_config};
use crate::time_utils::{local_now, since_duration};
use crate::types::{
    DEFAULT_FADE_IN_SECS, DEFAULT_FADE_OUT_SECS, FADE_TICK_MS, LiveOverrides, LiveVolumeFade,
    LiveVolumeFadeDirection, LiveVolumeFadeRequest, SERVICE_TICK_MS, ScheduleEntry,
    ServiceDirective, ServiceState,
};

const MAX_SERVICE_COMMAND_BYTES: usize = 1024;
const SERVICE_SOCKET_TIMEOUT: Duration = Duration::from_millis(100);
const MAX_SERVICE_COMMANDS_PER_TICK: usize = 8;
const ICECAST_RETRY_DELAY: Duration = Duration::from_secs(5);
const PLANNER_SYNC_INTERVAL: Duration = Duration::from_secs(30);

pub fn run_service(db_path: &Path, config_path: &Path, socket_path: &Path) -> Result<()> {
    gst::init().context("Failed to initialize GStreamer")?;
    let listener = bind_service_socket(socket_path)?;
    let mut overrides = LiveOverrides::default();
    let mut state = ServiceState::new();
    let mut last_time_signal_tick: Option<i64> = None;
    let mut time_signal_overlays = Vec::new();
    let mut last_planner_sync: Option<Instant> = None;
    let mut icecast_stream = match start_icecast_device_stream(config_path) {
        Ok(stream) => stream,
        Err(error) => {
            eprintln!("Failed to start Icecast device stream: {error:#}");
            None
        }
    };
    let mut icecast_retry_at = Instant::now() + ICECAST_RETRY_DELAY;

    println!(
        "Service running. socket={} schedule_db={} config={}",
        socket_path.display(),
        db_path.display(),
        config_path.display()
    );

    loop {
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
        if last_planner_sync.is_none_or(|at| at.elapsed() >= PLANNER_SYNC_INTERVAL) {
            match sync_planner_schedule(db_path, config_path) {
                Ok(report) if report.did_work() => {
                    println!(
                        "Planner generated {} date(s) and {} schedule entries",
                        report.generated_dates.len(),
                        report.inserted_entries
                    );
                }
                Ok(_) => {}
                Err(error) => eprintln!("Planner sync failed: {error:#}"),
            }
            last_planner_sync = Some(Instant::now());
        }
        sync_cron_schedule(db_path)?;
        let queued_items = count_schedule_entries(db_path)?;
        let next_entry = load_next_schedule_entry(db_path)?;

        let directive = process_pending_service_commands(
            &listener,
            &mut overrides,
            &mut state,
            queued_items,
        )?;
        match directive {
            ServiceDirective::Continue
            | ServiceDirective::SkipCurrent
            | ServiceDirective::ReplaceCurrent => {}
            ServiceDirective::StopAudio => {
                stop_time_signal_overlays(&mut time_signal_overlays);
            }
            ServiceDirective::StopService => {
                println!("Service shutdown requested.");
                stop_time_signal_overlays(&mut time_signal_overlays);
                stop_icecast_stream(&mut icecast_stream);
                break;
            }
        }

        let now = local_now();
        let next_due = next_entry.filter(|entry| entry.at <= now);
        if state.audio_enabled {
            maybe_start_time_signal_overlay(
                config_path,
                next_due.as_ref().map(|entry| entry.file.as_str()),
                &mut last_time_signal_tick,
                &mut time_signal_overlays,
            );
        }
        poll_time_signal_overlays(&mut time_signal_overlays);

        let Some(entry) = next_due.filter(|_| state.audio_enabled) else {
            state.now_playing = None;
            state.now_playing_id = None;
            thread::sleep(std::time::Duration::from_millis(SERVICE_TICK_MS));
            continue;
        };

        state.now_playing = Some(entry.file.clone());
        state.now_playing_id = Some(entry.id);

        let mut playback_context = ServicePlaybackContext {
            listener: &listener,
            overrides: &mut overrides,
            state: &mut state,
            db_path,
            config_path,
            queued_items,
            last_time_signal_tick: &mut last_time_signal_tick,
            time_signal_overlays: &mut time_signal_overlays,
            icecast_stream: &mut icecast_stream,
        };
        let outcome = match play_entry_with_service_control(&entry, &mut playback_context) {
            Ok(outcome) => outcome,
            Err(error) => {
                eprintln!(
                    "Failed to play #{} {}: {error:#}. Removing failed schedule entry and continuing.",
                    entry.id, entry.file
                );
                remove_schedule_entry(db_path, entry.id).with_context(|| {
                    format!("Failed to remove failed schedule entry #{}", entry.id)
                })?;
                state.now_playing = None;
                state.now_playing_id = None;
                continue;
            }
        };

        match outcome {
            ServiceDirective::Continue
            | ServiceDirective::SkipCurrent
            | ServiceDirective::ReplaceCurrent => {
                remove_schedule_entry(db_path, entry.id)?;
                if outcome == ServiceDirective::ReplaceCurrent {
                    println!("Replaced and removed #{}", entry.id);
                } else {
                    println!("Completed and removed #{}", entry.id);
                }
            }
            ServiceDirective::StopService => {
                println!("Service shutdown requested during playback.");
                stop_time_signal_overlays(&mut time_signal_overlays);
                stop_icecast_stream(&mut icecast_stream);
                break;
            }
            ServiceDirective::StopAudio => {
                stop_time_signal_overlays(&mut time_signal_overlays);
                println!("Playback stopped for #{}", entry.id);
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
            Err(error) => return Err(error).context("Service socket accept failed"),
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
            let value: f64 = value_text
                .parse()
                .with_context(|| format!("Invalid volume value: {value_text}"))?;
            validate_volume(value)?;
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
        "skip" => Ok(("ok: skip requested\n".to_string(), ServiceDirective::SkipCurrent)),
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

struct ServicePlaybackContext<'a> {
    listener: &'a UnixListener,
    overrides: &'a mut LiveOverrides,
    state: &'a mut ServiceState,
    db_path: &'a Path,
    config_path: &'a Path,
    queued_items: usize,
    last_time_signal_tick: &'a mut Option<i64>,
    time_signal_overlays: &'a mut Vec<TimeSignalOverlay>,
    icecast_stream: &'a mut Option<crate::icecast::IcecastStream>,
}

fn play_entry_with_service_control(
    entry: &ScheduleEntry,
    context: &mut ServicePlaybackContext<'_>,
) -> Result<ServiceDirective> {
    validate_volume(entry.volume)?;
    let start_offset = scheduled_start_offset(entry);
    let sources = expand_playback_sources(&entry.file)?;

    for (index, source) in sources.iter().enumerate() {
        context.state.now_playing = Some(source.clone());
        let outcome = play_source_with_service_control(
            entry,
            source,
            if index == 0 { entry.fade_in_secs } else { 0 },
            if index + 1 == sources.len() {
                entry.fade_out_secs
            } else {
                0
            },
            if index == 0 {
                start_offset
            } else {
                Duration::ZERO
            },
            context,
        )?;

        if outcome != ServiceDirective::Continue {
            return Ok(outcome);
        }
    }

    Ok(ServiceDirective::Continue)
}

fn play_source_with_service_control(
    entry: &ScheduleEntry,
    source: &str,
    fade_in_secs: u64,
    fade_out_secs: u64,
    start_offset: Duration,
    context: &mut ServicePlaybackContext<'_>,
) -> Result<ServiceDirective> {
    validate_playback_source(source)?;

    let playbin = build_playbin_from_source(source)?;
    apply_live_audio_state(
        &playbin,
        fade_in_secs,
        entry.volume,
        entry.mute,
        *context.overrides,
    );

    if start_playbin_at_offset(&playbin, source, start_offset)? == PlaybackStart::PastEnd {
        println!(
            "Skipping #{} because offset {}s is past the end",
            entry.id,
            start_offset.as_secs()
        );
        return Ok(ServiceDirective::Continue);
    }
    let label = format!("#{}", entry.id);
    println!(
        "Playing {} {} (offset {}s, fade-in {}s, fade-out {}s, volume {:.2}, mute {})",
        label,
        source,
        start_offset.as_secs(),
        fade_in_secs,
        fade_out_secs,
        entry.volume,
        entry.mute
    );

    let bus = playbin.bus().context("Pipeline has no message bus")?;
    let fade_tick = gst::ClockTime::from_mseconds(FADE_TICK_MS);
    let fade_in_start = Instant::now()
        .checked_sub(start_offset)
        .unwrap_or_else(Instant::now);
    let mut fade_out_start: Option<Instant> = None;

    loop {
        poll_icecast_stream(context.icecast_stream);
        maybe_start_time_signal_overlay(
            context.config_path,
            Some(source),
            context.last_time_signal_tick,
            context.time_signal_overlays,
        );
        poll_time_signal_overlays(context.time_signal_overlays);

        let directive = process_pending_service_commands(
            context.listener,
            context.overrides,
            context.state,
            context.queued_items,
        )?;
        match directive {
            ServiceDirective::Continue => {}
            ServiceDirective::SkipCurrent => {
                playbin
                    .set_state(gst::State::Null)
                    .context("Failed to stop pipeline on skip request")?;
                stop_time_signal_overlays(context.time_signal_overlays);
                println!("Skip requested for {}", label);
                return Ok(ServiceDirective::SkipCurrent);
            }
            ServiceDirective::StopAudio => {
                playbin
                    .set_state(gst::State::Null)
                    .context("Failed to stop pipeline on audio stop request")?;
                stop_time_signal_overlays(context.time_signal_overlays);
                println!("Stop requested for {}", label);
                return Ok(ServiceDirective::StopAudio);
            }
            ServiceDirective::StopService => {
                playbin
                    .set_state(gst::State::Null)
                    .context("Failed to stop pipeline on shutdown request")?;
                stop_time_signal_overlays(context.time_signal_overlays);
                return Ok(ServiceDirective::StopService);
            }
            ServiceDirective::ReplaceCurrent => {
                fade_out_pipeline(
                    &playbin,
                    Duration::from_secs(entry.fade_out_secs),
                    current_playbin_volume(&playbin),
                );
                println!("Schedule replacement requested for {}", label);
                return Ok(ServiceDirective::ReplaceCurrent);
            }
        }

        if let Some(replacement) = pending_replacement(
            context.db_path,
            entry.id,
            is_remote_media_source(source),
            entry.fade_out_secs,
        )? {
            fade_out_pipeline(
                &playbin,
                replacement.fade_out_duration,
                current_playbin_volume(&playbin),
            );
            println!("{} is replacing {}", replacement.label, label);
            return Ok(ServiceDirective::ReplaceCurrent);
        }

        if let Some(message) = bus.timed_pop(fade_tick) {
            use gst::MessageView;
            match message.view() {
                MessageView::Eos(..) => break,
                MessageView::Error(err) => {
                    let src = err
                        .src()
                        .map(|s| s.path_string().to_string())
                        .unwrap_or_else(|| "unknown".to_string());
                    playbin
                        .set_state(gst::State::Null)
                        .context("Failed to stop GStreamer pipeline after playback error")?;
                    bail!("Playback error from {src}: {}", err.error());
                }
                _ => {}
            }
        }

        apply_pending_live_volume_fade_request(
            &playbin,
            context.overrides,
            entry.volume,
            entry.mute,
        );

        let (effective_volume, effective_mute) =
            resolve_effective_audio(entry.volume, entry.mute, *context.overrides);
        let target_volume = if effective_mute {
            0.0
        } else {
            effective_volume
        };
        playbin.set_property("mute", effective_mute);

        if fade_out_start.is_none() && fade_in_secs > 0 && !effective_mute {
            let ratio = (fade_in_start.elapsed().as_secs_f64() / fade_in_secs as f64).min(1.0);
            playbin.set_property("volume", target_volume * ratio);
        }

        if fade_out_secs > 0 && fade_out_start.is_none() {
            if let (Some(duration), Some(position)) = (
                playbin.query_duration::<gst::ClockTime>(),
                playbin.query_position::<gst::ClockTime>(),
            ) {
                let duration_ns = duration.nseconds();
                let position_ns = position.nseconds();
                if duration_ns > position_ns {
                    let remaining_secs = (duration_ns - position_ns) as f64 / 1_000_000_000.0;
                    if remaining_secs <= fade_out_secs as f64 {
                        fade_out_start = Some(Instant::now());
                    }
                }
            }
        }

        if let Some(live_volume) = update_live_volume_fade(context.overrides) {
            playbin.set_property("volume", live_volume);
        } else if let Some(started) = fade_out_start {
            let ratio = (started.elapsed().as_secs_f64() / fade_out_secs as f64).min(1.0);
            playbin.set_property("volume", target_volume * (1.0 - ratio));
        } else if fade_in_secs == 0 || effective_mute {
            playbin.set_property("volume", target_volume);
        }
    }

    playbin
        .set_state(gst::State::Null)
        .context("Failed to stop GStreamer pipeline")?;
    Ok(ServiceDirective::Continue)
}

fn apply_pending_live_volume_fade_request(
    playbin: &gst::Element,
    overrides: &mut LiveOverrides,
    base_volume: f64,
    base_mute: bool,
) {
    let Some(request) = overrides.fade_request.take() else {
        return;
    };

    let from_volume = current_playbin_volume(playbin);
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
                resolve_effective_audio(base_volume, base_mute, *overrides);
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

fn current_playbin_volume(playbin: &gst::Element) -> f64 {
    playbin.property::<f64>("volume").clamp(0.0, 1.0)
}

struct PendingReplacement {
    label: String,
    fade_out_duration: Duration,
}

fn is_normal_music_path(file: &str) -> bool {
    file.contains("/DANA/MUSIKE/") || file.contains("/MUSIKE_PROGRAMAK/MUSIKETAN/")
}

fn is_hard_scheduled_entry(entry: &ScheduleEntry) -> bool {
    if entry.planner_key.is_some() {
        return false;
    }
    let file = &entry.file;
    if file.starts_with("http://") || file.starts_with("https://") {
        return true;
    }
    !is_normal_music_path(file)
}

fn pending_replacement(
    db_path: &Path,
    current_id: u64,
    current_is_stream: bool,
    current_fade_out_secs: u64,
) -> Result<Option<PendingReplacement>> {
    let now = local_now();
    let now_ms = now
        .unix_timestamp()
        .checked_mul(1000)
        .and_then(|ms| ms.checked_add(i64::from(now.millisecond())))
        .context("Current timestamp out of range")?;
    sync_cron_schedule(db_path)?;
    let conn = open_schedule_db(db_path)?;
    let current_id = i64::try_from(current_id).context("Schedule id is too large for SQLite")?;

    let candidate = if current_is_stream {
        let row = conn
            .query_row(
                "SELECT id, at_unix_ms, fade_in_secs, file
                 FROM schedule_entries
                 WHERE id != ?1
                 ORDER BY at_unix_ms ASC, id ASC
                 LIMIT 1",
                params![current_id],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                },
            )
            .optional()
            .context("Failed to query next stream replacement entry")?;
        row
    } else {
        let mut stmt = conn
            .prepare(
                "SELECT id, at_unix_ms, fade_in_secs, file
                 FROM schedule_entries
                 WHERE id != ?1 AND planner_key IS NULL
                 ORDER BY at_unix_ms ASC, id ASC",
            )
            .context("Failed to prepare fixed programme query")?;
        let rows = stmt
            .query_map(params![current_id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .context("Failed to query fixed programme entries")?;
        let mut found = None;
        for row in rows {
            let candidate = row.context("Failed to read fixed programme entry")?;
            if is_hard_scheduled_entry(&ScheduleEntry {
                id: u64::try_from(candidate.0).unwrap_or(0),
                file: candidate.3.clone(),
                at: time::OffsetDateTime::UNIX_EPOCH,
                fade_in_secs: u64::try_from(candidate.2).unwrap_or(0),
                fade_out_secs: 0,
                volume: 1.0,
                mute: false,
                planner_key: None,
            }) {
                found = Some(candidate);
                break;
            }
        }
        found
    };

    let Some((entry_id, entry_at_ms, entry_fade_in_secs, _file)) = candidate else {
        return Ok(None);
    };
    let entry_fade_in_secs = u64::try_from(entry_fade_in_secs).unwrap_or(0);
    let fade_secs = if current_is_stream {
        if current_fade_out_secs > 0 {
            current_fade_out_secs
        } else {
            DEFAULT_FADE_OUT_SECS
        }
    } else if entry_fade_in_secs > 0 {
        entry_fade_in_secs
    } else if current_fade_out_secs > 0 {
        current_fade_out_secs
    } else {
        DEFAULT_FADE_OUT_SECS
    };
    let fade_ms = i64::try_from(fade_secs)
        .ok()
        .and_then(|seconds| seconds.checked_mul(1000))
        .unwrap_or(i64::MAX);
    if entry_at_ms > now_ms.saturating_add(fade_ms) {
        return Ok(None);
    }
    let remaining_ms = (entry_at_ms - now_ms).max(0).min(fade_ms) as u64;
    Ok(Some(PendingReplacement {
        label: format!("Scheduled item #{}", entry_id),
        fade_out_duration: Duration::from_millis(remaining_ms),
    }))
}

struct TimeSignalOverlay {
    source: String,
    playbin: gst::Element,
}

fn maybe_start_time_signal_overlay(
    config_path: &Path,
    current_source: Option<&str>,
    last_tick: &mut Option<i64>,
    overlays: &mut Vec<TimeSignalOverlay>,
) {
    let now = local_now();
    let config = match load_time_signal_config(config_path) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("Failed to load Greenwich time signal config: {error:#}");
            return;
        }
    };
    let Some(tick) = due_time_signal_tick(&config, now, *last_tick) else {
        return;
    };

    *last_tick = Some(tick);
    if !config.streams && current_source.is_some_and(is_remote_media_source) {
        if let Some(source) = current_source {
            println!(
                "Skipping Greenwich time signal for tick {tick} because stream is playing: {source}"
            );
        }
        return;
    }

    let Some(source) = config.source else {
        return;
    };

    let sources = match expand_playback_sources(&source) {
        Ok(sources) => sources,
        Err(error) => {
            eprintln!("Failed to expand Greenwich time signal {source}: {error:#}");
            return;
        }
    };

    for source in sources {
        match start_time_signal_overlay(&source) {
            Ok(overlay) => {
                println!("Playing Greenwich time signal overlay {source} for tick {tick}");
                overlays.push(overlay);
            }
            Err(error) => {
                eprintln!("Failed to play Greenwich time signal {source}: {error:#}. Continuing.");
            }
        }
    }
}

fn start_time_signal_overlay(source: &str) -> Result<TimeSignalOverlay> {
    validate_playback_source(source)?;
    let playbin = build_playbin_from_source(source)?;
    playbin.set_property("volume", 1.0f64);
    playbin.set_property("mute", false);
    playbin
        .set_state(gst::State::Playing)
        .context("Failed to set Greenwich time signal overlay to Playing")?;
    Ok(TimeSignalOverlay {
        source: source.to_string(),
        playbin,
    })
}

fn poll_time_signal_overlays(overlays: &mut Vec<TimeSignalOverlay>) {
    overlays.retain_mut(|overlay| {
        let Some(bus) = overlay.playbin.bus() else {
            let _ = overlay.playbin.set_state(gst::State::Null);
            eprintln!(
                "Stopping Greenwich time signal overlay {} because it has no message bus",
                overlay.source
            );
            return false;
        };

        let mut keep = true;
        while let Some(message) = bus.timed_pop(gst::ClockTime::ZERO) {
            use gst::MessageView;
            match message.view() {
                MessageView::Eos(..) => {
                    let _ = overlay.playbin.set_state(gst::State::Null);
                    println!("Completed Greenwich time signal overlay {}", overlay.source);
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
                        "Greenwich time signal overlay error from {src} for {}: {}",
                        overlay.source,
                        err.error()
                    );
                    keep = false;
                    break;
                }
                _ => {}
            }
        }

        keep
    });
}

fn stop_time_signal_overlays(overlays: &mut Vec<TimeSignalOverlay>) {
    for overlay in overlays.drain(..) {
        let _ = overlay.playbin.set_state(gst::State::Null);
    }
}

fn scheduled_start_offset(entry: &ScheduleEntry) -> Duration {
    // Full music tracks always start at 0, even when a preceding track ends a
    // little late; this prevents trimming the beginning of the next song.
    if entry.planner_key.is_some() || is_normal_music_path(&entry.file) {
        return Duration::ZERO;
    }
    let elapsed = since_duration(entry.at, local_now());
    if elapsed <= Duration::from_secs(5) {
        Duration::ZERO
    } else {
        elapsed
    }
}

fn fade_out_pipeline(playbin: &gst::Element, duration: Duration, start_volume: f64) {
    if duration.is_zero() || start_volume <= 0.0 {
        let _ = playbin.set_state(gst::State::Null);
        return;
    }

    let started = Instant::now();
    loop {
        let ratio = (started.elapsed().as_secs_f64() / duration.as_secs_f64()).min(1.0);
        playbin.set_property("volume", start_volume * (1.0 - ratio));
        if ratio >= 1.0 {
            break;
        }
        let remaining = duration.saturating_sub(started.elapsed());
        thread::sleep(remaining.min(Duration::from_millis(20)));
    }
    let _ = playbin.set_state(gst::State::Null);
}

#[cfg(test)]
mod tests {
    use super::{bind_service_socket, is_hard_scheduled_entry};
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

    fn test_schedule_entry(file: &str, planner_key: Option<&str>) -> crate::types::ScheduleEntry {
        crate::types::ScheduleEntry {
            id: 1,
            file: file.to_string(),
            at: time::OffsetDateTime::UNIX_EPOCH,
            fade_in_secs: 5,
            fade_out_secs: 5,
            volume: 1.0,
            mute: false,
            planner_key: planner_key.map(str::to_string),
        }
    }

    #[test]
    fn only_programmes_and_streams_can_interrupt_music() {
        let music = test_schedule_entry(
            "/media/itsuki/KAMARIE/DANA/MUSIKE/SOUL/SOUL_CLASSICS_3 04.mp3",
            Some("2026-12-19:soul:0001"),
        );
        let filler = test_schedule_entry(
            "/media/itsuki/KAMARIE/DANA/MUSIKE/GABONAK/GABONAK_5 289.mp3",
            None,
        );
        let program = test_schedule_entry(
            "/media/itsuki/KAMARIE/DANA/PROGRAMAK/3- IÑAKIGAZ BERBETAN/21- IÑAKIGAZ BERBETAN - PEDRO LASPIUR SAN PEDRO.mp3",
            None,
        );
        let stream = test_schedule_entry(
            "https://server12.mediasector.es/listen/bizkaia_irratia/bizkaiairratia.mp3",
            None,
        );
        assert!(!is_hard_scheduled_entry(&music));
        assert!(!is_hard_scheduled_entry(&filler));
        assert!(is_hard_scheduled_entry(&program));
        assert!(is_hard_scheduled_entry(&stream));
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
