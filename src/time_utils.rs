use anyhow::{Result, bail};
use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, PlainDateTime, Time, UtcOffset};

const SECONDS_PER_DAY: i64 = 24 * 60 * 60;

pub fn local_now() -> OffsetDateTime {
    OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc())
}

pub fn utc_now_rfc3339() -> String {
    format_rfc3339(OffsetDateTime::now_utc())
}

pub fn to_local(at: OffsetDateTime) -> OffsetDateTime {
    match UtcOffset::local_offset_at(at) {
        Ok(offset) => at.to_offset(offset),
        Err(_) => at,
    }
}

pub fn format_rfc3339(at: OffsetDateTime) -> String {
    at.format(&Rfc3339).unwrap_or_else(|_| at.to_string())
}

pub fn timestamp_millis(at: OffsetDateTime) -> i64 {
    at.unix_timestamp_nanos()
        .div_euclid(1_000_000)
        .try_into()
        .unwrap_or_else(|_| {
            if at.unix_timestamp_nanos() < 0 {
                i64::MIN
            } else {
                i64::MAX
            }
        })
}

pub fn since_duration(from: OffsetDateTime, at: OffsetDateTime) -> std::time::Duration {
    let elapsed = at - from;
    if elapsed.is_negative() {
        std::time::Duration::ZERO
    } else {
        elapsed.unsigned_abs()
    }
}

fn local_offset_at_unix_timestamp(timestamp: i64) -> Option<UtcOffset> {
    let instant = OffsetDateTime::from_unix_timestamp(timestamp).ok()?;
    UtcOffset::local_offset_at(instant).ok()
}

fn resolve_local_candidates(naive: PlainDateTime) -> Vec<OffsetDateTime> {
    let naive_timestamp = naive.assume_utc().unix_timestamp();
    let mut candidates = Vec::new();

    for sample in [
        naive_timestamp - 2 * SECONDS_PER_DAY,
        naive_timestamp - SECONDS_PER_DAY,
        naive_timestamp,
        naive_timestamp + SECONDS_PER_DAY,
        naive_timestamp + 2 * SECONDS_PER_DAY,
    ] {
        let Some(offset) = local_offset_at_unix_timestamp(sample) else {
            continue;
        };
        let candidate_timestamp = naive_timestamp - i64::from(offset.whole_seconds());
        if local_offset_at_unix_timestamp(candidate_timestamp) == Some(offset)
            && !candidates.contains(&candidate_timestamp)
        {
            candidates.push(candidate_timestamp);
        }
    }

    candidates.sort_unstable();
    candidates
        .into_iter()
        .filter_map(|timestamp| OffsetDateTime::from_unix_timestamp(timestamp).ok())
        .map(to_local)
        .collect()
}

pub fn resolve_local_datetime(naive: PlainDateTime, input: &str) -> Result<OffsetDateTime> {
    let candidates = resolve_local_candidates(naive);
    match candidates.as_slice() {
        [single] => Ok(*single),
        [first, second, ..] => bail!(
            "Ambiguous local datetime (DST overlap): {} or {}",
            format_rfc3339(*first),
            format_rfc3339(*second)
        ),
        [] => bail!("Invalid local datetime for your timezone: {input}"),
    }
}

pub fn resolve_local_datetime_compatible(naive: PlainDateTime) -> Result<OffsetDateTime> {
    let candidates = resolve_local_candidates(naive);
    match candidates.first() {
        Some(first) => Ok(*first),
        None => bail!(
            "Local time {} on {} does not exist because of a timezone transition",
            naive.time(),
            naive.date()
        ),
    }
}

pub fn parse_local_datetime(input: &str) -> Result<OffsetDateTime> {
    if let Ok(at) = OffsetDateTime::parse(input, &Rfc3339) {
        return Ok(to_local(at));
    }

    for format in [
        time::macros::format_description!("[hour]:[minute]:[second]"),
        time::macros::format_description!("[hour]:[minute]"),
    ] {
        if let Ok(time) = Time::parse(input, format) {
            let naive = local_now().date().with_time(time);
            return resolve_local_datetime(naive, input);
        }
    }

    for format in [
        time::macros::format_description!("[year]-[month]-[day] [hour]:[minute]:[second]"),
        time::macros::format_description!("[year]-[month]-[day] [hour]:[minute]"),
        time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]"),
        time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]"),
    ] {
        if let Ok(naive) = PlainDateTime::parse(input, format) {
            return resolve_local_datetime(naive, input);
        }
    }

    bail!(
        "Invalid datetime format: {input}. Use RFC3339 like 2026-05-10T21:30:00+02:00 or local form YYYY-MM-DD HH:MM[:SS]"
    )
}
