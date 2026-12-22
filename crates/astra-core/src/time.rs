use std::collections::HashMap;

use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveDateTime, TimeZone, Timelike, Utc};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

/// Normalizes 10-digit Unix timestamps in seconds (`1_000_000_000..10_000_000_000`,
/// i.e. 2001-09-09 .. 2286-11-20) into UTC Unix milliseconds, leaving `0`, small synthetic
/// counters, and 13-digit millisecond timestamps unchanged.
pub fn normalize_epoch_to_ms(raw: i64) -> i64 {
    if (1_000_000_000..10_000_000_000).contains(&raw) {
        raw.saturating_mul(1_000)
    } else {
        raw
    }
}

fn normalize_epoch_f64_to_ms(raw: f64) -> i64 {
    if (1_000_000_000.0..10_000_000_000.0).contains(&raw) {
        (raw * 1_000.0).round() as i64
    } else {
        raw.round() as i64
    }
}

/// Parses an ISO-8601 / RFC-3339 / SQLite datetime or numeric string strictly as UTC Unix milliseconds.
///
/// If an older SQLite cache entry or external payload contains a naive ISO-8601 / SQLite timestamp
/// without a `Z` suffix or explicit timezone offset (e.g. `"2026-12-22T07:54:12"` or
/// `"2026-12-22 07:54:12.345"`), it is interpreted strictly as UTC (`+00:00`).
pub fn parse_utc_timestamp_str(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(n) = s.parse::<i64>() {
        return Some(normalize_epoch_to_ms(n));
    }
    if s.bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.'))
        && let Ok(f) = s.parse::<f64>()
        && f.is_finite()
    {
        return Some(normalize_epoch_f64_to_ms(f));
    }

    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp_millis());
    }

    const OFFSET_FORMATS: &[&str] = &[
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M:%S%.f%z",
        "%Y-%m-%d %H:%M:%S%.f%z",
        "%Y-%m-%dT%H:%M%:z",
        "%Y-%m-%d %H:%M%:z",
        "%Y-%m-%dT%H:%M%z",
        "%Y-%m-%d %H:%M%z",
    ];
    for fmt in OFFSET_FORMATS {
        if let Ok(dt) = DateTime::parse_from_str(s, fmt) {
            return Some(dt.timestamp_millis());
        }
    }

    if let Some(stripped_z) = s.strip_suffix('Z').or_else(|| s.strip_suffix('z')) {
        return parse_naive_as_utc_ms(stripped_z.trim());
    }

    parse_naive_as_utc_ms(s)
}

fn parse_naive_as_utc_ms(s: &str) -> Option<i64> {
    const NAIVE_DT_FORMATS: &[&str] = &[
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ];
    for fmt in NAIVE_DT_FORMATS {
        if let Ok(ndt) = NaiveDateTime::parse_from_str(s, fmt) {
            return Some(ndt.and_utc().timestamp_millis());
        }
    }
    if let Ok(nd) = NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return nd
            .and_hms_opt(0, 0, 0)
            .map(|ndt| ndt.and_utc().timestamp_millis());
    }
    None
}

/// Parses a `serde_json::Value` (number, numeric string, ISO-8601 with `Z`/offset, or naive UTC ISO)
/// into UTC Unix milliseconds, normalizing 10-digit Unix seconds into milliseconds.
pub fn parse_utc_timestamp_value(val: &Value) -> Option<i64> {
    match val {
        Value::Null => None,
        Value::Number(n) => n
            .as_i64()
            .map(normalize_epoch_to_ms)
            .or_else(|| {
                n.as_u64()
                    .and_then(|u| i64::try_from(u).ok())
                    .map(normalize_epoch_to_ms)
            })
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.is_finite())
                    .map(normalize_epoch_f64_to_ms)
            }),
        Value::String(s) => parse_utc_timestamp_str(s),
        _ => None,
    }
}

/// Serde deserializer for non-optional UTC Unix millisecond fields (`0` when `null`/missing/empty).
pub fn de_utc_ts_ms<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    Ok(val
        .as_ref()
        .and_then(parse_utc_timestamp_value)
        .unwrap_or(0))
}

/// Serde deserializer for optional UTC Unix millisecond fields (`None` when `null`/missing/empty).
pub fn de_opt_utc_ts_ms<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    Ok(val.as_ref().and_then(parse_utc_timestamp_value))
}

