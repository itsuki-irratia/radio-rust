use anyhow::{Context, Result, bail};
use chrono::{
    DateTime, Datelike, Duration as ChronoDuration, Local, LocalResult, NaiveDate, TimeZone,
    Weekday,
};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::{
    default_planner_db_path, default_schedule_db_path, load_app_config, update_app_config,
};
use crate::schedule::open_schedule_db;
use crate::types::{AppConfig, SUPPORTED_EXTENSIONS};

const GROUP1_FOLDERS: &[&str] = &[
    "SIESTODROMUE",
    "TRANKI",
    "MUSICA CLASICA",
    "BANDAS SONORAS",
    "JAZZ",
    "GABONAK",
    "TERCERA EDAD",
    "RANCHERAS",
    "COUNTRY",
    "50-60-70",
    "RETRO",
    "SOUL",
    "SWING",
];

const GROUP1_PRIORITY_FOLDERS: &[&str] = &["BANDAS SONORAS", "MUSICA CLASICA", "JAZZ"];

const GROUP1_OTHER_FOLDERS: &[&str] = &[
    "SIESTODROMUE",
    "TRANKI",
    "GABONAK",
    "TERCERA EDAD",
    "RANCHERAS",
    "COUNTRY",
    "50-60-70",
    "RETRO",
    "SOUL",
    "SWING",
];

const GROUP2_FOLDERS: &[&str] = &[
    "MOTOWN",
    "JAMAICA",
    "EUSKAL MUSIKA",
    "CASTELLANO",
    "SPAIN",
    "UNITED STATES",
    "JAPAN",
    "70-80-90",
    "80",
    "90",
    "POP",
    "ALEGRE",
    "FUNK",
    "DISCO",
];

const GROUP2_OTHER_FOLDERS: &[&str] = &[
    "MOTOWN",
    "JAMAICA",
    "CASTELLANO",
    "SPAIN",
    "UNITED STATES",
    "JAPAN",
    "70-80-90",
    "80",
    "90",
    "POP",
    "ALEGRE",
    "FUNK",
    "DISCO",
];

const GROUP3_FOLDERS: &[&str] = &[
    "NEWWAVE",
    "STRANGER THINGS",
    "ROCK CLASICO",
    "HIP HOP",
    "SOTANO",
    "MUSICON",
    "FIESTA",
    "ELECTRONIKA",
    "PUNK",
    "METAL",
    "VARIOS",
    "WITXITA",
];

const SOBREMESA_FOLDERS: &[&str] = &["SIESTODROMUE", "TRANKI", "TERCERA EDAD"];

const EUSKERA_FOLDER: &str = "EUSKAL MUSIKA";

const MAX_SCAN_FILES: usize = 200_000;
const PLANNER_HISTORY_RETENTION_DAYS: i64 = 60;

const MUSIKETAN_RATIO: f64 = 0.8;
const MUSIKETAN_START_MIN: u32 = 17 * 60;
const MUSIKETAN_END_MIN: u32 = 20 * 60;

const GABONAK_FOLDER: &str = "GABONAK";
const GABONAK_HOLIDAY_START: (i32, u32, u32) = (2026, 12, 24);
const GABONAK_HOLIDAY_END: (i32, u32, u32) = (2027, 1, 6);

fn is_gabonak_holiday(date: NaiveDate) -> bool {
    let start = NaiveDate::from_ymd_opt(
        GABONAK_HOLIDAY_START.0,
        GABONAK_HOLIDAY_START.1,
        GABONAK_HOLIDAY_START.2,
    )
    .expect("valid GABONAK holiday start");
    let end = NaiveDate::from_ymd_opt(
        GABONAK_HOLIDAY_END.0,
        GABONAK_HOLIDAY_END.1,
        GABONAK_HOLIDAY_END.2,
    )
    .expect("valid GABONAK holiday end");
    date >= start && date <= end
}

#[derive(Debug, Clone, Copy)]
enum SlotKind {
    Group1Calm,
    Group1Priority,
    Group2Ratio,
    Group2General,
    Sobremesa,
    Musiketan,
    Group3,
    Gabonak,
}

#[derive(Debug, Clone, Copy)]
struct SlotDef {
    id: &'static str,
    name: &'static str,
    start_min: u32,
    end_min: u32,
    kind: SlotKind,
}

fn slots_for_day(date: NaiveDate, musiketan_active: bool) -> Vec<SlotDef> {
    if is_gabonak_holiday(date) {
        return vec![SlotDef {
            id: "gabonak-24h",
            name: "Especial Gabonak",
            start_min: 0,
            end_min: 1440,
            kind: SlotKind::Gabonak,
        }];
    }
    let musiketan_day = musiketan_active
        && matches!(
            date.weekday(),
            Weekday::Mon | Weekday::Tue | Weekday::Wed | Weekday::Thu
        );
    let sobremesa_end = if musiketan_day {
        MUSIKETAN_START_MIN
    } else {
        17 * 60 + 7
    };
    let group3_start = if musiketan_day {
        MUSIKETAN_END_MIN
    } else {
        17 * 60 + 7
    };
    let group3_id = if musiketan_day {
        "20-22-grupo03"
    } else {
        "17-22-grupo03"
    };
    let mut slots = vec![
        SlotDef {
            id: "00-01-grupo01-calma",
            name: "Grupo 01 · Noche tranquila",
            start_min: 0,
            end_min: 60,
            kind: SlotKind::Group1Calm,
        },
        SlotDef {
            id: "01-07-grupo01-prioridad",
            name: "Grupo 01 · Prioridad bandas sonoras, clásica y jazz",
            start_min: 60,
            end_min: 420,
            kind: SlotKind::Group1Priority,
        },
        SlotDef {
            id: "07-13-grupo02-ratio",
            name: "Grupo 02 · Tardes alegres (40 % euskera)",
            start_min: 420,
            end_min: 780,
            kind: SlotKind::Group2Ratio,
        },
        SlotDef {
            id: "13-15-grupo02",
            name: "Grupo 02 · Tardes alegres",
            start_min: 780,
            end_min: 907,
            kind: SlotKind::Group2General,
        },
        SlotDef {
            id: "15-17-sobremesa",
            name: "Sobremesa",
            start_min: 907,
            end_min: sobremesa_end,
            kind: SlotKind::Sobremesa,
        },
    ];
    if musiketan_day {
        slots.push(SlotDef {
            id: "17-20-musiketan",
            name: "Musiketan · 80 %",
            start_min: MUSIKETAN_START_MIN,
            end_min: MUSIKETAN_END_MIN,
            kind: SlotKind::Musiketan,
        });
    }
    slots.push(SlotDef {
        id: group3_id,
        name: "Grupo 03 · Noche con caña",
        start_min: group3_start,
        end_min: 1320,
        kind: SlotKind::Group3,
    });
    slots.push(SlotDef {
        id: "22-24-grupo01-calma",
        name: "Grupo 01 · Noche tranquila",
        start_min: 1320,
        end_min: 1440,
        kind: SlotKind::Group1Calm,
    });
    slots
}

#[derive(Debug, Clone)]
struct Track {
    path: String,
    folder: String,
    duration_ms: i64,
    series: String,
    euskera: bool,
}

struct Library {
    tracks: Vec<Track>,
    folders: HashMap<String, Vec<usize>>,
    musiketan: Vec<usize>,
    musiketan_folders: HashMap<String, Vec<usize>>,
}

#[derive(Debug, Clone)]
struct PlannedTrack {
    path: String,
    folder: String,
    duration_ms: i64,
    euskera: bool,
    at_ms: i64,
}

struct PlannedBlock {
    slot_id: &'static str,
    slot_name: &'static str,
    start_ms: i64,
    end_ms: i64,
    tracks: Vec<PlannedTrack>,
}

struct PlannedDay {
    date: NaiveDate,
    blocks: Vec<PlannedBlock>,
}

#[derive(Debug, Default)]
pub struct PlannerSyncReport {
    pub generated_dates: Vec<NaiveDate>,
    pub inserted_entries: usize,
}

impl PlannerSyncReport {
    pub fn did_work(&self) -> bool {
        !self.generated_dates.is_empty()
    }
}

#[derive(Debug)]
struct GeneratedDay {
    date: NaiveDate,
    blocks: usize,
    tracks: usize,
    covered_ms: i64,
    escaleta_path: Option<PathBuf>,
}

struct ScanSummary {
    total_tracks: i64,
    added: i64,
    updated: i64,
    removed: i64,
    total_duration_ms: i64,
    elapsed_secs: f64,
}

struct Rng {
    state: u64,
}

impl Rng {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = (self.next_u64() as usize) % (i + 1);
            items.swap(i, j);
        }
    }
}

struct TrackPool {
    stack: Vec<usize>,
}

impl TrackPool {
    fn new(mut items: Vec<usize>, rng: &mut Rng) -> Self {
        rng.shuffle(&mut items);
        Self { stack: items }
    }

