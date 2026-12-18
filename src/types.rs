use anyhow::Context;
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};
use time::OffsetDateTime;

use crate::planner_plan::PlannerPlan;

pub const SUPPORTED_EXTENSIONS: &[&str] =
    &["mp3", "aac", "flac", "ogg", "opus", "wav", "m4a", "xspf"];
pub const DEFAULT_CONFIG_DIR_NAME: &str = "radio-rust";
pub const DEFAULT_CONFIG_FILE_NAME: &str = "radio-rust.json";
pub const DEFAULT_SCHEDULE_DB_FILE_NAME: &str = "schedule.sqlite";
pub const DEFAULT_PROGRAMS_DB_FILE_NAME: &str = "programs.sqlite";
pub const FADE_TICK_MS: u64 = 200;
pub const DEFAULT_SERVICE_SOCKET_FILE_NAME: &str = "radio-fm.sock";
pub const SERVICE_TICK_MS: u64 = 250;
pub const DEFAULT_VOLUME: f64 = 1.0;
pub const DEFAULT_FADE_IN_SECS: u64 = 5;
pub const DEFAULT_FADE_OUT_SECS: u64 = 5;
pub const DEFAULT_MCP_PORT: u16 = 3333;
pub const DEFAULT_PLANNER_HORIZON_DAYS: u64 = 2;
pub const DEFAULT_PLANNER_REPEAT_DAYS: u64 = 7;
pub const DEFAULT_PLANNER_TIMEZONE: &str = "Europe/Madrid";

/// Playback values shared by scheduled and recurring entries.
#[derive(Debug, Clone, Copy)]
pub struct PlaybackOptions {
    pub fade_in_secs: u64,
    pub fade_out_secs: u64,
    pub volume: f64,
    pub mute: bool,
}

