/// Parse an ISO date, ISO timestamp, or RFC 2822 date into Unix milliseconds for a `since` filter.
/// Dates use UTC midnight. Zone-less datetimes invoke /bin/date synchronously
/// to resolve the host's local time, so async callers should use a blocking task.
pub fn parse_since(raw: &str) -> Option<i64> {
    parse_iso(raw).or_else(|| {
        let date = time::OffsetDateTime::parse(raw, &time::format_description::well_known::Rfc2822)
            .ok()?;
        Some(date.unix_timestamp() * 1000)
    })
}

fn parse_iso(raw: &str) -> Option<i64> {
    let number = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| s.parse::<i64>().ok())
            .flatten()
    };
    let time = |s: &str, allow_compact: bool| {
        let minute_start = match s.len() {
            4 if allow_compact => 2,
            5 if s.get(2..3)? == ":" => 3,
            _ => return None,
        };
        let h = number(s.get(..2)?)?;
        let m = number(s.get(minute_start..)?)?;
        (h < 24 && m < 60).then_some(h * 60 + m)
    };
    let mut parts = raw.splitn(2, ['T', 't']);
    let date = parts.next()?;
    let rest = parts.next();
    if !matches!(date.len(), 4 | 7 | 10)
        || (rest.is_some() && date.len() != 10)
        || (date.len() >= 7 && date.get(4..5)? != "-")
        || (date.len() == 10 && date.get(7..8)? != "-")
    {
        return None;
    }
    let year = number(date.get(..4)?)?;
    let month = if date.len() >= 7 {
        number(date.get(5..7)?)?
    } else {
        1
    };
    let day = if date.len() == 10 {
        number(date.get(8..)?)?
    } else {
        1
    };
    let calendar = time::Date::from_calendar_date(
        year as i32,
        time::Month::try_from(month as u8).ok()?,
        day as u8,
    )
    .ok()?;
    let days = calendar.midnight().assume_utc().unix_timestamp() / 86_400;
    let Some(rest) = rest else {
        return Some(days * 86_400_000);
    };
    let minutes = time(rest.get(..5)?, false)?;
    let suffix = rest.get(5..)?;
    let (seconds, mut zone) = if let Some(tail) = suffix.strip_prefix(':') {
        (number(tail.get(..2)?)?, tail.get(2..)?)
    } else {
        if suffix.starts_with('.') {
            return None;
        }
        (0, suffix)
    };
    if seconds >= 60 {
        return None;
    }
    let mut ms = 0;
    if let Some(frac) = zone.strip_prefix('.') {
        let len = frac.bytes().take_while(u8::is_ascii_digit).count();
        if len == 0 {
            return None;
        }
        for (digit, weight) in frac.bytes().take(len).zip([100, 10, 1]) {
            ms += i64::from(digit - b'0') * weight;
        }
        zone = &frac[len..];
    }
    let offset = match zone {
        "" => {
            let local = format!("{date}T{}:{seconds:02}", rest.get(..5)?);
            return Some(local_seconds(&local)? * 1000 + ms);
        }
        "Z" | "z" => 0,
        _ if zone.starts_with('+') => time(&zone[1..], true)?,
        _ if zone.starts_with('-') => -time(&zone[1..], true)?,
        _ => return None,
    };
    Some(((days * 1440 + minutes - offset) * 60 + seconds) * 1000 + ms)
}

// Only zone-less date-times need the host's time zone and historical DST rules.
fn local_seconds(local: &str) -> Option<i64> {
    let mut command = std::process::Command::new("/bin/date");
    #[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
    command.args(["-j", "-f", "%Y-%m-%dT%H:%M:%S", local, "+%s"]);
    #[cfg(not(any(target_vendor = "apple", target_os = "freebsd")))]
    command.args(["-d", local, "+%s"]);
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    std::str::from_utf8(&output.stdout)
        .ok()?
        .trim()
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::parse_since;

    #[test]
    fn absolute_dates_respect_offsets() {
        let midnight = Some(1_767_225_600_000);
        assert_eq!(parse_since("2026-01-01T00:00:00Z"), midnight);
        assert_eq!(parse_since("Thu, 01 Jan 2026 00:00:00 GMT"), midnight);
        assert_eq!(
            parse_since("Thu, 01 Jan 2026 00:00:00 +0900"),
            Some(1_767_193_200_000)
        );
    }

    #[test]
    fn rejects_relative_and_invalid_dates() {
        assert_eq!(parse_since("5m"), None);
        assert_eq!(parse_since("Thu, 32 Jan 2026 00:00:00 GMT"), None);
    }
}
