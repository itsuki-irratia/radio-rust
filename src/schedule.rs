use anyhow::{Context, Result, bail};
use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use time::format_description::well_known::Rfc3339;
use time::{Date, OffsetDateTime, Time};

use crate::config::read_utf8_file_limited;
use crate::playback::{
    canonical_playback_source, expand_playback_sources, is_remote_media_source, is_xspf_source,
};
use crate::time_utils::{
    format_rfc3339, local_now, parse_local_datetime, resolve_local_datetime, timestamp_millis,
    to_local,
};
use crate::types::{
    EntryKind, PlaybackOptions, SUPPORTED_EXTENSIONS, ScanResult, ScheduleDb, ScheduleEntry,
};

const MAX_SCANNED_MEDIA_FILES: usize = 100_000;
const MAX_SCANNED_DIRECTORIES: usize = 100_000;
const MAX_TIMELINE_FILE_BYTES: usize = 16 * 1024 * 1024;
const MAX_TIMELINE_ENTRIES: usize = 200_000;
const MAX_FADE_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TimelineDocument {
    entries: Vec<TimelineInputEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TimelineInputEntry {
    #[serde(alias = "file")]
    source: String,
    at: String,
    #[serde(default)]
    kind: Option<EntryKind>,
    #[serde(default)]
    hard: bool,
    #[serde(default)]
    overlay: bool,
    #[serde(default)]
    fade_in_ms: Option<u64>,
    #[serde(default)]
    fade_out_ms: Option<u64>,
    #[serde(default)]
    fade_in_secs: Option<u64>,
    #[serde(default)]
    fade_out_secs: Option<u64>,
    #[serde(default)]
    volume: Option<f64>,
    #[serde(default)]
    mute: bool,
    #[serde(default)]
    key: Option<String>,
}

pub fn run_scan(folder: &Path, json: bool) -> Result<()> {
    if !folder.exists() {
        bail!("Folder does not exist: {}", folder.display());
    }
    if !folder.is_dir() {
        bail!("Path is not a directory: {}", folder.display());
    }

    let mut files = Vec::new();
    collect_media_files(folder, &mut files)?;
    files.sort();

    if json {
        let result = ScanResult {
            folder: folder
                .canonicalize()
                .context("Failed to canonicalize folder path")?
                .display()
                .to_string(),
            files: files
                .into_iter()
                .map(|path| path.display().to_string())
                .collect(),
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&result).context("Failed to serialize JSON output")?
        );
    } else {
        for path in files {
            println!("{}", path.display());
        }
    }
    Ok(())
}

pub fn run_schedule_add(
    db_path: &Path,
    source: &str,
    at: &str,
    kind: Option<EntryKind>,
    hard: bool,
    overlay: bool,
    key: Option<String>,
    playback: PlaybackOptions,
) -> Result<()> {
    let (kind, normalized_source) = normalize_source(source, kind)?;
    let at_dt = parse_local_datetime(at)?;
    let entry = prepare_entry(
        kind,
        normalized_source,
        at_dt,
        hard,
        overlay,
        0,
        playback.fade_in_ms,
        playback.fade_out_ms,
        playback.volume,
        playback.mute,
        key,
    )?;
    let conn = open_schedule_db(db_path)?;
    let entry = ScheduleEntry {
        id: insert_new_schedule_entry(&conn, &entry)?,
        ..entry
    };
    print_entry_added(&entry);
    Ok(())
}

pub fn run_schedule_list(
    db_path: &Path,
    json: bool,
    day: Option<&str>,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<()> {
    let filter = parse_schedule_filter(day, from, to)?;
    let mut db = load_schedule(db_path)?;
    if let Some(filter) = filter {
        db.entries.retain(|entry| filter.matches(entry.at));
    }

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&db).context("Failed to serialize schedule JSON")?
        );
        return Ok(());
    }

    if db.entries.is_empty() {
        if let Some(filter) = filter {
            println!(
                "No scheduled items for {} in {}",
                filter.description(),
                db_path.display()
            );
        } else {
            println!("No scheduled items in {}", db_path.display());
        }
        return Ok(());
    }

    for entry in db.entries {
        println!("{}", format_entry_line(&entry));
    }
    Ok(())
}

pub fn run_schedule_remove(db_path: &Path, id: u64) -> Result<()> {
    let removed = remove_schedule_entry(db_path, id)?;
    if removed {
        println!("Removed schedule item #{id}");
    } else {
        println!("No schedule item #{id}");
    }
    Ok(())
}

pub fn run_schedule_clear(db_path: &Path, from: &str, to: &str) -> Result<()> {
    let range = parse_half_open_range(from, to)?;
    let mut conn = open_schedule_db(db_path)?;
    let transaction = conn
        .transaction()
        .context("Failed to start schedule clear transaction")?;
    let removed = transaction
        .execute(
            "DELETE FROM schedule_entries
             WHERE at_unix_ms >= ?1 AND at_unix_ms < ?2",
            params![range.from_ms, range.to_ms],
        )
        .context("Failed to clear schedule range")?;
    transaction
        .commit()
        .context("Failed to commit schedule clear")?;
    println!(
        "Cleared {removed} schedule item(s) in [{}, {})",
        format_rfc3339(range.from),
        format_rfc3339(range.to)
    );
    Ok(())
}

pub fn run_schedule_import(db_path: &Path, timeline_path: &Path) -> Result<()> {
    let entries = load_timeline_entries(timeline_path)?;
    let mut conn = open_schedule_db(db_path)?;
    let transaction = conn
        .transaction()
        .context("Failed to start timeline import transaction")?;
    for entry in &entries {
        insert_schedule_entry(&transaction, entry)?;
    }
    transaction
        .commit()
        .context("Failed to commit timeline import")?;
    println!(
        "Imported {} schedule item(s) from {}",
        entries.len(),
        timeline_path.display()
    );
    Ok(())
}

