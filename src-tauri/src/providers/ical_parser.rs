//! HTTPS ICS / iCal feed fetcher & parser (Google Calendar, Outlook, iCloud private feeds).
//!
//! Supports DTSTART/DTEND with UTC, TZID (IANA + common Windows zone names), floating and
//! all-day values; RRULE expansion (DAILY / WEEKLY / MONTHLY / YEARLY with INTERVAL, COUNT,
//! UNTIL, BYDAY incl. ordinals, BYMONTHDAY); EXDATE; RECURRENCE-ID overrides; STATUS:CANCELLED.

use std::collections::{HashMap, HashSet};
use std::io::BufReader;

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc, Weekday};
use ical::IcalParser;
use ical::property::Property;
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CalendarEvent {
    pub uid: String,
    pub title: String,
    pub start: String,
    pub end: String,
    pub all_day: bool,
    pub location: Option<String>,
    pub url: Option<String>,
    pub calendar: Option<String>,
    /// Part of a repeating series (RRULE or an overridden occurrence): subscriptions, rent…
    pub recurring: bool,
}

#[derive(Debug, Clone, Copy)]
enum Zone {
    Utc,
    Named(chrono_tz::Tz),
    Local,
}

#[derive(Debug, Clone, Copy)]
struct EventTime {
    naive: NaiveDateTime,
    zone: Zone,
    all_day: bool,
}

impl EventTime {
    fn to_utc(self) -> DateTime<Utc> {
        match self.zone {
            Zone::Utc => Utc.from_utc_datetime(&self.naive),
            Zone::Named(tz) => tz
                .from_local_datetime(&self.naive)
                .earliest()
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|| Utc.from_utc_datetime(&self.naive)),
            Zone::Local => Local
                .from_local_datetime(&self.naive)
                .earliest()
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|| Utc.from_utc_datetime(&self.naive)),
        }
    }
    fn with_naive(self, naive: NaiveDateTime) -> EventTime {
        EventTime { naive, ..self }
    }
}

/// Windows zone names Outlook emits in TZID -> IANA.
fn windows_zone(name: &str) -> Option<&'static str> {
    Some(match name {
        "Pacific Standard Time" => "America/Los_Angeles",
        "Mountain Standard Time" => "America/Denver",
        "US Mountain Standard Time" => "America/Phoenix",
        "Central Standard Time" => "America/Chicago",
        "Eastern Standard Time" => "America/New_York",
        "Atlantic Standard Time" => "America/Halifax",
        "Alaskan Standard Time" => "America/Anchorage",
        "Hawaiian Standard Time" => "Pacific/Honolulu",
        "GMT Standard Time" => "Europe/London",
        "Greenwich Standard Time" => "Atlantic/Reykjavik",
        "W. Europe Standard Time" => "Europe/Berlin",
        "Romance Standard Time" => "Europe/Paris",
        "Central Europe Standard Time" => "Europe/Budapest",
        "Central European Standard Time" => "Europe/Warsaw",
        "E. Europe Standard Time" => "Europe/Chisinau",
        "FLE Standard Time" => "Europe/Kiev",
        "GTB Standard Time" => "Europe/Bucharest",
        "Russian Standard Time" => "Europe/Moscow",
        "Turkey Standard Time" => "Europe/Istanbul",
        "Israel Standard Time" => "Asia/Jerusalem",
        "Egypt Standard Time" => "Africa/Cairo",
        "South Africa Standard Time" => "Africa/Johannesburg",
        "Morocco Standard Time" => "Africa/Casablanca",
        "W. Central Africa Standard Time" => "Africa/Lagos",
        "Arabian Standard Time" => "Asia/Dubai",
        "Arab Standard Time" => "Asia/Riyadh",
        "India Standard Time" => "Asia/Kolkata",
        "Pakistan Standard Time" => "Asia/Karachi",
        "Bangladesh Standard Time" => "Asia/Dhaka",
        "SE Asia Standard Time" => "Asia/Bangkok",
        "China Standard Time" => "Asia/Shanghai",
        "Singapore Standard Time" => "Asia/Singapore",
        "Taipei Standard Time" => "Asia/Taipei",
        "Tokyo Standard Time" => "Asia/Tokyo",
        "Korea Standard Time" => "Asia/Seoul",
        "AUS Eastern Standard Time" => "Australia/Sydney",
        "E. Australia Standard Time" => "Australia/Brisbane",
        "Cen. Australia Standard Time" => "Australia/Adelaide",
        "W. Australia Standard Time" => "Australia/Perth",
        "New Zealand Standard Time" => "Pacific/Auckland",
        "SA Pacific Standard Time" => "America/Bogota",
        "Pacific SA Standard Time" => "America/Santiago",
        "E. South America Standard Time" => "America/Sao_Paulo",
        "Argentina Standard Time" => "America/Buenos_Aires",
        "Mexico Standard Time" | "Central Standard Time (Mexico)" => "America/Mexico_City",
        "Canada Central Standard Time" => "America/Regina",
        "UTC" | "Coordinated Universal Time" => "UTC",
        _ => return None,
    })
}

