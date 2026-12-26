use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::StatusCode;
use reqwest::header::HeaderMap;
use serde_json::Value;

pub(crate) const MAX_RETRY_DELAY_MS: u64 = 16_000;
const MAX_PARSED_RETRY_AFTER_MS: u64 = 86_400_000;
const UNIX_EPOCH_SECONDS_THRESHOLD: u64 = 1_000_000_000;
const UNIX_EPOCH_MILLIS_THRESHOLD: u64 = 1_000_000_000_000;

/// HTTP 429 时在缺少标准 `Retry-After` 头时检查的成对限流头 `(remaining, reset)`。
const PAIRED_RESET_HEADERS: [(&str, &str); 7] = [
    (
        "anthropic-ratelimit-requests-remaining",
        "anthropic-ratelimit-requests-reset",
    ),
    (
        "anthropic-ratelimit-tokens-remaining",
        "anthropic-ratelimit-tokens-reset",
    ),
    (
        "anthropic-ratelimit-input-tokens-remaining",
        "anthropic-ratelimit-input-tokens-reset",
    ),
    (
        "anthropic-ratelimit-output-tokens-remaining",
        "anthropic-ratelimit-output-tokens-reset",
    ),
    (
        "x-ratelimit-remaining-requests",
        "x-ratelimit-reset-requests",
    ),
    ("x-ratelimit-remaining-tokens", "x-ratelimit-reset-tokens"),
    ("x-ratelimit-remaining", "x-ratelimit-reset"),
];

const STANDALONE_RESET_HEADERS: [&str; 3] = [
    "anthropic-ratelimit-unified-reset",
    "x-ratelimit-reset-after",
    "ratelimit-reset",
];

pub(crate) fn extract_retry_after_ms(
    status: StatusCode,
    headers: &HeaderMap,
    body: &str,
) -> Option<u64> {
    extract_retry_after_ms_at(status, headers, body, SystemTime::now())
}

pub(crate) fn extract_retry_after_ms_at(
    status: StatusCode,
    headers: &HeaderMap,
    body: &str,
    now: SystemTime,
) -> Option<u64> {
    if let Some(raw) = header_str(headers, "retry-after-ms")
        && let Some(ms) = parse_retry_after_ms(raw)
    {
        return Some(ms);
    }

    if let Some(raw) = headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        && let Some(ms) = parse_retry_after_value_at(raw, now)
    {
        return Some(ms);
    }

    // 仅在 HTTP 429 解析厂商配额 reset 头与 JSON 提示，避免 5xx/408 误读常规窗口头。
    if status != StatusCode::TOO_MANY_REQUESTS {
        return None;
    }

    if let Some(ms) = extract_paired_reset_headers(headers, now) {
        return Some(ms);
    }

    for name in STANDALONE_RESET_HEADERS {
        if let Some(raw) = header_str(headers, name)
            && let Some(ms) = parse_reset_hint_ms_at(raw, now)
        {
            return Some(ms);
        }
    }

    extract_json_retry_after_ms_at(body, now)
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn extract_paired_reset_headers(headers: &HeaderMap, now: SystemTime) -> Option<u64> {
    let mut exhausted_delay: Option<u64> = None;
    let mut fallback_delay: Option<u64> = None;

    for (remaining_name, reset_name) in PAIRED_RESET_HEADERS {
        let Some(reset_raw) = header_str(headers, reset_name) else {
            continue;
        };
        let Some(delay_ms) = parse_reset_hint_ms_at(reset_raw, now) else {
            continue;
        };
        match header_str(headers, remaining_name).and_then(|v| v.parse::<u64>().ok()) {
            Some(0) => {
                exhausted_delay = Some(exhausted_delay.map_or(delay_ms, |prev| prev.max(delay_ms)));
            }
            Some(_) => {}
            None => {
                fallback_delay = Some(fallback_delay.map_or(delay_ms, |prev| prev.max(delay_ms)));
            }
        }
    }

    exhausted_delay.or(fallback_delay)
}

fn extract_json_retry_after_ms_at(body: &str, now: SystemTime) -> Option<u64> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    let candidates = [val.get("error"), Some(&val)];

    for obj in candidates.into_iter().flatten() {
        if let Some(ms) = obj.get("retry_after_ms").and_then(parse_json_ms) {
            return Some(ms);
        }
        for key in ["retry_after", "reset_at", "resets_at"] {
            if let Some(field) = obj.get(key)
                && let Some(ms) = parse_json_reset_field_at(field, now)
            {
                return Some(ms);
            }
        }
    }
    None
}

