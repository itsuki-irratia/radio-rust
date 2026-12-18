use anyhow::{Context, Result, bail};
use chrono::{Datelike, NaiveDate, Weekday};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

pub const KNOWN_SOURCES: &[&str] = &["main", "musiketan"];

pub type FolderGroups = BTreeMap<String, Vec<String>>;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum PlannerDay {
    Mon,
    Tue,
    Wed,
    Thu,
    Fri,
    Sat,
    Sun,
}

impl PlannerDay {
    pub fn weekday(self) -> Weekday {
        match self {
            Self::Mon => Weekday::Mon,
            Self::Tue => Weekday::Tue,
            Self::Wed => Weekday::Wed,
            Self::Thu => Weekday::Thu,
            Self::Fri => Weekday::Fri,
            Self::Sat => Weekday::Sat,
            Self::Sun => Weekday::Sun,
        }
    }

    fn all() -> Vec<Self> {
        vec![
            Self::Mon,
            Self::Tue,
            Self::Wed,
            Self::Thu,
            Self::Fri,
            Self::Sat,
            Self::Sun,
        ]
    }
}

fn all_days() -> Vec<PlannerDay> {
    PlannerDay::all()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlannerPlan {
    #[serde(default = "default_folder_groups")]
    pub folder_groups: FolderGroups,
    #[serde(default = "default_slots")]
    pub slots: Vec<PlannerSlot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language_group: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub date_overrides: Vec<PlannerDateOverride>,
    /// Keep each selected track complete: tracks may cross slot/segment boundaries
    /// and the next selection starts only when the current track ends. Fades are
    /// then reserved for forced schedule cuts (external stream/program boundaries).
    #[serde(default = "default_keep_full_tracks")]
    pub keep_full_tracks: bool,
}

fn default_keep_full_tracks() -> bool {
    true
}

impl Default for PlannerPlan {
    fn default() -> Self {
        Self {
            folder_groups: default_folder_groups(),
            slots: default_slots(),
            language_group: default_language_group(),
            date_overrides: default_date_overrides(),
            keep_full_tracks: default_keep_full_tracks(),
        }
    }
}

impl PlannerPlan {
    pub fn date_override_for(&self, date: NaiveDate) -> Result<Option<&PlannerDateOverride>> {
        for entry in &self.date_overrides {
            if entry.contains(date)? {
                return Ok(Some(entry));
            }
        }
        Ok(None)
    }

    pub fn slots_on_date(&self, date: NaiveDate) -> Result<(&[PlannerSlot], bool)> {
        if let Some(entry) = self.date_override_for(date)? {
            Ok((&entry.slots, entry.ignore_repeat_days))
        } else {
            Ok((&self.slots, false))
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlannerDateOverride {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub ignore_repeat_days: bool,
    pub slots: Vec<PlannerSlot>,
}

impl PlannerDateOverride {
    pub fn contains(&self, date: NaiveDate) -> Result<bool> {
        let from = parse_override_date(&self.from, "from")?;
        let to = parse_override_date(&self.to, "to")?;
        Ok(date >= from && date <= to)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlannerSlot {
    pub id: String,
    pub name: String,
    pub start: String,
    pub end: String,
    #[serde(default = "all_days")]
    pub days: Vec<PlannerDay>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub without_source: Option<String>,
    pub segments: Vec<PlannerSegment>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlannerSegment {
    #[serde(default = "default_share")]
    pub share: f64,
    #[serde(default = "default_source")]
    pub source: String,
    pub selection: PlannerSelection,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PlannerSelection {
    Balanced {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        groups: Vec<String>,
        #[serde(default)]
        all_folders: bool,
    },
    PriorityMix {
        priority: Vec<String>,
        other: Vec<String>,
        #[serde(default = "default_priority_count")]
        priority_count: usize,
        #[serde(default = "default_cycle_length")]
        cycle_length: usize,
    },
    Ratio {
        primary: Vec<String>,
        #[serde(default = "default_primary_ratio")]
        primary_ratio: f64,
        secondary: Vec<String>,
    },
}

fn default_share() -> f64 {
    1.0
}

fn default_source() -> String {
    "main".to_string()
}

fn default_priority_count() -> usize {
    3
}

fn default_cycle_length() -> usize {
    4
}

fn default_primary_ratio() -> f64 {
    0.4
}

fn default_date_overrides() -> Vec<PlannerDateOverride> {
    vec![PlannerDateOverride {
        from: "2026-12-24".to_string(),
        to: "2027-01-06".to_string(),
        ignore_repeat_days: true,
        slots: vec![slot(
            "gabonak-24h",
            "Especial Gabonak",
            "00:00",
            "24:00",
            PlannerDay::all(),
            None,
            None,
            vec![main_segment(balanced_groups(&["gabonak"]))],
        )],
    }]
}

fn default_language_group() -> Option<String> {
    Some("euskera".to_string())
}

fn group_names(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

fn default_folder_groups() -> FolderGroups {
    let mut groups = BTreeMap::new();
    groups.insert(
        "group1".to_string(),
        group_names(&[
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
        ]),
    );
    groups.insert(
        "group1_priority".to_string(),
        group_names(&["BANDAS SONORAS", "MUSICA CLASICA", "JAZZ"]),
    );
    groups.insert(
        "group1_other".to_string(),
        group_names(&[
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
        ]),
    );
    groups.insert(
        "group2".to_string(),
        group_names(&[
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
        ]),
    );
    groups.insert(
        "group2_other".to_string(),
        group_names(&[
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
        ]),
    );
    groups.insert("euskera".to_string(), group_names(&["EUSKAL MUSIKA"]));
    groups.insert("gabonak".to_string(), group_names(&["GABONAK"]));
    groups.insert(
        "group3".to_string(),
        group_names(&[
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
        ]),
    );
    groups.insert(
        "sobremesa".to_string(),
        group_names(&["SIESTODROMUE", "TRANKI", "TERCERA EDAD"]),
    );
    groups
}

#[allow(clippy::too_many_arguments)]
fn slot(
    id: &str,
    name: &str,
    start: &str,
    end: &str,
    days: Vec<PlannerDay>,
    requires_source: Option<&str>,
    without_source: Option<&str>,
    segments: Vec<PlannerSegment>,
) -> PlannerSlot {
    PlannerSlot {
        id: id.to_string(),
        name: name.to_string(),
        start: start.to_string(),
        end: end.to_string(),
        days,
        requires_source: requires_source.map(str::to_string),
        without_source: without_source.map(str::to_string),
        segments,
    }
}

fn main_segment(selection: PlannerSelection) -> PlannerSegment {
    PlannerSegment {
        share: 1.0,
        source: "main".to_string(),
        selection,
    }
}

fn balanced_groups(groups: &[&str]) -> PlannerSelection {
    PlannerSelection::Balanced {
        groups: group_names(groups),
        all_folders: false,
    }
}

fn default_slots() -> Vec<PlannerSlot> {
    let all_days = PlannerDay::all();
    let monday_to_thursday = vec![
        PlannerDay::Mon,
        PlannerDay::Tue,
        PlannerDay::Wed,
        PlannerDay::Thu,
    ];
    let friday_to_sunday = vec![PlannerDay::Fri, PlannerDay::Sat, PlannerDay::Sun];
    let every_day = all_days;
    vec![
        slot(
            "00-01-grupo01-calma",
            "Grupo 01 · Noche tranquila",
            "00:00",
            "01:00",
            every_day.clone(),
            None,
            None,
            vec![main_segment(balanced_groups(&["group1"]))],
        ),
        slot(
            "01-07-grupo01-prioridad",
            "Grupo 01 · Prioridad bandas sonoras, clásica y jazz",
            "01:00",
            "07:00",
            every_day.clone(),
            None,
            None,
            vec![main_segment(PlannerSelection::PriorityMix {
                priority: group_names(&["group1_priority"]),
                other: group_names(&["group1_other"]),
                priority_count: 3,
                cycle_length: 4,
            })],
        ),
        slot(
            "07-13-grupo02-ratio",
            "Grupo 02 · Tardes alegres (40 % euskera)",
            "07:00",
            "13:00",
            every_day.clone(),
            None,
            None,
            vec![main_segment(PlannerSelection::Ratio {
                primary: group_names(&["euskera"]),
                primary_ratio: 0.4,
                secondary: group_names(&["group2_other"]),
            })],
        ),
        slot(
            "13-15-grupo02",
            "Grupo 02 · Tardes alegres",
            "13:00",
            "15:07",
            friday_to_sunday.clone(),
            None,
            None,
            vec![main_segment(balanced_groups(&["group2"]))],
        ),
        slot(
            "15-17-sobremesa",
            "Sobremesa",
            "15:07",
            "17:07",
            friday_to_sunday.clone(),
            None,
            None,
            vec![main_segment(balanced_groups(&["sobremesa"]))],
        ),
        slot(
            "15-17-sobremesa-weekday",
            "Sobremesa",
            "15:07",
            "17:07",
            monday_to_thursday.clone(),
            None,
            Some("musiketan"),
            vec![main_segment(balanced_groups(&["sobremesa"]))],
        ),
        slot(
            "15-17-sobremesa-musiketan",
            "Sobremesa",
            "15:07",
            "17:00",
            monday_to_thursday.clone(),
            Some("musiketan"),
            None,
            vec![main_segment(balanced_groups(&["sobremesa"]))],
        ),
        slot(
            "17-20-musiketan",
            "Musiketan · 80 %",
            "17:00",
            "20:00",
            monday_to_thursday.clone(),
            Some("musiketan"),
            None,
            vec![
                PlannerSegment {
                    share: 0.8,
                    source: "musiketan".to_string(),
                    selection: PlannerSelection::Balanced {
                        groups: Vec::new(),
                        all_folders: true,
                    },
                },
                PlannerSegment {
                    share: 0.2,
                    source: "main".to_string(),
                    selection: balanced_groups(&["group3"]),
                },
            ],
        ),
        slot(
            "17-22-grupo03",
            "Grupo 03 · Noche con caña",
            "17:07",
            "22:00",
            friday_to_sunday.clone(),
            None,
            None,
            vec![main_segment(balanced_groups(&["group3"]))],
        ),
        slot(
            "17-22-grupo03-weekday",
            "Grupo 03 · Noche con caña",
            "17:07",
            "22:00",
            monday_to_thursday.clone(),
            None,
            Some("musiketan"),
            vec![main_segment(balanced_groups(&["group3"]))],
        ),
        slot(
            "20-22-grupo03",
            "Grupo 03 · Noche con caña",
            "20:00",
            "22:00",
            monday_to_thursday,
            Some("musiketan"),
            None,
            vec![main_segment(balanced_groups(&["group3"]))],
        ),
        slot(
            "22-24-grupo01-calma",
            "Grupo 01 · Noche tranquila",
            "22:00",
            "24:00",
            every_day,
            None,
            None,
            vec![main_segment(balanced_groups(&["group1"]))],
        ),
    ]
}

pub fn parse_planner_timezone(raw: &str) -> Result<Tz> {
    raw.parse::<Tz>().with_context(|| {
        format!("Invalid planner timezone {raw}. Use an IANA timezone name such as Europe/Madrid")
    })
}

fn parse_override_date(raw: &str, field: &str) -> Result<NaiveDate> {
    NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .with_context(|| format!("Invalid planner date override {field} {raw}. Use YYYY-MM-DD"))
}

pub fn parse_slot_time_minutes(raw: &str, allow_24: bool) -> Result<u32> {
    let bytes = raw.as_bytes();
    if bytes.len() != 5 || bytes[2] != b':' {
        bail!("Invalid planner time {raw}. Use HH:MM");
    }
    if !bytes[0].is_ascii_digit()
        || !bytes[1].is_ascii_digit()
        || !bytes[3].is_ascii_digit()
        || !bytes[4].is_ascii_digit()
    {
        bail!("Invalid planner time {raw}. Use HH:MM");
    }
    let hours: u32 = raw[..2].parse().context("Invalid planner hour")?;
    let minutes: u32 = raw[3..].parse().context("Invalid planner minute")?;
    if minutes > 59 {
        bail!("Invalid planner time {raw}: minutes must be 00-59");
    }
    if hours == 24 {
        if !allow_24 || minutes != 0 {
            bail!("Invalid planner time {raw}: 24:00 is only allowed as an end time");
        }
        return Ok(24 * 60);
    }
    if hours > 23 {
        bail!("Invalid planner time {raw}: hours must be 00-23");
    }
    Ok(hours * 60 + minutes)
}

impl PlannerSlot {
    pub fn start_minutes(&self) -> Result<u32> {
        parse_slot_time_minutes(&self.start, false)
    }

    pub fn end_minutes(&self) -> Result<u32> {
        parse_slot_time_minutes(&self.end, true)
    }

    pub fn applies_to_day(&self, date: NaiveDate) -> bool {
        let weekday = date.weekday();
        self.days.iter().any(|day| day.weekday() == weekday)
    }

    pub fn applies_to(&self, date: NaiveDate, source_active: impl Fn(&str) -> bool) -> bool {
        if !self.applies_to_day(date) {
            return false;
        }
        if let Some(source) = self.requires_source.as_deref()
            && !source_active(source)
        {
            return false;
        }
        if let Some(source) = self.without_source.as_deref()
            && source_active(source)
        {
            return false;
        }
        true
    }
}

pub fn validate_planner_plan(plan: &PlannerPlan) -> Result<()> {
    if plan.folder_groups.is_empty() {
        bail!("Planner plan must define at least one folder group");
    }
    for (group_name, folders) in &plan.folder_groups {
        if group_name.trim().is_empty() {
            bail!("Planner folder group names cannot be empty");
        }
        if folders.is_empty() {
            bail!("Planner folder group {group_name} cannot be empty");
        }
        let mut seen = HashSet::new();
        for folder in folders {
            if folder.trim().is_empty() {
                bail!("Planner folder group {group_name} contains an empty folder name");
            }
            if !seen.insert(folder.as_str()) {
                bail!("Planner folder group {group_name} repeats folder {folder}");
            }
        }
    }
    if let Some(group) = plan.language_group.as_deref()
        && !plan.folder_groups.contains_key(group)
    {
        bail!("Planner language_group {group} is not defined in folder_groups");
    }
    if plan.slots.is_empty() {
        bail!("Planner plan must define at least one slot");
    }

    let mut ids = HashSet::new();
    validate_plan_slots(plan, &plan.slots, &mut ids)?;
    validate_slot_overlaps(&plan.slots, "default grid")?;

    let mut ranges = Vec::new();
    for date_override in &plan.date_overrides {
        let from = parse_override_date(&date_override.from, "from")?;
        let to = parse_override_date(&date_override.to, "to")?;
        if from > to {
            bail!(
                "Planner date override starts after it ends ({}..{})",
                date_override.from,
                date_override.to
            );
        }
        for (previous_from, previous_to, previous_from_text, previous_to_text) in &ranges {
            if from <= *previous_to && *previous_from <= to {
                bail!(
                    "Planner date overrides {previous_from_text}..{previous_to_text} and {}..{} overlap",
                    date_override.from,
                    date_override.to
                );
            }
        }
        ranges.push((
            from,
            to,
            date_override.from.as_str(),
            date_override.to.as_str(),
        ));
        if date_override.slots.is_empty() {
            bail!(
                "Planner date override {}..{} must define at least one slot",
                date_override.from,
                date_override.to
            );
        }
        validate_plan_slots(plan, &date_override.slots, &mut ids)?;
        validate_slot_overlaps(
            &date_override.slots,
            &format!("date override {}..{}", date_override.from, date_override.to),
        )?;
    }
    Ok(())
}

fn validate_plan_slots(
    plan: &PlannerPlan,
    slots: &[PlannerSlot],
    ids: &mut HashSet<String>,
) -> Result<()> {
    for slot in slots {
        if slot.id.trim().is_empty() {
            bail!("Planner slot IDs cannot be empty");
        }
        if !ids.insert(slot.id.clone()) {
            bail!("Planner slot ID {} is duplicated", slot.id);
        }
        if slot.name.trim().is_empty() {
            bail!("Planner slot {} has an empty name", slot.id);
        }
        let start = parse_slot_time_minutes(&slot.start, false)
            .with_context(|| format!("Invalid start time in planner slot {}", slot.id))?;
        let end = parse_slot_time_minutes(&slot.end, true)
            .with_context(|| format!("Invalid end time in planner slot {}", slot.id))?;
        if start >= end {
            bail!(
                "Planner slot {} must end after it starts ({}–{})",
                slot.id,
                slot.start,
                slot.end
            );
        }
        if slot.days.is_empty() {
            bail!("Planner slot {} must specify at least one day", slot.id);
        }
        let mut seen_days = HashSet::new();
        for day in &slot.days {
            if !seen_days.insert(*day) {
                bail!("Planner slot {} repeats a weekday", slot.id);
            }
        }
        validate_source_condition(
            slot.id.as_str(),
            "requires_source",
            slot.requires_source.as_deref(),
        )?;
        validate_source_condition(
            slot.id.as_str(),
            "without_source",
            slot.without_source.as_deref(),
        )?;
        if slot.requires_source.is_some() && slot.requires_source == slot.without_source {
            bail!(
                "Planner slot {} cannot require and exclude the same source",
                slot.id
            );
        }
        if slot.segments.is_empty() {
            bail!("Planner slot {} must define at least one segment", slot.id);
        }
        let mut total_share = 0.0;
        for segment in &slot.segments {
            if !segment.share.is_finite() || segment.share <= 0.0 || segment.share > 1.0 {
                bail!(
                    "Planner slot {} segment share {} must be between 0 and 1",
                    slot.id,
                    segment.share
                );
            }
            total_share += segment.share;
            if !KNOWN_SOURCES.contains(&segment.source.as_str()) {
                bail!(
                    "Planner slot {} references unknown source {}",
                    slot.id,
                    segment.source
                );
            }
            validate_selection(plan, &slot.id, &segment.selection)?;
        }
        if (total_share - 1.0).abs() > 1e-6 {
            bail!(
                "Planner slot {} segment shares must total 1.0, got {total_share}",
                slot.id
            );
        }
    }
    Ok(())
}

fn validate_source_condition(slot_id: &str, field: &str, source: Option<&str>) -> Result<()> {
    if let Some(source) = source
        && !KNOWN_SOURCES.contains(&source)
    {
        bail!("Planner slot {slot_id} {field} references unknown source {source}");
    }
    Ok(())
}

fn validate_selection(
    plan: &PlannerPlan,
    slot_id: &str,
    selection: &PlannerSelection,
) -> Result<()> {
    let check_groups = |groups: &[String], label: &str| -> Result<()> {
        if groups.is_empty() {
            bail!("Planner slot {slot_id} {label} must reference at least one folder group");
        }
        for group in groups {
            if !plan.folder_groups.contains_key(group) {
                bail!("Planner slot {slot_id} {label} references unknown folder group {group}");
            }
        }
        Ok(())
    };
    match selection {
        PlannerSelection::Balanced {
            groups,
            all_folders,
        } => {
            if *all_folders && !groups.is_empty() {
                bail!(
                    "Planner slot {slot_id} balanced selection cannot set both groups and all_folders"
                );
            }
            if !*all_folders {
                check_groups(groups, "balanced selection")?;
            }
        }
        PlannerSelection::PriorityMix {
            priority,
            other,
            priority_count,
            cycle_length,
        } => {
            check_groups(priority, "priority_mix priority")?;
            check_groups(other, "priority_mix other")?;
            if *cycle_length == 0 || *cycle_length > 100 {
                bail!("Planner slot {slot_id} cycle_length must be between 1 and 100");
            }
            if *priority_count == 0 || *priority_count > *cycle_length {
                bail!("Planner slot {slot_id} priority_count must be between 1 and cycle_length");
            }
        }
        PlannerSelection::Ratio {
            primary,
            primary_ratio,
            secondary,
        } => {
            check_groups(primary, "ratio primary")?;
            check_groups(secondary, "ratio secondary")?;
            if !primary_ratio.is_finite() || *primary_ratio <= 0.0 || *primary_ratio >= 1.0 {
                bail!("Planner slot {slot_id} primary_ratio must be between 0 and 1");
            }
        }
    }
    Ok(())
}

fn validate_slot_overlaps(slots: &[PlannerSlot], label: &str) -> Result<()> {
    for weekday in PlannerDay::all() {
        for musiketan_active in [false, true] {
            let source_active = |source: &str| match source {
                "main" => true,
                "musiketan" => musiketan_active,
                _ => false,
            };
            let date = date_for_weekday(weekday);
            let mut intervals = Vec::new();
            for slot in slots {
                if slot.applies_to(date, source_active) {
                    intervals.push((slot.start_minutes()?, slot.end_minutes()?, slot.id.as_str()));
                }
            }
            intervals.sort_by_key(|(start, end, _)| (*start, *end));
            for pair in intervals.windows(2) {
                let (_, previous_end, previous_id) = pair[0];
                let (next_start, _, next_id) = pair[1];
                if next_start < previous_end {
                    bail!(
                        "Planner {label} slots {previous_id} and {next_id} overlap on {:?}",
                        weekday
                    );
                }
            }
        }
    }
    Ok(())
}

fn date_for_weekday(day: PlannerDay) -> NaiveDate {
    // 2026-12-07 is a Monday.
    let offset = match day {
        PlannerDay::Mon => 0,
        PlannerDay::Tue => 1,
        PlannerDay::Wed => 2,
        PlannerDay::Thu => 3,
        PlannerDay::Fri => 4,
        PlannerDay::Sat => 5,
        PlannerDay::Sun => 6,
    };
    NaiveDate::from_ymd_opt(2026, 12, 7 + offset).expect("valid planner validation date")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_plan_is_valid() {
        validate_planner_plan(&PlannerPlan::default()).expect("default planner plan is valid");
    }

    #[test]
    fn default_plan_round_trips_through_json() {
        let plan = PlannerPlan::default();
        let raw = serde_json::to_string(&plan).expect("serialize plan");
        let decoded: PlannerPlan = serde_json::from_str(&raw).expect("deserialize plan");
        assert_eq!(decoded, plan);
    }

    #[test]
    fn rejects_overlapping_slots() {
        let mut plan = PlannerPlan::default();
        plan.slots[1].start = "00:30".to_string();
        let error = validate_planner_plan(&plan).expect_err("overlap rejected");
        assert!(format!("{error:#}").contains("overlap"));
    }

    #[test]
    fn rejects_unknown_group_and_bad_ratios() {
        let mut plan = PlannerPlan::default();
        plan.slots[0].segments[0].selection = PlannerSelection::Balanced {
            groups: vec!["missing".to_string()],
            all_folders: false,
        };
        assert!(validate_planner_plan(&plan).is_err());

        let mut plan = PlannerPlan::default();
        plan.slots[2].segments[0].selection = PlannerSelection::Ratio {
            primary: vec!["euskera".to_string()],
            primary_ratio: 1.5,
            secondary: vec!["group2_other".to_string()],
        };
        assert!(validate_planner_plan(&plan).is_err());
    }

    #[test]
    fn rejects_invalid_segment_shares_and_times() {
        let mut plan = PlannerPlan::default();
        plan.slots[0].segments[0].share = 0.5;
        assert!(validate_planner_plan(&plan).is_err());

        let mut plan = PlannerPlan::default();
        plan.slots[0].start = "24:00".to_string();
        assert!(validate_planner_plan(&plan).is_err());
    }

    #[test]
    fn validates_and_parses_planner_timezones() {
        let timezone = parse_planner_timezone("Europe/Madrid").expect("valid timezone");
        assert_eq!(timezone.name(), "Europe/Madrid");
        assert!(parse_planner_timezone("Mars/Olympus_Mons").is_err());
    }

    #[test]
    fn rejects_overlapping_date_overrides() {
        let mut plan = PlannerPlan::default();
        plan.date_overrides.push(PlannerDateOverride {
            from: "2027-01-06".to_string(),
            to: "2027-01-10".to_string(),
            ignore_repeat_days: false,
            slots: vec![PlannerSlot {
                id: "other-override".to_string(),
                name: "Other override".to_string(),
                start: "00:00".to_string(),
                end: "24:00".to_string(),
                days: PlannerDay::all(),
                requires_source: None,
                without_source: None,
                segments: vec![main_segment(balanced_groups(&["gabonak"]))],
            }],
        });
        let error = validate_planner_plan(&plan).expect_err("overlapping overrides rejected");
        assert!(format!("{error:#}").contains("overlap"));
    }

    #[test]
    fn accepts_source_dependent_slots_without_false_overlap() {
        let mut plan = PlannerPlan::default();
        let slots = validate_planner_plan(&plan);
        assert!(slots.is_ok());

        plan.slots.push(PlannerSlot {
            id: "extra-friday".to_string(),
            name: "Extra".to_string(),
            start: "18:00".to_string(),
            end: "19:00".to_string(),
            days: vec![PlannerDay::Fri],
            requires_source: None,
            without_source: Some("musiketan".to_string()),
            segments: vec![main_segment(balanced_groups(&["group3"]))],
        });
        let error = validate_planner_plan(&plan).expect_err("overlap on Friday rejected");
        assert!(format!("{error:#}").contains("overlap"));
    }
}