    fn take(
        &mut self,
        library: &Library,
        used: &HashSet<usize>,
        excluded: &HashSet<String>,
        last_series: Option<&str>,
    ) -> Option<usize> {
        let mut deferred = Vec::new();
        let mut chosen = None;
        while let Some(index) = self.stack.pop() {
            let track = &library.tracks[index];
            if used.contains(&index) || excluded.contains(&track.path) {
                continue;
            }
            if let Some(last) = last_series {
                if track.series == last && !self.stack.is_empty() {
                    deferred.push(index);
                    if deferred.len() >= 16 {
                        chosen = deferred.pop();
                        break;
                    }
                    continue;
                }
            }
            chosen = Some(index);
            break;
        }
        while let Some(index) = deferred.pop() {
            self.stack.push(index);
        }
        chosen
    }
}

struct BalancedPool {
    pools: Vec<TrackPool>,
    turn: usize,
}

impl BalancedPool {
    fn from_pools(pools: Vec<TrackPool>, rng: &mut Rng) -> Self {
        let count = pools.len();
        let turn = if count == 0 {
            0
        } else {
            (rng.next_u64() as usize) % count
        };
        Self { pools, turn }
    }

    fn new(library: &Library, folders: &[&str], rng: &mut Rng) -> Self {
        let mut pools = Vec::new();
        for folder in folders {
            let Some(indices) = library.folders.get(*folder) else {
                continue;
            };
            if indices.is_empty() {
                continue;
            }
            pools.push(TrackPool::new(indices.clone(), rng));
        }
        Self::from_pools(pools, rng)
    }

    fn from_folder_map(folders: &HashMap<String, Vec<usize>>, rng: &mut Rng) -> Self {
        let mut names: Vec<&String> = folders
            .iter()
            .filter(|(_, indices)| !indices.is_empty())
            .map(|(name, _)| name)
            .collect();
        names.sort();
        let pools = names
            .into_iter()
            .map(|name| TrackPool::new(folders[name].clone(), rng))
            .collect();
        Self::from_pools(pools, rng)
    }

    fn take(
        &mut self,
        library: &Library,
        used: &HashSet<usize>,
        excluded: &HashSet<String>,
        last_series: Option<&str>,
    ) -> Option<usize> {
        let count = self.pools.len();
        if count == 0 {
            return None;
        }
        for offset in 0..count {
            let index = (self.turn + offset) % count;
            if let Some(track) = self.pools[index].take(library, used, excluded, last_series) {
                self.turn = (index + 1) % count;
                return Some(track);
            }
        }
        None
    }
}

struct PriorityMixPool {
    priority: BalancedPool,
    other: BalancedPool,
    picks: usize,
}

impl PriorityMixPool {
    fn new(library: &Library, rng: &mut Rng) -> Self {
        let priority = BalancedPool::new(library, GROUP1_PRIORITY_FOLDERS, rng);
        let other = BalancedPool::new(library, GROUP1_OTHER_FOLDERS, rng);
        Self {
            priority,
            other,
            picks: 0,
        }
    }

    fn take(
        &mut self,
        library: &Library,
        used: &HashSet<usize>,
        excluded: &HashSet<String>,
        last_series: Option<&str>,
    ) -> Option<usize> {
        let prefer_priority = self.picks % 4 != 3;
        let picked = if prefer_priority {
            self.priority
                .take(library, used, excluded, last_series)
                .or_else(|| self.other.take(library, used, excluded, last_series))
        } else {
            self.other
                .take(library, used, excluded, last_series)
                .or_else(|| self.priority.take(library, used, excluded, last_series))
        };
        if picked.is_some() {
            self.picks += 1;
        }
        picked
    }
}

struct RatioPool {
    euskera: TrackPool,
    other: BalancedPool,
    total: usize,
    euskera_count: usize,
}

impl RatioPool {
    fn new(library: &Library, rng: &mut Rng) -> Self {
        let euskera_indices = library
            .folders
            .get(EUSKERA_FOLDER)
            .cloned()
            .unwrap_or_default();
        Self {
            euskera: TrackPool::new(euskera_indices, rng),
            other: BalancedPool::new(library, GROUP2_OTHER_FOLDERS, rng),
            total: 0,
            euskera_count: 0,
        }
    }

    fn take(
        &mut self,
        library: &Library,
        used: &HashSet<usize>,
        excluded: &HashSet<String>,
        last_series: Option<&str>,
    ) -> Option<usize> {
        let next_total = self.total + 1;
        let target_euskera = ((next_total as f64) * 0.4).round() as usize;
        let want_euskera = self.euskera_count < target_euskera;
        let picked = if want_euskera {
            self.euskera
                .take(library, used, excluded, last_series)
                .or_else(|| self.other.take(library, used, excluded, last_series))
        } else {
            self.other
                .take(library, used, excluded, last_series)
                .or_else(|| self.euskera.take(library, used, excluded, last_series))
        };
        if let Some(index) = picked {
            self.total += 1;
            if library.tracks[index].euskera {
                self.euskera_count += 1;
            }
        }
        picked
    }
}

enum SlotPool {
    Single(TrackPool),
    Balanced(BalancedPool),
    PriorityMix(PriorityMixPool),
    Ratio(RatioPool),
}

impl SlotPool {
    fn take(
        &mut self,
        library: &Library,
        used: &HashSet<usize>,
        excluded: &HashSet<String>,
        last_series: Option<&str>,
    ) -> Option<usize> {
        match self {
            Self::Single(pool) => pool.take(library, used, excluded, last_series),
            Self::Balanced(pool) => pool.take(library, used, excluded, last_series),
            Self::PriorityMix(pool) => pool.take(library, used, excluded, last_series),
            Self::Ratio(pool) => pool.take(library, used, excluded, last_series),
        }
    }
}

fn build_slot_pool(kind: SlotKind, library: &Library, rng: &mut Rng) -> SlotPool {
    match kind {
        SlotKind::Group1Calm => {
            SlotPool::Balanced(BalancedPool::new(library, GROUP1_FOLDERS, rng))
        }
        SlotKind::Group1Priority => SlotPool::PriorityMix(PriorityMixPool::new(library, rng)),
        SlotKind::Group2Ratio => SlotPool::Ratio(RatioPool::new(library, rng)),
        SlotKind::Group2General => {
            SlotPool::Balanced(BalancedPool::new(library, GROUP2_FOLDERS, rng))
        }
        SlotKind::Sobremesa => SlotPool::Balanced(BalancedPool::new(
            library,
            SOBREMESA_FOLDERS,
            rng,
        )),
        SlotKind::Musiketan => {
            SlotPool::Single(TrackPool::new(library.musiketan.clone(), rng))
        }
        SlotKind::Group3 => {
            SlotPool::Balanced(BalancedPool::new(library, GROUP3_FOLDERS, rng))
        }
        SlotKind::Gabonak => SlotPool::Single(TrackPool::new(
            library
                .folders
                .get(GABONAK_FOLDER)
                .cloned()
                .unwrap_or_default(),
            rng,
        )),
    }
}

pub fn run_planner_configure(
    config_path: &Path,
    music_dir: Option<PathBuf>,
    musiketan_dir: Option<PathBuf>,
    lists_dir: Option<PathBuf>,
    horizon_days: Option<u64>,
    repeat_days: Option<u64>,
) -> Result<()> {
    let music_dir = match music_dir {
        Some(path) => {
            if !path.is_dir() {
                bail!("Music directory does not exist: {}", path.display());
            }
            Some(
                path.canonicalize()
                    .with_context(|| format!("Failed to canonicalize {}", path.display()))?
                    .display()
                    .to_string(),
            )
        }
        None => None,
    };
    let musiketan_dir = match musiketan_dir {
        Some(path) => {
            if !path.is_dir() {
                bail!("MUSIKETAN music directory does not exist: {}", path.display());
            }
            Some(
                path.canonicalize().with_context(|| {
                    format!("Failed to canonicalize MUSIKETAN directory {}", path.display())
                })?
                .display()
                .to_string(),
            )
        }
        None => None,
    };
    let lists_dir = match lists_dir {
        Some(path) => {
            fs::create_dir_all(&path).with_context(|| {
                format!("Failed to create planner lists directory {}", path.display())
            })?;
            if !path.is_dir() {
                bail!("Planner lists path is not a directory: {}", path.display());
            }
            Some(
                path.canonicalize()
                    .with_context(|| format!("Failed to canonicalize {}", path.display()))?
                    .display()
                    .to_string(),
            )
        }
        None => None,
    };

    let config = update_app_config(config_path, |config| {
        if let Some(dir) = music_dir {
            config.planner.music_dir = Some(dir);
        }
        if let Some(dir) = musiketan_dir {
            config.planner.musiketan_dir = Some(dir);
        }
        if let Some(dir) = lists_dir {
            config.planner.lists_dir = Some(dir);
        }
        if let Some(days) = horizon_days {
            config.planner.horizon_days = days;
        }
        if let Some(days) = repeat_days {
            config.planner.repeat_days = days;
        }
        Ok(())
    })?;

    println!(
        "Planner configured | music_dir {} | musiketan_dir {} | lists_dir {} | horizon_days {} | repeat_days {}",
        config.planner.music_dir.as_deref().unwrap_or("none"),
        config.planner.musiketan_dir.as_deref().unwrap_or("none"),
        config.planner.lists_dir.as_deref().unwrap_or("none"),
        config.planner.horizon_days,
        config.planner.repeat_days
    );
    Ok(())
}

