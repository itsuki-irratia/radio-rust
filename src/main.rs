mod cli;
mod config;
mod icecast;
mod mcp;
mod playback;
mod schedule;
mod service;
mod time_utils;
mod types;

use anyhow::{Context, Result, bail};
use clap::Parser;

use crate::cli::{
    Cli, Commands, IcecastCommands, McpCommands, McpTokenCommands, ScheduleCommands,
    ServiceCommands,
};
use crate::config::{
    load_app_config, resolve_config_path, resolve_db_path, resolve_service_socket_path,
};
use crate::icecast::{
    IcecastConfigure, run_icecast_configure, run_icecast_devices, run_icecast_disable,
    run_icecast_enable, run_icecast_set_device, run_icecast_start, run_icecast_status,
    run_icecast_stream, run_icecast_test,
};
use crate::mcp::{
    run_mcp_configure, run_mcp_disable, run_mcp_enable, run_mcp_server, run_mcp_status,
    run_mcp_token_create, run_mcp_token_list, run_mcp_token_revoke,
};
use crate::schedule::{
    run_scan, run_schedule_add, run_schedule_clear, run_schedule_import, run_schedule_list,
    run_schedule_remove, run_schedule_replace, validate_volume,
};
use crate::service::{run_service, send_service_command};
use crate::types::{AppConfig, EntryKind, PlaybackOptions};

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Scan { folder, json } => run_scan(&folder, json),
        Commands::Schedule { command } => run_schedule_command(command),
        Commands::Icecast { command } => run_icecast_command(command),
        Commands::Mcp { command } => run_mcp_command(command),
        Commands::Service { command } => run_service_command(command),
    }
}

fn run_schedule_command(command: ScheduleCommands) -> Result<()> {
    match command {
        ScheduleCommands::Add {
            source,
            at,
            kind,
            hard,
            overlay,
            fade_in_ms,
            fade_out_ms,
            fade_in,
            fade_out,
            volume,
            mute,
            key,
            db,
            config,
        } => {
            let db = resolve_db_path(db)?;
            let playback = resolve_playback_options(
                config,
                fade_in_ms,
                fade_out_ms,
                fade_in,
                fade_out,
                volume,
                mute,
            )?;
            let kind = match kind {
                Some(value) => Some(EntryKind::parse(&value).with_context(|| {
                    format!("Invalid entry kind {value}. Use file or stream")
                })?),
                None => None,
            };
            run_schedule_add(&db, &source, &at, kind, hard, overlay, key, playback)
        }
        ScheduleCommands::List {
            db,
            json,
            day,
            from,
            to,
        } => run_schedule_list(
            &resolve_db_path(db)?,
            json,
            day.as_deref(),
            from.as_deref(),
            to.as_deref(),
        ),
        ScheduleCommands::Remove { id, db } => {
            run_schedule_remove(&resolve_db_path(db)?, id)
        }
        ScheduleCommands::Clear { from, to, db } => {
            run_schedule_clear(&resolve_db_path(db)?, &from, &to)
        }
        ScheduleCommands::Import { file, db } => {
            run_schedule_import(&resolve_db_path(db)?, &file)
        }
        ScheduleCommands::Replace {
            from,
            to,
            file,
            dry_run,
            db,
        } => run_schedule_replace(&resolve_db_path(db)?, &from, &to, &file, dry_run),
    }
}

fn run_mcp_command(command: McpCommands) -> Result<()> {
    match command {
        McpCommands::Configure {
            port,
            enabled,
            config,
        } => run_mcp_configure(
            &resolve_config_path(config)?,
            port,
            parse_bool_arg(&enabled)?,
        ),
        McpCommands::Enable { config } => run_mcp_enable(&resolve_config_path(config)?),
        McpCommands::Disable { config } => run_mcp_disable(&resolve_config_path(config)?),
        McpCommands::Status { config, json } => run_mcp_status(&resolve_config_path(config)?, json),
        McpCommands::Run { config, port } => run_mcp_server(&resolve_config_path(config)?, port),
        McpCommands::Token { command } => run_mcp_token_command(command),
    }
}

fn run_mcp_token_command(command: McpTokenCommands) -> Result<()> {
    match command {
        McpTokenCommands::Create {
            name,
            scope,
            config,
        } => run_mcp_token_create(&resolve_config_path(config)?, &name, &scope),
        McpTokenCommands::List { config, json } => {
            run_mcp_token_list(&resolve_config_path(config)?, json)
        }
        McpTokenCommands::Revoke { id, config } => {
            run_mcp_token_revoke(&resolve_config_path(config)?, &id)
        }
    }
}

fn parse_bool_arg(value: &str) -> Result<bool> {
    match value {
        "true" | "on" | "yes" | "1" => Ok(true),
        "false" | "off" | "no" | "0" => Ok(false),
        _ => bail!("Use true or false"),
    }
}

fn run_icecast_command(command: IcecastCommands) -> Result<()> {
    match command {
        IcecastCommands::Configure {
            server,
            mount,
            username,
            password,
            device,
            name,
            description,
            genre,
            public,
            enabled,
            config,
        } => {
            let enabled = parse_bool_arg(&enabled)?;
            run_icecast_configure(
                &resolve_config_path(config)?,
                IcecastConfigure {
                    server,
                    mount,
                    username,
                    password,
                    device,
                    name,
                    description,
                    genre,
                    public,
                    enabled,
                },
            )
        }
        IcecastCommands::Enable { config } => run_icecast_enable(&resolve_config_path(config)?),
        IcecastCommands::Disable { config } => run_icecast_disable(&resolve_config_path(config)?),
        IcecastCommands::Status { config, json } => {
            run_icecast_status(&resolve_config_path(config)?, json)
        }
        IcecastCommands::Test { config } => run_icecast_test(&resolve_config_path(config)?),
        IcecastCommands::Devices => run_icecast_devices(),
        IcecastCommands::SetDevice { device, config } => {
            run_icecast_set_device(&resolve_config_path(config)?, &device)
        }
        IcecastCommands::Start { config } => run_icecast_start(&resolve_config_path(config)?),
        IcecastCommands::Stream { source, config } => {
            run_icecast_stream(&resolve_config_path(config)?, &source)
        }
    }
}