/// Serde deserializer for `HashMap<String, i64>` maps of UTC timestamps (`null` -> empty map).
pub fn de_utc_ts_ms_map<'de, D>(deserializer: D) -> Result<HashMap<String, i64>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<HashMap<String, Value>>::deserialize(deserializer)?;
    let Some(raw) = opt else {
        return Ok(HashMap::new());
    };
    Ok(raw
        .into_iter()
        .map(|(k, v)| (k, parse_utc_timestamp_value(&v).unwrap_or(0)))
        .collect())
}

/// Serde deserializer for `HashMap<String, HashMap<String, i64>>` nested maps of UTC timestamps.
pub fn de_utc_ts_ms_nested_map<'de, D>(
    deserializer: D,
) -> Result<HashMap<String, HashMap<String, i64>>, D::Error>
where
    D: Deserializer<'de>,
{
    let opt = Option::<HashMap<String, Option<HashMap<String, Value>>>>::deserialize(deserializer)?;
    let Some(raw) = opt else {
        return Ok(HashMap::new());
    };
    Ok(raw
        .into_iter()
        .map(|(ch, inner_opt)| {
            let parsed_inner = inner_opt
                .unwrap_or_default()
                .into_iter()
                .map(|(uid, v)| (uid, parse_utc_timestamp_value(&v).unwrap_or(0)))
                .collect();
            (ch, parsed_inner)
        })
        .collect())
}

pub fn ru_month_genitive(month: u32) -> &'static str {
    match month {
        1 => "января",
        2 => "февраля",
        3 => "марта",
        4 => "апреля",
        5 => "мая",
        6 => "июня",
        7 => "июля",
        8 => "августа",
        9 => "сентября",
        10 => "октября",
        11 => "ноября",
        _ => "декабря",
    }
}

/// Converts a UTC Unix millisecond timestamp into the given target timezone.
pub fn utc_ms_to_datetime_in_tz<Tz: TimeZone>(utc_ms: i64, tz: &Tz) -> DateTime<Tz> {
    let utc_dt =
        DateTime::<Utc>::from_timestamp_millis(utc_ms).unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
    utc_dt.with_timezone(tz)
}

pub fn unix_ms_to_ymdhms_in_tz<Tz: TimeZone>(
    utc_ms: i64,
    tz: &Tz,
) -> (i32, u32, u32, u32, u32, u32) {
    let dt = utc_ms_to_datetime_in_tz(utc_ms, tz);
    (
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second(),
    )
}

/// Converts a UTC Unix millisecond timestamp into `(year, month, day, hour, minute, second)`
/// in the device's current local timezone (`chrono::Local`).
pub fn unix_ms_to_local_ymdhms(utc_ms: i64) -> (i32, u32, u32, u32, u32, u32) {
    unix_ms_to_ymdhms_in_tz(utc_ms, &Local)
}

pub fn is_same_day_in_tz<Tz: TimeZone>(a_utc_ms: i64, b_utc_ms: i64, tz: &Tz) -> bool {
    let da = utc_ms_to_datetime_in_tz(a_utc_ms, tz).date_naive();
    let db = utc_ms_to_datetime_in_tz(b_utc_ms, tz).date_naive();
    da == db
}

pub fn is_same_local_day(a_utc_ms: i64, b_utc_ms: i64) -> bool {
    is_same_day_in_tz(a_utc_ms, b_utc_ms, &Local)
}

pub fn format_short_hhmm_in_tz<Tz: TimeZone>(utc_ms: i64, tz: &Tz) -> String {
    let dt = utc_ms_to_datetime_in_tz(utc_ms, tz);
    format!("{:02}:{:02}", dt.hour(), dt.minute())
}

pub fn format_local_short_hhmm(utc_ms: i64) -> String {
    format_short_hhmm_in_tz(utc_ms, &Local)
}