fn param<'a>(prop: &'a Property, name: &str) -> Option<&'a str> {
    prop.params.as_ref()?.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).and_then(|(_, v)| v.first()).map(|s| s.as_str())
}

fn zone_for(tzid: Option<&str>) -> Zone {
    let Some(raw) = tzid else { return Zone::Local };
    let id = raw.trim_matches('"').trim_start_matches('/');
    if let Ok(tz) = id.parse::<chrono_tz::Tz>() {
        return Zone::Named(tz);
    }
    if let Some(iana) = windows_zone(id) {
        if let Ok(tz) = iana.parse::<chrono_tz::Tz>() {
            return Zone::Named(tz);
        }
    }
    Zone::Local
}

fn parse_value(value: &str, tzid: Option<&str>, date_only_hint: bool) -> Option<EventTime> {
    let v = value.trim();
    if date_only_hint || v.len() == 8 {
        let date_str = if v.len() >= 8 { v.get(..8)? } else { v };
        let date = NaiveDate::parse_from_str(date_str, "%Y%m%d").ok()?;
        return Some(EventTime { naive: date.and_time(NaiveTime::MIN), zone: Zone::Local, all_day: true });
    }
    if let Some(stripped) = v.strip_suffix('Z') {
        let naive = NaiveDateTime::parse_from_str(stripped, "%Y%m%dT%H%M%S").ok()?;
        return Some(EventTime { naive, zone: Zone::Utc, all_day: false });
    }
    let naive = NaiveDateTime::parse_from_str(v, "%Y%m%dT%H%M%S")
        .or_else(|_| NaiveDateTime::parse_from_str(v, "%Y%m%dT%H%M"))
        .ok()?;
    Some(EventTime { naive, zone: zone_for(tzid), all_day: false })
}

fn parse_prop_time(prop: &Property) -> Option<EventTime> {
    let value = prop.value.as_deref()?;
    let date_only = param(prop, "VALUE").map(|v| v.eq_ignore_ascii_case("DATE")).unwrap_or(false);
    parse_value(value, param(prop, "TZID"), date_only)
}

/// ISO-8601 duration like "PT1H30M", "P1D", "-PT15M".
fn parse_duration(raw: &str) -> Option<Duration> {
    let (neg, body) = match raw.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, raw.trim_start_matches('+')),
    };
    let body = body.strip_prefix('P')?;
    let mut total = Duration::zero();
    let mut num = String::new();
    let mut in_time = false;
    for c in body.chars() {
        match c {
            'T' => in_time = true,
            '0'..='9' => num.push(c),
            _ => {
                let n: i64 = num.parse().ok()?;
                num.clear();
                let part = match (c, in_time) {
                    ('W', _) => Duration::try_weeks(n)?,
                    ('D', _) => Duration::try_days(n)?,
                    ('H', true) => Duration::try_hours(n)?,
                    ('M', true) => Duration::try_minutes(n)?,
                    ('S', true) => Duration::try_seconds(n)?,
                    _ => return None,
                };
                total = total.checked_add(&part)?;
            }
        }
    }
    if !num.is_empty() {
        return None;
    }
    if neg { Duration::zero().checked_sub(&total) } else { Some(total) }
}