pub fn run_schedule_replace(
    db_path: &Path,
    from: &str,
    to: &str,
    timeline_path: &Path,
    dry_run: bool,
) -> Result<()> {
    let range = parse_half_open_range(from, to)?;
    let entries = load_timeline_entries(timeline_path)?;
    for entry in &entries {
        let at_ms = timestamp_millis(entry.at);
        if at_ms < range.from_ms || at_ms >= range.to_ms {
            bail!(
                "Timeline entry at {} is outside replacement range [{}, {})",
                format_rfc3339(entry.at),
                format_rfc3339(range.from),
                format_rfc3339(range.to)
            );
        }
    }

    let mut conn = open_schedule_db(db_path)?;
    let transaction = conn
        .transaction()
        .context("Failed to start timeline replacement transaction")?;
    let existing: i64 = transaction
        .query_row(
            "SELECT COUNT(*) FROM schedule_entries
             WHERE at_unix_ms >= ?1 AND at_unix_ms < ?2",
            params![range.from_ms, range.to_ms],
            |row| row.get(0),
        )
        .context("Failed to count existing timeline entries in range")?;
    if dry_run {
        println!(
            "Dry run: would replace {} existing item(s) with {} item(s) in [{}, {})",
            existing,
            entries.len(),
            format_rfc3339(range.from),
            format_rfc3339(range.to)
        );
        return Ok(());
    }

    let removed = transaction
        .execute(
            "DELETE FROM schedule_entries
             WHERE at_unix_ms >= ?1 AND at_unix_ms < ?2",
            params![range.from_ms, range.to_ms],
        )
        .context("Failed to remove timeline entries in replacement range")?;
    for entry in &entries {
        insert_schedule_entry(&transaction, entry)?;
    }
    transaction
        .commit()
        .context("Failed to commit timeline replacement")?;
    println!(
        "Replaced {removed} schedule item(s) with {} item(s) in [{}, {})",
        entries.len(),
        format_rfc3339(range.from),
        format_rfc3339(range.to)
    );
    Ok(())
}

pub fn load_timeline_entries(timeline_path: &Path) -> Result<Vec<ScheduleEntry>> {
    let raw = read_utf8_file_limited(
        timeline_path,
        MAX_TIMELINE_FILE_BYTES,
        "timeline file",
    )?;
    let value: serde_json::Value = serde_json::from_str(&raw)
        .with_context(|| format!("Failed to parse timeline file {}", timeline_path.display()))?;
    let raw_entries: Vec<TimelineInputEntry> = match value {
        serde_json::Value::Array(_) => serde_json::from_value(value)
            .context("Failed to parse timeline entry array")?,
        serde_json::Value::Object(_) => {
            let document: TimelineDocument = serde_json::from_value(value)
                .context("Failed to parse timeline document; expected {\"entries\": [...]}")?;
            document.entries
        }
        _ => bail!("Timeline file must contain a JSON object or array of entries"),
    };
    if raw_entries.len() > MAX_TIMELINE_ENTRIES {
        bail!(
            "Timeline contains {} entries; the maximum is {MAX_TIMELINE_ENTRIES}",
            raw_entries.len()
        );
    }

    let mut entries = Vec::with_capacity(raw_entries.len());
    for (index, raw_entry) in raw_entries.into_iter().enumerate() {
        let at = parse_local_datetime(&raw_entry.at).with_context(|| {
            format!(
                "Invalid timeline entry #{} timestamp {}",
                index + 1,
                raw_entry.at
            )
        })?;
        let (kind, source) = normalize_source(&raw_entry.source, raw_entry.kind)
            .with_context(|| format!("Invalid timeline entry #{} source", index + 1))?;
        let fade_in_ms = raw_entry
            .fade_in_ms
            .or_else(|| raw_entry.fade_in_secs.map(|seconds| seconds.saturating_mul(1000)))
            .unwrap_or(0);
        let fade_out_ms = raw_entry
            .fade_out_ms
            .or_else(|| raw_entry.fade_out_secs.map(|seconds| seconds.saturating_mul(1000)))
            .unwrap_or(0);
        let entry = prepare_entry(
            kind,
            source,
            at,
            raw_entry.hard,
            raw_entry.overlay,
            0,
            fade_in_ms,
            fade_out_ms,
            raw_entry.volume.unwrap_or(1.0),
            raw_entry.mute,
            raw_entry.key,
        )
        .with_context(|| format!("Invalid timeline entry #{}", index + 1))?;
        entries.push(entry);
    }
    Ok(entries)
}

pub fn load_schedule(db_path: &Path) -> Result<ScheduleDb> {
    let conn = open_schedule_db(db_path)?;
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {SCHEDULE_ENTRY_COLUMNS}
             FROM schedule_entries
             ORDER BY at_unix_ms ASC, id ASC"
        ))
        .context("Failed to prepare schedule query")?;
    let entries = stmt
        .query_map([], schedule_entry_from_row)
        .context("Failed to query schedule entries")?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("Failed to read schedule entries")?;
    Ok(ScheduleDb { entries })
}

pub fn load_next_schedule_entry(db_path: &Path) -> Result<Option<ScheduleEntry>> {
    let conn = open_schedule_db(db_path)?;
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {SCHEDULE_ENTRY_COLUMNS}
             FROM schedule_entries
             WHERE COALESCE(overlay, 0) = 0
             ORDER BY at_unix_ms ASC, id ASC
             LIMIT 1"
        ))
        .context("Failed to prepare next schedule query")?;
    let entry = stmt
        .query_row([], schedule_entry_from_row)
        .optional()
        .context("Failed to query next schedule entry")?;
    Ok(entry)
}