pub fn format_header_timestamp_in_tz<Tz: TimeZone>(
    msg_utc_ms: i64,
    now_utc_ms: i64,
    tz: &Tz,
) -> String {
    let msg_dt = utc_ms_to_datetime_in_tz(msg_utc_ms, tz);
    let now_dt = utc_ms_to_datetime_in_tz(now_utc_ms, tz);
    let msg_date = msg_dt.date_naive();
    let today_date = now_dt.date_naive();
    let hh = msg_dt.hour();
    let mm = msg_dt.minute();

    if msg_date == today_date {
        format!("Сегодня, {hh:02}:{mm:02}")
    } else if today_date.pred_opt() == Some(msg_date) {
        format!("Вчера, {hh:02}:{mm:02}")
    } else {
        format!(
            "{:02}.{:02}.{} {hh:02}:{mm:02}",
            msg_dt.day(),
            msg_dt.month(),
            msg_dt.year()
        )
    }
}

pub fn format_local_header_timestamp(msg_utc_ms: i64, now_utc_ms: i64) -> String {
    format_header_timestamp_in_tz(msg_utc_ms, now_utc_ms, &Local)
}

pub fn format_day_divider_in_tz<Tz: TimeZone>(msg_utc_ms: i64, now_utc_ms: i64, tz: &Tz) -> String {
    let msg_dt = utc_ms_to_datetime_in_tz(msg_utc_ms, tz);
    let now_dt = utc_ms_to_datetime_in_tz(now_utc_ms, tz);
    let msg_date = msg_dt.date_naive();
    let today_date = now_dt.date_naive();

    if msg_date == today_date {
        return "Сегодня".to_string();
    }
    if today_date.pred_opt() == Some(msg_date) {
        return "Вчера".to_string();
    }
    format!(
        "{} {} {}",
        msg_dt.day(),
        ru_month_genitive(msg_dt.month()),
        msg_dt.year()
    )
}

