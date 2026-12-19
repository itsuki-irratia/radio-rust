use clap::{Parser, Subcommand};
use std::path::PathBuf;

use crate::types::{DEFAULT_FADE_IN_SECS, DEFAULT_FADE_OUT_SECS, DEFAULT_MCP_PORT};

#[derive(Parser, Debug)]
#[command(author, version, about = "Minimal timeline audio player and radio service")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    Scan {
        folder: PathBuf,
        #[arg(long)]
        json: bool,
    },
    Schedule {
        #[command(subcommand)]
        command: ScheduleCommands,
    },
    Icecast {
        #[command(subcommand)]
        command: IcecastCommands,
    },
    Mcp {
        #[command(subcommand)]
        command: McpCommands,
    },
    Service {
        #[command(subcommand)]
        command: ServiceCommands,
    },
}

#[derive(Subcommand, Debug)]
pub enum ScheduleCommands {
    /// Add a local file (or XSPF) or an HTTP/HTTPS stream at an exact timestamp.
    Add {
        source: String,
        #[arg(long)]
        at: String,
        /// Entry kind: `file` or `stream`. Inferred from the source when omitted.
        #[arg(long)]
        kind: Option<String>,
        /// Start this file at its exact scheduled time, interrupting current audio.
        #[arg(long, default_value_t = false)]
        hard: bool,
        /// Play this local file on top of current audio without replacing it.
        #[arg(long, default_value_t = false)]
        overlay: bool,
        #[arg(long)]
        fade_in_ms: Option<u64>,
        #[arg(long)]
        fade_out_ms: Option<u64>,
        /// Legacy alias for --fade-in-ms, in seconds.
        #[arg(long)]
        fade_in: Option<u64>,
        /// Legacy alias for --fade-out-ms, in seconds.
        #[arg(long)]
        fade_out: Option<u64>,
        #[arg(long)]
        volume: Option<f64>,
        #[arg(long, default_value_t = false)]
        mute: bool,
        /// Optional idempotency key stored with the timeline entry.
        #[arg(long)]
        key: Option<String>,
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long)]
        config: Option<PathBuf>,
    },
    List {
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        day: Option<String>,
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        to: Option<String>,
    },
    Remove {
        id: u64,
        #[arg(long)]
        db: Option<PathBuf>,
    },
    /// Remove timeline entries in the half-open range [from, to).
    Clear {
        #[arg(long)]
        from: String,
        #[arg(long)]
        to: String,
        #[arg(long)]
        db: Option<PathBuf>,
    },
    /// Append a JSON timeline file (`{"entries":[...]}` or an array).
    Import {
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        db: Option<PathBuf>,
    },
    /// Atomically replace all entries in [from, to) with a timeline file.
    Replace {
        #[arg(long)]
        from: String,
        #[arg(long)]
        to: String,
        #[arg(long)]
        file: PathBuf,
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        #[arg(long)]
        db: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub enum IcecastCommands {
    Configure {
        #[arg(long)]
        server: String,
        #[arg(long)]
        mount: String,
        #[arg(long, default_value = "source")]
        username: String,
        #[arg(long)]
        password: String,
        #[arg(long)]
        device: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        genre: Option<String>,
        #[arg(long, default_value_t = false)]
        public: bool,
        #[arg(long, default_value = "true")]
        enabled: String,
        #[arg(long)]
        config: Option<PathBuf>,
    },
    Enable {
        #[arg(long)]
        config: Option<PathBuf>,
    },
    Disable {
        #[arg(long)]
        config: Option<PathBuf>,
    },
    Status {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    Test {
        #[arg(long)]
        config: Option<PathBuf>,
    },
    Devices,
    SetDevice {
        device: String,
        #[arg(long)]
        config: Option<PathBuf>,
    },
    Start {
        #[arg(long)]
        config: Option<PathBuf>,
    },
    Stream {
        source: String,
        #[arg(long)]
        config: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub enum McpCommands {
    Configure {
        #[arg(long, default_value_t = DEFAULT_MCP_PORT)]
        port: u16,
        #[arg(long, default_value = "true")]
        enabled: String,
        #[arg(long)]
        config: Option<PathBuf>,
    },
    Enable {
        #[arg(long)]
        config: Option<PathBuf>,
    },
    Disable {
        #[arg(long)]
        config: Option<PathBuf>,
    },
    Status {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    Run {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        port: Option<u16>,
    },
    Token {
        #[command(subcommand)]
        command: McpTokenCommands,
    },
}

#[derive(Subcommand, Debug)]
pub enum McpTokenCommands {
    Create {
        #[arg(long, default_value = "default")]
        name: String,
        #[arg(long, default_value = "read")]
        scope: String,
        #[arg(long)]
        config: Option<PathBuf>,
    },
    List {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    Revoke {
        id: String,
        #[arg(long)]
        config: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub enum ServiceCommands {
    Run {
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    Play {
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    Status {
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    SetVolume {
        value: f64,
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    FadeIn {
        #[arg(default_value_t = DEFAULT_FADE_IN_SECS)]
        seconds: u64,
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    FadeOut {
        #[arg(default_value_t = DEFAULT_FADE_OUT_SECS)]
        seconds: u64,
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    Mute {
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    Unmute {
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    Skip {
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    Stop {
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    Shutdown {
        #[arg(long)]
        socket: Option<PathBuf>,
    },
}