pub fn load_next_schedule_entry_excluding(
    db_path: &Path,
    current_id: u64,
) -> Result<Option<ScheduleEntry>> {
    let conn = open_schedule_db(db_path)?;
    let current_id = i64::try_from(current_id).context("Schedule id is too large for SQLite")?;
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {SCHEDULE_ENTRY_COLUMNS}
             FROM schedule_entries
             WHERE id != ?1 AND COALESCE(overlay, 0) = 0
             ORDER BY at_unix_ms ASC, id ASC
             LIMIT 1"
        ))
        .context("Failed to prepare next schedule query")?;
    let entry = stmt
        .query_row(params![current_id], schedule_entry_from_row)
        .optional()
        .context("Failed to query next schedule entry")?;
    Ok(entry)
}

pub fn load_latest_schedule_entry_at_or_before(
    db_path: &Path,
    at_ms: i64,
) -> Result<Option<ScheduleEntry>> {
    let conn = open_schedule_db(db_path)?;
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {SCHEDULE_ENTRY_COLUMNS}
             FROM schedule_entries
             WHERE at_unix_ms <= ?1 AND COALESCE(overlay, 0) = 0
             ORDER BY at_unix_ms DESC, id DESC
             LIMIT 1"
        ))
        .context("Failed to prepare latest schedule query")?;
    let entry = stmt
        .query_row(params![at_ms], schedule_entry_from_row)
        .optional()
        .context("Failed to query latest schedule entry")?;
    Ok(entry)
}

/// Claim overlay entries that are due now. Stale overlay entries older than
/// `grace_ms` are removed without playback so a service restart cannot replay a
/// backlog of past time signals. Returns `(due_entries, skipped_stale_count)`.
pub fn take_due_overlay_entries(
    db_path: &Path,
    now_ms: i64,
    grace_ms: i64,
) -> Result<(Vec<ScheduleEntry>, usize)> {
    let mut conn = open_schedule_db(db_path)?;
    let transaction = conn
        .transaction()
        .context("Failed to start overlay claim transaction")?;
    let mut stmt = transaction
        .prepare(&format!(
            "SELECT {SCHEDULE_ENTRY_COLUMNS}
             FROM schedule_entries
             WHERE COALESCE(overlay, 0) = 1 AND at_unix_ms <= ?1
             ORDER BY at_unix_ms ASC, id ASC"
        ))
        .context("Failed to prepare overlay query")?;
    let entries = stmt
        .query_map(params![now_ms], schedule_entry_from_row)
        .context("Failed to query due overlay entries")?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("Failed to read due overlay entries")?;
    drop(stmt);

    let cutoff_ms = now_ms.saturating_sub(grace_ms);
    let mut due = Vec::new();
    let mut skipped_stale = 0usize;
    for entry in entries {
        let id = i64::try_from(entry.id).context("Overlay id is too large for SQLite")?;
        transaction
            .execute("DELETE FROM schedule_entries WHERE id = ?1", params![id])
            .with_context(|| format!("Failed to claim overlay entry #{}", entry.id))?;
        if timestamp_millis(entry.at) < cutoff_ms {
            skipped_stale += 1;
        } else {
            due.push(entry);
        }
    }
    transaction
        .commit()
        .context("Failed to commit overlay claim transaction")?;
    Ok((due, skipped_stale))
}

pub fn count_schedule_entries(db_path: &Path) -> Result<usize> {
    let conn = open_schedule_db(db_path)?;
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM schedule_entries", [], |row| row.get(0))
        .context("Failed to count schedule entries")?;
    Ok(usize::try_from(count).unwrap_or(0))
}

pub fn remove_schedule_entry(db_path: &Path, id: u64) -> Result<bool> {
    let conn = open_schedule_db(db_path)?;
    let id = i64::try_from(id).context("Schedule id is too large for SQLite")?;
    let removed = conn
        .execute("DELETE FROM schedule_entries WHERE id = ?1", params![id])
        .context("Failed to remove schedule entry")?;
    Ok(removed > 0)
}

pub fn open_schedule_db(db_path: &Path) -> Result<Connection> {
    if let Some(parent) = db_path.parent().filter(|path| !path.as_os_str().is_empty()) {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "Failed to create schedule database directory {}",
                parent.display()
            )
        })?;
    }

    let conn = Connection::open(db_path)
        .with_context(|| format!("Failed to open schedule database {}", db_path.display()))?;
    conn.busy_timeout(Duration::from_secs(5))
        .context("Failed to configure schedule database busy timeout")?;
    let _ = conn.pragma_update(None, "journal_mode", "WAL");
    let _ = conn.pragma_update(None, "synchronous", "NORMAL");
    init_schedule_schema(&conn)?;
    Ok(conn)
}