fn parse_json_ms(value: &Value) -> Option<u64> {
    match value {
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                return Some(u.min(MAX_PARSED_RETRY_AFTER_MS));
            }
            let f = n.as_f64()?;
            parse_non_negative_f64_ms(f, 1.0)
        }
        Value::String(s) => parse_retry_after_ms(s),
        _ => None,
    }
}

fn parse_json_reset_field_at(value: &Value, now: SystemTime) -> Option<u64> {
    match value {
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                return Some(ms_from_numeric_reset(u, now));
            }
            let f = n.as_f64()?;
            ms_from_float_reset(f, now)
        }
        Value::String(s) => parse_reset_hint_ms_at(s, now),
        _ => None,
    }
}

fn parse_retry_after_ms(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(ms) = trimmed.parse::<u64>() {
        return Some(ms.min(MAX_PARSED_RETRY_AFTER_MS));
    }
    let ms_f = trimmed.parse::<f64>().ok()?;
    parse_non_negative_f64_ms(ms_f, 1.0)
}

fn parse_retry_after_value_at(raw: &str, now: SystemTime) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(secs.saturating_mul(1000).min(MAX_PARSED_RETRY_AFTER_MS));
    }
    if let Ok(secs_f) = trimmed.parse::<f64>()
        && let Some(ms) = parse_non_negative_f64_ms(secs_f, 1000.0)
    {
        return Some(ms);
    }
    let target = parse_http_date(trimmed)?;
    Some(duration_until_ms(target, now))
}

fn parse_reset_hint_ms_at(raw: &str, now: SystemTime) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(ms) = parse_compound_duration_ms(trimmed) {
        return Some(ms);
    }
    if let Some(target) = parse_rfc3339(trimmed) {
        return Some(duration_until_ms(target, now));
    }
    if let Some(target) = parse_http_date(trimmed) {
        return Some(duration_until_ms(target, now));
    }
    if let Ok(number) = trimmed.parse::<u64>() {
        return Some(ms_from_numeric_reset(number, now));
    }
    let secs_f = trimmed.parse::<f64>().ok()?;
    ms_from_float_reset(secs_f, now)
}

fn ms_from_numeric_reset(number: u64, now: SystemTime) -> u64 {
    if number >= UNIX_EPOCH_MILLIS_THRESHOLD {
        let target = UNIX_EPOCH + Duration::from_millis(number);
        duration_until_ms(target, now)
    } else if number >= UNIX_EPOCH_SECONDS_THRESHOLD {
        let target = UNIX_EPOCH + Duration::from_secs(number);
        duration_until_ms(target, now)
    } else {
        number.saturating_mul(1000).min(MAX_PARSED_RETRY_AFTER_MS)
    }
}

fn ms_from_float_reset(number: f64, now: SystemTime) -> Option<u64> {
    if !number.is_finite() || number < 0.0 {
        return None;
    }
    let now_secs = now
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    if number >= UNIX_EPOCH_MILLIS_THRESHOLD as f64 {
        let diff_ms = (number - now_secs * 1000.0).max(0.0);
        parse_non_negative_f64_ms(diff_ms, 1.0)
    } else if number >= UNIX_EPOCH_SECONDS_THRESHOLD as f64 {
        let diff_secs = (number - now_secs).max(0.0);
        parse_non_negative_f64_ms(diff_secs, 1000.0)
    } else {
        parse_non_negative_f64_ms(number, 1000.0)
    }
}

fn duration_until_ms(target: SystemTime, now: SystemTime) -> u64 {
    let ms = target
        .duration_since(now)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    ms.min(MAX_PARSED_RETRY_AFTER_MS)
}

fn parse_non_negative_f64_ms(value: f64, scale_to_ms: f64) -> Option<u64> {
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let scaled = (value * scale_to_ms).ceil();
    if !scaled.is_finite() || scaled < 0.0 {
        return None;
    }
    let capped = scaled.min(MAX_PARSED_RETRY_AFTER_MS as f64);
    Some(capped as u64)
}

