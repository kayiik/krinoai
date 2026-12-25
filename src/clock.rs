//! Deterministic routine cadence, nominal calendar keys and local-zone revalidation.
// The persistence/scheduler tasks consume this module after the clock-only milestone.
#![allow(dead_code)]

pub mod local;

use crate::util::{bad, internal, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use time::{Date, Duration, Month, OffsetDateTime, PrimitiveDateTime, Time};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Zone {
    Local,
    Utc,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Repeat {
    Interval {
        every_minutes: i64,
    },
    Weekly {
        weekdays: Vec<u8>,
        hour: u8,
        minute: u8,
        timezone: Zone,
    },
    /// Slice 3.12: every day at one wall-clock time, in the named
    /// zone. Slot computation delegates to the weekly machinery
    /// with all seven weekdays; the kind round-trips as `daily`.
    Daily {
        hour: u8,
        minute: u8,
        timezone: Zone,
    },
    /// Slice 3.12: a five-field cron expression
    /// (`minute hour day-of-month month weekday`, `*`, lists,
    /// ranges and steps; weekday 0 and 7 are both Sunday). The
    /// parsed sets are kept alongside the original text so
    /// `to_json` round-trips exactly what the operator wrote.
    Cron {
        expr: CronExpr,
        timezone: Zone,
    },
}

/// Slice 3.12: a parsed five-field cron expression. Weekdays are
/// normalised to 1..=7 (Monday..Sunday); `dom_restricted` /
/// `dow_restricted` record whether that field was `*`, for the
/// standard cron rule that a restricted day-of-month OR a restricted
/// weekday matches when both are restricted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CronExpr {
    pub minutes: Vec<u8>,
    pub hours: Vec<u8>,
    pub days_of_month: Vec<u8>,
    pub months: Vec<u8>,
    pub days_of_week: Vec<u8>,
    pub dom_restricted: bool,
    pub dow_restricted: bool,
    pub expr: String,
}

fn parse_cron_field(text: &str, min: u8, max: u8) -> Result<(Vec<u8>, bool)> {
    let mut values: Vec<u8> = Vec::new();
    let mut restricted = false;
    for part in text.split(',') {
        if part.is_empty() {
            return Err(bad("cron fields must not be empty"));
        }
        if part != "*" {
            restricted = true;
        }
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => {
                let step: u8 = step
                    .parse()
                    .map_err(|_| bad("cron step must be a positive integer"))?;
                if step == 0 {
                    return Err(bad("cron step must be a positive integer"));
                }
                (range, step)
            }
            None => (part, 1),
        };
        let (lo, hi) = if range == "*" {
            (min, max)
        } else if let Some((a, b)) = range.split_once('-') {
            (
                a.parse().map_err(|_| bad("cron range bounds must be integers"))?,
                b.parse().map_err(|_| bad("cron range bounds must be integers"))?,
            )
        } else {
            let v: u8 = range
                .parse()
                .map_err(|_| bad("cron field values must be integers"))?;
            (v, v)
        };
        if lo < min || hi > max || lo > hi {
            return Err(bad(format!(
                "cron field {text} is outside {min}..={max}"
            )));
        }
        let mut v = lo;
        while v <= hi {
            values.push(v);
            match v.checked_add(step) {
                Some(next) if next <= hi => v = next,
                _ => break,
            }
        }
    }
    values.sort_unstable();
    values.dedup();
    Ok((values, restricted))
}

pub fn parse_cron_expr(text: &str) -> Result<CronExpr> {
    let fields: Vec<&str> = text.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(bad(
            "cron expr must have five fields: minute hour day-of-month month weekday",
        ));
    }
    let (minutes, _) = parse_cron_field(fields[0], 0, 59)?;
    let (hours, _) = parse_cron_field(fields[1], 0, 23)?;
    let (days_of_month, dom_restricted) = parse_cron_field(fields[2], 1, 31)?;
    let (months, _) = parse_cron_field(fields[3], 1, 12)?;
    let (mut days_of_week, dow_restricted) = parse_cron_field(fields[4], 0, 7)?;
    for day in days_of_week.iter_mut() {
        if *day == 0 {
            *day = 7;
        }
    }
    days_of_week.sort_unstable();
    days_of_week.dedup();
    Ok(CronExpr {
        minutes,
        hours,
        days_of_month,
        months,
        days_of_week,
        dom_restricted,
        dow_restricted,
        expr: text.to_owned(),
    })
}

impl CronExpr {
    fn matches_day(&self, date: Date) -> bool {
        if !self.months.contains(&u8::from(date.month())) {
            return false;
        }
        let dom = self.days_of_month.contains(&date.day());
        let dow = self.days_of_week.contains(&date.weekday().number_from_monday());
        match (self.dom_restricted, self.dow_restricted) {
            (true, true) => dom || dow,
            (true, false) => dom,
            (false, true) => dow,
            (false, false) => true,
        }
    }

    fn times(&self) -> Vec<(u8, u8)> {
        let mut times = Vec::new();
        for hour in &self.hours {
            for minute in &self.minutes {
                times.push((*hour, *minute));
            }
        }
        times.sort_unstable();
        times
    }
}

fn parse_hhmm(text: &str) -> Result<(u8, u8)> {
    let bytes = text.as_bytes();
    if bytes.len() != 5
        || bytes[2] != b':'
        || ![bytes[0], bytes[1], bytes[3], bytes[4]]
            .iter()
            .all(u8::is_ascii_digit)
    {
        return Err(bad("time must be 24-hour HH:MM"));
    }
    Ok((
        (bytes[0] - b'0') * 10 + bytes[1] - b'0',
        (bytes[3] - b'0') * 10 + bytes[4] - b'0',
    ))
}

fn parse_timezone(object: &serde_json::Map<String, Value>) -> Result<Zone> {
    match object.get("timezone") {
        None => Ok(Zone::Local),
        Some(Value::String(s)) if s == "local" => Ok(Zone::Local),
        Some(Value::String(s)) if s == "UTC" => Ok(Zone::Utc),
        _ => Err(bad("timezone must be local or UTC")),
    }
}

impl Repeat {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Interval { every_minutes } => {
                interval_ms(*every_minutes)?;
            }
            Self::Weekly {
                weekdays,
                hour,
                minute,
                ..
            } => {
                if weekdays.is_empty()
                    || weekdays.iter().any(|d| !(1..=7).contains(d))
                    || weekdays
                        .iter()
                        .enumerate()
                        .any(|(i, d)| weekdays[..i].contains(d))
                {
                    return Err(bad(
                        "weekdays must contain distinct integers from 1 through 7",
                    ));
                }
                Time::from_hms(*hour, *minute, 0).map_err(|_| bad("time must be 24-hour HH:MM"))?;
            }
            Self::Daily { hour, minute, .. } => {
                Time::from_hms(*hour, *minute, 0).map_err(|_| bad("time must be 24-hour HH:MM"))?;
            }
            Self::Cron { expr, .. } => {
                let reparsed = parse_cron_expr(&expr.expr)?;
                if reparsed != *expr {
                    return Err(bad("cron expr does not match its parsed fields"));
                }
            }
        }
        Ok(())
    }

    pub fn to_json(&self) -> Value {
        match self {
            Self::Interval { every_minutes } => {
                json!({"kind":"interval","every_minutes":every_minutes})
            }
            Self::Weekly {
                weekdays,
                hour,
                minute,
                timezone,
            } => json!({
                "kind":"weekly", "weekdays":weekdays, "time":format!("{hour:02}:{minute:02}"),
                "timezone": if *timezone == Zone::Local { "local" } else { "UTC" }
            }),
            Self::Daily {
                hour,
                minute,
                timezone,
            } => json!({
                "kind":"daily", "time":format!("{hour:02}:{minute:02}"),
                "timezone": if *timezone == Zone::Local { "local" } else { "UTC" }
            }),
            Self::Cron { expr, timezone } => json!({
                "kind":"cron", "expr":expr.expr,
                "timezone": if *timezone == Zone::Local { "local" } else { "UTC" }
            }),
        }
    }
}