#[derive(Serialize)]
pub struct ScanResult {
    pub folder: String,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduleEntry {
    pub id: u64,
    pub file: String,
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    pub fade_in_secs: u64,
    pub fade_out_secs: u64,
    #[serde(default = "default_volume")]
    pub volume: f64,
    #[serde(default)]
    pub mute: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planner_key: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ScheduleDb {
    pub entries: Vec<ScheduleEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CronEntry {
    pub id: u64,
    pub expression: String,
    pub file: String,
    pub fade_in_secs: u64,
    pub fade_out_secs: u64,
    #[serde(default = "default_volume")]
    pub volume: f64,
    #[serde(default)]
    pub mute: bool,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct CronDb {
    pub entries: Vec<CronEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamEntry {
    pub id: u64,
    pub slug: String,
    pub name: String,
    pub url: String,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct StreamDb {
    pub entries: Vec<StreamEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TimeSignalConfig {
    pub enabled: bool,
    pub source: Option<String>,
    pub streams: bool,
}

impl<'de> Deserialize<'de> for TimeSignalConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct TimeSignalConfigInput {
            #[serde(default)]
            enabled: bool,
            #[serde(default)]
            source: Option<String>,
            streams: Option<bool>,
            #[serde(default)]
            skip_during_streams: Option<bool>,
        }

        let input = TimeSignalConfigInput::deserialize(deserializer)?;
        Ok(Self {
            enabled: input.enabled,
            source: input.source,
            streams: input
                .streams
                .unwrap_or_else(|| input.skip_during_streams.map(|skip| !skip).unwrap_or(true)),
        })
    }
}

impl Default for TimeSignalConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            source: None,
            streams: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FadeConfig {
    #[serde(default = "default_fade_duration_secs")]
    pub duration: u64,
}

impl Default for FadeConfig {
    fn default() -> Self {
        Self {
            duration: DEFAULT_FADE_IN_SECS,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackConfig {
    #[serde(default = "default_volume")]
    pub default_volume: f64,
    #[serde(default)]
    pub default_mute: bool,
}

impl Default for PlaybackConfig {
    fn default() -> Self {
        Self {
            default_volume: DEFAULT_VOLUME,
            default_mute: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IcecastConfig {
    #[serde(default)]
    pub enabled: bool,
    pub server: Option<String>,
    pub device: Option<String>,
    #[serde(default = "default_icecast_mount")]
    pub mount: String,
    #[serde(default = "default_icecast_username")]
    pub username: String,
    pub password: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub genre: Option<String>,
    #[serde(default)]
    pub public: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannerConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub music_dir: Option<String>,
    #[serde(default)]
    pub musiketan_dir: Option<String>,
    #[serde(default)]
    pub lists_dir: Option<String>,
    #[serde(default = "default_planner_horizon_days")]
    pub horizon_days: u64,
    #[serde(default = "default_planner_repeat_days")]
    pub repeat_days: u64,
    #[serde(default = "default_planner_timezone")]
    pub timezone: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<PlannerPlan>,
}

impl PlannerConfig {
    pub fn effective_plan(&self) -> PlannerPlan {
        self.plan.clone().unwrap_or_default()
    }

    pub fn timezone_value(&self) -> anyhow::Result<Tz> {
        self.timezone
            .parse::<Tz>()
            .with_context(|| format!("Invalid planner timezone {}", self.timezone))
    }
}

impl Default for PlannerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            music_dir: None,
            musiketan_dir: None,
            lists_dir: None,
            horizon_days: DEFAULT_PLANNER_HORIZON_DAYS,
            repeat_days: DEFAULT_PLANNER_REPEAT_DAYS,
            timezone: DEFAULT_PLANNER_TIMEZONE.to_string(),
            plan: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_mcp_port")]
    pub port: u16,
    #[serde(default)]
    pub tokens: Vec<McpToken>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToken {
    pub id: String,
    pub name: String,
    pub token_hash: String,
    pub created_at: String,
    #[serde(default = "legacy_mcp_token_scope")]
    pub scope: McpTokenScope,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTokenScope {
    Read,
    Control,
    Admin,
}

impl McpTokenScope {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "read" => Some(Self::Read),
            "control" => Some(Self::Control),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Control => "control",
            Self::Admin => "admin",
        }
    }
}

fn legacy_mcp_token_scope() -> McpTokenScope {
    // Configurations created before scopes existed granted full CLI access.
    // Keep that behavior until their owners explicitly rotate the tokens.
    McpTokenScope::Admin
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: DEFAULT_MCP_PORT,
            tokens: Vec::new(),
        }
    }
}

impl Default for IcecastConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            server: None,
            device: None,
            mount: default_icecast_mount(),
            username: default_icecast_username(),
            password: None,
            name: None,
            description: None,
            genre: None,
            public: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct AppConfig {
    #[serde(default)]
    pub fade: FadeConfig,
    #[serde(default)]
    pub playback: PlaybackConfig,
    #[serde(default)]
    pub streams: StreamDb,
    #[serde(default)]
    pub time_signal: TimeSignalConfig,
    #[serde(default)]
    pub icecast: IcecastConfig,
    #[serde(default)]
    pub mcp: McpConfig,
    #[serde(default)]
    pub planner: PlannerConfig,
}

impl<'de> Deserialize<'de> for AppConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct AppConfigInput {
            #[serde(default)]
            fade: Option<FadeConfig>,
            #[serde(default)]
            playback: PlaybackConfigInput,
            #[serde(default)]
            streams: StreamDb,
            #[serde(default)]
            time_signal: TimeSignalConfig,
            #[serde(default)]
            icecast: IcecastConfig,
            #[serde(default)]
            mcp: McpConfig,
            #[serde(default)]
            planner: PlannerConfig,
        }

        #[derive(Default, Deserialize)]
        struct PlaybackConfigInput {
            #[serde(default = "default_volume")]
            default_volume: f64,
            #[serde(default)]
            default_mute: bool,
            #[serde(default)]
            default_fade_in_secs: Option<u64>,
            #[serde(default)]
            default_fade_out_secs: Option<u64>,
        }

        let input = AppConfigInput::deserialize(deserializer)?;
        let fade_duration = input
            .fade
            .map(|fade| fade.duration)
            .or(input.playback.default_fade_in_secs)
            .or(input.playback.default_fade_out_secs)
            .unwrap_or(DEFAULT_FADE_IN_SECS);

        Ok(Self {
            fade: FadeConfig {
                duration: fade_duration,
            },
            playback: PlaybackConfig {
                default_volume: input.playback.default_volume,
                default_mute: input.playback.default_mute,
            },
            streams: input.streams,
            time_signal: input.time_signal,
            icecast: input.icecast,
            mcp: input.mcp,
            planner: input.planner,
        })
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct LiveOverrides {
    pub volume: Option<f64>,
    pub mute: Option<bool>,
    pub fade_request: Option<LiveVolumeFadeRequest>,
    pub active_fade: Option<LiveVolumeFade>,
    pub fade_return_volume: Option<f64>,
}

#[derive(Debug, Clone, Copy)]
pub struct LiveVolumeFadeRequest {
    pub direction: LiveVolumeFadeDirection,
    pub duration: Duration,
}

#[derive(Debug, Clone, Copy)]
pub enum LiveVolumeFadeDirection {
    In,
    Out,
}

#[derive(Debug, Clone, Copy)]
pub struct LiveVolumeFade {
    pub started_at: Instant,
    pub duration: Duration,
    pub from_volume: f64,
    pub to_volume: f64,
}

#[derive(Debug, Clone)]
pub struct ServiceState {
    pub now_playing: Option<String>,
    pub now_playing_id: Option<u64>,
    pub audio_enabled: bool,
}

impl ServiceState {
    pub fn new() -> Self {
        Self {
            now_playing: None,
            now_playing_id: None,
            audio_enabled: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceDirective {
    Continue,
    SkipCurrent,
    StopAudio,
    ReplaceCurrent,
    StopService,
}

pub fn default_volume() -> f64 {
    DEFAULT_VOLUME
}

pub fn default_fade_duration_secs() -> u64 {
    DEFAULT_FADE_IN_SECS
}

pub fn default_icecast_mount() -> String {
    "/radio.ogg".to_string()
}

pub fn default_icecast_username() -> String {
    "source".to_string()
}

pub fn default_enabled() -> bool {
    true
}

pub fn default_mcp_port() -> u16 {
    DEFAULT_MCP_PORT
}

pub fn default_planner_horizon_days() -> u64 {
    DEFAULT_PLANNER_HORIZON_DAYS
}

pub fn default_planner_repeat_days() -> u64 {
    DEFAULT_PLANNER_REPEAT_DAYS
}

pub fn default_planner_timezone() -> String {
    DEFAULT_PLANNER_TIMEZONE.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_playback_fade_defaults_migrate_to_fade_duration() {
        let raw = r#"{
            "playback": {
                "default_fade_in_secs": 7,
                "default_fade_out_secs": 9,
                "default_volume": 0.4,
                "default_mute": true
            }
        }"#;

        let config: AppConfig = serde_json::from_str(raw).expect("legacy config parses");

        assert_eq!(config.fade.duration, 7);
        assert_eq!(config.playback.default_volume, 0.4);
        assert!(config.playback.default_mute);
    }

    #[test]
    fn app_config_serializes_fade_separately_from_playback() {
        let config = AppConfig {
            fade: FadeConfig { duration: 5 },
            playback: PlaybackConfig {
                default_volume: 1.0,
                default_mute: false,
            },
            ..AppConfig::default()
        };

        let raw = serde_json::to_string_pretty(&config).expect("config serializes");

        assert!(raw.contains("\"fade\""));
        assert!(raw.contains("\"duration\": 5"));
        assert!(raw.contains("\"playback\""));
        assert!(raw.contains("\"default_volume\": 1.0"));
        assert!(!raw.contains("default_fade_in_secs"));
        assert!(!raw.contains("default_fade_out_secs"));
    }

    #[test]
    fn planner_config_defaults_preserve_builtin_plan_and_timezone() {
        let raw = r#"{
            "planner": {
                "enabled": false,
                "horizon_days": 3
            }
        }"#;

        let config: AppConfig = serde_json::from_str(raw).expect("legacy planner config parses");
        assert_eq!(config.planner.timezone, DEFAULT_PLANNER_TIMEZONE);
        assert!(config.planner.plan.is_none());
        assert_eq!(config.planner.effective_plan(), PlannerPlan::default());
        assert_eq!(config.planner.horizon_days, 3);
    }

    #[test]
    fn app_config_defaults_mcp_to_disabled_with_a_port() {
        let config: AppConfig = serde_json::from_str("{}").expect("empty config parses");

        assert!(!config.mcp.enabled);
        assert_eq!(config.mcp.port, DEFAULT_MCP_PORT);
        assert!(config.mcp.tokens.is_empty());
    }

    #[test]
    fn legacy_mcp_tokens_keep_their_existing_admin_access() {
        let raw = r#"{
            "id": "token-id",
            "name": "legacy",
            "token_hash": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "created_at": "2026-08-19T00:00:00Z"
        }"#;

        let token: McpToken = serde_json::from_str(raw).expect("legacy token parses");

        assert_eq!(token.scope, McpTokenScope::Admin);
    }
}