fn init_schedule_schema(conn: &Connection) -> Result<()> {
    let table_existed: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master
             WHERE type = 'table' AND name = 'schedule_entries')",
            [],
            |row| row.get(0),
        )
        .context("Failed to inspect schedule schema")?;
    let had_hard_column = table_existed && column_exists(conn, "schedule_entries", "hard")?;
    let had_fade_in_ms =
        table_existed && column_exists(conn, "schedule_entries", "fade_in_ms")?;
    let had_fade_out_ms =
        table_existed && column_exists(conn, "schedule_entries", "fade_out_ms")?;

    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS schedule_entries (
            id INTEGER PRIMARY KEY,
            file TEXT NOT NULL,
            at_unix_ms INTEGER NOT NULL,
            at_rfc3339 TEXT NOT NULL,
            fade_in_secs INTEGER NOT NULL DEFAULT 0,
            fade_out_secs INTEGER NOT NULL DEFAULT 0,
            volume REAL NOT NULL DEFAULT 1.0,
            mute INTEGER NOT NULL DEFAULT 0 CHECK (mute IN (0, 1)),
            cron_id INTEGER,
            cron_at_unix_ms INTEGER,
            planner_key TEXT,
            kind TEXT NOT NULL DEFAULT 'file' CHECK (kind IN ('file', 'stream')),
            hard INTEGER NOT NULL DEFAULT 0 CHECK (hard IN (0, 1)),
            overlay INTEGER NOT NULL DEFAULT 0 CHECK (overlay IN (0, 1)),
            fade_in_ms INTEGER,
            fade_out_ms INTEGER,
            entry_key TEXT
        );
        CREATE INDEX IF NOT EXISTS schedule_entries_at_idx
            ON schedule_entries (at_unix_ms, id);
        ",
    )
    .context("Failed to initialize schedule database schema")?;

    if table_existed {
        add_schedule_column_if_missing(conn, "cron_id", "INTEGER")?;
        add_schedule_column_if_missing(conn, "cron_at_unix_ms", "INTEGER")?;
        add_schedule_column_if_missing(conn, "planner_key", "TEXT")?;
        add_schedule_column_if_missing(conn, "kind", "TEXT NOT NULL DEFAULT 'file'")?;
        add_schedule_column_if_missing(conn, "hard", "INTEGER NOT NULL DEFAULT 0")?;
        add_schedule_column_if_missing(conn, "overlay", "INTEGER NOT NULL DEFAULT 0")?;
        add_schedule_column_if_missing(conn, "fade_in_ms", "INTEGER")?;
        add_schedule_column_if_missing(conn, "fade_out_ms", "INTEGER")?;
        add_schedule_column_if_missing(conn, "entry_key", "TEXT")?;
    }

    if table_existed && !had_hard_column {
        // Legacy migration only: planner rows were normal continuous music,
        // while unplanned/explicit rows were timed events that should start
        // at their scheduled hour. Streams are exact by nature.
        conn.execute_batch(
            "
            UPDATE schedule_entries
               SET kind = 'stream'
             WHERE (file LIKE 'http://%' OR file LIKE 'https://%');
            UPDATE schedule_entries
               SET hard = 1
             WHERE planner_key IS NULL OR kind = 'stream';
            ",
        )
        .context("Failed to migrate legacy schedule entry kinds")?;
    }
    if table_existed && (!had_fade_in_ms || !had_fade_out_ms) {
        conn.execute(
            "UPDATE schedule_entries
                SET fade_in_ms = COALESCE(fade_in_ms, fade_in_secs * 1000),
                    fade_out_ms = COALESCE(fade_out_ms, fade_out_secs * 1000)
              WHERE fade_in_ms IS NULL OR fade_out_ms IS NULL",
            [],
        )
        .context("Failed to migrate legacy schedule fade durations")?;
    }
    conn.execute_batch(
        "
        CREATE UNIQUE INDEX IF NOT EXISTS schedule_entries_cron_occurrence_idx
            ON schedule_entries (cron_id, cron_at_unix_ms)
            WHERE cron_id IS NOT NULL AND cron_at_unix_ms IS NOT NULL;
        CREATE UNIQUE INDEX IF NOT EXISTS schedule_entries_planner_key_idx
            ON schedule_entries (planner_key)
            WHERE planner_key IS NOT NULL;
        CREATE UNIQUE INDEX IF NOT EXISTS schedule_entries_key_idx
            ON schedule_entries (entry_key)
            WHERE entry_key IS NOT NULL;
        ",
    )
    .context("Failed to initialize schedule database indexes")?;
    Ok(())
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .context("Failed to inspect table columns")?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .context("Failed to query table columns")?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("Failed to read table columns")?;
    Ok(names.iter().any(|name| name == column))
}

fn add_schedule_column_if_missing(conn: &Connection, name: &str, data_type: &str) -> Result<()> {
    if column_exists(conn, "schedule_entries", name)? {
        return Ok(());
    }
    let sql = format!("ALTER TABLE schedule_entries ADD COLUMN {name} {data_type}");
    conn.execute(&sql, [])
        .with_context(|| format!("Failed to add schedule column {name}"))?;
    Ok(())
}

const SCHEDULE_ENTRY_COLUMNS: &str = "id, file, at_rfc3339, \
    COALESCE(kind, 'file'), COALESCE(hard, 0), \
    COALESCE(fade_in_ms, fade_in_secs * 1000), \
    COALESCE(fade_out_ms, fade_out_secs * 1000), \
    volume, mute, entry_key, COALESCE(overlay, 0)";

fn prepare_entry(
    kind: EntryKind,
    source: String,
    at: OffsetDateTime,
    hard: bool,
    overlay: bool,
    _id: u64,
    fade_in_ms: u64,
    fade_out_ms: u64,
    volume: f64,
    mute: bool,
    key: Option<String>,
) -> Result<ScheduleEntry> {
    validate_volume(volume)?;
    if fade_in_ms > MAX_FADE_MS {
        bail!("fade_in_ms {fade_in_ms} exceeds the maximum of {MAX_FADE_MS} ms");
    }
    if fade_out_ms > MAX_FADE_MS {
        bail!("fade_out_ms {fade_out_ms} exceeds the maximum of {MAX_FADE_MS} ms");
    }
    if overlay {
        if kind != EntryKind::File {
            bail!("Overlay entries must use kind file");
        }
        if is_xspf_source(&source) {
            bail!("Overlay entries must be a single local audio file, not an XSPF playlist");
        }
    }
    let key = match key {
        Some(key) => {
            let key = key.trim().to_string();
            if key.is_empty() {
                bail!("Entry key cannot be empty");
            }
            Some(key)
        }
        None => None,
    };
    Ok(ScheduleEntry {
        id: 0,
        source,
        at: to_local(at),
        kind,
        hard: hard || kind == EntryKind::Stream,
        overlay,
        fade_in_ms,
        fade_out_ms,
        volume,
        mute,
        entry_key: key,
    })
}