fn unescape(text: &str) -> String {
    text.replace("\\n", " ").replace("\\N", " ").replace("\\,", ",").replace("\\;", ";").replace("\\\\", "\\")
}

fn first_link(text: &str) -> Option<String> {
    let start = text.find("https://")?;
    let rest = &text[start..];
    let end = rest.find(|c: char| c.is_whitespace() || c == '<' || c == '>' || c == '"' || c == '\\').unwrap_or(rest.len());
    Some(rest[..end].to_string())
}

#[derive(Debug)]
struct RRule {
    freq: String,
    interval: i64,
    count: Option<u32>,
    until: Option<DateTime<Utc>>,
    by_day: Vec<(i32, Weekday)>,
    by_month_day: Vec<i32>,
    by_month: Vec<u32>,
    wkst: Weekday,
}

impl Default for RRule {
    fn default() -> Self {
        Self {
            freq: String::new(),
            interval: 1,
            count: None,
            until: None,
            by_day: Vec::new(),
            by_month_day: Vec::new(),
            by_month: Vec::new(),
            wkst: Weekday::Mon,
        }
    }
}

fn weekday(code: &str) -> Option<Weekday> {
    Some(match code {
        "MO" => Weekday::Mon,
        "TU" => Weekday::Tue,
        "WE" => Weekday::Wed,
        "TH" => Weekday::Thu,
        "FR" => Weekday::Fri,
        "SA" => Weekday::Sat,
        "SU" => Weekday::Sun,
        _ => return None,
    })
}

fn parse_rrule(raw: &str, start: &EventTime) -> Option<RRule> {
    let mut rule = RRule { interval: 1, ..Default::default() };
    for part in raw.split(';') {
        let (k, v) = part.split_once('=')?;
        match k.to_ascii_uppercase().as_str() {
            "FREQ" => rule.freq = v.to_ascii_uppercase(),
            "INTERVAL" => rule.interval = v.parse().unwrap_or(1).max(1),
            "COUNT" => rule.count = v.parse().ok(),
            "UNTIL" => {
                rule.until = parse_value(v, None, v.len() == 8).and_then(|t| {
                    let t = if t.all_day {
                        let end_of_day = Duration::try_days(1)?.checked_sub(&Duration::try_seconds(1)?)?;
                        t.with_naive(t.naive.checked_add_signed(end_of_day)?)
                    } else {
                        t
                    };
                    let t = if matches!(t.zone, Zone::Local) && !v.ends_with('Z') { EventTime { zone: start.zone, ..t } } else { t };
                    Some(t.to_utc())
                })
            }
            "BYDAY" => {
                for item in v.split(',') {
                    let item = item.trim();
                    if item.len() < 2 {
                        continue;
                    }
                    let split_at = item.len() - 2;
                    if !item.is_char_boundary(split_at) {
                        continue;
                    }
                    let (ord, code) = item.split_at(split_at);
                    if let Some(day) = weekday(code) {
                        rule.by_day.push((ord.parse::<i32>().unwrap_or(0), day));
                    }
                }
            }
            "BYMONTHDAY" => rule.by_month_day = v.split(',').filter_map(|d| d.parse().ok()).collect(),
            "BYMONTH" => {
                rule.by_month = v
                    .split(',')
                    .filter_map(|m| m.trim().parse::<u32>().ok())
                    .filter(|m| (1..=12).contains(m))
                    .collect();
            }
            "WKST" => {
                if let Some(w) = weekday(v.trim()) {
                    rule.wkst = w;
                }
            }
            _ => {}
        }
    }
    if rule.freq.is_empty() { None } else { Some(rule) }
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = if month == 12 {
        match year.checked_add(1) {
            Some(y) => (y, 1),
            None => return 31,
        }
    } else {
        (year, month + 1)
    };
    NaiveDate::from_ymd_opt(ny, nm, 1).and_then(|d| d.pred_opt()).map(|d| d.day()).unwrap_or(30)
}