pub fn run_planner_set_enabled(config_path: &Path, enabled: bool) -> Result<()> {
    if enabled {
        let current = load_app_config(config_path)?;
        if current
            .planner
            .music_dir
            .as_deref()
            .is_none_or(|value| value.trim().is_empty())
        {
            bail!("Configure planner music_dir before enabling the planner");
        }
        if current
            .planner
            .lists_dir
            .as_deref()
            .is_none_or(|value| value.trim().is_empty())
        {
            bail!("Configure planner lists_dir before enabling the planner");
        }
    }

    update_app_config(config_path, |config| {
        config.planner.enabled = enabled;
        Ok(())
    })?;
    println!("Planner enabled: {enabled}");
    Ok(())
}

pub fn run_planner_status(
    config_path: &Path,
    planner_db_override: Option<PathBuf>,
    json: bool,
) -> Result<()> {
    let config = load_app_config(config_path)?;
    let planner_db = match planner_db_override {
        Some(path) => path,
        None => default_planner_db_path()?,
    };
    let (indexed_tracks, total_duration_ms, musiketan_tracks, musiketan_duration_ms, last_planned_date) =
        if planner_db.exists() {
            let conn = open_planner_db(&planner_db)?;
            let stats = library_stats(&conn)?;
            let musiketan_stats = source_stats(&conn, "musiketan")?;
            let last_date: Option<String> = conn
                .query_row("SELECT MAX(date) FROM history", [], |row| row.get(0))
                .optional()?
                .flatten();
            (
                stats.0,
                stats.1,
                musiketan_stats.0,
                musiketan_stats.1,
                last_date,
            )
        } else {
            (0, 0, 0, 0, None)
        };

    let schedule_db = default_schedule_db_path()?;
    let now_ms = Local::now().timestamp_millis();
    let upcoming_planner_entries = if schedule_db.exists() {
        let conn = open_schedule_db(&schedule_db)?;
        conn.query_row(
            "SELECT COUNT(*) FROM schedule_entries
             WHERE planner_key IS NOT NULL AND at_unix_ms >= ?1",
            params![now_ms],
            |row| row.get::<_, i64>(0),
        )?
    } else {
        0
    };

    if json {
        let value = serde_json::json!({
            "enabled": config.planner.enabled,
            "music_dir": config.planner.music_dir,
            "musiketan_dir": config.planner.musiketan_dir,
            "lists_dir": config.planner.lists_dir,
            "horizon_days": config.planner.horizon_days,
            "repeat_days": config.planner.repeat_days,
            "planner_db": planner_db.display().to_string(),
            "indexed_tracks": indexed_tracks,
            "indexed_duration_hours": (total_duration_ms as f64) / 3_600_000.0,
            "musiketan_tracks": musiketan_tracks,
            "musiketan_duration_hours": (musiketan_duration_ms as f64) / 3_600_000.0,
            "last_planned_date": last_planned_date,
            "upcoming_planner_entries": upcoming_planner_entries,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&value).context("Failed to serialize planner status")?
        );
        return Ok(());
    }

    println!(
        "Planner | enabled {} | music_dir {} | musiketan_dir {} | lists_dir {} | horizon_days {} | repeat_days {}",
        config.planner.enabled,
        config.planner.music_dir.as_deref().unwrap_or("none"),
        config.planner.musiketan_dir.as_deref().unwrap_or("none"),
        config.planner.lists_dir.as_deref().unwrap_or("none"),
        config.planner.horizon_days,
        config.planner.repeat_days
    );
    println!(
        "Index | db {} | tracks {} | duration {:.1} h | musiketan_tracks {} | musiketan_duration {:.1} h | last_planned_date {}",
        planner_db.display(),
        indexed_tracks,
        (total_duration_ms as f64) / 3_600_000.0,
        musiketan_tracks,
        (musiketan_duration_ms as f64) / 3_600_000.0,
        last_planned_date.as_deref().unwrap_or("none")
    );
    println!("Schedule | upcoming planner entries {upcoming_planner_entries}");
    Ok(())
}

pub fn run_planner_scan(
    config_path: &Path,
    planner_db_override: Option<PathBuf>,
    force: bool,
) -> Result<()> {
    let config = load_app_config(config_path)?;
    let music_dir = config
        .planner
        .music_dir
        .as_deref()
        .context("Planner music_dir is not configured")?;
    let planner_db = match planner_db_override {
        Some(path) => path,
        None => default_planner_db_path()?,
    };
    let summary = index_library(
        &planner_db,
        Path::new(music_dir),
        config.planner.musiketan_dir.as_deref().map(Path::new),
        force,
    )?;
    println!(
        "Indexed {} tracks ({:.1} h) in {} in {:.1}s | added {} | updated {} | removed {}",
        summary.total_tracks,
        (summary.total_duration_ms as f64) / 3_600_000.0,
        planner_db.display(),
        summary.elapsed_secs,
        summary.added,
        summary.updated,
        summary.removed
    );
    Ok(())
}

pub fn run_planner_generate(
    config_path: &Path,
    planner_db_override: Option<PathBuf>,
    date_input: Option<&str>,
    dry_run: bool,
) -> Result<()> {
    let config = load_app_config(config_path)?;
    let planner_db = match planner_db_override {
        Some(path) => path,
        None => default_planner_db_path()?,
    };
    let schedule_db = default_schedule_db_path()?;
    let date = parse_planner_date(date_input)?;
    let music_dir = config
        .planner
        .music_dir
        .as_deref()
        .context("Planner music_dir is not configured")?;
    if !Path::new(music_dir).is_dir() {
        bail!("Planner music directory is unavailable: {music_dir}");
    }
    let generated = generate_date(&config, &planner_db, &schedule_db, date, dry_run)?;
    if dry_run {
        let conn = open_planner_db(&planner_db)?;
        let library = load_library(&conn)?;
        let musiketan_active = validate_musiketan(&config, &library, date)?;
        let day = plan_day(
            &library,
            &conn,
            date,
            Local::now().timestamp_millis(),
            config.planner.repeat_days,
            musiketan_active,
        )?;
        print!("{}", render_escaleta(&day));
    } else {
        println!(
            "Planner generated {} | blocks {} | tracks {} | covered {:.1} h | escaleta {}",
            generated.date,
            generated.blocks,
            generated.tracks,
            (generated.covered_ms as f64) / 3_600_000.0,
            generated
                .escaleta_path
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "none".to_string())
        );
    }
    Ok(())
}

pub fn run_planner_sync(
    config_path: &Path,
    planner_db_override: Option<PathBuf>,
) -> Result<()> {
    let config = load_app_config(config_path)?;
    let schedule_db = default_schedule_db_path()?;
    let planner_db = match planner_db_override {
        Some(path) => path,
        None => default_planner_db_path()?,
    };
    let report = sync_planner_schedule_with_db(&schedule_db, &config, &planner_db)?;
    if report.generated_dates.is_empty() {
        println!("Planner schedule is already up to date");
    } else {
        println!(
            "Planner generated {} date(s) and inserted {} schedule entries",
            report.generated_dates.len(),
            report.inserted_entries
        );
    }
    Ok(())
}

pub fn sync_planner_schedule(schedule_db: &Path, config_path: &Path) -> Result<PlannerSyncReport> {
    let config = load_app_config(config_path)?;
    if !config.planner.enabled {
        return Ok(PlannerSyncReport::default());
    }
    let planner_db = default_planner_db_path()?;
    sync_planner_schedule_with_db(schedule_db, &config, &planner_db)
}

fn sync_planner_schedule_with_db(
    schedule_db: &Path,
    config: &AppConfig,
    planner_db: &Path,
) -> Result<PlannerSyncReport> {
    if !config.planner.enabled {
        return Ok(PlannerSyncReport::default());
    }
    let music_dir = config
        .planner
        .music_dir
        .as_deref()
        .context("Planner music_dir is not configured")?;
    if !Path::new(music_dir).is_dir() {
        bail!("Planner music directory is unavailable: {music_dir}");
    }
    let lists_dir = config
        .planner
        .lists_dir
        .as_deref()
        .context("Planner lists_dir is not configured")?;
    if !Path::new(lists_dir).exists() {
        bail!("Planner lists directory is unavailable: {lists_dir}");
    }

    let planner_conn = open_planner_db(planner_db)?;
    let (track_count, _) = library_stats(&planner_conn)?;
    if track_count == 0 {
        bail!("Planner library index is empty; run `radio-rust planner scan`");
    }

    let now = Local::now();
    let today = now.date_naive();
    let start_of_today = local_datetime(today, 0)?.timestamp_millis();
    let history_cutoff = (today - ChronoDuration::days(PLANNER_HISTORY_RETENTION_DAYS))
        .format("%Y-%m-%d")
        .to_string();
    planner_conn.execute(
        "DELETE FROM history WHERE date < ?1",
        params![history_cutoff],
    )?;

    let schedule_conn = open_schedule_db(schedule_db)?;
    schedule_conn.execute(
        "DELETE FROM schedule_entries WHERE planner_key IS NOT NULL AND at_unix_ms < ?1",
        params![start_of_today],
    )?;

    let mut missing_dates = Vec::new();
    for offset in 0..=config.planner.horizon_days.max(1) {
        let date = today + ChronoDuration::days(offset as i64);
        let date_prefix = format!("{}:%", date.format("%Y-%m-%d"));
        let existing: i64 = schedule_conn.query_row(
            "SELECT COUNT(*) FROM schedule_entries WHERE planner_key LIKE ?1",
            params![date_prefix],
            |row| row.get(0),
        )?;
        if existing == 0 {
            missing_dates.push(date);
        }
    }
    drop(schedule_conn);
    drop(planner_conn);

    let mut report = PlannerSyncReport::default();
    for date in missing_dates {
        let generated = generate_date(config, planner_db, schedule_db, date, false)?;
        report.inserted_entries += generated.tracks;
        report.generated_dates.push(date);
    }
    Ok(report)
}

