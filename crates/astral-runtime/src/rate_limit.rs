use std::time::{SystemTime, UNIX_EPOCH};

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

/// parse a retry-after value in seconds or http-date form. caps at 30 minutes.
pub fn parse_retry_after(value: &str, now: i64) -> Option<i64> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(seconds) = value.parse::<i64>() {
        if seconds > 0 {
            return Some(now + (seconds * 1000).min(30 * 60_000));
        }
        return None;
    }
    let target = httpdate(value)?;
    if target > now {
        Some(now + (target - now).min(30 * 60_000))
    } else {
        None
    }
}

fn httpdate(value: &str) -> Option<i64> {
    // imf-fixdate: sun, 06 nov 1994 08:49:37 gmt
    let mut parts = value.split_whitespace();
    let _weekday = parts.next()?;
    let day = parts.next()?.trim_end_matches(',').parse::<i64>().ok()?;
    let month = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year = parts.next()?.parse::<i64>().ok()?;
    let clock = parts.next()?;
    let mut clock = clock.split(':');
    let hour = clock.next()?.parse::<i64>().ok()?;
    let minute = clock.next()?.parse::<i64>().ok()?;
    let second = clock.next()?.parse::<i64>().ok()?;
    let days = days_from_civil(year, month, day);
    Some((days * 86_400 + hour * 3600 + minute * 60 + second) * 1000)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// generic suspension rule for admin/manual paths; gateway traffic uses
/// the provider-aware policy in `astral_server::gateway`.
pub fn suspend_until(status: u16, retry_after: Option<&str>, now: i64) -> Option<(i64, String)> {
    match status {
        401 => Some((now + 10 * 60_000, "401 unauthorized".to_string())),
        403 => Some((now + 5 * 60_000, "403 forbidden".to_string())),
        429 => {
            let until = retry_after
                .and_then(|value| parse_retry_after(value, now))
                .unwrap_or(now + 30 * 60_000);
            Some((until, "429 rate limited".to_string()))
        }
        status if status >= 500 => Some((now + 45_000, format!("{status} upstream"))),
        _ => None,
    }
}

pub fn now() -> i64 {
    now_ms()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_seconds_and_http_dates() {
        assert_eq!(parse_retry_after("17", 1000), Some(18_000));
        assert_eq!(parse_retry_after("0", 1000), None);
        assert!(parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT", 784_111_776_000).is_some());
        let (until, _) = suspend_until(429, Some("17"), 1000).unwrap();
        assert_eq!(until, 18_000);
    }
}