fn nth_weekday(year: i32, month: u32, ord: i32, day: Weekday) -> Option<NaiveDate> {
    if ord > 0 {
        let first = NaiveDate::from_ymd_opt(year, month, 1)?;
        let offset = (7 + day.num_days_from_monday() as i64 - first.weekday().num_days_from_monday() as i64) % 7;
        let weeks = (ord as i64).checked_sub(1)?.checked_mul(7)?;
        let days = offset.checked_add(weeks)?;
        let date = first.checked_add_signed(Duration::try_days(days)?)?;
        (date.month() == month).then_some(date)
    } else if ord < 0 {
        let last = NaiveDate::from_ymd_opt(year, month, days_in_month(year, month))?;
        let offset = (7 + last.weekday().num_days_from_monday() as i64 - day.num_days_from_monday() as i64) % 7;
        let weeks = (-(ord as i64)).checked_sub(1)?.checked_mul(7)?;
        let days = offset.checked_add(weeks)?;
        let date = last.checked_sub_signed(Duration::try_days(days)?)?;
        (date.month() == month).then_some(date)
    } else {
        None
    }
}

fn add_months(year: i32, month: u32, add: i64) -> Option<(i32, u32)> {
    let total = (year as i64).checked_mul(12)?.checked_add(month as i64 - 1)?.checked_add(add)?;
    let new_year = i32::try_from(total.div_euclid(12)).ok()?;
    let new_month = total.rem_euclid(12) as u32 + 1;
    Some((new_year, new_month))
}