fn generate_date(
    config: &AppConfig,
    planner_db: &Path,
    schedule_db: &Path,
    date: NaiveDate,
    dry_run: bool,
) -> Result<GeneratedDay> {
    let mut planner_conn = open_planner_db(planner_db)?;
    let library = load_library(&planner_conn)?;
    if library.tracks.is_empty() {
        bail!("Planner library index is empty; run `radio-rust planner scan`");
    }
    let musiketan_active = validate_musiketan(config, &library, date)?;

    let date_text = date.format("%Y-%m-%d").to_string();
    if !dry_run {
        planner_conn.execute("DELETE FROM history WHERE date = ?1", params![date_text])?;
    }

    let now_ms = if date == Local::now().date_naive() {
        Local::now().timestamp_millis()
    } else {
        local_datetime(date, 0)?.timestamp_millis()
    };
    let day = plan_day(
        &library,
        &planner_conn,
        date,
        now_ms,
        config.planner.repeat_days,
        musiketan_active,
    )?;

    let block_count = day.blocks.len();
    let track_count: usize = day.blocks.iter().map(|block| block.tracks.len()).sum();
    let covered_ms: i64 = day
        .blocks
        .iter()
        .map(|block| block.end_ms - block.start_ms)
        .sum();

    if dry_run {
        return Ok(GeneratedDay {
            date,
            blocks: block_count,
            tracks: track_count,
            covered_ms,
            escaleta_path: None,
        });
    }

    let lists_dir = config
        .planner
        .lists_dir
        .as_deref()
        .context("Planner lists_dir is not configured")?;
    let escaleta_path = write_playlist_outputs(Path::new(lists_dir), &day)?;

    publish_schedule_entries(schedule_db, config, &day)?;
    publish_history(&mut planner_conn, &day)?;

    Ok(GeneratedDay {
        date,
        blocks: block_count,
        tracks: track_count,
        covered_ms,
        escaleta_path: Some(escaleta_path),
    })
}

fn publish_schedule_entries(schedule_db: &Path, config: &AppConfig, day: &PlannedDay) -> Result<()> {
    let mut conn = open_schedule_db(schedule_db)?;
    let transaction = conn
        .transaction()
        .context("Failed to start planner schedule transaction")?;
    let date_text = day.date.format("%Y-%m-%d").to_string();
    let prefix = format!("{date_text}:%");
    transaction.execute(
        "DELETE FROM schedule_entries WHERE planner_key LIKE ?1",
        params![prefix],
    )?;

    let fade_in = i64::try_from(config.fade.duration).context("Fade duration too large")?;
    let fade_out = i64::try_from(config.fade.duration).context("Fade duration too large")?;
    let volume = config.playback.default_volume;
    let mute = if config.playback.default_mute { 1 } else { 0 };

    for block in &day.blocks {
        for (index, track) in block.tracks.iter().enumerate() {
            let at = Local
                .timestamp_millis_opt(track.at_ms)
                .single()
                .context("Invalid planner timestamp")?;
            let planner_key = format!("{date_text}:{}:{:04}", block.slot_id, index);
            transaction.execute(
                "INSERT INTO schedule_entries
                    (file, at_unix_ms, at_rfc3339, fade_in_secs, fade_out_secs, volume, mute, planner_key)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    &track.path,
                    track.at_ms,
                    at.to_rfc3339(),
                    fade_in,
                    fade_out,
                    volume,
                    mute,
                    planner_key,
                ],
            )
            .with_context(|| format!("Failed to schedule planner track {}", track.path))?;
        }
    }
    transaction
        .commit()
        .context("Failed to commit planner schedule transaction")?;
    Ok(())
}

fn publish_history(conn: &mut Connection, day: &PlannedDay) -> Result<()> {
    let date_text = day.date.format("%Y-%m-%d").to_string();
    let transaction = conn
        .transaction()
        .context("Failed to start planner history transaction")?;
    transaction.execute("DELETE FROM history WHERE date = ?1", params![date_text])?;
    for block in &day.blocks {
        for track in &block.tracks {
            transaction.execute(
                "INSERT INTO history (date, slot, path) VALUES (?1, ?2, ?3)",
                params![date_text, block.slot_id, track.path],
            )?;
        }
    }
    transaction
        .commit()
        .context("Failed to commit planner history transaction")?;
    Ok(())
}

fn plan_musiketan_block(
    library: &Library,
    slot: &SlotDef,
    start_ms: i64,
    slot_end: i64,
    rng: &mut Rng,
    used_day: &mut HashSet<usize>,
    excluded: &HashSet<String>,
) -> Result<PlannedBlock> {
    let split_ms = (start_ms
        + (((slot_end - start_ms) as f64) * MUSIKETAN_RATIO).round() as i64)
        .clamp(start_ms, slot_end);
    let mut tracks = Vec::new();

    let mut musiketan_pool = BalancedPool::from_folder_map(&library.musiketan_folders, rng);
    let mut cursor_ms = start_ms;
    let mut last_series: Option<String> = None;
    while cursor_ms < split_ms {
        let Some(index) = musiketan_pool.take(
            library,
            used_day,
            excluded,
            last_series.as_deref(),
        ) else {
            bail!("Not enough MUSIKETAN tracks to fill slot {}", slot.id);
        };
        let track = &library.tracks[index];
        if track.duration_ms <= 0 {
            continue;
        }
        used_day.insert(index);
        last_series = Some(track.series.clone());
        tracks.push(PlannedTrack {
            path: track.path.clone(),
            folder: track.folder.clone(),
            duration_ms: track.duration_ms,
            euskera: track.euskera,
            at_ms: cursor_ms,
        });
        cursor_ms = cursor_ms
            .checked_add(track.duration_ms)
            .context("Planner duration overflow")?;
    }

    let mut other_pool = BalancedPool::new(library, GROUP3_FOLDERS, rng);
    let mut cursor_ms = split_ms;
    let mut last_series: Option<String> = None;
    while cursor_ms < slot_end {
        let Some(index) = other_pool.take(library, used_day, excluded, last_series.as_deref())
        else {
            bail!("Not enough tracks to fill planner slot {}", slot.id);
        };
        let track = &library.tracks[index];
        if track.duration_ms <= 0 {
            continue;
        }
        used_day.insert(index);
        last_series = Some(track.series.clone());
        tracks.push(PlannedTrack {
            path: track.path.clone(),
            folder: track.folder.clone(),
            duration_ms: track.duration_ms,
            euskera: track.euskera,
            at_ms: cursor_ms,
        });
        cursor_ms = cursor_ms
            .checked_add(track.duration_ms)
            .context("Planner duration overflow")?;
    }

    Ok(PlannedBlock {
        slot_id: slot.id,
        slot_name: slot.name,
        start_ms,
        end_ms: slot_end,
        tracks,
    })
}

