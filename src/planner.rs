use anyhow::{Context, Result, bail};
use chrono::{
    DateTime, Datelike, Duration as ChronoDuration, LocalResult, NaiveDate, TimeZone, Utc, Weekday,
};
use chrono_tz::Tz;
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
    MAX_CONFIG_FILE_BYTES, default_planner_db_path, default_schedule_db_path, load_app_config,
    read_utf8_file_limited, update_app_config,
};
use crate::planner_plan::{
    PlannerPlan, PlannerSelection, parse_planner_timezone, validate_planner_plan,
};
use crate::schedule::open_schedule_db;
use crate::types::{AppConfig, SUPPORTED_EXTENSIONS};

const MAX_SCAN_FILES: usize = 200_000;
const PLANNER_HISTORY_RETENTION_DAYS: i64 = 60;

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
    fade_in: bool,
    fade_out: bool,
}

struct PlannedBlock {
    slot_id: String,
    slot_name: String,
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

    fn new_from_folder_names(
        folder_map: &HashMap<String, Vec<usize>>,
        folders: &[String],
        rng: &mut Rng,
    ) -> Self {
        let mut pools = Vec::new();
        for folder in folders {
            let Some(indices) = folder_map.get(folder) else {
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
    priority_count: usize,
    cycle_length: usize,
}

impl PriorityMixPool {
    #[allow(clippy::too_many_arguments)]
    fn new(
        folder_map: &HashMap<String, Vec<usize>>,
        plan: &PlannerPlan,
        priority_groups: &[String],
        other_groups: &[String],
        priority_count: usize,
        cycle_length: usize,
        rng: &mut Rng,
    ) -> Result<Self> {
        let priority_folders =
            grouped_folder_names(plan, priority_groups, "priority_mix priority")?;
        let other_folders = grouped_folder_names(plan, other_groups, "priority_mix other")?;
        let priority = BalancedPool::new_from_folder_names(folder_map, &priority_folders, rng);
        let other = BalancedPool::new_from_folder_names(folder_map, &other_folders, rng);
        Ok(Self {
            priority,
            other,
            picks: 0,
            priority_count,
            cycle_length,
        })
    }

    fn take(
        &mut self,
        library: &Library,
        used: &HashSet<usize>,
        excluded: &HashSet<String>,
        last_series: Option<&str>,
    ) -> Option<usize> {
        let prefer_priority = self.picks % self.cycle_length < self.priority_count;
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
    primary: TrackPool,
    secondary: BalancedPool,
    primary_folders: HashSet<String>,
    total: usize,
    primary_count: usize,
    primary_ratio: f64,
}

impl RatioPool {
    fn new(
        folder_map: &HashMap<String, Vec<usize>>,
        plan: &PlannerPlan,
        primary_groups: &[String],
        primary_ratio: f64,
        secondary_groups: &[String],
        rng: &mut Rng,
    ) -> Result<Self> {
        let primary_folders = grouped_folder_names(plan, primary_groups, "ratio primary")?;
        let secondary_folders = grouped_folder_names(plan, secondary_groups, "ratio secondary")?;
        let mut primary_indices = Vec::new();
        let mut seen_indices = HashSet::new();
        for folder in &primary_folders {
            if let Some(indices) = folder_map.get(folder) {
                for index in indices {
                    if seen_indices.insert(*index) {
                        primary_indices.push(*index);
                    }
                }
            }
        }
        let primary = TrackPool::new(primary_indices, rng);
        let secondary = BalancedPool::new_from_folder_names(folder_map, &secondary_folders, rng);
        Ok(Self {
            primary,
            secondary,
            primary_folders: primary_folders.into_iter().collect(),
            total: 0,
            primary_count: 0,
            primary_ratio,
        })
    }

    fn take(
        &mut self,
        library: &Library,
        used: &HashSet<usize>,
        excluded: &HashSet<String>,
        last_series: Option<&str>,
    ) -> Option<usize> {
        let next_total = self.total + 1;
        let target_primary = ((next_total as f64) * self.primary_ratio).round() as usize;
        let want_primary = self.primary_count < target_primary;
        let picked = if want_primary {
            self.primary
                .take(library, used, excluded, last_series)
                .or_else(|| self.secondary.take(library, used, excluded, last_series))
        } else {
            self.secondary
                .take(library, used, excluded, last_series)
                .or_else(|| self.primary.take(library, used, excluded, last_series))
        };
        if let Some(index) = picked {
            self.total += 1;
            if self.primary_folders.contains(&library.tracks[index].folder) {
                self.primary_count += 1;
            }
        }
        picked
    }
}

enum SlotPool {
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
            Self::Balanced(pool) => pool.take(library, used, excluded, last_series),
            Self::PriorityMix(pool) => pool.take(library, used, excluded, last_series),
            Self::Ratio(pool) => pool.take(library, used, excluded, last_series),
        }
    }
}

fn source_folder_map<'a>(
    library: &'a Library,
    source: &str,
) -> Result<&'a HashMap<String, Vec<usize>>> {
    match source {
        "main" => Ok(&library.folders),
        "musiketan" => Ok(&library.musiketan_folders),
        _ => bail!("Unknown planner source {source}"),
    }
}

fn grouped_folder_names(plan: &PlannerPlan, groups: &[String], label: &str) -> Result<Vec<String>> {
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    for group in groups {
        let folders = plan
            .folder_groups
            .get(group)
            .with_context(|| format!("Planner {label} references unknown folder group {group}"))?;
        for folder in folders {
            if seen.insert(folder.as_str()) {
                names.push(folder.clone());
            }
        }
    }
    Ok(names)
}

fn build_selection_pool(
    plan: &PlannerPlan,
    library: &Library,
    source: &str,
    selection: &PlannerSelection,
    rng: &mut Rng,
) -> Result<SlotPool> {
    let folder_map = source_folder_map(library, source)?;
    match selection {
        PlannerSelection::Balanced {
            groups,
            all_folders,
        } => {
            let pool = if *all_folders {
                BalancedPool::from_folder_map(folder_map, rng)
            } else {
                let folders = grouped_folder_names(plan, groups, "balanced selection")?;
                BalancedPool::new_from_folder_names(folder_map, &folders, rng)
            };
            Ok(SlotPool::Balanced(pool))
        }
        PlannerSelection::PriorityMix {
            priority,
            other,
            priority_count,
            cycle_length,
        } => Ok(SlotPool::PriorityMix(PriorityMixPool::new(
            folder_map,
            plan,
            priority,
            other,
            *priority_count,
            *cycle_length,
            rng,
        )?)),
        PlannerSelection::Ratio {
            primary,
            primary_ratio,
            secondary,
        } => Ok(SlotPool::Ratio(RatioPool::new(
            folder_map,
            plan,
            primary,
            *primary_ratio,
            secondary,
            rng,
        )?)),
    }
}