fn normalize_source(source: &str, kind: Option<EntryKind>) -> Result<(EntryKind, String)> {
    let source = source.trim();
    if source.is_empty() {
        bail!("Audio source cannot be empty");
    }
    let inferred = if is_remote_media_source(source) {
        EntryKind::Stream
    } else {
        EntryKind::File
    };
    let kind = kind.unwrap_or(inferred);
    match kind {
        EntryKind::Stream => {
            if !is_remote_media_source(source) {
                bail!("Stream source must start with http:// or https://");
            }
            if source.chars().any(char::is_whitespace) {
                bail!("Stream URL cannot contain whitespace");
            }
            Ok((EntryKind::Stream, source.to_string()))
        }
        EntryKind::File => {
            if is_remote_media_source(source) {
                bail!("Remote URL must use kind stream (or omit kind to infer it)");
            }
            let canonical = canonical_playback_source(source)?;
            if !is_supported_media_file(Path::new(&canonical)) {
                bail!("Unsupported media extension for {canonical}");
            }
            if is_xspf_source(&canonical) {
                expand_playback_sources(&canonical)?;
            }
            Ok((EntryKind::File, canonical))
        }
    }
}

fn insert_schedule_entry(conn: &Connection, entry: &ScheduleEntry) -> Result<()> {
    let id = i64::try_from(entry.id).context("Schedule id is too large for SQLite")?;
    insert_entry_with_id(conn, entry, id)
}

fn insert_new_schedule_entry(conn: &Connection, entry: &ScheduleEntry) -> Result<u64> {
    insert_entry_with_id(conn, entry, 0)?;
    let id = conn.last_insert_rowid();
    u64::try_from(id).context("SQLite returned an invalid schedule id")
}

fn insert_entry_with_id(conn: &Connection, entry: &ScheduleEntry, explicit_id: i64) -> Result<()> {
    let fade_in_secs = i64::try_from(entry.fade_in_ms / 1000)
        .context("Fade-in duration is too large for SQLite")?;
    let fade_out_secs = i64::try_from(entry.fade_out_ms / 1000)
        .context("Fade-out duration is too large for SQLite")?;
    let fade_in_ms =
        i64::try_from(entry.fade_in_ms).context("Fade-in milliseconds are too large for SQLite")?;
    let fade_out_ms = i64::try_from(entry.fade_out_ms)
        .context("Fade-out milliseconds are too large for SQLite")?;
    let id_param: Option<i64> = (explicit_id > 0).then_some(explicit_id);
    conn.execute(
        "INSERT INTO schedule_entries
            (id, file, at_unix_ms, at_rfc3339, fade_in_secs, fade_out_secs, volume, mute,
             kind, hard, fade_in_ms, fade_out_ms, entry_key, overlay)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            id_param,
            &entry.source,
            timestamp_millis(entry.at),
            format_rfc3339(entry.at),
            fade_in_secs,
            fade_out_secs,
            entry.volume,
            if entry.mute { 1 } else { 0 },
            entry.kind.as_str(),
            if entry.hard { 1 } else { 0 },
            fade_in_ms,
            fade_out_ms,
            entry.entry_key.as_deref(),
            if entry.overlay { 1 } else { 0 },
        ],
    )
    .with_context(|| {
        format!(
            "Failed to insert schedule entry at {} ({})",
            format_rfc3339(entry.at),
            entry.source
        )
    })?;
    Ok(())
}

fn schedule_entry_from_row(row: &Row<'_>) -> rusqlite::Result<ScheduleEntry> {
    let id: i64 = row.get(0)?;
    let at_text: String = row.get(2)?;
    let at = OffsetDateTime::parse(&at_text, &Rfc3339)
        .map_err(|error| rusqlite::Error::FromSqlConversionFailure(2, Type::Text, Box::new(error)))
        .map(to_local)?;
    let kind_text: String = row.get(3)?;
    let kind = EntryKind::parse(&kind_text).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            3,
            Type::Text,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid schedule entry kind {kind_text}"),
            )),
        )
    })?;
    let hard: i64 = row.get(4)?;
    let fade_in_ms: i64 = row.get(5)?;
    let fade_out_ms: i64 = row.get(6)?;
    let mute: i64 = row.get(8)?;
    let overlay: i64 = row.get(10)?;

    Ok(ScheduleEntry {
        id: u64::try_from(id).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(0, Type::Integer, Box::new(error))
        })?,
        source: row.get(1)?,
        at,
        kind,
        hard: hard != 0,
        overlay: overlay != 0,
        fade_in_ms: u64::try_from(fade_in_ms).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(5, Type::Integer, Box::new(error))
        })?,
        fade_out_ms: u64::try_from(fade_out_ms).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(6, Type::Integer, Box::new(error))
        })?,
        volume: row.get(7)?,
        mute: mute != 0,
        entry_key: row.get(9)?,
    })
}

fn print_entry_added(entry: &ScheduleEntry) {
    let hard_label = if entry.hard { " exact" } else { "" };
    let overlay_label = if entry.overlay { " overlay" } else { "" };
    let key_label = entry
        .entry_key
        .as_deref()
        .map(|key| format!(" | key {}", key))
        .unwrap_or_default();
    println!(
        "Added #{} at {} | kind {}{}{} | fade-in {}ms | fade-out {}ms | volume {:.2} | mute {}{} | {}",
        entry.id,
        format_rfc3339(entry.at),
        entry.kind.as_str(),
        hard_label,
        overlay_label,
        entry.fade_in_ms,
        entry.fade_out_ms,
        entry.volume,
        entry.mute,
        key_label,
        entry.source
    );
}

