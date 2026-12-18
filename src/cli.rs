use clap::{Parser, Subcommand};
use std::path::PathBuf;

use crate::types::{DEFAULT_FADE_IN_SECS, DEFAULT_FADE_OUT_SECS, DEFAULT_MCP_PORT};

#[derive(Parser, Debug)]
#[command(author, version, about = "Radio FM starter CLI + GUI")]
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
    Programs {
        #[command(subcommand)]
        command: ProgramsCommands,
    },
    Streams {
        #[command(subcommand)]
        command: StreamsCommands,
    },
    #[command(name = "time-signal", aliases = ["greenwich", "greenwitch"])]
    TimeSignal {
        #[command(subcommand)]
        command: TimeSignalCommands,
    },
    Cron {
        #[command(subcommand)]
        command: CronCommands,
    },
    Planner {
        #[command(subcommand)]
        command: PlannerCommands,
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
pub enum StreamsCommands {
    Add {
        slug: String,
        name: String,
        url: String,
        #[arg(long)]
        config: Option<PathBuf>,
    },
    List {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum TimeSignalCommands {
    SetAudio {
        source: String,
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
    DisableDuringStreams {
        #[arg(long)]
        config: Option<PathBuf>,
    },
    EnableDuringStreams {
        #[arg(long)]
        config: Option<PathBuf>,
    },
    Streams {
        enabled: String,
        #[arg(long)]
        config: Option<PathBuf>,
    },
    Status {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum CronCommands {
    Add {
        file: PathBuf,
        #[arg(long)]
        expr: String,
        #[arg(long)]
        fade_in: Option<u64>,
        #[arg(long)]
        fade_out: Option<u64>,
        #[arg(long)]
        volume: Option<f64>,
        #[arg(long, default_value_t = false)]
        mute: bool,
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
    },
    Remove {
        id: u64,
        #[arg(long)]
        db: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub enum PlannerCommands {
    Configure {
        #[arg(long)]
        music_dir: Option<PathBuf>,
        #[arg(long)]
        musiketan_dir: Option<PathBuf>,
        #[arg(long)]
        lists_dir: Option<PathBuf>,
        #[arg(long)]
        horizon_days: Option<u64>,
        #[arg(long)]
        repeat_days: Option<u64>,
        #[arg(long)]
        timezone: Option<String>,
        #[arg(long)]
        plan_file: Option<PathBuf>,
        #[arg(long)]
        config: Option<PathBuf>,
    },
    Plan {
        #[command(subcommand)]
        command: PlannerPlanCommands,
    },
    Validate {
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
        db: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    Scan {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long, default_value_t = false)]
        force: bool,
    },
    Generate {
        #[arg(long)]
        date: Option<String>,
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        db: Option<PathBuf>,
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    Sync {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        db: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub enum PlannerPlanCommands {
    Show {
        #[arg(long)]
        config: Option<PathBuf>,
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
pub enum ScheduleCommands {
    Add {
        file: PathBuf,
        #[arg(long)]
        at: String,
        #[arg(long)]
        fade_in: Option<u64>,
        #[arg(long)]
        fade_out: Option<u64>,
        #[arg(long)]
        volume: Option<f64>,
        #[arg(long, default_value_t = false)]
        mute: bool,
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
    Run {
        #[arg(long)]
        db: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub enum ProgramsCommands {
    Add {
        slug: String,
        name: String,
        #[arg(long)]
        days: String,
        #[arg(long)]
        start: String,
        #[arg(long)]
        end: String,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        platform: Option<String>,
        #[arg(long)]
        url: Option<String>,
        #[arg(long)]
        db: Option<PathBuf>,
    },
    Update {
        slug: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        days: Option<String>,
        #[arg(long)]
        start: Option<String>,
        #[arg(long)]
        end: Option<String>,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        platform: Option<String>,
        #[arg(long)]
        url: Option<String>,
        #[arg(long)]
        enabled: Option<bool>,
        #[arg(long)]
        db: Option<PathBuf>,
    },
    List {
        #[arg(long)]
        json: bool,
        #[arg(long)]
        db: Option<PathBuf>,
    },
    Remove {
        slug: String,
        #[arg(long)]
        db: Option<PathBuf>,
    },
    Exception {
        #[command(subcommand)]
        command: ProgramExceptionCommands,
    },
    Special {
        #[command(subcommand)]
        command: SpecialProgramCommands,
    },
    Export {
        #[arg(long)]
        from_month: String,
        #[arg(long)]
        to_month: String,
        #[arg(long)]
        output_dir: PathBuf,
        #[arg(long)]
        db: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub enum ProgramExceptionCommands {
    Set {
        slug: String,
        #[arg(long)]
        date: String,
        #[arg(long, default_value_t = false)]
        cancel: bool,
        #[arg(long)]
        start: Option<String>,
        #[arg(long)]
        end: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        db: Option<PathBuf>,
    },
    List {
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        to: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        db: Option<PathBuf>,
    },
    Remove {
        slug: String,
        date: String,
        #[arg(long)]
        db: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub enum SpecialProgramCommands {
    Add {
        slug: String,
        name: String,
        #[arg(long)]
        date: String,
        #[arg(long)]
        start: String,
        #[arg(long)]
        end: String,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        platform: Option<String>,
        #[arg(long)]
        url: Option<String>,
        #[arg(long)]
        db: Option<PathBuf>,
    },
    List {
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        to: Option<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        db: Option<PathBuf>,
    },
    Remove {
        slug: String,
        date: String,
        #[arg(long)]
        db: Option<PathBuf>,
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