fn plan_day(
    library: &Library,
    conn: &Connection,
    date: NaiveDate,
    now_ms: i64,
    repeat_days: u64,
    musiketan_active: bool,
) -> Result<PlannedDay> {
    let now_date = Local
        .timestamp_millis_opt(now_ms)
        .single()
        .context("Invalid current planner timestamp")?
        .date_naive();
    if date < now_date {
        bail!("Cannot generate a planner day in the past: {date}");
    }

    let excluded = if is_gabonak_holiday(date) {
        HashSet::new()
    } else {
        load_recent_paths(conn, date, repeat_days)?
    };
    let mut used_day = HashSet::new();
    let seed = (date.num_days_from_ce() as u64)
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .rotate_left(17);
    let mut rng = Rng::new(seed);
    let mut blocks = Vec::new();

    for slot in slots_for_day(date, musiketan_active) {
        if matches!(slot.kind, SlotKind::Group2General)
            && !matches!(
                date.weekday(),
                Weekday::Fri | Weekday::Sat | Weekday::Sun
            )
        {
            continue;
        }
        let slot_start = local_datetime(date, slot.start_min)?.timestamp_millis();
        let slot_end = local_datetime(date, slot.end_min)?.timestamp_millis();
        if slot_end <= now_ms {
            continue;
        }
        let start_ms = if slot_start < now_ms {
            now_ms
        } else {
            slot_start
        };
        if start_ms >= slot_end {
            continue;
        }

        if matches!(slot.kind, SlotKind::Musiketan) {
            let block = plan_musiketan_block(
                library,
                &slot,
                start_ms,
                slot_end,
                &mut rng,
                &mut used_day,
                &excluded,
            )?;
            blocks.push(block);
            continue;
        }

        let mut pool = build_slot_pool(slot.kind, library, &mut rng);
        let mut elapsed_ms = 0i64;
        let mut last_series: Option<String> = None;
        let mut tracks = Vec::new();
        let target_ms = slot_end - start_ms;

        while elapsed_ms < target_ms {
            let Some(index) = pool.take(library, &used_day, &excluded, last_series.as_deref())
            else {
                bail!(
                    "Not enough tracks to fill planner slot {} on {}",
                    slot.id,
                    date
                );
            };
            let track = &library.tracks[index];
            if track.duration_ms <= 0 {
                continue;
            }
            let at_ms = start_ms + elapsed_ms;
            used_day.insert(index);
            last_series = Some(track.series.clone());
            elapsed_ms = elapsed_ms
                .checked_add(track.duration_ms)
                .context("Planner duration overflow")?;
            tracks.push(PlannedTrack {
                path: track.path.clone(),
                folder: track.folder.clone(),
                duration_ms: track.duration_ms,
                euskera: track.euskera,
                at_ms,
            });
        }

        blocks.push(PlannedBlock {
            slot_id: slot.id,
            slot_name: slot.name,
            start_ms,
            end_ms: slot_end,
            tracks,
        });
    }

    Ok(PlannedDay { date, blocks })
}

fn load_recent_paths(
    conn: &Connection,
    date: NaiveDate,
    repeat_days: u64,
) -> Result<HashSet<String>> {
    if repeat_days == 0 {
        return Ok(HashSet::new());
    }
    let earliest = (date - ChronoDuration::days(repeat_days as i64))
        .format("%Y-%m-%d")
        .to_string();
    let target = date.format("%Y-%m-%d").to_string();
    let mut stmt = conn.prepare(
        "SELECT DISTINCT path FROM history WHERE date >= ?1 AND date < ?2",
    )?;
    let paths = stmt
        .query_map(params![earliest, target], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<HashSet<_>, _>>()?;
    Ok(paths)
}

fn local_datetime(date: NaiveDate, minute_of_day: u32) -> Result<DateTime<Local>> {
    let day_offset = (minute_of_day / 1440) as i64;
    let minutes = (minute_of_day % 1440) as i64;
    let naive = date
        .and_hms_opt(0, 0, 0)
        .context("Invalid planner date")?
        + ChronoDuration::days(day_offset)
        + ChronoDuration::minutes(minutes);
    match Local.from_local_datetime(&naive) {
        LocalResult::Single(dt) => Ok(dt),
        LocalResult::Ambiguous(first, _) => Ok(first),
        LocalResult::None => bail!("Local time {naive} does not exist in Europe/Madrid"),
    }
}

fn parse_planner_date(input: Option<&str>) -> Result<NaiveDate> {
    match input {
        None => Ok(Local::now().date_naive()),
        Some("today") => Ok(Local::now().date_naive()),
        Some("tomorrow") => Ok(Local::now().date_naive() + ChronoDuration::days(1)),
        Some(value) => NaiveDate::parse_from_str(value, "%Y-%m-%d")
            .with_context(|| format!("Invalid planner date {value}. Use YYYY-MM-DD")),
    }
}

fn write_playlist_outputs(lists_dir: &Path, day: &PlannedDay) -> Result<PathBuf> {
    let date_dir = lists_dir.join(day.date.format("%Y-%m-%d").to_string());
    fs::create_dir_all(&date_dir)
        .with_context(|| format!("Failed to create planner output directory {}", date_dir.display()))?;
    for block in &day.blocks {
        let playlist_path = date_dir.join(format!("{}.m3u8", block.slot_id));
        let contents = render_m3u8(day.date, block);
        write_file_atomic(&playlist_path, contents.as_bytes())?;

        let xspf_path = date_dir.join(format!("{}.xspf", block.slot_id));
        let contents = render_xspf(day.date, block)?;
        write_file_atomic(&xspf_path, contents.as_bytes())?;
    }
    let escaleta_path = date_dir.join("escaleta.md");
    let contents = render_escaleta(day);
    write_file_atomic(&escaleta_path, contents.as_bytes())?;
    Ok(escaleta_path)
}

fn write_file_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("Invalid planner output filename")?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temp = parent.join(format!(
        ".{filename}.{}.{}.tmp",
        std::process::id(),
        nonce
    ));
    let result = (|| -> Result<()> {
        let mut file = File::create(&temp)
            .with_context(|| format!("Failed to create {}", temp.display()))?;
        file.write_all(contents)
            .with_context(|| format!("Failed to write {}", temp.display()))?;
        file.sync_all()
            .with_context(|| format!("Failed to sync {}", temp.display()))?;
        fs::rename(&temp, path)
            .with_context(|| format!("Failed to replace {}", path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn render_escaleta(day: &PlannedDay) -> String {
    let mut output = String::new();
    let _ = writeln!(
        output,
        "# Escaleta {} ({}, Europe/Madrid)",
        day.date,
        weekday_es(day.date)
    );
    for block in &day.blocks {
        let _ = writeln!(
            output,
            "\n## {}–{} · {}",
            format_time(block.start_ms),
            format_time(block.end_ms),
            block.slot_name
        );
        let _ = writeln!(
            output,
            "| Inicio | Fin | Duración | Carpeta | Idioma | Archivo |"
        );
        let _ = writeln!(output, "|---|---|---|---|---|---|");
        for track in &block.tracks {
            let effective_end = (track.at_ms + track.duration_ms).min(block.end_ms);
            let _ = writeln!(
                output,
                "| {} | {} | {} | {} | {} | {} |",
                format_time(track.at_ms),
                format_time(effective_end),
                format_duration(effective_end - track.at_ms),
                track.folder,
                if track.euskera { "Euskera" } else { "Otros" },
                escape_markdown(&file_name(&track.path))
            );
        }
    }
    output
}

fn render_m3u8(date: NaiveDate, block: &PlannedBlock) -> String {
    let mut output = String::from("#EXTM3U\n");
    let _ = writeln!(
        output,
        "#PLAYLIST:{} {} {}–{}",
        block.slot_name,
        date,
        format_time(block.start_ms),
        format_time(block.end_ms)
    );
    for track in &block.tracks {
        let effective_end = (track.at_ms + track.duration_ms).min(block.end_ms);
        let seconds = ((effective_end - track.at_ms) + 999) / 1000;
        let title = format!(
            "{} - {}",
            track.folder,
            file_stem(&track.path)
        );
        let _ = writeln!(output, "#EXTINF:{seconds},{title}");
        let _ = writeln!(output, "{}", track.path);
    }
    output
}

fn render_xspf(date: NaiveDate, block: &PlannedBlock) -> Result<String> {
    let mut output = String::new();
    output.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    output.push_str("<playlist version=\"1\" xmlns=\"http://xspf.org/ns/0/\">\n");
    let _ = writeln!(
        output,
        "  <title>{} {} {}–{}</title>",
        xml_escape(block.slot_name),
        date,
        format_time(block.start_ms),
        format_time(block.end_ms)
    );
    output.push_str("  <trackList>\n");
    for track in &block.tracks {
        let effective_end = (track.at_ms + track.duration_ms).min(block.end_ms);
        let duration_ms = (effective_end - track.at_ms).max(0);
        let uri = gstreamer::glib::filename_to_uri(Path::new(&track.path), None)
            .with_context(|| format!("Failed to build file URI for {}", track.path))?;
        let title = format!("{} - {}", track.folder, file_stem(&track.path));
        let _ = writeln!(output, "    <track>");
        let _ = writeln!(
            output,
            "      <location>{}</location>",
            xml_escape(&uri.to_string())
        );
        let _ = writeln!(output, "      <title>{}</title>", xml_escape(&title));
        let _ = writeln!(output, "      <duration>{duration_ms}</duration>");
        let _ = writeln!(output, "    </track>");
    }
    output.push_str("  </trackList>\n");
    output.push_str("</playlist>\n");
    Ok(output)
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn format_time(ms: i64) -> String {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|dt| dt.format("%H:%M:%S").to_string())
        .unwrap_or_else(|| "??:??:??".to_string())
}

fn format_duration(ms: i64) -> String {
    let total_seconds = (ms.max(0) + 500) / 1000;
    format!("{:02}:{:02}", total_seconds / 60, total_seconds % 60)
}

fn file_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
        .to_string()
}

fn file_stem(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
        .to_string()
}

fn escape_markdown(value: &str) -> String {
    value.replace('|', "\\|")
}

fn weekday_es(date: NaiveDate) -> &'static str {
    match date.weekday() {
        Weekday::Mon => "lunes",
        Weekday::Tue => "martes",
        Weekday::Wed => "miércoles",
        Weekday::Thu => "jueves",
        Weekday::Fri => "viernes",
        Weekday::Sat => "sábado",
        Weekday::Sun => "domingo",
    }
}

fn open_planner_db(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create planner directory {}", parent.display()))?;
    }
    let conn = Connection::open(path)
        .with_context(|| format!("Failed to open planner database {}", path.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .context("Failed to configure planner database busy timeout")?;
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS tracks (
            path TEXT PRIMARY KEY,
            folder TEXT NOT NULL,
            duration_ms INTEGER NOT NULL,
            series TEXT NOT NULL,
            euskera INTEGER NOT NULL CHECK (euskera IN (0, 1)),
            source TEXT NOT NULL DEFAULT 'main',
            mtime_ns INTEGER NOT NULL,
            size INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS tracks_folder_idx ON tracks (folder);
        CREATE TABLE IF NOT EXISTS history (
            id INTEGER PRIMARY KEY,
            date TEXT NOT NULL,
            slot TEXT NOT NULL,
            path TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS history_date_idx ON history (date);
        CREATE INDEX IF NOT EXISTS history_path_idx ON history (path);
        ",
    )
    .context("Failed to initialize planner database schema")?;
    let has_source = {
        let mut stmt = conn
            .prepare("PRAGMA table_info(tracks)")
            .context("Failed to inspect planner tracks schema")?;
        let mut rows = stmt.query([]).context("Failed to query planner tracks schema")?;
        let mut found = false;
        while let Some(row) = rows.next().context("Failed to read planner tracks schema")? {
            let name: String = row.get(1).context("Invalid PRAGMA table_info row")?;
            if name == "source" {
                found = true;
                break;
            }
        }
        found
    };
    if !has_source {
        conn.execute(
            "ALTER TABLE tracks ADD COLUMN source TEXT NOT NULL DEFAULT 'main'",
            [],
        )
        .context("Failed to migrate planner tracks source column")?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS tracks_source_idx ON tracks (source);",
    )
    .context("Failed to create planner tracks source index")?;
    Ok(conn)
}

fn library_stats(conn: &Connection) -> Result<(i64, i64)> {
    let (count, total): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(duration_ms), 0) FROM tracks",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok((count, total))
}

fn source_stats(conn: &Connection, source: &str) -> Result<(i64, i64)> {
    let (count, total): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(duration_ms), 0) FROM tracks WHERE source = ?1",
        params![source],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok((count, total))
}

fn validate_musiketan(config: &AppConfig, library: &Library, date: NaiveDate) -> Result<bool> {
    if is_gabonak_holiday(date) {
        return Ok(false);
    }
    if !matches!(
        date.weekday(),
        Weekday::Mon | Weekday::Tue | Weekday::Wed | Weekday::Thu
    ) {
        return Ok(false);
    }
    let Some(dir) = config.planner.musiketan_dir.as_deref() else {
        return Ok(false);
    };
    if !Path::new(dir).is_dir() {
        eprintln!(
            "Planner MUSIKETAN directory unavailable ({dir}); generating this day without Musiketan block"
        );
        return Ok(false);
    }
    if library.musiketan.is_empty() {
        eprintln!(
            "Planner MUSIKETAN library index is empty; generating this day without Musiketan block"
        );
        return Ok(false);
    }
    Ok(true)
}

fn load_library(conn: &Connection) -> Result<Library> {
    let mut stmt = conn.prepare(
        "SELECT path, folder, duration_ms, series, euskera, source
         FROM tracks
         WHERE duration_ms > 0
         ORDER BY path ASC",
    )?;
    let mut tracks = Vec::new();
    let mut folders: HashMap<String, Vec<usize>> = HashMap::new();
    let mut musiketan = Vec::new();
    let mut musiketan_folders: HashMap<String, Vec<usize>> = HashMap::new();
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, String>(5)?,
        ))
    })?;
    for row in rows {
        let (path, folder, duration_ms, series, euskera, source) = row?;
        let index = tracks.len();
        if source == "musiketan" {
            musiketan.push(index);
            musiketan_folders
                .entry(folder.clone())
                .or_default()
                .push(index);
        } else {
            folders.entry(folder.clone()).or_default().push(index);
        }
        tracks.push(Track {
            path,
            folder,
            duration_ms,
            series,
            euskera: source != "musiketan" && euskera != 0,
        });
    }
    Ok(Library {
        tracks,
        folders,
        musiketan,
        musiketan_folders,
    })
}