fn effective_planner_plan(config: &AppConfig) -> Result<(PlannerPlan, Tz)> {
    let plan = config.planner.effective_plan();
    validate_planner_plan(&plan)?;
    let timezone = parse_planner_timezone(&config.planner.timezone)?;
    Ok((plan, timezone))
}

#[allow(clippy::too_many_arguments)]
pub fn run_planner_configure(
    config_path: &Path,
    music_dir: Option<PathBuf>,
    musiketan_dir: Option<PathBuf>,
    lists_dir: Option<PathBuf>,
    horizon_days: Option<u64>,
    repeat_days: Option<u64>,
    timezone: Option<&str>,
    plan_file: Option<PathBuf>,
) -> Result<()> {
    let (plan, plan_timezone) = match plan_file {
        Some(path) => {
            let raw = read_utf8_file_limited(&path, MAX_CONFIG_FILE_BYTES, "planner plan file")?;
            let mut value: serde_json::Value = serde_json::from_str(&raw)
                .with_context(|| format!("Failed to parse planner plan file {}", path.display()))?;
            let plan_timezone = match value
                .as_object_mut()
                .and_then(|object| object.remove("timezone"))
            {
                Some(serde_json::Value::String(value)) => {
                    parse_planner_timezone(&value).with_context(|| {
                        format!("Invalid timezone in planner plan file {}", path.display())
                    })?;
                    Some(value)
                }
                Some(_) => bail!(
                    "Invalid timezone in planner plan file {}: expected a string",
                    path.display()
                ),
                None => None,
            };
            let plan: PlannerPlan = serde_json::from_value(value)
                .with_context(|| format!("Failed to parse planner plan file {}", path.display()))?;
            validate_planner_plan(&plan)
                .with_context(|| format!("Invalid planner plan file {}", path.display()))?;
            (Some(plan), plan_timezone)
        }
        None => (None, None),
    };
    let timezone = match timezone {
        Some(value) => {
            parse_planner_timezone(value)?;
            Some(value.to_string())
        }
        None => plan_timezone,
    };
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
                bail!(
                    "MUSIKETAN music directory does not exist: {}",
                    path.display()
                );
            }
            Some(
                path.canonicalize()
                    .with_context(|| {
                        format!(
                            "Failed to canonicalize MUSIKETAN directory {}",
                            path.display()
                        )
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
                format!(
                    "Failed to create planner lists directory {}",
                    path.display()
                )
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
        if let Some(timezone) = timezone {
            config.planner.timezone = timezone;
        }
        if let Some(plan) = plan {
            config.planner.plan = Some(plan);
        }
        Ok(())
    })?;

    println!(
        "Planner configured | music_dir {} | musiketan_dir {} | lists_dir {} | horizon_days {} | repeat_days {} | timezone {} | plan {}",
        config.planner.music_dir.as_deref().unwrap_or("none"),
        config.planner.musiketan_dir.as_deref().unwrap_or("none"),
        config.planner.lists_dir.as_deref().unwrap_or("none"),
        config.planner.horizon_days,
        config.planner.repeat_days,
        config.planner.timezone,
        if config.planner.plan.is_some() {
            "custom"
        } else {
            "default"
        }
    );
    Ok(())
}

pub fn run_planner_plan_show(config_path: &Path) -> Result<()> {
    let config = load_app_config(config_path)?;
    let (plan, timezone) = effective_planner_plan(&config)?;
    let mut value = serde_json::to_value(&plan).context("Failed to serialize planner plan")?;
    if let Some(map) = value.as_object_mut() {
        map.insert(
            "timezone".to_string(),
            serde_json::Value::String(timezone.name().to_string()),
        );
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&value).context("Failed to serialize planner plan")?
    );
    Ok(())
}