fn format_entry_line(entry: &ScheduleEntry) -> String {
    let hard_label = if entry.hard { " exact" } else { "" };
    let overlay_label = if entry.overlay { " overlay" } else { "" };
    let key_label = entry
        .entry_key
        .as_deref()
        .map(|key| format!(" | key {}", key))
        .unwrap_or_default();
    format!(
        "#{} | {} | kind {}{}{} | fade-in {}ms | fade-out {}ms | volume {:.2} | mute {}{} | {}",
        entry.id,
        format_rfc3339(entry.at),
        entry.kind.as_str(),
        hard_label,
        overlay_label,
        entry.fade_in_ms,
        entry.fade_out_ms,
        entry.volume,
        entry.mute,
        key_label,
        entry.source
    )
}

pub fn validate_volume(volume: f64) -> Result<()> {
    if !(0.0..=1.0).contains(&volume) {
        bail!("Invalid volume {volume}. Use a value between 0.0 and 1.0");
    }
    Ok(())
}

fn collect_media_files(dir: &Path, output: &mut Vec<PathBuf>) -> Result<()> {
    let mut pending_directories = vec![dir.to_path_buf()];
    let mut scanned_directories = 0usize;

    while let Some(directory) = pending_directories.pop() {
        scanned_directories += 1;
        if scanned_directories > MAX_SCANNED_DIRECTORIES {
            bail!("Scan exceeds the {MAX_SCANNED_DIRECTORIES} directory limit");
        }
        let entries = fs::read_dir(&directory)
            .with_context(|| format!("Failed reading directory {}", directory.display()))?;

        for entry in entries {
            let entry = entry
                .with_context(|| format!("Failed reading an entry in {}", directory.display()))?;
            let path = entry.path();
            let file_type = entry
                .file_type()
                .with_context(|| format!("Failed to inspect {}", path.display()))?;

            // Do not follow links while scanning an operator-provided tree.
            // A directory link can otherwise create an unbounded traversal cycle.
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                pending_directories.push(path);
                continue;
            }

            if file_type.is_file() && is_supported_media_file(&path) {
                if output.len() == MAX_SCANNED_MEDIA_FILES {
                    bail!("Scan exceeds the {MAX_SCANNED_MEDIA_FILES} media-file limit");
                }
                output.push(path);
            }
        }
    }

    Ok(())
}

fn is_supported_media_file(path: &Path) -> bool {
    let Some(extension) = path.extension().and_then(|ext| ext.to_str()) else {
        return false;
    };

    let extension_lower = extension.to_ascii_lowercase();
    SUPPORTED_EXTENSIONS.contains(&extension_lower.as_str())
}

fn parse_schedule_day(input: &str) -> Result<Date> {
    if input.eq_ignore_ascii_case("today") {
        return Ok(local_now().date());
    }

    Date::parse(
        input,
        time::macros::format_description!("[year]-[month]-[day]"),
    )
    .with_context(|| format!("Invalid day {input}. Use `today` or a local date like 2026-05-10"))
}

#[derive(Clone, Copy)]
struct ScheduleFilter {
    from: OffsetDateTime,
    to: OffsetDateTime,
}

impl ScheduleFilter {
    fn matches(self, at: OffsetDateTime) -> bool {
        self.from <= at && at <= self.to
    }

    fn description(self) -> String {
        if self.from == self.to {
            format_rfc3339(self.from)
        } else {
            format!("{} to {}", format_rfc3339(self.from), format_rfc3339(self.to))
        }
    }
}

fn parse_date_boundary(input: &str, end_of_day: bool) -> Result<Option<OffsetDateTime>> {
    let Ok(date) = Date::parse(
        input,
        time::macros::format_description!("[year]-[month]-[day]"),
    ) else {
        return Ok(None);
    };
    let time = if end_of_day {
        Time::from_hms_nano(23, 59, 59, 999_999_999)
            .context("Invalid end-of-day time")?
    } else {
        Time::MIDNIGHT
    };
    Ok(Some(resolve_local_datetime(
        date.with_time(time),
        input,
    )?))
}