/// 解析 Go/OpenAI 风格的复合时长（如 `6m0s`、`1h2m3s`、`250ms`、`1.5s`）。
fn parse_compound_duration_ms(raw: &str) -> Option<u64> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    let mut total_ms = 0u64;
    let mut parsed_any = false;

    while i < bytes.len() {
        let num_start = i;
        let mut saw_digit = false;
        let mut saw_dot = false;
        while i < bytes.len() {
            match bytes[i] {
                b'0'..=b'9' => {
                    saw_digit = true;
                    i += 1;
                }
                b'.' if !saw_dot => {
                    saw_dot = true;
                    i += 1;
                }
                _ => break,
            }
        }
        if !saw_digit {
            return None;
        }
        let num_str = &raw[num_start..i];
        let unit_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let unit = &raw[unit_start..i];
        let scale_ms = match unit {
            "ms" => 1.0,
            "s" => 1000.0,
            "m" => 60_000.0,
            "h" => 3_600_000.0,
            _ => return None,
        };
        let value: f64 = num_str.parse().ok()?;
        let part_ms = parse_non_negative_f64_ms(value, scale_ms)?;
        total_ms = total_ms
            .saturating_add(part_ms)
            .min(MAX_PARSED_RETRY_AFTER_MS);
        parsed_any = true;
    }

    parsed_any.then_some(total_ms)
}

/// 解析常见 RFC 3339 时间戳（`YYYY-MM-DDTHH:MM:SS[.fff](Z|+HH:MM|-HH:MM)`）。
fn parse_rfc3339(raw: &str) -> Option<SystemTime> {
    let (date_part, rest) = raw.split_once('T').or_else(|| raw.split_once('t'))?;
    let mut date_segs = date_part.split('-');
    let year: i64 = date_segs.next()?.parse().ok()?;
    let month: u32 = date_segs.next()?.parse().ok()?;
    let day: u32 = date_segs.next()?.parse().ok()?;
    if date_segs.next().is_some() {
        return None;
    }

    let (time_part, offset_secs): (&str, i64) =
        if let Some(stripped) = rest.strip_suffix('Z').or_else(|| rest.strip_suffix('z')) {
            (stripped, 0)
        } else {
            let sign_idx = rest.rfind(['+', '-'])?;
            let (t, off) = rest.split_at(sign_idx);
            let sign: i64 = if off.starts_with('-') { -1 } else { 1 };
            let mut off_segs = off[1..].split(':');
            let oh: i64 = off_segs.next()?.parse().ok()?;
            let om: i64 = off_segs.next()?.parse().ok()?;
            if off_segs.next().is_some() || !(0..=23).contains(&oh) || !(0..=59).contains(&om) {
                return None;
            }
            (t, sign * (oh * 3600 + om * 60))
        };

    let (hms, frac_nanos) = match time_part.split_once('.') {
        Some((hms, frac)) => (hms, parse_fractional_nanos(frac)?),
        None => (time_part, 0),
    };
    let (h, m, s) = parse_hms(hms)?;
    let base = to_system_time(year, month, day, h, m, s)?;
    let adjusted = if offset_secs >= 0 {
        base.checked_sub(Duration::from_secs(offset_secs as u64))?
    } else {
        base.checked_add(Duration::from_secs(offset_secs.unsigned_abs()))?
    };
    adjusted.checked_add(Duration::from_nanos(u64::from(frac_nanos)))
}

fn parse_fractional_nanos(frac: &str) -> Option<u32> {
    if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut nanos = 0u32;
    let mut scale = 100_000_000u32;
    for b in frac.bytes().take(9) {
        nanos += u32::from(b - b'0') * scale;
        scale /= 10;
    }
    Some(nanos)
}