pub fn parse_repeat(value: &Value) -> Result<Repeat> {
    let object = value
        .as_object()
        .ok_or_else(|| bad("repeat must be an object"))?;
    let repeat = match object.get("kind").and_then(Value::as_str) {
        Some("interval") => {
            if object
                .keys()
                .any(|key| !["kind", "every_minutes"].contains(&key.as_str()))
            {
                return Err(bad("interval repeat accepts only kind and every_minutes"));
            }
            Repeat::Interval {
                every_minutes: value["every_minutes"]
                    .as_i64()
                    .ok_or_else(|| bad("every_minutes must be an integer"))?,
            }
        }
        Some("weekly") => {
            if object
                .keys()
                .any(|key| !["kind", "weekdays", "time", "timezone"].contains(&key.as_str()))
            {
                return Err(bad(
                    "weekly repeat accepts only kind, weekdays, time and timezone",
                ));
            }
            let mut weekdays = value["weekdays"]
                .as_array()
                .ok_or_else(|| bad("weekdays must be an array"))?
                .iter()
                .map(|day| {
                    day.as_u64()
                        .and_then(|d| u8::try_from(d).ok())
                        .ok_or_else(|| bad("weekdays must be integers from 1 through 7"))
                })
                .collect::<Result<Vec<_>>>()?;
            weekdays.sort_unstable();
            let text = value["time"]
                .as_str()
                .ok_or_else(|| bad("time must be 24-hour HH:MM"))?;
            let (hour, minute) = parse_hhmm(text)?;
            Repeat::Weekly {
                weekdays,
                hour,
                minute,
                timezone: parse_timezone(object)?,
            }
        }
        Some("daily") => {
            if object
                .keys()
                .any(|key| !["kind", "time", "timezone"].contains(&key.as_str()))
            {
                return Err(bad(
                    "daily repeat accepts only kind, time and timezone",
                ));
            }
            let text = value["time"]
                .as_str()
                .ok_or_else(|| bad("time must be 24-hour HH:MM"))?;
            let (hour, minute) = parse_hhmm(text)?;
            Repeat::Daily {
                hour,
                minute,
                timezone: parse_timezone(object)?,
            }
        }
        Some("cron") => {
            if object
                .keys()
                .any(|key| !["kind", "expr", "timezone"].contains(&key.as_str()))
            {
                return Err(bad(
                    "cron repeat accepts only kind, expr and timezone",
                ));
            }
            let text = value["expr"]
                .as_str()
                .ok_or_else(|| bad("expr must be a five-field cron expression"))?;
            Repeat::Cron {
                expr: parse_cron_expr(text)?,
                timezone: parse_timezone(object)?,
            }
        }
        _ => return Err(bad("repeat kind must be interval, weekly, daily or cron")),
    };
    repeat.validate()?;
    Ok(repeat)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetiredSlots {
    pub interval: Option<i64>,
    pub local: Option<String>,
    pub utc: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalCursor {
    pub nominal: String,
    /// Inclusive first nominal candidate, including any skipped gaps.
    pub search_from: String,
    pub zone_id: String,
    pub rules_fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Slot {
    pub utc_ms: i64,
    pub key: String,
    pub local: Option<LocalCursor>,
}

pub trait LocalZone {
    fn local_at(&self, utc_ms: i64) -> Result<PrimitiveDateTime>;
    fn resolve(&self, local: PrimitiveDateTime) -> Result<Vec<i64>>;
    fn stamp(&self, from: Date, through: Date) -> Result<(String, String)>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DueSelection {
    NotDue,
    Due {
        latest: Slot,
        next: Slot,
        retired: RetiredSlots,
    },
    Rebased {
        next: Slot,
        retired: RetiredSlots,
    },
}

fn interval_ms(minutes: i64) -> Result<i64> {
    if !(5..=10080).contains(&minutes) {
        return Err(bad("every_minutes must be from 5 through 10080"));
    }
    minutes.checked_mul(60_000).ok_or_else(clock_range)
}

fn clock_range() -> crate::util::Error {
    internal("Routine clock is outside the supported calendar or millisecond range")
}

pub(super) fn civil_at(ms: i64) -> Result<PrimitiveDateTime> {
    let utc = OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .map_err(|_| clock_range())?;
    Ok(PrimitiveDateTime::new(utc.date(), utc.time()))
}

pub(super) fn timestamp(dt: PrimitiveDateTime) -> Result<i64> {
    let nanos = dt.assume_utc().unix_timestamp_nanos();
    if nanos % 1_000_000 != 0 {
        return Err(internal("Routine clock requires millisecond precision"));
    }
    i64::try_from(nanos / 1_000_000).map_err(|_| clock_range())
}

fn nominal(dt: PrimitiveDateTime) -> String {
    let year = if dt.year() < 0 {
        format!("-{:04}", -dt.year())
    } else {
        format!("{:04}", dt.year())
    };
    format!(
        "{year}-{:02}-{:02}T{:02}:{:02}",
        u8::from(dt.month()),
        dt.day(),
        dt.hour(),
        dt.minute()
    )
}

fn parse_nominal(text: &str) -> Result<PrimitiveDateTime> {
    let invalid = || internal("Invalid persisted routine nominal calendar cursor");
    let (date, time) = text.split_once('T').ok_or_else(invalid)?;
    let (ym, day) = date.rsplit_once('-').ok_or_else(invalid)?;
    let (year, month) = ym.rsplit_once('-').ok_or_else(invalid)?;
    let (hour, minute) = time.split_once(':').ok_or_else(invalid)?;
    let date = Date::from_calendar_date(
        year.parse().map_err(|_| invalid())?,
        Month::try_from(month.parse::<u8>().map_err(|_| invalid())?).map_err(|_| invalid())?,
        day.parse().map_err(|_| invalid())?,
    )
    .map_err(|_| invalid())?;
    let dt = date
        .with_hms(
            hour.parse().map_err(|_| invalid())?,
            minute.parse().map_err(|_| invalid())?,
            0,
        )
        .map_err(|_| invalid())?;
    if nominal(dt) != text {
        return Err(invalid());
    }
    Ok(dt)
}

struct Calendar<'a> {
    weekdays: &'a [u8],
    time: Time,
    timezone: Zone,
}

impl<'a> Calendar<'a> {
    fn from_repeat(repeat: &'a Repeat) -> Result<Self> {
        if let Repeat::Weekly {
            weekdays,
            hour,
            minute,
            timezone,
        } = repeat
        {
            Ok(Self {
                weekdays,
                time: Time::from_hms(*hour, *minute, 0).map_err(|_| clock_range())?,
                timezone: *timezone,
            })
        } else {
            Err(internal("Expected a weekly routine"))
        }
    }

    fn wall_at(&self, ms: i64, zone: &dyn LocalZone) -> Result<PrimitiveDateTime> {
        match self.timezone {
            Zone::Local => zone.local_at(ms),
            Zone::Utc => civil_at(ms),
        }
    }

    fn watermark(&self, retired: &RetiredSlots) -> Result<Option<PrimitiveDateTime>> {
        match self.timezone {
            Zone::Local => &retired.local,
            Zone::Utc => &retired.utc,
        }
        .as_deref()
        .map(parse_nominal)
        .transpose()
    }

    fn retire(&self, retired: &mut RetiredSlots, through: PrimitiveDateTime) -> Result<()> {
        if self.watermark(retired)?.is_none_or(|old| through > old) {
            let target = match self.timezone {
                Zone::Local => &mut retired.local,
                Zone::Utc => &mut retired.utc,
            };
            *target = Some(nominal(through));
        }
        Ok(())
    }

    fn on_date(&self, date: Date, forward: bool) -> Result<PrimitiveDateTime> {
        for days in 0..7 {
            let date = date
                .checked_add(Duration::days(if forward { days } else { -days }))
                .ok_or_else(clock_range)?;
            if self.weekdays.contains(&date.weekday().number_from_monday()) {
                return Ok(date.with_time(self.time));
            }
        }
        Err(internal("Routine has no eligible weekday"))
    }

    fn following(&self, dt: PrimitiveDateTime) -> Result<PrimitiveDateTime> {
        self.on_date(dt.date().next_day().ok_or_else(clock_range)?, true)
    }

    fn preceding(&self, dt: PrimitiveDateTime) -> Result<PrimitiveDateTime> {
        self.on_date(dt.date().previous_day().ok_or_else(clock_range)?, false)
    }

    fn resolve(&self, dt: PrimitiveDateTime, zone: &dyn LocalZone) -> Result<Option<i64>> {
        match self.timezone {
            Zone::Local => Ok(zone.resolve(dt)?.into_iter().min()),
            Zone::Utc => Ok(Some(timestamp(dt)?)),
        }
    }

    fn slot(
        &self,
        dt: PrimitiveDateTime,
        utc_ms: i64,
        search_from: PrimitiveDateTime,
        zone: &dyn LocalZone,
    ) -> Result<Slot> {
        let text = nominal(dt);
        let local = if self.timezone == Zone::Local {
            let (zone_id, rules_fingerprint) = zone.stamp(search_from.date(), dt.date())?;
            Some(LocalCursor {
                nominal: text.clone(),
                search_from: nominal(search_from),
                zone_id,
                rules_fingerprint,
            })
        } else {
            None
        };
        Ok(Slot {
            utc_ms,
            key: format!(
                "{}:{text}",
                if self.timezone == Zone::Local {
                    "local"
                } else {
                    "UTC"
                }
            ),
            local,
        })
    }

    fn saved_nominal(&self, saved: &Slot) -> Result<PrimitiveDateTime> {
        let text = match self.timezone {
            Zone::Local => saved.local.as_ref().map(|c| c.nominal.as_str()),
            Zone::Utc => saved.key.strip_prefix("UTC:"),
        }
        .ok_or_else(|| internal("Missing persisted routine calendar cursor"))?;
        parse_nominal(text)
    }

    fn consistent(&self, saved: &Slot, zone: &dyn LocalZone) -> Result<bool> {
        let cursor = saved
            .local
            .as_ref()
            .ok_or_else(|| internal("Missing local routine cursor; resume the routine"))?;
        let dt = parse_nominal(&cursor.nominal)?;
        let mut candidate = parse_nominal(&cursor.search_from)?;
        if candidate > dt {
            return Err(internal("Invalid local routine search horizon"));
        }
        let (id, fingerprint) = zone.stamp(candidate.date(), dt.date())?;
        if id != cursor.zone_id || fingerprint != cursor.rules_fingerprint {
            return Ok(false);
        }
        // Revisit gaps as well as the saved mapping: an earlier missing slot may now exist.
        candidate = self.on_date(candidate.date(), true)?;
        while candidate <= dt {
            if let Some(ms) = self.resolve(candidate, zone)? {
                return Ok(candidate == dt
                    && ms == saved.utc_ms
                    && saved.key == format!("local:{}", nominal(dt)));
            }
            candidate = self.following(candidate)?;
        }
        Ok(false)
    }
}

/// Slice 3.12: the cron analogue of `Calendar`. A cron repeat is a
/// set of (hour, minute) times on matching days, so the search walks
/// days (at most six years forward or back — a cron with no
/// occurrence inside that window, e.g. Feb 29 from just after one,
/// is still found; anything rarer is out of scope for a scheduler)
/// instead of jumping between eligible weekdays.
struct CronCal<'a> {
    expr: &'a CronExpr,
    timezone: Zone,
}

impl<'a> CronCal<'a> {
    fn from_repeat(repeat: &'a Repeat) -> Result<Self> {
        if let Repeat::Cron { expr, timezone } = repeat {
            Ok(Self { expr, timezone: *timezone })
        } else {
            Err(internal("Expected a cron routine"))
        }
    }

    fn wall_at(&self, ms: i64, zone: &dyn LocalZone) -> Result<PrimitiveDateTime> {
        match self.timezone {
            Zone::Local => zone.local_at(ms),
            Zone::Utc => civil_at(ms),
        }
    }

    fn watermark(&self, retired: &RetiredSlots) -> Result<Option<PrimitiveDateTime>> {
        match self.timezone {
            Zone::Local => &retired.local,
            Zone::Utc => &retired.utc,
        }
        .as_deref()
        .map(parse_nominal)
        .transpose()
    }

    fn retire(&self, retired: &mut RetiredSlots, through: PrimitiveDateTime) -> Result<()> {
        if self.watermark(retired)?.is_none_or(|old| through > old) {
            let target = match self.timezone {
                Zone::Local => &mut retired.local,
                Zone::Utc => &mut retired.utc,
            };
            *target = Some(nominal(through));
        }
        Ok(())
    }

    fn resolve(&self, dt: PrimitiveDateTime, zone: &dyn LocalZone) -> Result<Option<i64>> {
        match self.timezone {
            Zone::Local => Ok(zone.resolve(dt)?.into_iter().min()),
            Zone::Utc => Ok(Some(timestamp(dt)?)),
        }
    }

    fn slot(
        &self,
        dt: PrimitiveDateTime,
        utc_ms: i64,
        search_from: PrimitiveDateTime,
        zone: &dyn LocalZone,
    ) -> Result<Slot> {
        let text = nominal(dt);
        let local = if self.timezone == Zone::Local {
            let (zone_id, rules_fingerprint) = zone.stamp(search_from.date(), dt.date())?;
            Some(LocalCursor {
                nominal: text.clone(),
                search_from: nominal(search_from),
                zone_id,
                rules_fingerprint,
            })
        } else {
            None
        };
        Ok(Slot {
            utc_ms,
            key: format!(
                "{}:{text}",
                if self.timezone == Zone::Local { "local" } else { "UTC" }
            ),
            local,
        })
    }

    fn saved_nominal(&self, saved: &Slot) -> Result<PrimitiveDateTime> {
        let text = match self.timezone {
            Zone::Local => saved.local.as_ref().map(|c| c.nominal.as_str()),
            Zone::Utc => saved.key.strip_prefix("UTC:"),
        }
        .ok_or_else(|| internal("Missing persisted routine calendar cursor"))?;
        parse_nominal(text)
    }

    fn consistent(&self, saved: &Slot, zone: &dyn LocalZone) -> Result<bool> {
        let cursor = saved
            .local
            .as_ref()
            .ok_or_else(|| internal("Missing local routine cursor; resume the routine"))?;
        let dt = parse_nominal(&cursor.nominal)?;
        let mut candidate = parse_nominal(&cursor.search_from)?;
        if candidate > dt {
            return Err(internal("Invalid local routine search horizon"));
        }
        let (id, fingerprint) = zone.stamp(candidate.date(), dt.date())?;
        if id != cursor.zone_id || fingerprint != cursor.rules_fingerprint {
            return Ok(false);
        }
        let mut date = candidate.date();
        while candidate <= dt {
            if self.expr.matches_day(date) {
                for (hour, minute) in self.expr.times() {
                    let at = date.with_time(Time::from_hms(hour, minute, 0).map_err(|_| clock_range())?);
                    if at > dt {
                        break;
                    }
                    if at < candidate {
                        continue;
                    }
                    if let Some(ms) = self.resolve(at, zone)? {
                        return Ok(at == dt
                            && ms == saved.utc_ms
                            && saved.key == format!("local:{}", nominal(dt)));
                    }
                }
            }
            candidate = date
                .with_time(Time::from_hms(0, 0, 0).map_err(|_| clock_range())?)
                .checked_add(Duration::days(1))
                .ok_or_else(clock_range)?;
            date = candidate.date();
            if date > dt.date() {
                break;
            }
        }
        Ok(false)
    }
}

const CRON_SEARCH_DAYS: i64 = 6 * 366;

fn next_cron_slot(
    repeat: &Repeat,
    after_ms: i64,
    retired: &RetiredSlots,
    zone: &dyn LocalZone,
) -> Result<Slot> {
    let cal = CronCal::from_repeat(repeat)?;
    let mut after = cal.wall_at(after_ms, zone)?;
    if let Some(watermark) = cal.watermark(retired)? {
        after = after.max(watermark);
    }
    let mut date = after.date();
    let mut search_from: Option<PrimitiveDateTime> = None;
    for _ in 0..CRON_SEARCH_DAYS {
        if cal.expr.matches_day(date) {
            for (hour, minute) in cal.expr.times() {
                let dt = date.with_time(Time::from_hms(hour, minute, 0).map_err(|_| clock_range())?);
                if search_from.is_none() {
                    search_from = Some(dt);
                }
                if dt <= after {
                    continue;
                }
                if let Some(ms) = cal.resolve(dt, zone)? {
                    if ms > after_ms {
                        return cal.slot(dt, ms, search_from.unwrap(), zone);
                    }
                }
            }
        }
        date = date.next_day().ok_or_else(clock_range)?;
    }
    Err(clock_range())
}

fn select_due_cron(
    repeat: &Repeat,
    saved: &Slot,
    now_ms: i64,
    retired: &RetiredSlots,
    zone: &dyn LocalZone,
) -> Result<DueSelection> {
    let cal = CronCal::from_repeat(repeat)?;
    if saved.utc_ms > now_ms {
        return Ok(DueSelection::NotDue);
    }
    if cal.timezone == Zone::Local && !cal.consistent(saved, zone)? {
        let mut retired = retired.clone();
        let wall = cal.wall_at(now_ms, zone)?;
        // Retire through the latest matching candidate at or before
        // now, so the rebase does not replay it.
        let mut date = wall.date();
        'outer: for _ in 0..CRON_SEARCH_DAYS {
            if cal.expr.matches_day(date) {
                for (hour, minute) in cal.expr.times().into_iter().rev() {
                    let dt = date.with_time(Time::from_hms(hour, minute, 0).map_err(|_| clock_range())?);
                    if dt <= wall && cal.resolve(dt, zone)?.is_some() {
                        cal.retire(&mut retired, dt)?;
                        break 'outer;
                    }
                }
            }
            date = date.previous_day().ok_or_else(clock_range)?;
        }
        let next = next_cron_slot(repeat, now_ms, &retired, zone)?;
        return Ok(DueSelection::Rebased { next, retired });
    }
    let first = cal.saved_nominal(saved)?;
    let watermark = cal.watermark(retired)?;
    let mut date = cal.wall_at(now_ms, zone)?.date();
    for _ in 0..CRON_SEARCH_DAYS {
        if date < first.date() {
            break;
        }
        if cal.expr.matches_day(date) {
            for (hour, minute) in cal.expr.times().into_iter().rev() {
                let dt = date.with_time(Time::from_hms(hour, minute, 0).map_err(|_| clock_range())?);
                if dt < first || watermark.is_some_and(|old| dt <= old) {
                    continue;
                }
                if let Some(ms) = cal.resolve(dt, zone)? {
                    if ms <= now_ms {
                        let latest = cal.slot(dt, ms, dt, zone)?;
                        let mut retired = retired.clone();
                        cal.retire(&mut retired, dt)?;
                        let next = next_cron_slot(repeat, now_ms, &retired, zone)?;
                        return Ok(DueSelection::Due { latest, next, retired });
                    }
                }
            }
        }
        date = date.previous_day().ok_or_else(clock_range)?;
    }
    Ok(DueSelection::NotDue)
}

fn interval_slot(ms: i64) -> Slot {
    Slot {
        utc_ms: ms,
        key: format!("interval:{ms}"),
        local: None,
    }
}

pub fn next_slot(
    repeat: &Repeat,
    after_ms: i64,
    retired: &RetiredSlots,
    zone: &dyn LocalZone,
) -> Result<Slot> {
    repeat.validate()?;
    if let Repeat::Interval { every_minutes } = repeat {
        let period = i128::from(interval_ms(*every_minutes)?);
        let anchor = i128::from(after_ms);
        let cutoff = i128::from(retired.interval.map_or(after_ms, |old| old.max(after_ms)));
        let next = anchor + ((cutoff - anchor) / period + 1) * period;
        return Ok(interval_slot(
            i64::try_from(next).map_err(|_| clock_range())?,
        ));
    }
    if let Repeat::Daily {
        hour,
        minute,
        timezone,
    } = repeat
    {
        // A daily repeat is a weekly repeat on every weekday.
        return next_slot(
            &Repeat::Weekly {
                weekdays: vec![1, 2, 3, 4, 5, 6, 7],
                hour: *hour,
                minute: *minute,
                timezone: *timezone,
            },
            after_ms,
            retired,
            zone,
        );
    }
    if matches!(repeat, Repeat::Cron { .. }) {
        return next_cron_slot(repeat, after_ms, retired, zone);
    }
    let calendar = Calendar::from_repeat(repeat)?;
    let mut after = calendar.wall_at(after_ms, zone)?;
    if let Some(watermark) = calendar.watermark(retired)? {
        after = after.max(watermark);
    }
    let mut candidate = calendar.on_date(after.date(), true)?;
    if candidate <= after {
        candidate = calendar.following(candidate)?;
    }
    let mut search_from = candidate;
    loop {
        if let Some(ms) = calendar.resolve(candidate, zone)? {
            if ms > after_ms {
                return calendar.slot(candidate, ms, search_from, zone);
            }
            candidate = calendar.following(candidate)?;
            search_from = candidate;
        } else {
            candidate = calendar.following(candidate)?;
        }
    }
}

pub fn select_due(
    repeat: &Repeat,
    saved: &Slot,
    now_ms: i64,
    retired: &RetiredSlots,
    zone: &dyn LocalZone,
) -> Result<DueSelection> {
    repeat.validate()?;
    if let Repeat::Interval { every_minutes } = repeat {
        if saved.utc_ms > now_ms {
            return Ok(DueSelection::NotDue);
        }
        let period = i128::from(interval_ms(*every_minutes)?);
        let anchor = i128::from(saved.utc_ms);
        let latest = i64::try_from(anchor + (i128::from(now_ms) - anchor) / period * period)
            .map_err(|_| clock_range())?;
        if retired.interval.is_some_and(|old| latest <= old) {
            return Ok(DueSelection::NotDue);
        }
        let next = i64::try_from(i128::from(latest) + period).map_err(|_| clock_range())?;
        let mut retired = retired.clone();
        retired.interval = Some(latest);
        return Ok(DueSelection::Due {
            latest: interval_slot(latest),
            next: interval_slot(next),
            retired,
        });
    }
    if let Repeat::Daily {
        hour,
        minute,
        timezone,
    } = repeat
    {
        return select_due(
            &Repeat::Weekly {
                weekdays: vec![1, 2, 3, 4, 5, 6, 7],
                hour: *hour,
                minute: *minute,
                timezone: *timezone,
            },
            saved,
            now_ms,
            retired,
            zone,
        );
    }
    if matches!(repeat, Repeat::Cron { .. }) {
        return select_due_cron(repeat, saved, now_ms, retired, zone);
    }
    let calendar = Calendar::from_repeat(repeat)?;
    if calendar.timezone == Zone::Local && !calendar.consistent(saved, zone)? {
        let mut retired = retired.clone();
        let wall = calendar.wall_at(now_ms, zone)?;
        let mut candidate = calendar.on_date(wall.date(), false)?;
        loop {
            let mapping = calendar.resolve(candidate, zone)?;
            if mapping.is_some_and(|ms| ms <= now_ms) || (mapping.is_none() && candidate <= wall) {
                calendar.retire(&mut retired, candidate)?;
                break;
            }
            candidate = calendar.preceding(candidate)?;
        }
        let next = next_slot(repeat, now_ms, &retired, zone)?;
        return Ok(DueSelection::Rebased { next, retired });
    }
    if saved.utc_ms > now_ms {
        return Ok(DueSelection::NotDue);
    }
    let first = calendar.saved_nominal(saved)?;
    let watermark = calendar.watermark(retired)?;
    // Start at today's nominal time even during a fold: its earlier instant may be due
    // while the repeated wall clock still reads before that nominal time.
    let mut candidate = calendar.on_date(calendar.wall_at(now_ms, zone)?.date(), false)?;
    while candidate >= first && watermark.is_none_or(|old| candidate > old) {
        if let Some(ms) = calendar.resolve(candidate, zone)? {
            if ms <= now_ms {
                let latest = calendar.slot(candidate, ms, candidate, zone)?;
                let mut retired = retired.clone();
                calendar.retire(&mut retired, candidate)?;
                let next = next_slot(repeat, now_ms, &retired, zone)?;
                return Ok(DueSelection::Due {
                    latest,
                    next,
                    retired,
                });
            }
        }
        candidate = calendar.preceding(candidate)?;
    }
    Ok(DueSelection::NotDue)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::{internal, rfc3339};
    use serde_json::json;
    use time::{Date, Duration, Month, PrimitiveDateTime, Time};

    fn civil(y: i32, m: u8, d: u8, h: u8, min: u8) -> PrimitiveDateTime {
        Date::from_calendar_date(y, Month::try_from(m).unwrap(), d)
            .unwrap()
            .with_time(Time::from_hms(h, min, 0).unwrap())
    }

    fn utc(y: i32, m: u8, d: u8, h: u8, min: u8) -> i64 {
        i64::try_from(civil(y, m, d, h, min).assume_utc().unix_timestamp_nanos() / 1_000_000)
            .unwrap()
    }

    struct Eastern {
        no_gap: bool,
        identity: &'static str,
        rules: &'static str,
    }

    impl Default for Eastern {
        fn default() -> Self {
            Self {
                no_gap: false,
                identity: "Eastern",
                rules: "2026",
            }
        }
    }

    impl LocalZone for Eastern {
        fn local_at(&self, ms: i64) -> Result<PrimitiveDateTime> {
            let dst = ms >= utc(2026, 3, 8, 7, 0) && ms < utc(2026, 11, 1, 6, 0);
            let dt = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
                .unwrap();
            Ok(PrimitiveDateTime::new(dt.date(), dt.time())
                - Duration::hours(if dst { 4 } else { 5 }))
        }

        fn resolve(&self, local: PrimitiveDateTime) -> Result<Vec<i64>> {
            if self.no_gap && local >= civil(2026, 3, 8, 2, 0) && local < civil(2026, 3, 8, 3, 0) {
                return Ok(vec![i64::try_from(
                    (local + Duration::hours(5))
                        .assume_utc()
                        .unix_timestamp_nanos()
                        / 1_000_000,
                )
                .unwrap()]);
            }
            let mut candidates = Vec::new();
            for offset in [4, 5] {
                let ms = i64::try_from(
                    (local + Duration::hours(offset))
                        .assume_utc()
                        .unix_timestamp_nanos()
                        / 1_000_000,
                )
                .unwrap();
                if self.local_at(ms)? == local {
                    candidates.push(ms);
                }
            }
            Ok(candidates)
        }

        fn stamp(&self, _: Date, _: Date) -> Result<(String, String)> {
            Ok((self.identity.into(), self.rules.into()))
        }
    }

    struct Unavailable;
    impl LocalZone for Unavailable {
        fn local_at(&self, _: i64) -> Result<PrimitiveDateTime> {
            Err(internal(
                "Local timezone unavailable; check OS timezone settings",
            ))
        }
        fn resolve(&self, _: PrimitiveDateTime) -> Result<Vec<i64>> {
            Err(internal(
                "Local timezone unavailable; check OS timezone settings",
            ))
        }
        fn stamp(&self, _: Date, _: Date) -> Result<(String, String)> {
            Err(internal(
                "Local timezone unavailable; check OS timezone settings",
            ))
        }
    }

    fn weekly(days: &[u8], at: &str, zone: &str) -> Repeat {
        parse_repeat(&json!({"kind":"weekly","weekdays":days,"time":at,"timezone":zone})).unwrap()
    }

    #[test]
    fn m3_clock_repeat_validation_and_json() {
        for minutes in [5, 10080] {
            let value = json!({"kind":"interval","every_minutes":minutes});
            assert_eq!(parse_repeat(&value).unwrap().to_json(), value);
        }
        assert!(parse_repeat(&json!({"kind":"interval","every_minutes":i64::MAX})).is_err());
        assert!(parse_repeat(&json!({"kind":"weekly","weekdays":[1,1],"time":"8:00"})).is_err());
        for value in [
            json!(null),
            json!([]),
            json!({"kind":"other"}),
            json!({"kind":"interval","every_minutes":4}),
            json!({"kind":"interval","every_minutes":10081}),
            json!({"kind":"interval","every_minutes":"5"}),
            json!({"kind":"interval","every_minutes":5.0}),
            json!({"kind":"interval","every_minutes":5,"time":"08:00"}),
            json!({"kind":"interval","every_minutes":5,"timezone":"UTC"}),
            json!({"kind":"weekly","weekdays":[],"time":"08:00"}),
            json!({"kind":"weekly","weekdays":[0],"time":"08:00"}),
            json!({"kind":"weekly","weekdays":[8],"time":"08:00"}),
            json!({"kind":"weekly","weekdays":[1,1],"time":"08:00"}),
            json!({"kind":"weekly","weekdays":[true],"time":"08:00"}),
            json!({"kind":"weekly","weekdays":[1],"time":"8:00"}),
            json!({"kind":"weekly","weekdays":[1],"time":"24:00"}),
            json!({"kind":"weekly","weekdays":[1],"time":"08:60"}),
            json!({"kind":"weekly","weekdays":[1],"time":"08:00","timezone":"utc"}),
            json!({"kind":"weekly","weekdays":[1],"time":"08:00","timezone":null}),
            json!({"kind":"weekly","weekdays":[1],"time":"08:00","every_minutes":5}),
        ] {
            assert!(parse_repeat(&value).is_err(), "{value}");
        }
        assert_eq!(
            parse_repeat(&json!({"kind":"weekly","weekdays":[7,1],"time":"08:00"}))
                .unwrap()
                .to_json(),
            json!({"kind":"weekly","weekdays":[1,7],"time":"08:00","timezone":"local"})
        );
    }

    #[test]
    fn m3_clock_gap_and_fold_earlier_once() {
        let zone = Eastern::default();
        let empty = RetiredSlots::default();
        let gap_next = next_slot(
            &weekly(&[7], "02:30", "local"),
            utc(2026, 3, 8, 5, 0),
            &empty,
            &zone,
        )
        .unwrap();
        assert_eq!(rfc3339(gap_next.utc_ms), "2026-03-15T06:30:00.000Z");
        let repeat = weekly(&[7], "01:30", "local");
        let fold_next = next_slot(&repeat, utc(2026, 11, 1, 4, 0), &empty, &zone).unwrap();
        assert_eq!(rfc3339(fold_next.utc_ms), "2026-11-01T05:30:00.000Z");
        let DueSelection::Due { latest, next, .. } =
            select_due(&repeat, &fold_next, utc(2026, 11, 1, 6, 15), &empty, &zone).unwrap()
        else {
            panic!("earlier fold instant is due even at repeated 01:15")
        };
        assert_eq!(latest.key, fold_next.key);
        assert_eq!(rfc3339(next.utc_ms), "2026-11-08T06:30:00.000Z");
        let DueSelection::Due {
            latest,
            next,
            retired,
        } = select_due(&repeat, &fold_next, utc(2026, 11, 1, 6, 45), &empty, &zone).unwrap()
        else {
            panic!("fold should run once")
        };
        assert_eq!(latest.key, fold_next.key);
        assert_eq!(rfc3339(next.utc_ms), "2026-11-08T06:30:00.000Z");
        assert!(matches!(
            select_due(&repeat, &next, utc(2026, 11, 1, 6, 50), &retired, &zone).unwrap(),
            DueSelection::NotDue
        ));
    }

    #[test]
    fn m3_clock_calendar_boundaries_and_selector_watermarks() {
        let empty = RetiredSlots::default();
        let repeat = weekly(&[4], "00:00", "UTC");
        let leap = next_slot(&repeat, utc(2024, 2, 28, 23, 59), &empty, &Unavailable).unwrap();
        assert_eq!(rfc3339(leap.utc_ms), "2024-02-29T00:00:00.000Z");
        let rollover = next_slot(&repeat, utc(2026, 12, 31, 0, 0), &empty, &Unavailable).unwrap();
        assert_eq!(rfc3339(rollover.utc_ms), "2027-01-07T00:00:00.000Z");
        let DueSelection::Due { retired, .. } =
            select_due(&repeat, &leap, leap.utc_ms, &empty, &Unavailable).unwrap()
        else {
            panic!("due")
        };
        let again = next_slot(&repeat, utc(2024, 2, 28, 0, 0), &retired, &Unavailable).unwrap();
        assert_eq!(rfc3339(again.utc_ms), "2024-03-07T00:00:00.000Z");
        let local = next_slot(
            &weekly(&[4], "00:00", "local"),
            utc(2024, 2, 28, 0, 0),
            &retired,
            &Eastern::default(),
        )
        .unwrap();
        assert_eq!(rfc3339(local.utc_ms), "2024-02-29T05:00:00.000Z");
        assert!(retired.interval.is_none() && retired.local.is_none());
        let decoded: Slot = serde_json::from_value(serde_json::to_value(&local).unwrap()).unwrap();
        assert_eq!(decoded, local);
    }

    #[test]
    fn m3_clock_interval_latest_only_overflow_and_backward_time() {
        let repeat = parse_repeat(&json!({"kind":"interval","every_minutes":5})).unwrap();
        let empty = RetiredSlots::default();
        let saved = next_slot(&repeat, 0, &empty, &Unavailable).unwrap();
        assert_eq!(saved.utc_ms, 300_000);
        assert!(matches!(
            select_due(&repeat, &saved, 299_999, &empty, &Unavailable).unwrap(),
            DueSelection::NotDue
        ));
        let DueSelection::Due {
            latest,
            next,
            retired,
        } = select_due(&repeat, &saved, 3_000_000_000_001, &empty, &Unavailable).unwrap()
        else {
            panic!("due")
        };
        assert_eq!(latest.utc_ms, 3_000_000_000_000);
        assert_eq!(next.utc_ms, 3_000_000_300_000);
        assert_eq!(retired.interval, Some(latest.utc_ms));
        assert!(matches!(
            select_due(&repeat, &saved, 600_000, &retired, &Unavailable).unwrap(),
            DueSelection::NotDue
        ));
        assert_eq!(
            next_slot(&repeat, 0, &retired, &Unavailable)
                .unwrap()
                .utc_ms,
            3_000_000_300_000
        );
        assert!(next_slot(&repeat, i64::MAX, &empty, &Unavailable).is_err());
        let at_end = Slot {
            utc_ms: i64::MAX,
            key: "interval:end".into(),
            local: None,
        };
        assert!(select_due(&repeat, &at_end, i64::MAX, &empty, &Unavailable).is_err());
    }

    #[test]
    fn m3_clock_weekly_downtime_is_latest_only_and_dst_is_not_rebase() {
        let zone = Eastern::default();
        let repeat = weekly(&[7], "08:00", "local");
        let saved = next_slot(
            &repeat,
            utc(2026, 3, 1, 0, 0),
            &RetiredSlots::default(),
            &zone,
        )
        .unwrap();
        let DueSelection::Due {
            latest,
            next,
            retired,
        } = select_due(
            &repeat,
            &saved,
            utc(2026, 4, 1, 0, 0),
            &RetiredSlots::default(),
            &zone,
        )
        .unwrap()
        else {
            panic!("ordinary DST must not rebase")
        };
        assert_eq!(rfc3339(latest.utc_ms), "2026-03-29T12:00:00.000Z");
        assert_eq!(rfc3339(next.utc_ms), "2026-04-05T12:00:00.000Z");
        assert!(matches!(
            select_due(&repeat, &saved, utc(2026, 3, 8, 14, 0), &retired, &zone).unwrap(),
            DueSelection::NotDue
        ));
    }

    #[test]
    fn m3_clock_revalidates_saved_gap_horizon_and_same_offset_changes() {
        let repeat = weekly(&[7], "02:30", "local");
        let empty = RetiredSlots::default();
        let old = Eastern::default();
        let saved = next_slot(&repeat, utc(2026, 3, 8, 5, 0), &empty, &old).unwrap();
        for changed in [
            Eastern {
                no_gap: true,
                identity: "Other",
                ..Eastern::default()
            },
            Eastern {
                no_gap: true,
                rules: "new-rules",
                ..Eastern::default()
            },
            Eastern {
                no_gap: true,
                ..Eastern::default()
            },
        ] {
            assert_eq!(
                old.local_at(utc(2026, 3, 8, 9, 0)).unwrap(),
                changed.local_at(utc(2026, 3, 8, 9, 0)).unwrap()
            );
            let DueSelection::Rebased { next, retired } =
                select_due(&repeat, &saved, utc(2026, 3, 8, 9, 0), &empty, &changed).unwrap()
            else {
                panic!("changed gap must rebase, even before saved deadline")
            };
            assert_eq!(rfc3339(next.utc_ms), "2026-03-15T06:30:00.000Z");
            assert!(retired.local.is_some());
        }
        assert!(
            next_slot(&repeat, utc(2026, 1, 1, 0, 0), &empty, &Unavailable)
                .unwrap_err()
                .message
                .contains("timezone")
        );
        assert!(select_due(&repeat, &saved, utc(2026, 3, 8, 9, 0), &empty, &Unavailable).is_err());
    }

    #[test]
    fn m3_clock_rejects_malformed_and_unknown_repeat_fields() {
        for value in [
            json!({}),
            json!({"kind":1}),
            json!({"kind":"interval"}),
            json!({"kind":"interval","every_minutes":true}),
            json!({"kind":"interval","every_minutes":-5}),
            json!({"kind":"interval","every_minutes":18446744073709551615_u64}),
            json!({"kind":"interval","every_minutes":5,"extra":null}),
            json!({"kind":"weekly","weekdays":"1","time":"08:00"}),
            json!({"kind":"weekly","weekdays":[1.0],"time":"08:00"}),
            json!({"kind":"weekly","weekdays":[1],"time":800}),
            json!({"kind":"weekly","weekdays":[1],"time":"08:00:00"}),
            json!({"kind":"weekly","weekdays":[1],"time":" 08:00"}),
            json!({"kind":"weekly","weekdays":[1],"time":"08:00 "}),
            json!({"kind":"weekly","weekdays":[1],"time":"０8:00"}),
            json!({"kind":"weekly","weekdays":[1],"time":"08:00","extra":false}),
        ] {
            assert_eq!(
                parse_repeat(&value).unwrap_err().code,
                "BAD_REQUEST",
                "{value}"
            );
        }
        let valid =
            json!({"kind":"weekly","weekdays":[1,2,3,4,5,6,7],"time":"23:59","timezone":"UTC"});
        assert_eq!(parse_repeat(&valid).unwrap().to_json(), valid);
    }

    #[test]
    fn m3_clock_strict_future_fold_gap_and_millisecond_boundaries() {
        let empty = RetiredSlots::default();
        let zone = Eastern::default();
        let repeat = weekly(&[7], "01:30", "local");
        let next = next_slot(&repeat, utc(2026, 11, 1, 5, 45), &empty, &zone).unwrap();
        assert_eq!(rfc3339(next.utc_ms), "2026-11-08T06:30:00.000Z");
        let next = next_slot(&repeat, utc(2026, 11, 1, 6, 15), &empty, &zone).unwrap();
        assert_eq!(rfc3339(next.utc_ms), "2026-11-08T06:30:00.000Z");
        let utc_repeat = weekly(&[4], "00:00", "UTC");
        let before_epoch = next_slot(&utc_repeat, -1, &empty, &Unavailable).unwrap();
        assert_eq!(before_epoch.utc_ms, 0);
        assert_eq!(
            next_slot(&utc_repeat, 0, &empty, &Unavailable)
                .unwrap()
                .utc_ms,
            604_800_000
        );
        let gap_repeat = weekly(&[7], "02:30", "local");
        let gap = next_slot(&gap_repeat, utc(2026, 3, 8, 5, 0), &empty, &zone).unwrap();
        assert!(matches!(
            select_due(&gap_repeat, &gap, utc(2026, 3, 9, 12, 0), &empty, &zone).unwrap(),
            DueSelection::NotDue
        ));
    }

    struct Fixed {
        hours: i64,
        identity: &'static str,
    }

    impl LocalZone for Fixed {
        fn local_at(&self, ms: i64) -> Result<PrimitiveDateTime> {
            let dt = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
                .unwrap();
            Ok(PrimitiveDateTime::new(dt.date(), dt.time()) + Duration::hours(self.hours))
        }
        fn resolve(&self, local: PrimitiveDateTime) -> Result<Vec<i64>> {
            Ok(vec![i64::try_from(
                (local - Duration::hours(self.hours))
                    .assume_utc()
                    .unix_timestamp_nanos()
                    / 1_000_000,
            )
            .unwrap()])
        }
        fn stamp(&self, _: Date, _: Date) -> Result<(String, String)> {
            Ok((self.identity.into(), "unchanged".into()))
        }
    }

    #[test]
    fn m3_clock_mapping_and_identity_rebase_retire_without_catchup() {
        let repeat = weekly(&[1, 2, 3, 4, 5, 6, 7], "08:00", "local");
        let old = Fixed {
            hours: 0,
            identity: "old",
        };
        let empty = RetiredSlots::default();
        let saved = next_slot(&repeat, utc(2026, 1, 1, 0, 0), &empty, &old).unwrap();
        for changed in [
            Fixed {
                hours: 2,
                identity: "old",
            },
            Fixed {
                hours: 0,
                identity: "new",
            },
        ] {
            let DueSelection::Rebased { next, retired } =
                select_due(&repeat, &saved, utc(2026, 1, 3, 12, 0), &empty, &changed).unwrap()
            else {
                panic!("rebase, not downtime catchup")
            };
            assert_eq!(next.utc_ms, utc(2026, 1, 4, (8 - changed.hours) as u8, 0));
            let backwards = next_slot(&repeat, utc(2026, 1, 1, 0, 0), &retired, &changed).unwrap();
            assert_eq!(backwards.key, next.key);
            assert!(
                next.local.as_ref().unwrap().search_from <= next.local.as_ref().unwrap().nominal
            );
        }
    }

    #[test]
    fn m3_clock_watermarks_survive_edits_rebases_and_selector_switches() {
        let repeat = weekly(&[1, 2, 3, 4, 5, 6, 7], "08:00", "local");
        let zone = Fixed {
            hours: 0,
            identity: "old",
        };
        let empty = RetiredSlots::default();
        let saved = next_slot(&repeat, utc(2026, 1, 1, 0, 0), &empty, &zone).unwrap();
        let DueSelection::Due { mut retired, .. } =
            select_due(&repeat, &saved, utc(2026, 1, 3, 12, 0), &empty, &zone).unwrap()
        else {
            panic!("due")
        };
        retired.interval = Some(900_000);
        retired.utc = Some("2026-01-02T08:00".into());
        let changed_repeat = weekly(&[1, 2, 3, 4, 5, 6, 7], "07:00", "local");
        assert_eq!(
            next_slot(&changed_repeat, utc(2026, 1, 1, 0, 0), &retired, &zone)
                .unwrap()
                .utc_ms,
            utc(2026, 1, 4, 7, 0)
        );
        let changed = Fixed {
            hours: 0,
            identity: "new",
        };
        let DueSelection::Rebased {
            next,
            retired: rebased,
        } = select_due(&repeat, &saved, utc(2026, 1, 2, 0, 0), &retired, &changed).unwrap()
        else {
            panic!("rebase")
        };
        assert_eq!(next.utc_ms, utc(2026, 1, 4, 8, 0));
        assert_eq!(rebased, retired);
        let utc_repeat = weekly(&[1, 2, 3, 4, 5, 6, 7], "08:00", "UTC");
        assert_eq!(
            next_slot(&utc_repeat, utc(2026, 1, 1, 0, 0), &retired, &Unavailable)
                .unwrap()
                .utc_ms,
            utc(2026, 1, 3, 8, 0)
        );
        assert_eq!(
            next_slot(
                &Repeat::Interval { every_minutes: 5 },
                0,
                &retired,
                &Unavailable
            )
            .unwrap()
            .utc_ms,
            1_200_000
        );
    }

    #[test]
    fn m3_clock_long_downtime_does_not_replay_calendar_slots() {
        use std::cell::Cell;
        struct Counted(Cell<usize>);
        impl LocalZone for Counted {
            fn local_at(&self, ms: i64) -> Result<PrimitiveDateTime> {
                Fixed {
                    hours: 0,
                    identity: "counted",
                }
                .local_at(ms)
            }
            fn resolve(&self, local: PrimitiveDateTime) -> Result<Vec<i64>> {
                self.0.set(self.0.get() + 1);
                Fixed {
                    hours: 0,
                    identity: "counted",
                }
                .resolve(local)
            }
            fn stamp(&self, _: Date, _: Date) -> Result<(String, String)> {
                Ok(("counted".into(), "stable".into()))
            }
        }
        let zone = Counted(Cell::new(0));
        let repeat = weekly(&[1, 2, 3, 4, 5, 6, 7], "00:00", "local");
        let empty = RetiredSlots::default();
        let saved = next_slot(&repeat, utc(2020, 1, 1, 0, 0), &empty, &zone).unwrap();
        let DueSelection::Due { latest, next, .. } =
            select_due(&repeat, &saved, utc(2026, 12, 31, 0, 0), &empty, &zone).unwrap()
        else {
            panic!("latest due")
        };
        assert_eq!(latest.utc_ms, utc(2026, 12, 31, 0, 0));
        assert_eq!(next.utc_ms, utc(2027, 1, 1, 0, 0));
        assert!(zone.0.get() < 20, "must search from now, not replay years");
    }

    #[test]
    fn m3_clock_gap_horizon_and_rule_stamp_span_year_rollover() {
        struct YearGaps;
        impl LocalZone for YearGaps {
            fn local_at(&self, ms: i64) -> Result<PrimitiveDateTime> {
                Fixed {
                    hours: 0,
                    identity: "year-gaps",
                }
                .local_at(ms)
            }
            fn resolve(&self, local: PrimitiveDateTime) -> Result<Vec<i64>> {
                if local == civil(2026, 12, 31, 8, 0) || local == civil(2027, 1, 7, 8, 0) {
                    Ok(vec![])
                } else {
                    Fixed {
                        hours: 0,
                        identity: "year-gaps",
                    }
                    .resolve(local)
                }
            }
            fn stamp(&self, from: Date, through: Date) -> Result<(String, String)> {
                Ok((
                    "year-gaps".into(),
                    format!("{}-{}", from.year(), through.year()),
                ))
            }
        }
        let zone = YearGaps;
        let repeat = weekly(&[4], "08:00", "local");
        let empty = RetiredSlots::default();
        let saved = next_slot(&repeat, utc(2026, 12, 30, 0, 0), &empty, &zone).unwrap();
        assert_eq!(saved.utc_ms, utc(2027, 1, 14, 8, 0));
        let cursor = saved.local.as_ref().unwrap();
        assert_eq!(cursor.search_from, "2026-12-31T08:00");
        assert_eq!(cursor.nominal, "2027-01-14T08:00");
        assert_eq!(cursor.rules_fingerprint, "2026-2027");
        let DueSelection::Due { latest, next, .. } =
            select_due(&repeat, &saved, utc(2027, 1, 14, 9, 0), &empty, &zone).unwrap()
        else {
            panic!("year rollover is not a rebase")
        };
        assert_eq!(latest.key, saved.key);
        assert_eq!(next.utc_ms, utc(2027, 1, 21, 8, 0));
    }

    #[test]
    fn m3_clock_lookup_errors_are_not_silently_treated_as_gaps() {
        struct FailsAt(u8);
        impl LocalZone for FailsAt {
            fn local_at(&self, ms: i64) -> Result<PrimitiveDateTime> {
                if self.0 == 0 {
                    return Unavailable.local_at(ms);
                }
                Fixed {
                    hours: 0,
                    identity: "old",
                }
                .local_at(ms)
            }
            fn resolve(&self, local: PrimitiveDateTime) -> Result<Vec<i64>> {
                if self.0 == 1 {
                    return Unavailable.resolve(local);
                }
                Fixed {
                    hours: 0,
                    identity: "old",
                }
                .resolve(local)
            }
            fn stamp(&self, from: Date, through: Date) -> Result<(String, String)> {
                if self.0 == 2 {
                    return Unavailable.stamp(from, through);
                }
                Fixed {
                    hours: 0,
                    identity: "old",
                }
                .stamp(from, through)
            }
        }
        let repeat = weekly(&[1, 2, 3, 4, 5, 6, 7], "08:00", "local");
        let empty = RetiredSlots::default();
        let saved = next_slot(
            &repeat,
            utc(2026, 1, 1, 0, 0),
            &empty,
            &Fixed {
                hours: 0,
                identity: "old",
            },
        )
        .unwrap();
        for stage in 0..3 {
            assert!(next_slot(&repeat, utc(2026, 1, 1, 0, 0), &empty, &FailsAt(stage)).is_err());
            assert!(select_due(
                &repeat,
                &saved,
                utc(2026, 1, 2, 9, 0),
                &empty,
                &FailsAt(stage)
            )
            .is_err());
        }
    }

    #[test]
    fn slice312_daily_and_cron_parsing_and_next_slot() {
        let empty = RetiredSlots::default();
        // Daily round-trips and is a weekly repeat on every day.
        let daily = parse_repeat(&json!({"kind":"daily","time":"09:00","timezone":"UTC"})).unwrap();
        assert_eq!(daily.to_json(), json!({"kind":"daily","time":"09:00","timezone":"UTC"}));
        assert_eq!(
            next_slot(&daily, utc(2026, 1, 1, 10, 0), &empty, &Unavailable).unwrap().utc_ms,
            utc(2026, 1, 2, 9, 0)
        );
        assert_eq!(
            next_slot(&daily, utc(2026, 1, 1, 8, 0), &empty, &Unavailable).unwrap().utc_ms,
            utc(2026, 1, 1, 9, 0)
        );
        for value in [
            json!({"kind":"daily","time":"9:00","timezone":"UTC"}),
            json!({"kind":"daily","time":"24:00","timezone":"UTC"}),
            json!({"kind":"daily","time":"09:00","timezone":"utc"}),
            json!({"kind":"daily","time":"09:00","weekdays":[1]}),
            json!({"kind":"daily"}),
        ] {
            assert!(parse_repeat(&value).is_err(), "{value}");
        }
        // Cron round-trips; Monday 09:00, every 30 minutes, Feb 29.
        let monday = parse_repeat(&json!({"kind":"cron","expr":"0 9 * * 1","timezone":"UTC"})).unwrap();
        assert_eq!(monday.to_json(), json!({"kind":"cron","expr":"0 9 * * 1","timezone":"UTC"}));
        assert_eq!(
            next_slot(&monday, utc(2026, 1, 1, 0, 0), &empty, &Unavailable).unwrap().utc_ms,
            utc(2026, 1, 5, 9, 0)
        );
        let half = parse_repeat(&json!({"kind":"cron","expr":"*/30 * * * *","timezone":"UTC"})).unwrap();
        assert_eq!(
            next_slot(&half, utc(2026, 1, 1, 9, 5), &empty, &Unavailable).unwrap().utc_ms,
            utc(2026, 1, 1, 9, 30)
        );
        let leap = parse_repeat(&json!({"kind":"cron","expr":"0 0 29 2 *","timezone":"UTC"})).unwrap();
        assert_eq!(
            next_slot(&leap, utc(2026, 1, 1, 0, 0), &empty, &Unavailable).unwrap().utc_ms,
            utc(2028, 2, 29, 0, 0)
        );
        // Ranges, lists and steps; Sunday is 0 or 7.
        let listed = parse_repeat(&json!({"kind":"cron","expr":"0 8-10/2 * * 0,7","timezone":"UTC"})).unwrap();
        assert_eq!(
            next_slot(&listed, utc(2026, 1, 3, 0, 0), &empty, &Unavailable).unwrap().utc_ms,
            utc(2026, 1, 4, 8, 0)
        );
        for value in [
            json!({"kind":"cron","expr":"0 9 * *","timezone":"UTC"}),
            json!({"kind":"cron","expr":"60 9 * * *","timezone":"UTC"}),
            json!({"kind":"cron","expr":"0 24 * * *","timezone":"UTC"}),
            json!({"kind":"cron","expr":"0 9 32 * *","timezone":"UTC"}),
            json!({"kind":"cron","expr":"0 9 * 13 *","timezone":"UTC"}),
            json!({"kind":"cron","expr":"0 9 * * 8","timezone":"UTC"}),
            json!({"kind":"cron","expr":"*/0 * * * *","timezone":"UTC"}),
            json!({"kind":"cron","expr":"0 9 * * *","timezone":"UTC","extra":1}),
            json!({"kind":"cron","timezone":"UTC"}),
        ] {
            assert!(parse_repeat(&value).is_err(), "{value}");
        }
        // Cron due selection is latest-only and dedups via the
        // retired watermark, like weekly.
        let saved = next_slot(&monday, utc(2026, 1, 1, 0, 0), &empty, &Unavailable).unwrap();
        let DueSelection::Due { latest, next, retired } =
            select_due(&monday, &saved, utc(2026, 1, 19, 10, 0), &empty, &Unavailable).unwrap()
        else {
            panic!("due")
        };
        assert_eq!(rfc3339(latest.utc_ms), "2026-01-19T09:00:00.000Z");
        assert_eq!(rfc3339(next.utc_ms), "2026-01-26T09:00:00.000Z");
        assert!(matches!(
            select_due(&monday, &saved, utc(2026, 1, 19, 10, 0), &retired, &Unavailable).unwrap(),
            DueSelection::NotDue
        ));
        // Daily due selection follows the same latest-only rule.
        let saved = next_slot(&daily, utc(2026, 1, 1, 0, 0), &empty, &Unavailable).unwrap();
        let DueSelection::Due { latest, next, .. } =
            select_due(&daily, &saved, utc(2026, 1, 3, 12, 0), &empty, &Unavailable).unwrap()
        else {
            panic!("due")
        };
        assert_eq!(rfc3339(latest.utc_ms), "2026-01-03T09:00:00.000Z");
        assert_eq!(rfc3339(next.utc_ms), "2026-01-04T09:00:00.000Z");
    }

    #[test]
    fn m3_clock_interval_resume_keeps_new_cadence_beyond_off_grid_watermark() {
        let repeat = Repeat::Interval { every_minutes: 5 };
        let retired = RetiredSlots {
            interval: Some(900_001),
            ..RetiredSlots::default()
        };
        // Resume at 10 seconds: 310000, 610000 are retired; 910000 is first eligible.
        let saved = next_slot(&repeat, 10_000, &retired, &Unavailable).unwrap();
        assert_eq!(saved.utc_ms, 910_000);
        let DueSelection::Due { latest, next, .. } =
            select_due(&repeat, &saved, 1_600_000, &retired, &Unavailable).unwrap()
        else {
            panic!("due on the resumed cadence")
        };
        assert_eq!(latest.utc_ms, 1_510_000);
        assert_eq!(next.utc_ms, 1_810_000);
    }

    #[test]
    fn m3_clock_checked_ranges_invalid_direct_repeats_and_extreme_interval_span() {
        let empty = RetiredSlots::default();
        for repeat in [
            Repeat::Interval { every_minutes: 0 },
            Repeat::Interval {
                every_minutes: i64::MAX,
            },
            Repeat::Weekly {
                weekdays: vec![],
                hour: 8,
                minute: 0,
                timezone: Zone::Utc,
            },
            Repeat::Weekly {
                weekdays: vec![1, 1],
                hour: 8,
                minute: 0,
                timezone: Zone::Utc,
            },
            Repeat::Weekly {
                weekdays: vec![1],
                hour: 24,
                minute: 0,
                timezone: Zone::Utc,
            },
        ] {
            assert!(next_slot(&repeat, 0, &empty, &Unavailable).is_err());
        }
        let weekly = weekly(&[1], "08:00", "UTC");
        assert!(next_slot(&weekly, i64::MAX, &empty, &Unavailable).is_err());
        assert!(next_slot(&weekly, i64::MIN, &empty, &Unavailable).is_err());
        let repeat = Repeat::Interval { every_minutes: 5 };
        let saved = next_slot(&repeat, i64::MIN, &empty, &Unavailable).unwrap();
        let DueSelection::Due { latest, next, .. } =
            select_due(&repeat, &saved, i64::MAX - 600_000, &empty, &Unavailable).unwrap()
        else {
            panic!("wide arithmetic")
        };
        assert_eq!(latest.utc_ms, 9_223_372_036_854_124_192);
        assert_eq!(next.utc_ms, 9_223_372_036_854_424_192);
    }
}