fn index_library(
    db_path: &Path,
    music_dir: &Path,
    musiketan_dir: Option<&Path>,
    force: bool,
) -> Result<ScanSummary> {
    if !music_dir.is_dir() {
        bail!("Music directory does not exist: {}", music_dir.display());
    }
    if let Some(dir) = musiketan_dir {
        if !dir.is_dir() {
            bail!("MUSIKETAN music directory does not exist: {}", dir.display());
        }
    }
    let root = music_dir
        .canonicalize()
        .with_context(|| format!("Failed to canonicalize music directory {}", music_dir.display()))?;
    let musiketan_root = match musiketan_dir {
        Some(dir) => Some(dir.canonicalize().with_context(|| {
            format!("Failed to canonicalize MUSIKETAN music directory {}", dir.display())
        })?),
        None => None,
    };
    let started = std::time::Instant::now();
    let mut conn = open_planner_db(db_path)?;
    let existing: HashMap<String, (i64, i64, String)> = {
        let mut stmt = conn.prepare("SELECT path, mtime_ns, size, source FROM tracks")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let (path, mtime_ns, size, source) = row?;
            map.insert(path, (mtime_ns, size, source));
        }
        map
    };

    let mut files: Vec<(String, String, PathBuf)> = Vec::new();
    let mut roots: Vec<(&str, &Path)> = vec![("main", root.as_path())];
    if let Some(root_path) = musiketan_root.as_deref() {
        roots.push(("musiketan", root_path));
    }
    for (source, root_path) in roots {
        let mut root_files = Vec::new();
        collect_audio_files(root_path, &mut root_files)?;
        for (folder, path) in root_files {
            files.push((source.to_string(), folder, path));
            if files.len() > MAX_SCAN_FILES {
                bail!("Music library exceeds the {MAX_SCAN_FILES} file limit");
            }
        }
    }

    let mut visited = HashSet::with_capacity(files.len());
    let mut added = 0i64;
    let mut updated = 0i64;
    let mut skipped_errors = 0usize;

    let transaction = conn
        .transaction()
        .context("Failed to start planner scan transaction")?;
    for (source, folder, path) in files {
        let path_string = path.display().to_string();
        visited.insert(path_string.clone());
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => {
                eprintln!("Skipping {}: {error}", path.display());
                skipped_errors += 1;
                continue;
            }
        };
        let mtime_ns = metadata
            .mtime()
            .saturating_mul(1_000_000_000)
            .saturating_add(metadata.mtime_nsec());
        let size = i64::try_from(metadata.len()).unwrap_or(i64::MAX);
        let known = existing.get(&path_string).cloned();
        if !force && known == Some((mtime_ns, size, source.clone())) {
            continue;
        }
        let duration_ms = match audio_duration_ms(&path) {
            Ok(duration_ms) if duration_ms > 0 => duration_ms,
            Ok(_) => continue,
            Err(error) => {
                eprintln!("Skipping {}: {error:#}", path.display());
                skipped_errors += 1;
                continue;
            }
        };
        let series = series_key(&path);
        let euskera = if source == "main" && folder == EUSKERA_FOLDER {
            1
        } else {
            0
        };
        transaction
            .execute(
                "INSERT INTO tracks (path, folder, duration_ms, series, euskera, source, mtime_ns, size)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(path) DO UPDATE SET
                    folder = excluded.folder,
                    duration_ms = excluded.duration_ms,
                    series = excluded.series,
                    euskera = excluded.euskera,
                    source = excluded.source,
                    mtime_ns = excluded.mtime_ns,
                    size = excluded.size",
                params![
                    &path_string,
                    &folder,
                    duration_ms,
                    &series,
                    euskera,
                    &source,
                    mtime_ns,
                    size,
                ],
            )
            .with_context(|| format!("Failed to index {}", path.display()))?;
        if known.is_some() {
            updated += 1;
        } else {
            added += 1;
        }
    }

    let removed_paths: Vec<String> = existing
        .keys()
        .filter(|path| !visited.contains(*path))
        .cloned()
        .collect();
    let mut removed = 0i64;
    for path in removed_paths {
        transaction.execute("DELETE FROM tracks WHERE path = ?1", params![path])?;
        transaction.execute("DELETE FROM history WHERE path = ?1", params![path])?;
        removed += 1;
    }
    transaction
        .commit()
        .context("Failed to commit planner scan transaction")?;

    if skipped_errors > 0 {
        eprintln!("Skipped {skipped_errors} unreadable or unsupported file(s)");
    }
    let (total_tracks, total_duration_ms) = library_stats(&conn)?;
    Ok(ScanSummary {
        total_tracks,
        added,
        updated,
        removed,
        total_duration_ms,
        elapsed_secs: started.elapsed().as_secs_f64(),
    })
}