/// Occurrence start times (in event-local wall time) between dtstart and `window_end`.
fn expand(start: &EventTime, rule: &RRule, window_end: DateTime<Utc>) -> Vec<EventTime> {
    const MAX_ITER: usize = 20_000;
    let mut out = Vec::new();
    let time = start.naive.time();
    let date0 = start.naive.date();
    let mut emitted: u32 = 0;
    let mut push = |date: NaiveDate, out: &mut Vec<EventTime>| -> bool {
        let candidate = start.with_naive(date.and_time(time));
        if candidate.naive < start.naive {
            return true;
        }
        let utc = candidate.to_utc();
        if let Some(until) = rule.until {
            if utc > until {
                return false;
            }
        }
        if let Some(count) = rule.count {
            if emitted >= count {
                return false;
            }
        }
        if utc > window_end {
            return false;
        }
        emitted += 1;
        out.push(candidate);
        true
    };

    match rule.freq.as_str() {
        "DAILY" => {
            for i in 0..MAX_ITER {
                let Some(delta) = (i as i64).checked_mul(rule.interval).and_then(Duration::try_days) else {
                    break;
                };
                let Some(date) = date0.checked_add_signed(delta) else {
                    break;
                };
                if !push(date, &mut out) {
                    break;
                }
            }
        }
        "WEEKLY" => {
            let days: Vec<Weekday> =
                if rule.by_day.is_empty() { vec![date0.weekday()] } else { rule.by_day.iter().map(|(_, d)| *d).collect() };
            let wkst_idx = rule.wkst.num_days_from_monday() as i64;
            let day_offset = |d: Weekday| (d.num_days_from_monday() as i64 - wkst_idx).rem_euclid(7);
            let mut offsets: Vec<i64> = days.iter().map(|d| day_offset(*d)).collect();
            offsets.sort_unstable();
            offsets.dedup();
            let Some(week0_offset) = Duration::try_days(day_offset(date0.weekday())) else {
                return out;
            };
            let Some(week0) = date0.checked_sub_signed(week0_offset) else {
                return out;
            };
            'weeks: for w in 0..MAX_ITER {
                let Some(weeks_delta) = (w as i64).checked_mul(rule.interval).and_then(Duration::try_weeks) else {
                    break 'weeks;
                };
                let Some(week) = week0.checked_add_signed(weeks_delta) else {
                    break 'weeks;
                };
                for off in &offsets {
                    let Some(off_delta) = Duration::try_days(*off) else {
                        break 'weeks;
                    };
                    let Some(date) = week.checked_add_signed(off_delta) else {
                        break 'weeks;
                    };
                    if !push(date, &mut out) {
                        break 'weeks;
                    }
                }
            }
        }
        "MONTHLY" => {
            'months: for m in 0..MAX_ITER {
                let Some(month_delta) = (m as i64).checked_mul(rule.interval) else {
                    break 'months;
                };
                let Some((y, mo)) = add_months(date0.year(), date0.month(), month_delta) else {
                    break 'months;
                };
                let mut dates: Vec<NaiveDate> = Vec::new();
                if !rule.by_month_day.is_empty() {
                    for &d in &rule.by_month_day {
                        let dim = days_in_month(y, mo) as i32;
                        let day = if d < 0 { dim.saturating_add(d).saturating_add(1) } else { d };
                        if day >= 1 && day <= dim {
                            if let Some(date) = NaiveDate::from_ymd_opt(y, mo, day as u32) {
                                dates.push(date);
                            }
                        }
                    }
                } else if !rule.by_day.is_empty() {
                    for &(ord, wd) in &rule.by_day {
                        if ord != 0 {
                            if let Some(date) = nth_weekday(y, mo, ord, wd) {
                                dates.push(date);
                            }
                        } else {
                            for n in 1..=5 {
                                if let Some(date) = nth_weekday(y, mo, n, wd) {
                                    dates.push(date);
                                }
                            }
                        }
                    }
                } else if let Some(date) = NaiveDate::from_ymd_opt(y, mo, date0.day()) {
                    dates.push(date);
                }
                dates.sort_unstable();
                for date in dates {
                    if !push(date, &mut out) {
                        break 'months;
                    }
                }
                if NaiveDate::from_ymd_opt(y, mo, 1).map(|d| d.and_time(time)).is_some_and(|d| {
                    start.with_naive(d).to_utc() > window_end
                }) {
                    break;
                }
            }
        }
        "YEARLY" => {
            let mut months: Vec<u32> = if rule.by_month.is_empty() { vec![date0.month()] } else { rule.by_month.clone() };
            months.sort_unstable();
            months.dedup();
            'years: for i in 0..MAX_ITER.min(500) {
                let Some(year_offset) = (i as i64).checked_mul(rule.interval).and_then(|v| i32::try_from(v).ok()) else {
                    break;
                };
                let Some(year) = date0.year().checked_add(year_offset) else {
                    break;
                };
                let mut dates: Vec<NaiveDate> = Vec::new();
                for &mo in &months {
                    if !rule.by_month_day.is_empty() {
                        let dim = days_in_month(year, mo) as i32;
                        for &d in &rule.by_month_day {
                            let day = if d < 0 { dim.saturating_add(d).saturating_add(1) } else { d };
                            if day >= 1 && day <= dim {
                                if let Some(date) = NaiveDate::from_ymd_opt(year, mo, day as u32) {
                                    dates.push(date);
                                }
                            }
                        }
                    } else if !rule.by_day.is_empty() {
                        for &(ord, wd) in &rule.by_day {
                            if ord != 0 {
                                if let Some(date) = nth_weekday(year, mo, ord, wd) {
                                    dates.push(date);
                                }
                            } else {
                                for n in 1..=5 {
                                    if let Some(date) = nth_weekday(year, mo, n, wd) {
                                        dates.push(date);
                                    }
                                }
                            }
                        }
                    } else if let Some(date) = NaiveDate::from_ymd_opt(year, mo, date0.day()) {
                        dates.push(date);
                    }
                }
                dates.sort_unstable();
                dates.dedup();
                for date in dates {
                    if !push(date, &mut out) {
                        break 'years;
                    }
                }
                if NaiveDate::from_ymd_opt(year, 1, 1)
                    .map(|d| d.and_time(time))
                    .is_some_and(|d| start.with_naive(d).to_utc() > window_end)
                {
                    break;
                }
            }
        }
        _ => out.push(*start),
    }
    out
}

struct RawEvent {
    uid: String,
    title: String,
    start: EventTime,
    end: Option<EventTime>,
    duration: Option<Duration>,
    rrule: Option<String>,
    exdates: Vec<DateTime<Utc>>,
    recurrence_id: Option<DateTime<Utc>>,
    location: Option<String>,
    url: Option<String>,
    cancelled: bool,
}