fn parse_http_date(raw: &str) -> Option<SystemTime> {
    // 兼容 RFC 7231（IMF-fixdate）、RFC 850 与 ANSI C asctime 三种 HTTP-date 格式。
    let trimmed = raw.trim();
    if let Some((_, rest)) = trimmed.split_once(',') {
        let parts: Vec<&str> = rest.split_whitespace().collect();
        match parts.as_slice() {
            [day_s, mon_s, year_s, hms, "GMT"] => {
                let day: u32 = day_s.parse().ok()?;
                let month = parse_month(mon_s)?;
                let year: i64 = year_s.parse().ok()?;
                let (h, m, s) = parse_hms(hms)?;
                return to_system_time(year, month, day, h, m, s);
            }
            [date_s, hms, "GMT"] => {
                let mut segs = date_s.split('-');
                let day: u32 = segs.next()?.parse().ok()?;
                let month = parse_month(segs.next()?)?;
                let yy: i64 = segs.next()?.parse().ok()?;
                if segs.next().is_some() || !(0..=99).contains(&yy) {
                    return None;
                }
                let year = if yy >= 70 { 1900 + yy } else { 2000 + yy };
                let (h, m, s) = parse_hms(hms)?;
                return to_system_time(year, month, day, h, m, s);
            }
            _ => return None,
        }
    }

    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if let [_dow, mon_s, day_s, hms, year_s] = parts.as_slice() {
        let month = parse_month(mon_s)?;
        let day: u32 = day_s.parse().ok()?;
        let (h, m, s) = parse_hms(hms)?;
        let year: i64 = year_s.parse().ok()?;
        return to_system_time(year, month, day, h, m, s);
    }
    None
}

fn parse_month(raw: &str) -> Option<u32> {
    match raw {
        "Jan" => Some(1),
        "Feb" => Some(2),
        "Mar" => Some(3),
        "Apr" => Some(4),
        "May" => Some(5),
        "Jun" => Some(6),
        "Jul" => Some(7),
        "Aug" => Some(8),
        "Sep" => Some(9),
        "Oct" => Some(10),
        "Nov" => Some(11),
        "Dec" => Some(12),
        _ => None,
    }
}

fn parse_hms(raw: &str) -> Option<(u32, u32, u32)> {
    let mut parts = raw.split(':');
    let h: u32 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let s: u32 = parts.next()?.parse().ok()?;
    // 允许 60 秒并钳位到 59，以兼容 HTTP-date 与 RFC 3339 的闰秒表示。
    if parts.next().is_some() || h > 23 || m > 59 || s > 60 {
        return None;
    }
    Some((h, m, s.min(59)))
}