pub fn run_planner_validate(config_path: &Path) -> Result<()> {
    let config = load_app_config(config_path)?;
    let (plan, timezone) = effective_planner_plan(&config)?;
    println!(
        "Planner config is valid | timezone {} | folder_groups {} | slots {} | custom_plan {}",
        timezone.name(),
        plan.folder_groups.len(),
        plan.slots.len(),
        config.planner.plan.is_some()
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
    let (plan, timezone) = effective_planner_plan(&config)?;
    let planner_db = match planner_db_override {
        Some(path) => path,
        None => default_planner_db_path()?,
    };
    let (
        indexed_tracks,
        total_duration_ms,
        musiketan_tracks,
        musiketan_duration_ms,
        last_planned_date,
    ) = if planner_db.exists() {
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
    let now_ms = Utc::now().timestamp_millis();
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
            "timezone": timezone.name(),
            "custom_plan": config.planner.plan.is_some(),
            "folder_group_count": plan.folder_groups.len(),
            "slot_count": plan.slots.len(),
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
        "Planner | enabled {} | music_dir {} | musiketan_dir {} | lists_dir {} | horizon_days {} | repeat_days {} | timezone {} | plan {}",
        config.planner.enabled,
        config.planner.music_dir.as_deref().unwrap_or("none"),
        config.planner.musiketan_dir.as_deref().unwrap_or("none"),
        config.planner.lists_dir.as_deref().unwrap_or("none"),
        config.planner.horizon_days,
        config.planner.repeat_days,
        timezone.name(),
        if config.planner.plan.is_some() {
            "custom"
        } else {
            "default"
        }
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
    let (plan, _) = effective_planner_plan(&config)?;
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
        &plan,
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
    let (plan, timezone) = effective_planner_plan(&config)?;
    let planner_db = match planner_db_override {
        Some(path) => path,
        None => default_planner_db_path()?,
    };
    let schedule_db = default_schedule_db_path()?;
    let today = Utc::now().with_timezone(&timezone).date_naive();
    let date = parse_planner_date(date_input, today)?;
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
        let library = load_library(&conn, &plan)?;
        let musiketan_active = validate_musiketan(&config, &library, &plan, date)?;
        let day_start_overrun_ms =
            previous_day_overrun_ms(&schedule_db, &conn, date, timezone)?;
        let day = plan_day(
            &plan,
            &library,
            &conn,
            timezone,
            date,
            Utc::now().timestamp_millis(),
            config.planner.repeat_days,
            musiketan_active,
            day_start_overrun_ms,
        )?;
        print!("{}", render_escaleta(&day, timezone));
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

pub fn run_planner_sync(config_path: &Path, planner_db_override: Option<PathBuf>) -> Result<()> {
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
    let (_plan, timezone) = effective_planner_plan(config)?;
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

    let now = Utc::now().with_timezone(&timezone);
    let today = now.date_naive();
    let start_of_today = local_datetime(timezone, today, 0)?.timestamp_millis();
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
    let (plan, timezone) = effective_planner_plan(config)?;
    let mut planner_conn = open_planner_db(planner_db)?;
    let library = load_library(&planner_conn, &plan)?;
    if library.tracks.is_empty() {
        bail!("Planner library index is empty; run `radio-rust planner scan`");
    }
    let musiketan_active = validate_musiketan(config, &library, &plan, date)?;

    let date_text = date.format("%Y-%m-%d").to_string();
    if !dry_run {
        planner_conn.execute("DELETE FROM history WHERE date = ?1", params![date_text])?;
    }

    let now = Utc::now().with_timezone(&timezone);
    let now_ms = if date == now.date_naive() {
        now.timestamp_millis()
    } else {
        local_datetime(timezone, date, 0)?.timestamp_millis()
    };
    let day_start_overrun_ms =
        previous_day_overrun_ms(schedule_db, &planner_conn, date, timezone)?;
    let day = plan_day(
        &plan,
        &library,
        &planner_conn,
        timezone,
        date,
        now_ms,
        config.planner.repeat_days,
        musiketan_active,
        day_start_overrun_ms,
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
    let escaleta_path = write_playlist_outputs(Path::new(lists_dir), &day, timezone)?;

    publish_schedule_entries(schedule_db, config, &day, timezone, plan.keep_full_tracks)?;
    publish_history(&mut planner_conn, &day)?;

    Ok(GeneratedDay {
        date,
        blocks: block_count,
        tracks: track_count,
        covered_ms,
        escaleta_path: Some(escaleta_path),
    })
}

fn previous_day_overrun_ms(
    schedule_db: &Path,
    planner_conn: &Connection,
    date: NaiveDate,
    timezone: Tz,
) -> Result<i64> {
    if !schedule_db.exists() {
        return Ok(0);
    }
    let day_start = local_datetime(timezone, date, 0)?.timestamp_millis();
    let lower = day_start.saturating_sub(24 * 60 * 60 * 1000);
    let schedule_conn = open_schedule_db(schedule_db)?;
    let last: Option<(i64, String)> = schedule_conn
        .query_row(
            "SELECT at_unix_ms, file FROM schedule_entries
             WHERE at_unix_ms < ?1 AND at_unix_ms >= ?2
             ORDER BY at_unix_ms DESC, id DESC LIMIT 1",
            params![day_start, lower],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((at_ms, file)) = last else {
        return Ok(0);
    };
    let duration_ms: Option<i64> = planner_conn
        .query_row(
            "SELECT duration_ms FROM tracks WHERE path = ?1",
            params![&file],
            |row| row.get(0),
        )
        .optional()?;
    let duration_ms = match duration_ms {
        Some(duration) if duration > 0 => duration,
        _ => {
            let path = Path::new(&file);
            if file.starts_with("http://")
                || file.starts_with("https://")
                || !path.is_file()
            {
                return Ok(0);
            }
            match audio_duration_ms(path) {
                Ok(duration) if duration > 0 => duration,
                _ => return Ok(0),
            }
        }
    };
    Ok((at_ms.saturating_add(duration_ms) - day_start).max(0))
}

fn publish_schedule_entries(
    schedule_db: &Path,
    config: &AppConfig,
    day: &PlannedDay,
    timezone: Tz,
    keep_full_tracks: bool,
) -> Result<()> {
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

    let fade_secs = i64::try_from(config.fade.duration).context("Fade duration too large")?;
    let volume = config.playback.default_volume;
    let mute = if config.playback.default_mute { 1 } else { 0 };

    for block in &day.blocks {
        for (index, track) in block.tracks.iter().enumerate() {
            let at = Utc
                .timestamp_millis_opt(track.at_ms)
                .single()
                .context("Invalid planner timestamp")?
                .with_timezone(&timezone);
            let planner_key = format!("{date_text}:{}:{:04}", block.slot_id, index);
            let (fade_in, fade_out) = if keep_full_tracks {
                (
                    if track.fade_in { fade_secs } else { 0 },
                    if track.fade_out { fade_secs } else { 0 },
                )
            } else {
                (fade_secs, fade_secs)
            };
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

fn source_is_active(source: &str, musiketan_active: bool) -> bool {
    match source {
        "main" => true,
        "musiketan" => musiketan_active,
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn plan_day(
    plan: &PlannerPlan,
    library: &Library,
    conn: &Connection,
    timezone: Tz,
    date: NaiveDate,
    now_ms: i64,
    repeat_days: u64,
    musiketan_active: bool,
    day_start_overrun_ms: i64,
) -> Result<PlannedDay> {
    if plan.keep_full_tracks {
        plan_day_continuous(
            plan,
            library,
            conn,
            timezone,
            date,
            now_ms,
            repeat_days,
            musiketan_active,
            day_start_overrun_ms,
        )
    } else {
        plan_day_fixed(
            plan,
            library,
            conn,
            timezone,
            date,
            now_ms,
            repeat_days,
            musiketan_active,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn plan_day_continuous(
    plan: &PlannerPlan,
    library: &Library,
    conn: &Connection,
    timezone: Tz,
    date: NaiveDate,
    now_ms: i64,
    repeat_days: u64,
    musiketan_active: bool,
    day_start_overrun_ms: i64,
) -> Result<PlannedDay> {
    let now_date = Utc
        .timestamp_millis_opt(now_ms)
        .single()
        .context("Invalid current planner timestamp")?
        .with_timezone(&timezone)
        .date_naive();
    if date < now_date {
        bail!("Cannot generate a planner day in the past: {date}");
    }

    let (slots, ignore_repeat_days) = plan.slots_on_date(date)?;
    let excluded = if ignore_repeat_days {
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

    let source_active = |source: &str| source_is_active(source, musiketan_active);
    let mut active_slots = Vec::new();
    for slot in slots {
        if slot.applies_to(date, source_active) {
            active_slots.push((slot.start_minutes()?, slot.end_minutes()?, slot));
        }
    }
    active_slots.sort_by_key(|(start, end, _)| (*start, *end));

    let day_start_ms = local_datetime(timezone, date, 0)?.timestamp_millis();
    let mut cursor_ms = now_ms.max(day_start_ms.saturating_add(day_start_overrun_ms.max(0)));

    for (index, (slot_start_min, slot_end_min, slot)) in active_slots.iter().enumerate() {
        let slot_start = local_datetime(timezone, date, *slot_start_min)?.timestamp_millis();
        let slot_end = local_datetime(timezone, date, *slot_end_min)?.timestamp_millis();
        if slot_end <= now_ms {
            continue;
        }
        let nominal_start = if slot_start < now_ms { now_ms } else { slot_start };
        if nominal_start >= slot_end {
            continue;
        }

        let previous_end_min = if index == 0 {
            None
        } else {
            Some(active_slots[index - 1].1)
        };
        let next_start_min = active_slots.get(index + 1).map(|(start, _, _)| *start);
        let gap_before = previous_end_min.is_some_and(|previous| previous < *slot_start_min);
        let gap_after = next_start_min.is_some_and(|next| next > *slot_end_min);

        if gap_before || cursor_ms < nominal_start {
            cursor_ms = nominal_start;
        }
        if cursor_ms >= slot_end {
            continue;
        }

        let mut segment_ends = Vec::with_capacity(slot.segments.len());
        let mut cumulative_share = 0.0f64;
        for (segment_index, segment) in slot.segments.iter().enumerate() {
            cumulative_share += segment.share;
            let segment_end = if segment_index + 1 == slot.segments.len() {
                slot_end
            } else {
                let offset =
                    ((slot_end - nominal_start) as f64 * cumulative_share).round() as i64;
                nominal_start
                    .saturating_add(offset)
                    .clamp(nominal_start, slot_end)
            };
            segment_ends.push(segment_end);
        }

        let mut pools: Vec<Option<SlotPool>> =
            (0..slot.segments.len()).map(|_| None).collect();
        let mut tracks = Vec::new();
        let mut last_series: Option<String> = None;

        while cursor_ms < slot_end {
            let segment_index = segment_ends
                .iter()
                .position(|segment_end| cursor_ms < *segment_end)
                .unwrap_or(slot.segments.len() - 1);
            if pools[segment_index].is_none() {
                let segment = &slot.segments[segment_index];
                pools[segment_index] = Some(build_selection_pool(
                    plan,
                    library,
                    &segment.source,
                    &segment.selection,
                    &mut rng,
                )?);
            }
            let Some(pool) = pools[segment_index].as_mut() else {
                continue;
            };
            let Some(track_index) =
                pool.take(library, &used_day, &excluded, last_series.as_deref())
            else {
                bail!(
                    "Not enough tracks to fill planner slot {} on {}",
                    slot.id,
                    date
                );
            };
            let track = &library.tracks[track_index];
            if track.duration_ms <= 0 {
                continue;
            }
            used_day.insert(track_index);
            last_series = Some(track.series.clone());
            tracks.push(PlannedTrack {
                path: track.path.clone(),
                folder: track.folder.clone(),
                duration_ms: track.duration_ms,
                euskera: track.euskera,
                at_ms: cursor_ms,
                fade_in: false,
                fade_out: false,
            });
            cursor_ms = cursor_ms
                .checked_add(track.duration_ms)
                .context("Planner duration overflow")?;
        }

        if tracks.is_empty() {
            continue;
        }
        if gap_before {
            if let Some(first) = tracks.first_mut() {
                first.fade_in = true;
            }
        }
        if gap_after {
            if let Some(last) = tracks.last_mut() {
                last.fade_out = true;
            }
        }
        let block_start_ms = tracks.first().map(|track| track.at_ms).unwrap_or(nominal_start);
        blocks.push(PlannedBlock {
            slot_id: slot.id.clone(),
            slot_name: slot.name.clone(),
            start_ms: block_start_ms,
            end_ms: cursor_ms,
            tracks,
        });
    }

    Ok(PlannedDay { date, blocks })
}

#[allow(clippy::too_many_arguments)]
fn plan_day_fixed(
    plan: &PlannerPlan,
    library: &Library,
    conn: &Connection,
    timezone: Tz,
    date: NaiveDate,
    now_ms: i64,
    repeat_days: u64,
    musiketan_active: bool,
) -> Result<PlannedDay> {
    let now_date = Utc
        .timestamp_millis_opt(now_ms)
        .single()
        .context("Invalid current planner timestamp")?
        .with_timezone(&timezone)
        .date_naive();
    if date < now_date {
        bail!("Cannot generate a planner day in the past: {date}");
    }

    let (slots, ignore_repeat_days) = plan.slots_on_date(date)?;
    let excluded = if ignore_repeat_days {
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

    let source_active = |source: &str| source_is_active(source, musiketan_active);
    let mut active_slots = Vec::new();
    for slot in slots {
        if slot.applies_to(date, source_active) {
            active_slots.push((slot.start_minutes()?, slot.end_minutes()?, slot));
        }
    }
    active_slots.sort_by_key(|(start, end, _)| (*start, *end));

    for (slot_start_min, slot_end_min, slot) in active_slots {
        let slot_start = local_datetime(timezone, date, slot_start_min)?.timestamp_millis();
        let slot_end = local_datetime(timezone, date, slot_end_min)?.timestamp_millis();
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

        let mut tracks = Vec::new();
        let mut segment_start = start_ms;
        let mut cumulative_share = 0.0f64;
        for (segment_index, segment) in slot.segments.iter().enumerate() {
            cumulative_share += segment.share;
            let segment_end = if segment_index + 1 == slot.segments.len() {
                slot_end
            } else {
                let offset = ((slot_end - start_ms) as f64 * cumulative_share).round() as i64;
                start_ms
                    .saturating_add(offset)
                    .clamp(segment_start, slot_end)
            };
            let mut pool =
                build_selection_pool(plan, library, &segment.source, &segment.selection, &mut rng)?;
            let mut cursor_ms = segment_start;
            let mut last_series: Option<String> = None;
            while cursor_ms < segment_end {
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
                used_day.insert(index);
                last_series = Some(track.series.clone());
                tracks.push(PlannedTrack {
                    path: track.path.clone(),
                    folder: track.folder.clone(),
                    duration_ms: track.duration_ms,
                    euskera: track.euskera,
                    at_ms: cursor_ms,
                    fade_in: false,
                    fade_out: false,
                });
                cursor_ms = cursor_ms
                    .checked_add(track.duration_ms)
                    .context("Planner duration overflow")?;
            }
            segment_start = segment_end;
        }

        blocks.push(PlannedBlock {
            slot_id: slot.id.clone(),
            slot_name: slot.name.clone(),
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
    let mut stmt =
        conn.prepare("SELECT DISTINCT path FROM history WHERE date >= ?1 AND date < ?2")?;
    let paths = stmt
        .query_map(params![earliest, target], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<HashSet<_>, _>>()?;
    Ok(paths)
}

fn local_datetime(timezone: Tz, date: NaiveDate, minute_of_day: u32) -> Result<DateTime<Tz>> {
    let day_offset = (minute_of_day / 1440) as i64;
    let minutes = (minute_of_day % 1440) as i64;
    let naive = date.and_hms_opt(0, 0, 0).context("Invalid planner date")?
        + ChronoDuration::days(day_offset)
        + ChronoDuration::minutes(minutes);
    match timezone.from_local_datetime(&naive) {
        LocalResult::Single(dt) => Ok(dt),
        LocalResult::Ambiguous(first, _) => Ok(first),
        LocalResult::None => bail!("Local time {naive} does not exist in {}", timezone.name()),
    }
}

fn parse_planner_date(input: Option<&str>, today: NaiveDate) -> Result<NaiveDate> {
    match input {
        None => Ok(today),
        Some("today") => Ok(today),
        Some("tomorrow") => Ok(today + ChronoDuration::days(1)),
        Some(value) => NaiveDate::parse_from_str(value, "%Y-%m-%d")
            .with_context(|| format!("Invalid planner date {value}. Use YYYY-MM-DD")),
    }
}

fn write_playlist_outputs(lists_dir: &Path, day: &PlannedDay, timezone: Tz) -> Result<PathBuf> {
    let date_dir = lists_dir.join(day.date.format("%Y-%m-%d").to_string());
    fs::create_dir_all(&date_dir).with_context(|| {
        format!(
            "Failed to create planner output directory {}",
            date_dir.display()
        )
    })?;
    for block in &day.blocks {
        let playlist_path = date_dir.join(format!("{}.m3u8", block.slot_id));
        let contents = render_m3u8(day.date, block, timezone);
        write_file_atomic(&playlist_path, contents.as_bytes())?;

        let xspf_path = date_dir.join(format!("{}.xspf", block.slot_id));
        let contents = render_xspf(day.date, block, timezone)?;
        write_file_atomic(&xspf_path, contents.as_bytes())?;
    }
    let escaleta_path = date_dir.join("escaleta.md");
    let contents = render_escaleta(day, timezone);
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
    let temp = parent.join(format!(".{filename}.{}.{}.tmp", std::process::id(), nonce));
    let result = (|| -> Result<()> {
        let mut file =
            File::create(&temp).with_context(|| format!("Failed to create {}", temp.display()))?;
        file.write_all(contents)
            .with_context(|| format!("Failed to write {}", temp.display()))?;
        file.sync_all()
            .with_context(|| format!("Failed to sync {}", temp.display()))?;
        fs::rename(&temp, path).with_context(|| format!("Failed to replace {}", path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn render_escaleta(day: &PlannedDay, timezone: Tz) -> String {
    let mut output = String::new();
    let _ = writeln!(
        output,
        "# Escaleta {} ({}, {})",
        day.date,
        weekday_es(day.date),
        timezone.name()
    );
    for block in &day.blocks {
        let _ = writeln!(
            output,
            "\n## {}–{} · {}",
            format_time(block.start_ms, timezone),
            format_time(block.end_ms, timezone),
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
                format_time(track.at_ms, timezone),
                format_time(effective_end, timezone),
                format_duration(effective_end - track.at_ms),
                track.folder,
                if track.euskera { "Euskera" } else { "Otros" },
                escape_markdown(&file_name(&track.path))
            );
        }
    }
    output
}

fn render_m3u8(date: NaiveDate, block: &PlannedBlock, timezone: Tz) -> String {
    let mut output = String::from("#EXTM3U\n");
    let _ = writeln!(
        output,
        "#PLAYLIST:{} {} {}–{}",
        block.slot_name,
        date,
        format_time(block.start_ms, timezone),
        format_time(block.end_ms, timezone)
    );
    for track in &block.tracks {
        let effective_end = (track.at_ms + track.duration_ms).min(block.end_ms);
        let seconds = ((effective_end - track.at_ms) + 999) / 1000;
        let title = format!("{} - {}", track.folder, file_stem(&track.path));
        let _ = writeln!(output, "#EXTINF:{seconds},{title}");
        let _ = writeln!(output, "{}", track.path);
    }
    output
}

fn render_xspf(date: NaiveDate, block: &PlannedBlock, timezone: Tz) -> Result<String> {
    let mut output = String::new();
    output.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    output.push_str("<playlist version=\"1\" xmlns=\"http://xspf.org/ns/0/\">\n");
    let _ = writeln!(
        output,
        "  <title>{} {} {}–{}</title>",
        xml_escape(&block.slot_name),
        date,
        format_time(block.start_ms, timezone),
        format_time(block.end_ms, timezone)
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
            xml_escape(uri.as_ref())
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

fn format_time(ms: i64, timezone: Tz) -> String {
    Utc.timestamp_millis_opt(ms)
        .single()
        .map(|dt| dt.with_timezone(&timezone).format("%H:%M:%S").to_string())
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
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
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
        let mut rows = stmt
            .query([])
            .context("Failed to query planner tracks schema")?;
        let mut found = false;
        while let Some(row) = rows
            .next()
            .context("Failed to read planner tracks schema")?
        {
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
    conn.execute_batch("CREATE INDEX IF NOT EXISTS tracks_source_idx ON tracks (source);")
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

fn date_uses_source(plan: &PlannerPlan, date: NaiveDate, source: &str) -> Result<bool> {
    let (slots, _) = plan.slots_on_date(date)?;
    for slot in slots {
        if !slot.applies_to_day(date) {
            continue;
        }
        let slot_needs_source = slot.requires_source.as_deref() == Some(source)
            || slot.segments.iter().any(|segment| segment.source == source);
        if slot_needs_source {
            return Ok(true);
        }
    }
    Ok(false)
}

fn validate_musiketan(
    config: &AppConfig,
    library: &Library,
    plan: &PlannerPlan,
    date: NaiveDate,
) -> Result<bool> {
    if !date_uses_source(plan, date, "musiketan")? {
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

fn load_library(conn: &Connection, plan: &PlannerPlan) -> Result<Library> {
    let language_folders: HashSet<&str> = plan
        .language_group
        .as_deref()
        .and_then(|group| plan.folder_groups.get(group))
        .map(|folders| folders.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let mut stmt = conn.prepare(
        "SELECT path, folder, duration_ms, series, source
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
            row.get::<_, String>(4)?,
        ))
    })?;
    for row in rows {
        let (path, folder, duration_ms, series, source) = row?;
        let index = tracks.len();
        let euskera = source == "main" && language_folders.contains(folder.as_str());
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
            euskera,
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
    plan: &PlannerPlan,
    force: bool,
) -> Result<ScanSummary> {
    if !music_dir.is_dir() {
        bail!("Music directory does not exist: {}", music_dir.display());
    }
    if let Some(dir) = musiketan_dir {
        if !dir.is_dir() {
            bail!(
                "MUSIKETAN music directory does not exist: {}",
                dir.display()
            );
        }
    }
    let root = music_dir.canonicalize().with_context(|| {
        format!(
            "Failed to canonicalize music directory {}",
            music_dir.display()
        )
    })?;
    let musiketan_root = match musiketan_dir {
        Some(dir) => Some(dir.canonicalize().with_context(|| {
            format!(
                "Failed to canonicalize MUSIKETAN music directory {}",
                dir.display()
            )
        })?),
        None => None,
    };
    let started = std::time::Instant::now();
    let language_folders: HashSet<&str> = plan
        .language_group
        .as_deref()
        .and_then(|group| plan.folder_groups.get(group))
        .map(|folders| folders.iter().map(String::as_str).collect())
        .unwrap_or_default();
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
        let euskera = if source == "main" && language_folders.contains(folder.as_str()) {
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
        let xing_offset = offset + 4 + if frame.protected { 2 } else { 0 } + side_info;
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
                        let duration_ms =
                            (frames as f64) * (frame.samples_per_frame as f64) * 1000.0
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
    use crate::planner_plan::{PlannerDay, PlannerSegment, PlannerSlot};

    fn test_timezone() -> Tz {
        parse_planner_timezone("Europe/Madrid").unwrap()
    }

    fn test_plan() -> PlannerPlan {
        PlannerPlan::default()
    }

    fn test_library_for_plan(plan: &PlannerPlan) -> Library {
        let language_folders: HashSet<&str> = plan
            .language_group
            .as_deref()
            .and_then(|group| plan.folder_groups.get(group))
            .map(|folders| folders.iter().map(String::as_str).collect())
            .unwrap_or_default();
        let mut tracks = Vec::new();
        let mut folders: HashMap<String, Vec<usize>> = HashMap::new();
        let mut add = |folder: &str, count: usize, duration_ms: i64| {
            for index in 0..count {
                let path = format!("/music/{folder}/track {index:03}.mp3");
                let track_index = tracks.len();
                folders
                    .entry(folder.to_string())
                    .or_default()
                    .push(track_index);
                tracks.push(Track {
                    path,
                    folder: folder.to_string(),
                    duration_ms,
                    series: format!("{folder} series {index}"),
                    euskera: language_folders.contains(folder),
                });
            }
        };
        for folder in &plan.folder_groups["group1"] {
            add(folder, 30, 600_000);
        }
        for folder in &plan.folder_groups["group2"] {
            add(folder, 120, 600_000);
        }
        for folder in &plan.folder_groups["group3"] {
            add(folder, 60, 600_000);
        }
        Library {
            tracks,
            folders,
            musiketan: Vec::new(),
            musiketan_folders: HashMap::new(),
        }
    }

    fn test_library() -> Library {
        test_library_for_plan(&test_plan())
    }

    #[test]
    fn ratio_pool_rounds_forty_percent_by_song_count() {
        let plan = test_plan();
        let library = test_library();
        let selection = &plan
            .slots
            .iter()
            .find(|slot| slot.id == "07-13-grupo02-ratio")
            .unwrap()
            .segments[0]
            .selection;
        let mut rng = Rng::new(7);
        let mut pool = build_selection_pool(&plan, &library, "main", selection, &mut rng).unwrap();
        let used = HashSet::new();
        let excluded = HashSet::new();
        let mut euskera = 0usize;
        let mut total = 0usize;
        let mut last_series: Option<String> = None;
        for _ in 0..17 {
            let index = pool
                .take(&library, &used, &excluded, last_series.as_deref())
                .unwrap();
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
        let plan = test_plan();
        let timezone = test_timezone();
        let library = test_library();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE history (id INTEGER PRIMARY KEY, date TEXT NOT NULL, slot TEXT NOT NULL, path TEXT NOT NULL);",
        )
        .unwrap();

        let monday = NaiveDate::from_ymd_opt(2026, 12, 21).unwrap();
        let monday_start = local_datetime(timezone, monday, 0)
            .unwrap()
            .timestamp_millis();
        let monday_plan = plan_day(
            &plan,
            &library,
            &conn,
            timezone,
            monday,
            monday_start,
            0,
            false,
            0
        )
        .unwrap();
        assert!(
            !monday_plan
                .blocks
                .iter()
                .any(|block| block.slot_id == "13-15-grupo02")
        );
        let afternoon = monday_plan
            .blocks
            .iter()
            .find(|block| block.slot_id == "15-17-sobremesa-weekday")
            .unwrap();
        assert_eq!(format_time(afternoon.start_ms, timezone), "15:07:00");
        assert_eq!(format_time(afternoon.end_ms, timezone), "17:07:00");
        assert!(afternoon.tracks.first().unwrap().fade_in);
        let morning = monday_plan
            .blocks
            .iter()
            .find(|block| block.slot_id == "07-13-grupo02-ratio")
            .unwrap();
        assert!(morning.tracks.last().unwrap().fade_out);

        let friday = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        let friday_start = local_datetime(timezone, friday, 0)
            .unwrap()
            .timestamp_millis();
        let friday_plan = plan_day(
            &plan,
            &library,
            &conn,
            timezone,
            friday,
            friday_start,
            0,
            false,
            0
        )
        .unwrap();
        assert!(
            friday_plan
                .blocks
                .iter()
                .any(|block| block.slot_id == "13-15-grupo02")
        );
    }

    #[test]
    fn musiketan_slot_applies_monday_to_thursday_at_80_percent_time() {
        let plan = test_plan();
        let timezone = test_timezone();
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
        let thursday_start = local_datetime(timezone, thursday, 0)
            .unwrap()
            .timestamp_millis();
        let thursday_plan = plan_day(
            &plan,
            &library,
            &conn,
            timezone,
            thursday,
            thursday_start,
            0,
            true,
            0
        )
        .unwrap();
        let sobremesa = thursday_plan
            .blocks
            .iter()
            .find(|block| block.slot_id == "15-17-sobremesa-musiketan")
            .unwrap();
        assert_eq!(format_time(sobremesa.start_ms, timezone), "15:07:00");
        let block = thursday_plan
            .blocks
            .iter()
            .find(|block| block.slot_id == "17-20-musiketan")
            .unwrap();
        // A long Musiketan track is never cut at the nominal 17:00/20:00 boundary:
        // the next slot starts when the track actually ends.
        assert_eq!(block.start_ms, sobremesa.end_ms);
        assert_eq!(block.tracks.len(), 1);
        let first = block.tracks.first().unwrap();
        assert_eq!(first.path, "/musiketan/70_80_90/MUSIKETAN_01.mp3");
        assert_eq!(first.at_ms, block.start_ms);
        assert_eq!(block.end_ms, block.start_ms + 14_000_000);
        let next_block = thursday_plan
            .blocks
            .iter()
            .find(|block| block.slot_id == "20-22-grupo03")
            .unwrap();
        assert_eq!(next_block.start_ms, block.end_ms);
        assert_ne!(next_block.tracks[0].path, first.path);

        let friday = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        let friday_start = local_datetime(timezone, friday, 0)
            .unwrap()
            .timestamp_millis();
        let friday_plan = plan_day(
            &plan,
            &library,
            &conn,
            timezone,
            friday,
            friday_start,
            0,
            true,
            0
        )
        .unwrap();
        assert!(
            !friday_plan
                .blocks
                .iter()
                .any(|block| block.slot_id == "17-20-musiketan")
        );
        let friday_sobremesa = friday_plan
            .blocks
            .iter()
            .find(|block| block.slot_id == "15-17-sobremesa")
            .unwrap();
        let friday_sobremesa_nominal = local_datetime(timezone, friday, 15 * 60 + 7)
            .unwrap()
            .timestamp_millis();
        assert!(friday_sobremesa.start_ms >= friday_sobremesa_nominal);
        assert!(friday_sobremesa.end_ms > friday_sobremesa.start_ms);
    }

    #[test]
    fn continuous_day_respects_previous_day_overrun() {
        let plan = test_plan();
        let timezone = test_timezone();
        let library = test_library();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE history (id INTEGER PRIMARY KEY, date TEXT NOT NULL, slot TEXT NOT NULL, path TEXT NOT NULL);",
        )
        .unwrap();
        let date = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        let start = local_datetime(timezone, date, 0)
            .unwrap()
            .timestamp_millis();
        let overrun_ms = 120_000;
        let day = plan_day(
            &plan,
            &library,
            &conn,
            timezone,
            date,
            start,
            0,
            false,
            overrun_ms,
        )
        .unwrap();
        let first_block = &day.blocks[0];
        assert_eq!(first_block.start_ms, start + overrun_ms);
        assert_eq!(first_block.tracks[0].at_ms, start + overrun_ms);
    }

    #[test]
    fn keep_full_tracks_can_be_disabled_in_plan() {
        let mut plan = test_plan();
        plan.keep_full_tracks = false;
        let timezone = test_timezone();
        let library = test_library();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE history (id INTEGER PRIMARY KEY, date TEXT NOT NULL, slot TEXT NOT NULL, path TEXT NOT NULL);",
        )
        .unwrap();
        let date = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        let start = local_datetime(timezone, date, 0)
            .unwrap()
            .timestamp_millis();
        let day = plan_day(&plan, &library, &conn, timezone, date, start, 0, false, 120_000).unwrap();
        assert_eq!(day.blocks[0].start_ms, start);
    }

    #[test]
    fn full_day_has_no_repeated_tracks_and_rounds_ratio() {
        let planner_plan = test_plan();
        let timezone = test_timezone();
        let library = test_library();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE history (id INTEGER PRIMARY KEY, date TEXT NOT NULL, slot TEXT NOT NULL, path TEXT NOT NULL);",
        )
        .unwrap();
        let date = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        let start = local_datetime(timezone, date, 0)
            .unwrap()
            .timestamp_millis();
        let plan = plan_day(
            &planner_plan,
            &library,
            &conn,
            timezone,
            date,
            start,
            0,
            false,
            0
        )
        .unwrap();
        let mut seen = HashSet::new();
        for block in &plan.blocks {
            for track in &block.tracks {
                assert!(
                    seen.insert(track.path.clone()),
                    "repeated track {}",
                    track.path
                );
            }
            for pair in block.tracks.windows(2) {
                assert_ne!(
                    pair[0].folder, pair[1].folder,
                    "adjacent tracks from the same folder in {}",
                    block.slot_id
                );
            }
        }
        let mut all_tracks: Vec<&PlannedTrack> = plan
            .blocks
            .iter()
            .flat_map(|block| block.tracks.iter())
            .collect();
        all_tracks.sort_by_key(|track| track.at_ms);
        for pair in all_tracks.windows(2) {
            assert!(
                pair[1].at_ms >= pair[0].at_ms + pair[0].duration_ms,
                "next track overlaps previous track: {} -> {}",
                pair[0].path,
                pair[1].path
            );
        }
        assert!(all_tracks
            .iter()
            .all(|track| !track.fade_in && !track.fade_out));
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
    fn custom_plan_uses_configured_groups_slots_and_ratios() {
        let mut plan = PlannerPlan::default();
        plan.folder_groups.clear();
        plan.folder_groups
            .insert("primary".to_string(), vec!["ALPHA".to_string()]);
        plan.folder_groups
            .insert("secondary".to_string(), vec!["BETA".to_string()]);
        plan.language_group = Some("primary".to_string());
        plan.date_overrides.clear();
        plan.slots = vec![PlannerSlot {
            id: "custom-hour".to_string(),
            name: "Custom Hour".to_string(),
            start: "10:00".to_string(),
            end: "11:00".to_string(),
            days: vec![
                PlannerDay::Mon,
                PlannerDay::Tue,
                PlannerDay::Wed,
                PlannerDay::Thu,
                PlannerDay::Fri,
                PlannerDay::Sat,
                PlannerDay::Sun,
            ],
            requires_source: None,
            without_source: None,
            segments: vec![PlannerSegment {
                share: 1.0,
                source: "main".to_string(),
                selection: PlannerSelection::Ratio {
                    primary: vec!["primary".to_string()],
                    primary_ratio: 0.5,
                    secondary: vec!["secondary".to_string()],
                },
            }],
        }];
        validate_planner_plan(&plan).unwrap();
        let mut tracks = Vec::new();
        let mut folders: HashMap<String, Vec<usize>> = HashMap::new();
        for (folder, count) in [("ALPHA", 4), ("BETA", 4)] {
            for index in 0..count {
                let track_index = tracks.len();
                folders
                    .entry(folder.to_string())
                    .or_default()
                    .push(track_index);
                tracks.push(Track {
                    path: format!("/custom/{folder}/{index}.mp3"),
                    folder: folder.to_string(),
                    duration_ms: 600_000,
                    series: format!("{folder} {index}"),
                    euskera: folder == "ALPHA",
                });
            }
        }
        let library = Library {
            tracks,
            folders,
            musiketan: Vec::new(),
            musiketan_folders: HashMap::new(),
        };
        let timezone = test_timezone();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE history (id INTEGER PRIMARY KEY, date TEXT NOT NULL, slot TEXT NOT NULL, path TEXT NOT NULL);",
        )
        .unwrap();
        let date = NaiveDate::from_ymd_opt(2026, 12, 18).unwrap();
        let start = local_datetime(timezone, date, 0)
            .unwrap()
            .timestamp_millis();
        let day = plan_day(&plan, &library, &conn, timezone, date, start, 0, false,
            0).unwrap();
        assert_eq!(day.blocks.len(), 1);
        let block = &day.blocks[0];
        assert_eq!(block.slot_id, "custom-hour");
        assert_eq!(format_time(block.start_ms, timezone), "10:00:00");
        assert_eq!(format_time(block.end_ms, timezone), "11:00:00");
        let primary = block.tracks.iter().filter(|track| track.euskera).count();
        assert_eq!(primary, block.tracks.len() / 2);
    }

    #[test]
    fn gabonak_date_override_uses_gabonak_folder_all_day() {
        let plan = test_plan();
        let timezone = test_timezone();
        let mut tracks = Vec::new();
        let mut folders: HashMap<String, Vec<usize>> = HashMap::new();
        let mut gabonak_indices = Vec::new();
        for index in 0..160 {
            let track_index = tracks.len();
            gabonak_indices.push(track_index);
            tracks.push(Track {
                path: format!("/music/GABONAK/{index:03}.mp3"),
                folder: "GABONAK".to_string(),
                duration_ms: 600_000,
                series: format!("GABONAK {index}"),
                euskera: false,
            });
        }
        folders.insert("GABONAK".to_string(), gabonak_indices);
        let library = Library {
            tracks,
            folders,
            musiketan: Vec::new(),
            musiketan_folders: HashMap::new(),
        };
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE history (id INTEGER PRIMARY KEY, date TEXT NOT NULL, slot TEXT NOT NULL, path TEXT NOT NULL);",
        )
        .unwrap();

        for date in [
            NaiveDate::from_ymd_opt(2026, 12, 24).unwrap(),
            NaiveDate::from_ymd_opt(2027, 1, 6).unwrap(),
        ] {
            let start = local_datetime(timezone, date, 0)
                .unwrap()
                .timestamp_millis();
            let day = plan_day(&plan, &library, &conn, timezone, date, start, 0, true,
            0).unwrap();
            assert_eq!(day.blocks.len(), 1);
            let block = &day.blocks[0];
            assert_eq!(block.slot_id, "gabonak-24h");
            assert_eq!(format_time(block.start_ms, timezone), "00:00:00");
            assert_eq!(format_time(block.end_ms, timezone), "00:00:00");
            assert_eq!(block.end_ms - block.start_ms, 24 * 60 * 60 * 1000);
            assert!(block.tracks.iter().all(|track| track.folder == "GABONAK"));
            assert!(block.tracks.len() >= 144);
        }

        let jan_7 = NaiveDate::from_ymd_opt(2027, 1, 7).unwrap();
        let (normal_slots, ignore_repeat) = plan.slots_on_date(jan_7).unwrap();
        assert!(!ignore_repeat);
        assert!(!normal_slots.iter().any(|slot| slot.id == "gabonak-24h"));
    }

    #[test]
    fn local_datetime_rejects_nonexistent_dst_time() {
        let timezone = test_timezone();
        let date = NaiveDate::from_ymd_opt(2026, 3, 29).unwrap();
        assert!(local_datetime(timezone, date, 2 * 60 + 30).is_err());
        let valid = local_datetime(timezone, date, 3 * 60).unwrap();
        assert_eq!(format_time(valid.timestamp_millis(), timezone), "03:00:00");
    }

    #[test]
    fn series_key_strips_trailing_track_number() {
        assert_eq!(
            series_key(Path::new(
                "/music/ROCK CLASICO/CLASSIC_ROCK_CLASSICS canción 001.mp3"
            )),
            "CLASSIC_ROCK_CLASSICS canción"
        );
        assert_eq!(
            series_key(Path::new("/music/EUSKAL MUSIKA/EH-MUSIKA_26-1 01.mp3")),
            "EH-MUSIKA_26-1"
        );
    }

    #[test]
    fn planner_plan_file_configures_custom_plan_and_timezone() {
        let directory = std::env::temp_dir().join(format!(
            "radio-fm-planner-plan-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&directory).unwrap();
        let config_path = directory.join("radio-rust.json");
        let plan_path = directory.join("plan.json");
        let plan = PlannerPlan {
            folder_groups: [
                ("alpha".to_string(), vec!["ALPHA".to_string()]),
                ("beta".to_string(), vec!["BETA".to_string()]),
            ]
            .into_iter()
            .collect(),
            slots: vec![PlannerSlot {
                id: "custom-slot".to_string(),
                name: "Custom Slot".to_string(),
                start: "09:00".to_string(),
                end: "10:00".to_string(),
                days: vec![PlannerDay::Mon],
                requires_source: None,
                without_source: None,
                segments: vec![PlannerSegment {
                    share: 1.0,
                    source: "main".to_string(),
                    selection: PlannerSelection::Balanced {
                        groups: vec!["alpha".to_string()],
                        all_folders: false,
                    },
                }],
            }],
            language_group: None,
            date_overrides: Vec::new(),
            keep_full_tracks: true,
        };
        let mut plan_value = serde_json::to_value(&plan).unwrap();
        plan_value
            .as_object_mut()
            .unwrap()
            .insert("timezone".to_string(), serde_json::json!("UTC"));
        fs::write(&plan_path, serde_json::to_string(&plan_value).unwrap()).unwrap();

        run_planner_configure(
            &config_path,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(plan_path),
        )
        .unwrap();

        let config = load_app_config(&config_path).unwrap();
        assert_eq!(config.planner.timezone, "UTC");
        assert_eq!(config.planner.effective_plan(), plan);

        fs::remove_dir_all(&directory).unwrap();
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

        let report = sync_planner_schedule_with_db(&schedule_db, &config, &planner_db).unwrap();
        assert!(report.did_work());
        assert!(report.inserted_entries > 0);

        let second = sync_planner_schedule_with_db(&schedule_db, &config, &planner_db).unwrap();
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
        let timezone = test_timezone();
        let today_date = Utc::now().with_timezone(&timezone).date_naive();
        let today = today_date.format("%Y-%m-%d").to_string();
        let escaleta = directory.join("lists").join(&today).join("escaleta.md");
        if report.generated_dates.contains(&today_date) {
            assert!(escaleta.exists());
        }

        drop(schedule_conn);
        fs::remove_dir_all(directory).unwrap();
    }
}