pub fn format_local_day_divider(msg_utc_ms: i64, now_utc_ms: i64) -> String {
    format_day_divider_in_tz(msg_utc_ms, now_utc_ms, &Local)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn tz_east_hours(h: i32) -> FixedOffset {
        FixedOffset::east_opt(h * 3600).expect("valid east offset")
    }

    #[test]
    fn same_utc_timestamp_formats_across_utc1_utc3_utc7_and_handles_midnight_rollover() {
        // Message sent at 2026-12-21T21:30:00Z:
        // - In UTC+1 (Berlin):  2026-12-21 22:30 (Dec 21)
        // - In UTC+3 (Moscow):  2026-12-22 00:30 (Dec 22 — already past local midnight!)
        // - In UTC+7 (Novosib): 2026-12-22 04:30 (Dec 22)
        let msg_utc_ms = DateTime::parse_from_rfc3339("2026-12-21T21:30:00Z")
            .unwrap()
            .timestamp_millis();

        // Reader opens chat at 2026-12-21T23:15:00Z:
        // - In UTC+1: now is 2026-12-22 00:15 (Dec 22) -> msg (Dec 21 22:30) is "Вчера"!
        // - In UTC+3: now is 2026-12-22 02:15 (Dec 22) -> msg (Dec 22 00:30) is "Сегодня"!
        // - In UTC+7: now is 2026-12-22 06:15 (Dec 22) -> msg (Dec 22 04:30) is "Сегодня"!
        let now_utc_ms = DateTime::parse_from_rfc3339("2026-12-21T23:15:00Z")
            .unwrap()
            .timestamp_millis();

        let utc1 = tz_east_hours(1);
        let utc3 = tz_east_hours(3);
        let utc7 = tz_east_hours(7);

        assert_eq!(format_short_hhmm_in_tz(msg_utc_ms, &utc1), "22:30");
        assert_eq!(format_short_hhmm_in_tz(msg_utc_ms, &utc3), "00:30");
        assert_eq!(format_short_hhmm_in_tz(msg_utc_ms, &utc7), "04:30");

        assert_eq!(
            format_header_timestamp_in_tz(msg_utc_ms, now_utc_ms, &utc1),
            "Вчера, 22:30"
        );
        assert_eq!(
            format_day_divider_in_tz(msg_utc_ms, now_utc_ms, &utc1),
            "Вчера"
        );
        assert!(!is_same_day_in_tz(msg_utc_ms, now_utc_ms, &utc1));

        assert_eq!(
            format_header_timestamp_in_tz(msg_utc_ms, now_utc_ms, &utc3),
            "Сегодня, 00:30"
        );
        assert_eq!(
            format_day_divider_in_tz(msg_utc_ms, now_utc_ms, &utc3),
            "Сегодня"
        );
        assert!(is_same_day_in_tz(msg_utc_ms, now_utc_ms, &utc3));

        assert_eq!(
            format_header_timestamp_in_tz(msg_utc_ms, now_utc_ms, &utc7),
            "Сегодня, 04:30"
        );
        assert_eq!(
            format_day_divider_in_tz(msg_utc_ms, now_utc_ms, &utc7),
            "Сегодня"
        );
        assert!(is_same_day_in_tz(msg_utc_ms, now_utc_ms, &utc7));

        // Next day (2026-12-23T18:00:00Z): in UTC+1 msg (Dec 21) is already 2 days ago ("21 декабря 2026"),
        // whereas in UTC+3 / UTC+7 msg (Dec 22) is still "Вчера"!
        let dec23_now_ms = DateTime::parse_from_rfc3339("2026-12-23T18:00:00Z")
            .unwrap()
            .timestamp_millis();
        assert_eq!(
            format_day_divider_in_tz(msg_utc_ms, dec23_now_ms, &utc1),
            "21 декабря 2026"
        );
        assert_eq!(
            format_day_divider_in_tz(msg_utc_ms, dec23_now_ms, &utc3),
            "Вчера"
        );
        assert_eq!(
            format_header_timestamp_in_tz(msg_utc_ms, dec23_now_ms, &utc3),
            "Вчера, 00:30"
        );

        // On 2026-12-24T18:00:00Z: older full-date formatting shows 21 декабря in UTC+1 vs 22 декабря in UTC+3/UTC+7!
        let dec24_now_ms = DateTime::parse_from_rfc3339("2026-12-24T18:00:00Z")
            .unwrap()
            .timestamp_millis();
        assert_eq!(
            format_day_divider_in_tz(msg_utc_ms, dec24_now_ms, &utc1),
            "21 декабря 2026"
        );
        assert_eq!(
            format_header_timestamp_in_tz(msg_utc_ms, dec24_now_ms, &utc1),
            "21.12.2026 22:30"
        );
        assert_eq!(
            format_day_divider_in_tz(msg_utc_ms, dec24_now_ms, &utc3),
            "22 декабря 2026"
        );
        assert_eq!(
            format_header_timestamp_in_tz(msg_utc_ms, dec24_now_ms, &utc7),
            "22.12.2026 04:30"
        );
    }

    #[test]
    fn parses_iso_with_z_offset_and_naive_sqlite_strings_strictly_as_utc() {
        let expected_ms = DateTime::parse_from_rfc3339("2026-12-22T07:54:12.345Z")
            .unwrap()
            .timestamp_millis();

        // ISO-8601 with Z
        assert_eq!(
            parse_utc_timestamp_str("2026-12-22T07:54:12.345Z"),
            Some(expected_ms)
        );
        // ISO-8601 with explicit +03:00 offset representing the exact same UTC instant
        assert_eq!(
            parse_utc_timestamp_str("2026-12-22T10:54:12.345+03:00"),
            Some(expected_ms)
        );
        // Legacy SQLite / naive ISO strings WITHOUT 'Z' or offset -> MUST be treated as UTC!
        assert_eq!(
            parse_utc_timestamp_str("2026-12-22T07:54:12.345"),
            Some(expected_ms)
        );
        assert_eq!(
            parse_utc_timestamp_str("2026-12-22 07:54:12.345"),
            Some(expected_ms)
        );
        // Numeric string & integer JSON value
        assert_eq!(
            parse_utc_timestamp_str(&expected_ms.to_string()),
            Some(expected_ms)
        );
        assert_eq!(
            parse_utc_timestamp_value(&serde_json::json!(expected_ms)),
            Some(expected_ms)
        );
        // 10-digit Unix seconds are automatically normalized to milliseconds
        assert_eq!(
            parse_utc_timestamp_str("1700000500"),
            Some(1_700_000_500_000)
        );
        assert_eq!(
            parse_utc_timestamp_value(&serde_json::json!(1_700_000_500i64)),
            Some(1_700_000_500_000)
        );
        assert_eq!(parse_utc_timestamp_value(&serde_json::json!(0)), Some(0));
    }
}