fn to_system_time(
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Option<SystemTime> {
    if year < 1970 || !(1..=12).contains(&month) {
        return None;
    }
    let max_day = days_in_month(year, month);
    if day == 0 || day > max_day {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    let secs = (days as u64)
        .checked_mul(86_400)?
        .checked_add(u64::from(hour) * 3600 + u64::from(minute) * 60 + u64::from(second))?;
    UNIX_EPOCH.checked_add(Duration::from_secs(secs))
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Howard Hinnant 公历转 Unix 天数算法：把 1、2 月视为上一年末尾以简化闰日计算。
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400) as u64;
    let m = u64::from(month);
    let d = u64::from(day);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

#[cfg(test)]
mod tests {
    use reqwest::header::{HeaderValue, RETRY_AFTER};

    use super::*;

    #[test]
    fn parses_standard_retry_after_ms_seconds_fractional_and_http_dates() {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after-ms", HeaderValue::from_static("1250"));
        headers.insert(RETRY_AFTER, HeaderValue::from_static("9"));
        assert_eq!(
            extract_retry_after_ms_at(StatusCode::TOO_MANY_REQUESTS, &headers, "", UNIX_EPOCH),
            Some(1250)
        );

        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("1.5"));
        assert_eq!(
            extract_retry_after_ms_at(StatusCode::SERVICE_UNAVAILABLE, &headers, "", UNIX_EPOCH),
            Some(1500)
        );

        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("999"));
        assert_eq!(
            extract_retry_after_ms_at(StatusCode::TOO_MANY_REQUESTS, &headers, "", UNIX_EPOCH),
            Some(999_000)
        );

        // RFC 7231 示例时间对应 Unix 时间戳 784_111_777
        let target = UNIX_EPOCH + Duration::from_secs(784_111_777);
        let now = target - Duration::from_secs(4);
        let mut headers = HeaderMap::new();
        headers.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Sun, 06 Nov 1994 08:49:37 GMT"),
        );
        assert_eq!(
            extract_retry_after_ms_at(StatusCode::TOO_MANY_REQUESTS, &headers, "", now),
            Some(4000)
        );
        assert_eq!(
            extract_retry_after_ms_at(
                StatusCode::TOO_MANY_REQUESTS,
                &headers,
                "",
                target + Duration::from_secs(10)
            ),
            Some(0)
        );

        let mut rfc850 = HeaderMap::new();
        rfc850.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Sunday, 06-Nov-94 08:49:37 GMT"),
        );
        assert_eq!(
            extract_retry_after_ms_at(StatusCode::TOO_MANY_REQUESTS, &rfc850, "", now),
            Some(4000)
        );

        let mut asctime = HeaderMap::new();
        asctime.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Sun Nov  6 08:49:37 1994"),
        );
        assert_eq!(
            extract_retry_after_ms_at(StatusCode::TOO_MANY_REQUESTS, &asctime, "", now),
            Some(4000)
        );
    }

    #[test]
    fn parses_provider_ratelimit_headers_only_on_429() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-ratelimit-remaining-requests",
            HeaderValue::from_static("0"),
        );
        headers.insert(
            "x-ratelimit-reset-requests",
            HeaderValue::from_static("250ms"),
        );
        headers.insert(
            "x-ratelimit-remaining-tokens",
            HeaderValue::from_static("5000"),
        );
        headers.insert("x-ratelimit-reset-tokens", HeaderValue::from_static("6s"));

        // 429 时优先取 remaining == 0 的配额重置时长。
        assert_eq!(
            extract_retry_after_ms_at(StatusCode::TOO_MANY_REQUESTS, &headers, "", UNIX_EPOCH),
            Some(250)
        );
        // 503 绝不能误用常规限流窗口头。
        assert_eq!(
            extract_retry_after_ms_at(StatusCode::SERVICE_UNAVAILABLE, &headers, "", UNIX_EPOCH),
            None
        );

        let now = to_system_time(2026, 1, 1, 0, 0, 50).unwrap();
        let mut anthropic = HeaderMap::new();
        anthropic.insert(
            "anthropic-ratelimit-tokens-remaining",
            HeaderValue::from_static("0"),
        );
        anthropic.insert(
            "anthropic-ratelimit-tokens-reset",
            HeaderValue::from_static("2026-01-01T00:00:55Z"),
        );
        assert_eq!(
            extract_retry_after_ms_at(StatusCode::TOO_MANY_REQUESTS, &anthropic, "", now),
            Some(5000)
        );

        let mut unified = HeaderMap::new();
        unified.insert(
            "anthropic-ratelimit-unified-reset",
            HeaderValue::from_static("1767225655"),
        );
        // 2026-01-01T00:00:55Z == 1_767_225_655
        assert_eq!(
            extract_retry_after_ms_at(StatusCode::TOO_MANY_REQUESTS, &unified, "", now),
            Some(5000)
        );
    }

    #[test]
    fn parses_compound_durations_rfc3339_offsets_and_429_json_body() {
        assert_eq!(parse_compound_duration_ms("1s250ms"), Some(1250));
        assert_eq!(parse_compound_duration_ms("6m0s"), Some(360_000));
        assert_eq!(parse_compound_duration_ms("bad"), None);

        let now = to_system_time(2026, 1, 1, 0, 0, 50).unwrap();
        let target = parse_rfc3339("2026-01-01T08:00:53+08:00").unwrap();
        assert_eq!(duration_until_ms(target, now), 3000);

        let empty = HeaderMap::new();
        let body = r#"{"error":{"type":"rate_limit_error","retry_after_ms":320}}"#;
        assert_eq!(
            extract_retry_after_ms_at(StatusCode::TOO_MANY_REQUESTS, &empty, body, now),
            Some(320)
        );
        assert_eq!(
            extract_retry_after_ms_at(StatusCode::INTERNAL_SERVER_ERROR, &empty, body, now),
            None
        );

        let mut thirty_secs = HeaderMap::new();
        thirty_secs.insert(RETRY_AFTER, HeaderValue::from_static("30"));
        assert_eq!(
            extract_retry_after_ms_at(StatusCode::TOO_MANY_REQUESTS, &thirty_secs, "", now),
            Some(30_000)
        );

        let mut float_epoch = HeaderMap::new();
        float_epoch.insert(
            "anthropic-ratelimit-unified-reset",
            HeaderValue::from_static("1767225655.5"),
        );
        assert_eq!(
            extract_retry_after_ms_at(StatusCode::TOO_MANY_REQUESTS, &float_epoch, "", now),
            Some(5_500)
        );
    }
}