fn to_raw(props: &[Property]) -> Option<RawEvent> {
    let mut ev = RawEvent {
        uid: String::new(),
        title: "(No title)".into(),
        start: EventTime { naive: NaiveDateTime::MIN, zone: Zone::Utc, all_day: false },
        end: None,
        duration: None,
        rrule: None,
        exdates: Vec::new(),
        recurrence_id: None,
        location: None,
        url: None,
        cancelled: false,
    };
    let mut has_start = false;
    let mut description = String::new();
    for p in props {
        let value = p.value.clone().unwrap_or_default();
        match p.name.to_ascii_uppercase().as_str() {
            "UID" => ev.uid = value,
            "SUMMARY" => ev.title = unescape(&value),
            "DTSTART" => {
                if let Some(t) = parse_prop_time(p) {
                    ev.start = t;
                    has_start = true;
                }
            }
            "DTEND" => ev.end = parse_prop_time(p),
            "DURATION" => ev.duration = parse_duration(&value),
            "RRULE" => ev.rrule = Some(value),
            "EXDATE" => {
                for part in value.split(',') {
                    let date_only = param(p, "VALUE").map(|v| v.eq_ignore_ascii_case("DATE")).unwrap_or(false);
                    if let Some(t) = parse_value(part, param(p, "TZID"), date_only) {
                        ev.exdates.push(t.to_utc());
                    }
                }
            }
            "RECURRENCE-ID" => ev.recurrence_id = parse_prop_time(p).map(|t| t.to_utc()),
            "LOCATION" => ev.location = Some(unescape(&value)).filter(|s| !s.is_empty()),
            "URL" => ev.url = Some(value).filter(|s| !s.is_empty()),
            "DESCRIPTION" => description = value,
            "STATUS" => ev.cancelled = value.eq_ignore_ascii_case("CANCELLED"),
            _ => {}
        }
    }
    if ev.url.is_none() {
        ev.url = ev.location.as_deref().and_then(first_link).or_else(|| first_link(&description));
    }
    if ev.uid.is_empty() {
        ev.uid = format!("{}-{}", ev.title, ev.start.naive);
    }
    has_start.then_some(ev)
}

/// Parse one ICS document into concrete occurrences overlapping [now - 1h, now + days].
pub fn parse_ics(text: &str, days_ahead: i64) -> Result<Vec<CalendarEvent>, String> {
    let now = Utc::now();
    let window_start = now - Duration::hours(1);
    let window_end = Duration::try_days(days_ahead)
        .and_then(|d| now.checked_add_signed(d))
        .unwrap_or(DateTime::<Utc>::MAX_UTC);
    let mut out = Vec::new();

    for calendar in IcalParser::new(BufReader::new(text.as_bytes())) {
        let calendar = calendar.map_err(|e| format!("invalid ICS: {e}"))?;
        let cal_name = calendar
            .properties
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case("X-WR-CALNAME"))
            .and_then(|p| p.value.clone());

        let raws: Vec<RawEvent> = calendar.events.iter().filter_map(|e| to_raw(&e.properties)).collect();
        let overridden: HashSet<(String, i64)> = raws
            .iter()
            .filter_map(|r| r.recurrence_id.map(|rid| (r.uid.clone(), rid.timestamp())))
            .collect();

        for raw in &raws {
            if raw.cancelled {
                continue;
            }
            let length = match (raw.end, raw.duration) {
                (Some(end), _) => end.to_utc() - raw.start.to_utc(),
                (None, Some(d)) => d,
                (None, None) if raw.start.all_day => Duration::days(1),
                _ => Duration::zero(),
            };
            let starts: Vec<EventTime> = match (&raw.rrule, raw.recurrence_id) {
                (Some(rule), None) => match parse_rrule(rule, &raw.start) {
                    Some(r) => expand(&raw.start, &r, window_end),
                    None => vec![raw.start],
                },
                _ => vec![raw.start],
            };
            let exdates: HashSet<i64> = raw.exdates.iter().map(|d| d.timestamp()).collect();
            for occ in starts {
                let start = occ.to_utc();
                let Some(end) = start.checked_add_signed(length) else {
                    continue;
                };
                if end < window_start || start > window_end || exdates.contains(&start.timestamp()) {
                    continue;
                }
                if raw.recurrence_id.is_none() && raw.rrule.is_some() && overridden.contains(&(raw.uid.clone(), start.timestamp())) {
                    continue;
                }
                out.push(CalendarEvent {
                    uid: format!("{}@{}", raw.uid, start.timestamp()),
                    title: raw.title.clone(),
                    start: start.to_rfc3339(),
                    end: end.to_rfc3339(),
                    all_day: occ.all_day,
                    location: raw.location.clone(),
                    url: raw.url.clone(),
                    calendar: cal_name.clone(),
                    recurring: raw.rrule.is_some() || raw.recurrence_id.is_some(),
                });
            }
        }
    }
    Ok(out)
}