fn collect_audio_files(root: &Path, output: &mut Vec<(String, PathBuf)>) -> Result<()> {
    let entries = fs::read_dir(root)
        .with_context(|| format!("Failed to read music directory {}", root.display()))?;
    for entry in entries {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if !file_type.is_dir() || file_type.is_symlink() {
            continue;
        }
        let folder = entry.file_name().to_string_lossy().to_string();
        let mut pending = vec![entry.path()];
        while let Some(directory) = pending.pop() {
            for child in fs::read_dir(&directory)
                .with_context(|| format!("Failed to read {}", directory.display()))?
            {
                let child = child?;
                let child_type = child.file_type()?;
                if child_type.is_symlink() {
                    continue;
                }
                if child_type.is_dir() {
                    pending.push(child.path());
                } else if child_type.is_file() && is_audio_file(&child.path()) {
                    output.push((folder.clone(), child.path()));
                    if output.len() > MAX_SCAN_FILES {
                        bail!("Music library exceeds the {MAX_SCAN_FILES} file limit");
                    }
                }
            }
        }
    }
    Ok(())
}

fn is_audio_file(path: &Path) -> bool {
    let Some(extension) = path.extension().and_then(|ext| ext.to_str()) else {
        return false;
    };
    let extension = extension.to_ascii_lowercase();
    extension != "xspf" && SUPPORTED_EXTENSIONS.contains(&extension.as_str())
}

fn series_key(path: &Path) -> String {
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .trim();
    match stem.rsplit_once(' ') {
        Some((prefix, suffix))
            if !prefix.is_empty()
                && !suffix.is_empty()
                && suffix.chars().all(|character| character.is_ascii_digit()) =>
        {
            prefix.to_string()
        }
        _ => stem.to_string(),
    }
}

fn audio_duration_ms(path: &Path) -> Result<i64> {
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if extension == "mp3" {
        if let Some(duration) = mp3_duration_ms(path) {
            return Ok(duration);
        }
    }
    ffprobe_duration_ms(path)
}