fn parse_schedule_filter(
    day: Option<&str>,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<Option<ScheduleFilter>> {
    if day.is_some() && (from.is_some() || to.is_some()) {
        bail!("Use either `--day` or `--from`/`--to`, not both");
    }

    if let Some(day) = day {
        let day = parse_schedule_day(day)?;
        let from = resolve_local_datetime(day.with_time(Time::MIDNIGHT), &day.to_string())?;
        let to = resolve_local_datetime(
            day.with_time(Time::from_hms_nano(23, 59, 59, 999_999_999)?),
            &day.to_string(),
        )?;
        return Ok(Some(ScheduleFilter { from, to }));
    }

    match (from, to) {
        (None, None) => Ok(None),
        (Some(from), Some(to)) => {
            let from_value = match parse_date_boundary(from, false)? {
                Some(value) => value,
                None => parse_local_datetime(from)?,
            };
            let to_value = match parse_date_boundary(to, true)? {
                Some(value) => value,
                None => parse_local_datetime(to)?,
            };
            if from_value > to_value {
                bail!(
                    "Invalid range: --from {} is after --to {}",
                    format_rfc3339(from_value),
                    format_rfc3339(to_value)
                );
            }
            Ok(Some(ScheduleFilter {
                from: from_value,
                to: to_value,
            }))
        }
        (Some(_), None) => bail!("Missing --to for schedule range"),
        (None, Some(_)) => bail!("Missing --from for schedule range"),
    }
}

struct TimestampRange {
    from: OffsetDateTime,
    to: OffsetDateTime,
    from_ms: i64,
    to_ms: i64,
}

fn parse_half_open_range(from: &str, to: &str) -> Result<TimestampRange> {
    let from = parse_local_datetime(from)
        .with_context(|| format!("Invalid range start timestamp {from}"))?;
    let to = parse_local_datetime(to)
        .with_context(|| format!("Invalid range end timestamp {to}"))?;
    let from_ms = timestamp_millis(from);
    let to_ms = timestamp_millis(to);
    if from_ms >= to_ms {
        bail!(
            "Invalid range: start {} must be before end {}",
            format_rfc3339(from),
            format_rfc3339(to)
        );
    }
    Ok(TimestampRange {
        from,
        to,
        from_ms,
        to_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process;

    fn test_db_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "radio-fm-schedule-{name}-{}-{}.sqlite",
            process::id(),
            local_now().unix_timestamp_nanos()
        ))
    }

    #[test]
    fn migrates_legacy_entries_to_kinds_and_millisecond_fades() {
        let path = test_db_path("migration");
        {
            let conn = Connection::open(&path).expect("open legacy db");
            conn.execute_batch(
                "CREATE TABLE schedule_entries (
                    id INTEGER PRIMARY KEY,
                    file TEXT NOT NULL,
                    at_unix_ms INTEGER NOT NULL,
                    at_rfc3339 TEXT NOT NULL,
                    fade_in_secs INTEGER NOT NULL,
                    fade_out_secs INTEGER NOT NULL,
                    volume REAL NOT NULL DEFAULT 1.0,
                    mute INTEGER NOT NULL DEFAULT 0,
                    planner_key TEXT
                );
                INSERT INTO schedule_entries
                    (file, at_unix_ms, at_rfc3339, fade_in_secs, fade_out_secs, planner_key)
                VALUES
                    ('/tmp/song.mp3', 1000, '1970-01-01T00:00:01Z', 5, 5, 'slot:1'),
                    ('https://example.invalid/stream.mp3', 2000, '1970-01-01T00:00:02Z', 2, 3, NULL);",
            )
            .expect("create legacy schema");
        }

        let db = load_schedule(&path).expect("load migrated schedule");
        assert_eq!(db.entries.len(), 2);
        assert_eq!(db.entries[0].kind, EntryKind::File);
        assert!(!db.entries[0].hard);
        assert!(!db.entries[0].overlay);
        assert_eq!(db.entries[0].fade_in_ms, 5000);
        assert_eq!(db.entries[0].fade_out_ms, 5000);
        assert_eq!(db.entries[1].kind, EntryKind::Stream);
        assert!(db.entries[1].hard);
        assert_eq!(db.entries[1].fade_in_ms, 2000);
        assert_eq!(db.entries[1].fade_out_ms, 3000);

        std::fs::remove_file(path).expect("remove test db");
    }

    #[test]
    fn timeline_import_replace_and_clear_are_atomic() {
        let directory = std::env::temp_dir().join(format!(
            "radio-fm-timeline-test-{}-{}",
            process::id(),
            local_now().unix_timestamp_nanos()
        ));
        fs::create_dir_all(&directory).expect("create test dir");
        let media = directory.join("song.mp3");
        fs::write(&media, b"placeholder").expect("create media file");
        let timeline = directory.join("timeline.json");
        fs::write(
            &timeline,
            format!(
                r#"{{
                    "entries": [
                        {{"at": "2026-12-20T10:00:00+01:00", "source": "{}", "kind": "file", "fade_in_ms": 300, "fade_out_ms": 500}},
                        {{"at": "2026-12-20T10:04:00+01:00", "source": "https://example.invalid/live.ogg", "kind": "stream", "fade_out_ms": 1000}}
                    ]
                }}"#,
                media.display()
            ),
        )
        .expect("write timeline");
        let db = directory.join("schedule.sqlite");

        run_schedule_import(&db, &timeline).expect("import timeline");
        let first = load_schedule(&db).expect("list imported");
        assert_eq!(first.entries.len(), 2);
        assert_eq!(first.entries[0].fade_in_ms, 300);
        assert!(!first.entries[0].hard);
        assert_eq!(first.entries[1].kind, EntryKind::Stream);
        assert!(first.entries[1].hard);

        run_schedule_replace(
            &db,
            "2026-12-20T10:00:00+01:00",
            "2026-12-20T11:00:00+01:00",
            &timeline,
            true,
        )
        .expect("dry-run replace");
        assert_eq!(load_schedule(&db).expect("list after dry run").entries.len(), 2);

        run_schedule_clear(
            &db,
            "2026-12-20T10:00:00+01:00",
            "2026-12-20T11:00:00+01:00",
        )
        .expect("clear range");
        assert!(load_schedule(&db).expect("list after clear").entries.is_empty());

        fs::remove_dir_all(directory).expect("remove test dir");
    }
    #[test]
    fn timeline_replace_rolls_back_on_duplicate_key_and_out_of_range_entries() {
        let directory = std::env::temp_dir().join(format!(
            "radio-fm-timeline-rollback-test-{}-{}",
            process::id(),
            local_now().unix_timestamp_nanos()
        ));
        fs::create_dir_all(&directory).expect("create test dir");
        let media = directory.join("song.mp3");
        fs::write(&media, b"placeholder").expect("create media file");
        let original = directory.join("original.json");
        fs::write(
            &original,
            format!(
                r#"[{{"at": "2026-12-20T10:00:00+01:00", "source": "{}", "fade_in_ms": 111}}]"#,
                media.display()
            ),
        )
        .expect("write original timeline");
        let duplicate = directory.join("duplicate.json");
        fs::write(
            &duplicate,
            format!(
                r#"[
                    {{"at": "2026-12-20T10:10:00+01:00", "source": "{}", "key": "same"}},
                    {{"at": "2026-12-20T10:20:00+01:00", "source": "{}", "key": "same"}}
                ]"#,
                media.display(),
                media.display()
            ),
        )
        .expect("write duplicate-key timeline");
        let outside = directory.join("outside.json");
        fs::write(
            &outside,
            format!(
                r#"[{{"at": "2026-12-21T10:00:00+01:00", "source": "{}"}}]"#,
                media.display()
            ),
        )
        .expect("write out-of-range timeline");
        let db = directory.join("schedule.sqlite");
        run_schedule_import(&db, &original).expect("import original");

        assert!(
            run_schedule_replace(
                &db,
                "2026-12-20T10:00:00+01:00",
                "2026-12-20T11:00:00+01:00",
                &duplicate,
                false,
            )
            .is_err()
        );
        let after_duplicate = load_schedule(&db).expect("load after duplicate failure");
        assert_eq!(after_duplicate.entries.len(), 1);
        assert_eq!(after_duplicate.entries[0].fade_in_ms, 111);

        assert!(
            run_schedule_replace(
                &db,
                "2026-12-20T10:00:00+01:00",
                "2026-12-20T11:00:00+01:00",
                &outside,
                false,
            )
            .is_err()
        );
        assert_eq!(load_schedule(&db).expect("load after range error").entries.len(), 1);

        fs::remove_dir_all(directory).expect("remove test dir");
    }

    #[test]
    fn overlay_entries_are_claimed_separately_from_the_main_timeline() {
        let directory = std::env::temp_dir().join(format!(
            "radio-fm-overlay-test-{}-{}",
            process::id(),
            local_now().unix_timestamp_nanos()
        ));
        fs::create_dir_all(&directory).expect("create test dir");
        let main_media = directory.join("song.mp3");
        let overlay_media = directory.join("pips.ogg");
        fs::write(&main_media, b"placeholder").expect("create main media");
        fs::write(&overlay_media, b"placeholder").expect("create overlay media");
        let timeline = directory.join("timeline.json");
        fs::write(
            &timeline,
            format!(
                r#"{{
                    "entries": [
                        {{"at": "2026-12-20T09:50:00+01:00", "source": "{}", "overlay": true}},
                        {{"at": "2026-12-20T10:00:00+01:00", "source": "{}"}},
                        {{"at": "2026-12-20T10:00:00+01:00", "source": "{}", "overlay": true, "key": "pips-10"}}
                    ]
                }}"#,
                overlay_media.display(),
                main_media.display(),
                overlay_media.display()
            ),
        )
        .expect("write overlay timeline");
        let db = directory.join("schedule.sqlite");
        run_schedule_import(&db, &timeline).expect("import overlay timeline");

        let main_entry = load_next_schedule_entry(&db)
            .expect("load main timeline")
            .expect("main entry exists");
        assert_eq!(main_entry.kind, EntryKind::File);
        assert!(!main_entry.overlay);
        assert!(main_entry.source.ends_with("song.mp3"));

        let now_ms = timestamp_millis(
            parse_local_datetime("2026-12-20T10:00:00+01:00").expect("parse test timestamp"),
        );
        let (due, skipped_stale) = take_due_overlay_entries(&db, now_ms, 5_000)
            .expect("claim due overlays");
        assert_eq!(due.len(), 1);
        assert!(due[0].overlay);
        assert_eq!(due[0].entry_key.as_deref(), Some("pips-10"));
        assert_eq!(skipped_stale, 1);

        let (again, skipped_again) = take_due_overlay_entries(&db, now_ms, 5_000)
            .expect("claim overlays again");
        assert!(again.is_empty());
        assert_eq!(skipped_again, 0);
        let remaining = load_schedule(&db).expect("load remaining timeline");
        assert_eq!(remaining.entries.len(), 1);
        assert!(!remaining.entries[0].overlay);

        fs::remove_dir_all(directory).expect("remove test dir");
    }

    #[test]
    fn rejects_stream_and_xspf_overlays() {
        let directory = std::env::temp_dir().join(format!(
            "radio-fm-overlay-validation-test-{}-{}",
            process::id(),
            local_now().unix_timestamp_nanos()
        ));
        fs::create_dir_all(&directory).expect("create test dir");
        let stream_timeline = directory.join("stream-overlay.json");
        fs::write(
            &stream_timeline,
            r#"{"entries":[{"at":"2026-12-20T10:00:00+01:00","source":"https://example.invalid/live.ogg","overlay":true}]}"#,
        )
        .expect("write stream overlay timeline");
        let error = load_timeline_entries(&stream_timeline).expect_err("stream overlay rejected");
        assert!(format!("{error:#}").contains("kind file"));

        let xspf = directory.join("playlist.xspf");
        fs::write(
            &xspf,
            r#"<?xml version="1.0"?><playlist version="1"><trackList><track><location>https://example.invalid/live.ogg</location></track></trackList></playlist>"#,
        )
        .expect("write xspf");
        let xspf_timeline = directory.join("xspf-overlay.json");
        fs::write(
            &xspf_timeline,
            format!(
                r#"{{"entries":[{{"at":"2026-12-20T10:00:00+01:00","source":"{}","overlay":true}}]}}"#,
                xspf.display()
            ),
        )
        .expect("write xspf overlap timeline");
        let error = load_timeline_entries(&xspf_timeline).expect_err("xspf overlay rejected");
        assert!(format!("{error:#}").contains("XSPF"));

        fs::remove_dir_all(directory).expect("remove test dir");
    }

}