/// Fetch every configured feed (newline / whitespace separated; webcal:// accepted) and merge.
pub async fn fetch_all(client: &reqwest::Client, urls: &str) -> Result<Vec<CalendarEvent>, String> {
    let mut events = Vec::new();
    let mut errors = Vec::new();
    let mut seen: HashMap<String, ()> = HashMap::new();
    for raw in urls.lines().flat_map(|line| line.split_whitespace()) {
        let url = if let Some(rest) = raw.strip_prefix("webcal://") { format!("https://{rest}") } else { raw.to_string() };
        if !url.starts_with("https://") {
            errors.push("only https:// (or webcal://) feeds are allowed".to_string());
            continue;
        }
        if seen.insert(url.clone(), ()).is_some() {
            continue;
        }
        match client.get(&url).send().await {
            Ok(resp) if resp.status().is_success() => match resp.text().await {
                Ok(text) => match parse_ics(&text, 14) {
                    Ok(mut list) => events.append(&mut list),
                    Err(e) => errors.push(e),
                },
                Err(e) => errors.push(e.to_string()),
            },
            Ok(resp) => errors.push(format!("feed returned HTTP {}", resp.status().as_u16())),
            Err(e) => errors.push(e.to_string()),
        }
    }
    if events.is_empty() && !errors.is_empty() {
        return Err(errors.join("; "));
    }
    events.sort_by(|a, b| a.start.cmp(&b.start));
    events.truncate(100);
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weekly_rrule_expands() {
        let start = (Utc::now() - Duration::days(7)).format("%Y%m%dT%H%M%SZ").to_string();
        let ics = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:a\r\nSUMMARY:Standup\r\nDTSTART:{start}\r\nDURATION:PT15M\r\nRRULE:FREQ=WEEKLY;COUNT=10\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        );
        let events = parse_ics(&ics, 14).unwrap();
        assert!(events.len() >= 2, "expected at least two upcoming occurrences, got {}", events.len());
        assert!(events.iter().all(|e| e.title == "Standup"));
    }

    #[test]
    fn tzid_and_all_day() {
        let tomorrow = (Local::now() + Duration::days(1)).format("%Y%m%d").to_string();
        let ics = format!(
            "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:b\r\nSUMMARY:Netflix subscription renewal\r\nDTSTART;VALUE=DATE:{tomorrow}\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:c\r\nSUMMARY:Review\r\nDTSTART;TZID=Pacific Standard Time:{tomorrow}T090000\r\nDTEND;TZID=Pacific Standard Time:{tomorrow}T100000\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        );
        let events = parse_ics(&ics, 14).unwrap();
        assert_eq!(events.len(), 2);
        assert!(events.iter().any(|e| e.all_day));
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("PT1H30M"), Some(Duration::minutes(90)));
        assert_eq!(parse_duration("P1D"), Some(Duration::days(1)));
        assert_eq!(parse_duration("-PT15M"), Some(Duration::minutes(-15)));
        assert_eq!(parse_duration("P999999999999W"), None);
        assert_eq!(parse_duration("P99999999999999999999D"), None);
    }

    #[test]
    fn multibyte_utf8_does_not_panic() {
        let today = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
        let ics = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\n\
             BEGIN:VEVENT\r\nUID:utf8-date\r\nSUMMARY:BadDate\r\nDTSTART;VALUE=DATE:2026012\u{00e9}\r\nEND:VEVENT\r\n\
             BEGIN:VEVENT\r\nUID:utf8-emoji\r\nSUMMARY:EmojiDate\r\nDTSTART;VALUE=DATE:\u{1F389}\u{1F389}\u{1F389}\r\nEND:VEVENT\r\n\
             BEGIN:VEVENT\r\nUID:utf8-byday\r\nSUMMARY:EmojiByDay\r\nDTSTART:{today}\r\nDURATION:PT10M\r\nRRULE:FREQ=WEEKLY;BYDAY=\u{1F389},1\u{00e9},MO;COUNT=2\r\nEND:VEVENT\r\n\
             END:VCALENDAR\r\n"
        );
        let events = parse_ics(&ics, 30).unwrap();
        assert!(events.iter().all(|e| e.title == "EmojiByDay"));
    }

    #[test]
    fn extreme_intervals_and_durations_do_not_panic() {
        let start = Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
        for freq in ["DAILY", "WEEKLY", "MONTHLY", "YEARLY"] {
            let ics = format!(
                "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:ext-{freq}\r\nSUMMARY:{freq}\r\nDTSTART:{start}\r\nDURATION:P999999999999W\r\nRRULE:FREQ={freq};INTERVAL=999999999999999999\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
            );
            let events = parse_ics(&ics, 14).unwrap();
            assert_eq!(events.len(), 1, "expected initial occurrence for {freq}");
            assert_eq!(events[0].title, freq);
        }

        // Duration that fits in chrono::Duration but overflows DateTime<Utc>::checked_add_signed.
        let ics_dt_overflow = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:dt-overflow\r\nSUMMARY:Overflow\r\nDTSTART:{start}\r\nDURATION:P20000000W\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        );
        let events = parse_ics(&ics_dt_overflow, 14).unwrap();
        assert!(events.is_empty());
    }

    #[test]
    fn yearly_bymonth_byday_and_weekly_wkst_expand_accurately() {
        // 4th Thursday of November (Thanksgiving): 2025-11-27 -> 2026-11-26.
        let start = EventTime {
            naive: NaiveDate::from_ymd_opt(2025, 11, 27).unwrap().and_hms_opt(12, 0, 0).unwrap(),
            zone: Zone::Utc,
            all_day: false,
        };
        let rule = parse_rrule("FREQ=YEARLY;BYMONTH=11;BYDAY=4TH;COUNT=2", &start).unwrap();
        let occ = expand(&start, &rule, Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap());
        assert_eq!(occ.len(), 2);
        assert_eq!(occ[0].naive.date(), NaiveDate::from_ymd_opt(2025, 11, 27).unwrap());
        assert_eq!(occ[1].naive.date(), NaiveDate::from_ymd_opt(2026, 11, 26).unwrap());

        // WKST=SU: starting Sunday 2026-01-04 with INTERVAL=2;BYDAY=SU,TU must hit Tue Jan 6 in the SAME week.
        let sun = EventTime {
            naive: NaiveDate::from_ymd_opt(2026, 1, 4).unwrap().and_hms_opt(9, 0, 0).unwrap(),
            zone: Zone::Utc,
            all_day: false,
        };
        let wrule = parse_rrule("FREQ=WEEKLY;INTERVAL=2;BYDAY=SU,TU;WKST=SU;COUNT=3", &sun).unwrap();
        let wocc = expand(&sun, &wrule, Utc.with_ymd_and_hms(2026, 2, 1, 0, 0, 0).unwrap());
        let dates: Vec<NaiveDate> = wocc.iter().map(|o| o.naive.date()).collect();
        assert_eq!(
            dates,
            vec![
                NaiveDate::from_ymd_opt(2026, 1, 4).unwrap(),
                NaiveDate::from_ymd_opt(2026, 1, 6).unwrap(),
                NaiveDate::from_ymd_opt(2026, 1, 18).unwrap(),
            ]
        );
    }
}