fn mp3_duration_ms(path: &Path) -> Option<i64> {
    let size = fs::metadata(path).ok()?.len();
    if size < 4 {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let mut header = [0u8; 10];
    let read = file.read(&mut header).ok()?;
    let mut start = 0u64;
    if read >= 10 && &header[..3] == b"ID3" {
        let flags = header[5];
        let tag_size = ((header[6] as u64 & 0x7f) << 21)
            | ((header[7] as u64 & 0x7f) << 14)
            | ((header[8] as u64 & 0x7f) << 7)
            | (header[9] as u64 & 0x7f);
        start = 10 + tag_size + if flags & 0x10 != 0 { 10 } else { 0 };
    }
    if start >= size {
        return None;
    }

    let mut trailing = 0u64;
    if size >= 128 {
        file.seek(SeekFrom::Start(size - 128)).ok()?;
        let mut tail = [0u8; 128];
        if file.read_exact(&mut tail).is_ok() && &tail[..3] == b"TAG" {
            trailing = 128;
        }
    }

    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buffer = vec![0u8; (size - start).min(65_536) as usize];
    let bytes_read = file.read(&mut buffer).ok()?;
    buffer.truncate(bytes_read);
    for offset in 0..buffer.len().saturating_sub(4) {
        let Some(frame) = parse_mp3_frame_header(&buffer[offset..offset + 4]) else {
            continue;
        };
        let side_info = match (frame.version, frame.channels) {
            (1, 1) => 17,
            (1, _) => 32,
            (_, 1) => 9,
            (_, _) => 17,
        };
        let xing_offset = offset
            + 4
            + if frame.protected { 2 } else { 0 }
            + side_info;
        if xing_offset + 12 <= buffer.len() {
            let tag = &buffer[xing_offset..xing_offset + 4];
            if tag == b"Xing" || tag == b"Info" {
                let flags = u32::from_be_bytes([
                    buffer[xing_offset + 4],
                    buffer[xing_offset + 5],
                    buffer[xing_offset + 6],
                    buffer[xing_offset + 7],
                ]);
                if flags & 1 != 0 {
                    let frames = u32::from_be_bytes([
                        buffer[xing_offset + 8],
                        buffer[xing_offset + 9],
                        buffer[xing_offset + 10],
                        buffer[xing_offset + 11],
                    ]);
                    if frames > 0 {
                        let duration_ms = (frames as f64) * (frame.samples_per_frame as f64)
                            * 1000.0
                            / (frame.sample_rate as f64);
                        return Some(duration_ms.round() as i64);
                    }
                }
            }
        }
        if start + trailing >= size {
            return None;
        }
        let audio_bytes = (size - start - trailing) as f64;
        let duration_ms = audio_bytes * 8000.0 / (frame.bitrate_bps as f64);
        if duration_ms.is_finite() && duration_ms > 0.0 {
            return Some(duration_ms.round() as i64);
        }
        return None;
    }
    None
}

struct Mp3FrameHeader {
    version: u8,
    bitrate_bps: u32,
    sample_rate: u32,
    samples_per_frame: u32,
    channels: u8,
    protected: bool,
}

fn parse_mp3_frame_header(bytes: &[u8]) -> Option<Mp3FrameHeader> {
    if bytes.len() < 4 || bytes[0] != 0xff || (bytes[1] & 0xe0) != 0xe0 {
        return None;
    }
    let version_bits = (bytes[1] >> 3) & 0x03;
    let version = match version_bits {
        3 => 1u8,
        2 => 2u8,
        0 => 25u8,
        _ => return None,
    };
    let layer_bits = (bytes[1] >> 1) & 0x03;
    if layer_bits != 1 {
        return None;
    }
    let bitrate_index = ((bytes[2] >> 4) & 0x0f) as usize;
    let sample_rate_index = ((bytes[2] >> 2) & 0x03) as usize;
    if bitrate_index == 0 || bitrate_index == 15 || sample_rate_index == 3 {
        return None;
    }
    let bitrate_kbps = if version == 1 {
        const TABLE: [u32; 16] = [
            0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0,
        ];
        TABLE[bitrate_index]
    } else {
        const TABLE: [u32; 16] = [
            0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0,
        ];
        TABLE[bitrate_index]
    };
    if bitrate_kbps == 0 {
        return None;
    }
    let sample_rate = match version {
        1 => [44100u32, 48000, 32000][sample_rate_index],
        2 => [22050u32, 24000, 16000][sample_rate_index],
        _ => [11025u32, 12000, 8000][sample_rate_index],
    };
    let padding = ((bytes[2] >> 1) & 0x01) as u32;
    let bitrate_bps = bitrate_kbps * 1000;
    let frame_length = if version == 1 {
        144 * bitrate_bps / sample_rate + padding
    } else {
        72 * bitrate_bps / sample_rate + padding
    };
    if frame_length < 24 {
        return None;
    }
    let channels = if (bytes[3] >> 6) == 3 { 1 } else { 2 };
    let protected = (bytes[1] & 0x01) == 0;
    let samples_per_frame = if version == 1 { 1152 } else { 576 };
    Some(Mp3FrameHeader {
        version,
        bitrate_bps,
        sample_rate,
        samples_per_frame,
        channels,
        protected,
    })
}

fn ffprobe_duration_ms(path: &Path) -> Result<i64> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .with_context(|| format!("Failed to run ffprobe for {}", path.display()))?;
    if !output.status.success() {
        bail!(
            "ffprobe failed for {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text
        .lines()
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .context("ffprobe returned no duration")?;
    let seconds: f64 = line
        .parse()
        .with_context(|| format!("Invalid ffprobe duration {line}"))?;
    if !seconds.is_finite() || seconds <= 0.0 {
        bail!("Invalid ffprobe duration {seconds}");
    }
    Ok((seconds * 1000.0).round() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_library() -> Library {
        let mut tracks = Vec::new();
        let mut folders: HashMap<String, Vec<usize>> = HashMap::new();
        let mut add = |folder: &str, count: usize, duration_ms: i64| {
            for index in 0..count {
                let path = format!("/music/{folder}/track {index:03}.mp3");
                let track_index = tracks.len();
                folders.entry(folder.to_string()).or_default().push(track_index);
                tracks.push(Track {
                    path,
                    folder: folder.to_string(),
                    duration_ms,
                    series: format!("{folder} series {index}"),
                    euskera: folder == EUSKERA_FOLDER,
                });
            }
        };
        for folder in GROUP1_FOLDERS {
            add(folder, 30, 600_000);
        }
        for folder in GROUP2_FOLDERS {
            add(folder, 120, 600_000);
        }
        for folder in GROUP3_FOLDERS {
            add(folder, 60, 600_000);
        }
        Library {
            tracks,
            folders,
            musiketan: Vec::new(),
            musiketan_folders: HashMap::new(),
        }
    }

    #[test]
    fn ratio_pool_rounds_forty_percent_by_song_count() {
        let library = test_library();
        let mut rng = Rng::new(7);
        let mut pool = RatioPool::new(&library, &mut rng);
        let used = HashSet::new();
        let excluded = HashSet::new();
        let mut euskera = 0usize;
        let mut total = 0usize;
        let mut last_series: Option<String> = None;
        for _ in 0..17 {
            let index = pool.take(&library, &used, &excluded, last_series.as_deref()).unwrap();
            total += 1;
            if library.tracks[index].euskera {
                euskera += 1;
            }
            last_series = Some(library.tracks[index].series.clone());
            assert_eq!(
                euskera,
                ((total as f64) * 0.4).round() as usize,
                "ratio mismatch after {total} songs"
            );
        }
    }

    #[test]
    fn monday_skips_bizkaia_slot_and_friday_keeps_music() {
        let library = test_library();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE history (id INTEGER PRIMARY KEY, date TEXT NOT NULL, slot TEXT NOT NULL, path TEXT NOT NULL);",
        )
        .unwrap();

        let monday = NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();
        let monday_start = local_datetime(monday, 0).unwrap().timestamp_millis();
        let monday_plan = plan_day(&library, &conn, monday, monday_start, 0, false).unwrap();
        assert!(!monday_plan
            .blocks
            .iter()
            .any(|block| block.slot_id == "13-15-grupo02"));
        let afternoon = monday_plan
            .blocks
            .iter()
            .find(|block| block.slot_id == "15-17-sobremesa")
            .unwrap();
        assert_eq!(format_time(afternoon.start_ms), "15:07:00");

        let friday = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        let friday_start = local_datetime(friday, 0).unwrap().timestamp_millis();
        let friday_plan = plan_day(&library, &conn, friday, friday_start, 0, false).unwrap();
        assert!(friday_plan
            .blocks
            .iter()
            .any(|block| block.slot_id == "13-15-grupo02"));
    }

    #[test]
    fn musiketan_slot_applies_monday_to_thursday_at_80_percent_time() {
        let mut library = test_library();
        let musiketan_index = library.tracks.len();
        library.tracks.push(Track {
            path: "/musiketan/70_80_90/MUSIKETAN_01.mp3".to_string(),
            folder: "70_80_90".to_string(),
            duration_ms: 14_000_000,
            series: "MUSIKETAN_01".to_string(),
            euskera: false,
        });
        library.musiketan.push(musiketan_index);
        library
            .musiketan_folders
            .insert("70_80_90".to_string(), vec![musiketan_index]);
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE history (id INTEGER PRIMARY KEY, date TEXT NOT NULL, slot TEXT NOT NULL, path TEXT NOT NULL);",
        )
        .unwrap();

        let thursday = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let thursday_start = local_datetime(thursday, 0).unwrap().timestamp_millis();
        let plan = plan_day(&library, &conn, thursday, thursday_start, 0, true).unwrap();
        let block = plan
            .blocks
            .iter()
            .find(|block| block.slot_id == "17-20-musiketan")
            .unwrap();
        assert_eq!(format_time(block.start_ms), "17:00:00");
        assert_eq!(format_time(block.end_ms), "20:00:00");
        let first = block.tracks.first().unwrap();
        assert_eq!(first.path, "/musiketan/70_80_90/MUSIKETAN_01.mp3");
        assert_eq!(first.at_ms, block.start_ms);
        let split = local_datetime(thursday, 19 * 60 + 24).unwrap().timestamp_millis();
        let other = block
            .tracks
            .iter()
            .find(|track| track.at_ms >= split)
            .unwrap();
        assert_eq!(other.at_ms, split);
        assert_ne!(other.path, first.path);
        let sobremesa = plan
            .blocks
            .iter()
            .find(|block| block.slot_id == "15-17-sobremesa")
            .unwrap();
        assert_eq!(format_time(sobremesa.end_ms), "17:00:00");

        let friday = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        let friday_start = local_datetime(friday, 0).unwrap().timestamp_millis();
        let friday_plan = plan_day(&library, &conn, friday, friday_start, 0, true).unwrap();
        assert!(!friday_plan
            .blocks
            .iter()
            .any(|block| block.slot_id == "17-20-musiketan"));
        let friday_sobremesa = friday_plan
            .blocks
            .iter()
            .find(|block| block.slot_id == "15-17-sobremesa")
            .unwrap();
        assert_eq!(format_time(friday_sobremesa.end_ms), "17:07:00");
    }

    #[test]
    fn full_day_has_no_repeated_tracks_and_rounds_ratio() {
        let library = test_library();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE history (id INTEGER PRIMARY KEY, date TEXT NOT NULL, slot TEXT NOT NULL, path TEXT NOT NULL);",
        )
        .unwrap();
        let date = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        let start = local_datetime(date, 0).unwrap().timestamp_millis();
        let plan = plan_day(&library, &conn, date, start, 0, false).unwrap();
        let mut seen = HashSet::new();
        for block in &plan.blocks {
            for track in &block.tracks {
                assert!(seen.insert(track.path.clone()), "repeated track {}", track.path);
            }
            for pair in block.tracks.windows(2) {
                assert_ne!(
                    pair[0].folder, pair[1].folder,
                    "adjacent tracks from the same folder in {}",
                    block.slot_id
                );
            }
        }
        let morning = plan
            .blocks
            .iter()
            .find(|block| block.slot_id == "07-13-grupo02-ratio")
            .unwrap();
        let euskera = morning.tracks.iter().filter(|track| track.euskera).count();
        let total = morning.tracks.len();
        assert_eq!(euskera, ((total as f64) * 0.4).round() as usize);
    }

    #[test]
    fn gabonak_holiday_uses_gabonak_folder_all_day() {
        let dec_23 = NaiveDate::from_ymd_opt(2026, 12, 23).unwrap();
        let dec_24 = NaiveDate::from_ymd_opt(2026, 12, 24).unwrap();
        let jan_6 = NaiveDate::from_ymd_opt(2027, 1, 6).unwrap();
        let jan_7 = NaiveDate::from_ymd_opt(2027, 1, 7).unwrap();
        assert!(!is_gabonak_holiday(dec_23));
        assert!(is_gabonak_holiday(dec_24));
        assert!(is_gabonak_holiday(jan_6));
        assert!(!is_gabonak_holiday(jan_7));

        let holiday_slots = slots_for_day(dec_24, true);
        assert_eq!(holiday_slots.len(), 1);
        assert_eq!(holiday_slots[0].id, "gabonak-24h");
        assert_eq!(holiday_slots[0].start_min, 0);
        assert_eq!(holiday_slots[0].end_min, 1440);

        let normal_slots = slots_for_day(jan_7, true);
        assert!(normal_slots.iter().any(|slot| slot.id == "17-20-musiketan"));
        assert!(!normal_slots.iter().any(|slot| slot.id == "gabonak-24h"));
    }

    #[test]
    fn series_key_strips_trailing_track_number() {
        assert_eq!(
            series_key(Path::new("/music/ROCK CLASICO/CLASSIC_ROCK_CLASSICS canción 001.mp3")),
            "CLASSIC_ROCK_CLASSICS canción"
        );
        assert_eq!(
            series_key(Path::new("/music/EUSKAL MUSIKA/EH-MUSIKA_26-1 01.mp3")),
            "EH-MUSIKA_26-1"
        );
    }

    #[test]
    fn sync_publishes_schedule_and_history_once() {
        let directory = std::env::temp_dir().join(format!(
            "radio-fm-planner-sync-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(directory.join("music")).unwrap();
        fs::create_dir_all(directory.join("lists")).unwrap();
        let planner_db = directory.join("planner.sqlite");
        let schedule_db = directory.join("schedule.sqlite");
        let library = test_library();
        let conn = open_planner_db(&planner_db).unwrap();
        {
            let transaction = conn.unchecked_transaction().unwrap();
            for track in &library.tracks {
                transaction
                    .execute(
                        "INSERT INTO tracks (path, folder, duration_ms, series, euskera, mtime_ns, size)
                         VALUES (?1, ?2, ?3, ?4, ?5, 1, 1)",
                        params![
                            track.path,
                            track.folder,
                            track.duration_ms,
                            track.series,
                            if track.euskera { 1 } else { 0 },
                        ],
                    )
                    .unwrap();
            }
            transaction.commit().unwrap();
        }
        drop(conn);

        let mut config = AppConfig::default();
        config.planner.enabled = true;
        config.planner.music_dir = Some(directory.join("music").display().to_string());
        config.planner.lists_dir = Some(directory.join("lists").display().to_string());
        config.planner.horizon_days = 1;
        config.planner.repeat_days = 1;

        let report =
            sync_planner_schedule_with_db(&schedule_db, &config, &planner_db).unwrap();
        assert!(report.did_work());
        assert!(report.inserted_entries > 0);

        let second =
            sync_planner_schedule_with_db(&schedule_db, &config, &planner_db).unwrap();
        assert!(!second.did_work());

        let schedule_conn = open_schedule_db(&schedule_db).unwrap();
        let planned_entries: i64 = schedule_conn
            .query_row(
                "SELECT COUNT(*) FROM schedule_entries WHERE planner_key IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(planned_entries as usize, report.inserted_entries);
        let today = Local::now().date_naive().format("%Y-%m-%d").to_string();
        let escaleta = directory.join("lists").join(&today).join("escaleta.md");
        if report.generated_dates.contains(&Local::now().date_naive()) {
            assert!(escaleta.exists());
        }

        drop(schedule_conn);
        fs::remove_dir_all(directory).unwrap();
    }
}