fn run_service_command(command: ServiceCommands) -> Result<()> {
    match command {
        ServiceCommands::Run { db, config, socket } => run_service(
            &resolve_db_path(db)?,
            &resolve_config_path(config)?,
            &resolve_service_socket_path(socket)?,
        ),
        command => run_service_control_command(command),
    }
}

fn resolve_playback_options(
    config_path: Option<std::path::PathBuf>,
    fade_in_ms: Option<u64>,
    fade_out_ms: Option<u64>,
    fade_in_secs: Option<u64>,
    fade_out_secs: Option<u64>,
    volume: Option<f64>,
    mute: bool,
) -> Result<PlaybackOptions> {
    let config = load_app_config(&resolve_config_path(config_path)?)?;
    resolve_playback_options_from_config(
        &config,
        fade_in_ms,
        fade_out_ms,
        fade_in_secs,
        fade_out_secs,
        volume,
        mute,
    )
}

fn resolve_playback_options_from_config(
    config: &AppConfig,
    fade_in_ms: Option<u64>,
    fade_out_ms: Option<u64>,
    fade_in_secs: Option<u64>,
    fade_out_secs: Option<u64>,
    volume: Option<f64>,
    mute: bool,
) -> Result<PlaybackOptions> {
    let default_ms = config
        .fade
        .duration
        .checked_mul(1000)
        .context("Configured fade duration is too large")?;
    let fade_in_ms = match (fade_in_ms, fade_in_secs) {
        (Some(_), Some(_)) => bail!("Use either --fade-in-ms or --fade-in, not both"),
        (Some(value), None) => value,
        (None, Some(seconds)) => seconds
            .checked_mul(1000)
            .context("--fade-in value is too large")?,
        (None, None) => default_ms,
    };
    let fade_out_ms = match (fade_out_ms, fade_out_secs) {
        (Some(_), Some(_)) => bail!("Use either --fade-out-ms or --fade-out, not both"),
        (Some(value), None) => value,
        (None, Some(seconds)) => seconds
            .checked_mul(1000)
            .context("--fade-out value is too large")?,
        (None, None) => default_ms,
    };
    Ok(PlaybackOptions {
        fade_in_ms,
        fade_out_ms,
        volume: volume.unwrap_or(config.playback.default_volume),
        mute: mute || config.playback.default_mute,
    })
}

fn run_service_control_command(command: ServiceCommands) -> Result<()> {
    let (socket, request) = match command {
        ServiceCommands::Play { socket } => (socket, "play".to_owned()),
        ServiceCommands::Status { socket } => (socket, "status".to_owned()),
        ServiceCommands::SetVolume { value, socket } => {
            validate_volume(value)?;
            (socket, format!("set-volume {value}"))
        }
        ServiceCommands::FadeIn { seconds, socket } => (socket, format!("fade-in {seconds}")),
        ServiceCommands::FadeOut { seconds, socket } => (socket, format!("fade-out {seconds}")),
        ServiceCommands::Mute { socket } => (socket, "mute on".to_owned()),
        ServiceCommands::Unmute { socket } => (socket, "mute off".to_owned()),
        ServiceCommands::Skip { socket } => (socket, "skip".to_owned()),
        ServiceCommands::Stop { socket } => (socket, "stop".to_owned()),
        ServiceCommands::Shutdown { socket } => (socket, "shutdown".to_owned()),
        ServiceCommands::Run { .. } => unreachable!("service run is handled separately"),
    };
    let response = send_service_command(&resolve_service_socket_path(socket)?, &request)?;
    print!("{response}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::resolve_playback_options_from_config;
    use crate::types::AppConfig;

    #[test]
    fn playback_options_use_config_defaults_in_milliseconds() {
        let mut config = AppConfig::default();
        config.fade.duration = 2;
        config.playback.default_volume = 0.4;
        config.playback.default_mute = true;

        let options = resolve_playback_options_from_config(
            &config, None, None, None, None, None, false,
        )
        .expect("resolve options");

        assert_eq!(options.fade_in_ms, 2000);
        assert_eq!(options.fade_out_ms, 2000);
        assert_eq!(options.volume, 0.4);
        assert!(options.mute);
    }

    #[test]
    fn playback_options_allow_explicit_millisecond_values() {
        let options = resolve_playback_options_from_config(
            &AppConfig::default(),
            Some(150),
            Some(250),
            None,
            None,
            Some(0.3),
            true,
        )
        .expect("resolve options");

        assert_eq!(options.fade_in_ms, 150);
        assert_eq!(options.fade_out_ms, 250);
        assert_eq!(options.volume, 0.3);
        assert!(options.mute);
    }

    #[test]
    fn playback_options_reject_conflicting_fade_units() {
        assert!(
            resolve_playback_options_from_config(
                &AppConfig::default(),
                Some(200),
                None,
                Some(2),
                None,
                None,
                false,
            )
            .is_err()
        );
    }
}
