use paseo_core::home::time::OffsetDateTime;
use paseo_protocol::ScheduleCadence;

use super::tz::Zone;

const MINUTE_MS: i64 = 60_000;
const DAY: i64 = 1440;

pub(super) fn validate(cadence: &ScheduleCadence) -> Result<(), String> {
    match cadence {
        ScheduleCadence::Every { every_ms: 0 } => {
            return Err("everyMs must be a positive integer".into());
        }
        ScheduleCadence::Every { .. } => {}
        ScheduleCadence::Cron {
            expression,
            timezone,
        } => {
            Cron::parse(expression, false)?;
            Zone::load(timezone.as_deref())?;
        }
    }
    Ok(())
}

pub(super) fn next_after(cadence: &ScheduleCadence, instant: i64) -> Result<i64, String> {
    match cadence {
        ScheduleCadence::Every { every_ms } => {
            validate(cadence)?;
            instant
                .checked_add_unsigned(*every_ms)
                .ok_or_else(|| "Invalid time value".into())
        }
        ScheduleCadence::Cron {
            expression,
            timezone,
        } => {
            let cron = Cron::parse(expression, true)?;
            let zone = Zone::load(timezone.as_deref())?;
            cron.next(&zone, instant.div_euclid(MINUTE_MS) + 1)
                .and_then(|minute| minute.checked_mul(MINUTE_MS))
                .ok_or_else(|| {
                    format!("Unable to compute next run time for cron expression: {expression}")
                })
        }
    }
}

struct Field(u64);

impl Field {
    fn matches(&self, n: u8) -> bool {
        self.0 & (1 << n) != 0
    }

    fn parse(source: &str, name: &str, min: u8, max: u8) -> Result<Self, String> {
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
        let mut mask = 0;
        for item in source.split(',') {
            if item.is_empty() {
                return Err(format!("Invalid cron {name} field"));
            }
            let (base, step) = match item.split_once('/') {
                None => (item, 1),
                Some((base, s)) => {
                    let step = s
                        .parse::<usize>()
                        .ok()
                        .filter(|n| *n != 0 && n.to_string() == s)
                        .ok_or_else(|| format!("Invalid cron {name} step"))?;
                    (base, step)
                }
            };
            let (start, end) = if base == "*" {
                (min, max)
            } else if let Some((a, b)) =
                base.split_once('-').filter(|(a, b)| digits(a) && digits(b))
            {
                let invalid = || format!("Invalid cron {name} range");
                let a = a.parse::<u8>().map_err(|_| invalid())?;
                let b = b.parse::<u8>().map_err(|_| invalid())?;
                if a > b || a < min || b > max {
                    return Err(invalid());
                }
                (a, b)
            } else {
                let n = base
                    .parse::<u8>()
                    .ok()
                    .filter(|n| digits(base) && (min..=max).contains(n))
                    .ok_or_else(|| format!("Invalid cron {name} value"))?;
                (n, n)
            };
            for value in (start..=end).step_by(step) {
                mask |= 1 << value;
            }
        }
        Ok(Self(mask))
    }
}

struct Cron {
    minute: Field,
    hour: Field,
    day: Field,
    month: Field,
    weekday: Field,
    wildcard_day: bool,
}

impl Cron {
    fn parse(expression: &str, legacy: bool) -> Result<Self, String> {
        let fields: Vec<_> = expression.split_whitespace().collect();
        let [minute, hour, day, month, weekday] = fields[..] else {
            return Err("Cron expressions must have 5 fields".into());
        };
        let cron = Self {
            minute: Field::parse(minute, "minute", 0, 59)?,
            hour: Field::parse(hour, "hour", 0, 23)?,
            day: Field::parse(day, "day-of-month", 1, 31)?,
            month: Field::parse(month, "month", 1, 12)?,
            weekday: Field::parse(weekday, "day-of-week", 0, 6)?,
            wildcard_day: day.starts_with('*') || weekday.starts_with('*'),
        };
        // Persisted schedules historically treated 5/2 as the singleton 5.
        if !legacy {
            let names = ["minute", "hour", "day-of-month", "month", "day-of-week"];
            for (field, name) in fields.into_iter().zip(names) {
                if field.split(',').any(|item| {
                    item.split_once('/')
                        .is_some_and(|(base, _)| base.bytes().all(|c| c.is_ascii_digit()))
                }) {
                    return Err(format!(
                        "Invalid cron {name} step: use * or a range before /"
                    ));
                }
            }
        }
        Ok(cron)
    }

    fn matches_date(&self, local: OffsetDateTime) -> bool {
        let day = self.day.matches(local.day());
        let weekday = self
            .weekday
            .matches(local.weekday().number_days_from_sunday());
        self.month.matches(local.month() as u8)
            && if self.wildcard_day {
                day && weekday
            } else {
                day || weekday
            }
    }

    fn next(&self, zone: &Zone, mut minute: i64) -> Option<i64> {
        // Gregorian dates and weekdays repeat every 400 years. Walk in UTC
        // order, limiting each local date/hour skip to the next transition
        // so gaps are skipped and both occurrences of a fold remain visible.
        let limit = (minute.div_euclid(DAY) + 146_097 + 2) * DAY;
        while minute < limit {
            let (offset, transition) = zone.segment(minute);
            let local_minute = minute + offset;
            let local = OffsetDateTime::from_unix_timestamp(local_minute * 60).ok()?;
            let advance = if !self.matches_date(local) {
                DAY - local_minute.rem_euclid(DAY)
            } else if !self.hour.matches(local.hour()) {
                60 - i64::from(local.minute())
            } else if !self.minute.matches(local.minute()) {
                1
            } else {
                return Some(minute);
            };
            minute = (minute + advance).min(transition);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_core::home::time::format_description::well_known::Rfc3339;

    fn cron(expression: &str, timezone: Option<&str>) -> ScheduleCadence {
        ScheduleCadence::Cron {
            expression: expression.to_owned(),
            timezone: timezone.map(str::to_owned),
        }
    }

    fn ms(date: &str) -> i64 {
        OffsetDateTime::parse(&format!("{date}Z"), &Rfc3339)
            .unwrap()
            .unix_timestamp()
            * 1000
    }

    #[test]
    fn validates_fields() {
        for (expr, message) in [
            ("* * *", "Cron expressions must have 5 fields"),
            ("* * * * * *", "Cron expressions must have 5 fields"),
            ("*/5/2 * * * *", "Invalid cron minute step"),
            ("*/05 * * * *", "Invalid cron minute step"),
            ("60 * * * *", "Invalid cron minute value"),
            ("* 24 * * *", "Invalid cron hour value"),
            ("* * 31-1 * *", "Invalid cron day-of-month range"),
            ("* * * */0 *", "Invalid cron month step"),
            ("* * * * mon", "Invalid cron day-of-week value"),
            ("* * * * 7", "Invalid cron day-of-week value"),
            ("1,,2 * * * *", "Invalid cron minute field"),
        ] {
            assert_eq!(validate(&cron(expr, None)).unwrap_err(), message);
        }
        for (expr, field) in [
            ("0/15 * * * *", "minute"),
            ("5/1 * * * *", "minute"),
            ("0,5/15 * * * *", "minute"),
            ("* 1/2 * * *", "hour"),
            ("* * 1/2 * *", "day-of-month"),
            ("* * * 1/2 *", "month"),
            ("* * * * 1/2", "day-of-week"),
        ] {
            assert_eq!(
                validate(&cron(expr, None)).unwrap_err(),
                format!("Invalid cron {field} step: use * or a range before /")
            );
        }
        for zone in ["Not/AZone", "/UTC", "../zoneinfo/UTC"] {
            assert_eq!(
                validate(&cron("* * * * *", Some(zone))).unwrap_err(),
                format!("Invalid timezone: {zone}")
            );
        }
        for (expr, expected) in [
            ("*/15 * * * *", [0, 15, 30, 45]),
            ("0-59/15 * * * *", [0, 15, 30, 45]),
            ("5-59/15 * * * *", [5, 20, 35, 50]),
        ] {
            let c = Cron::parse(expr, false).unwrap();
            assert_eq!(
                (0..60).filter(|n| c.minute.matches(*n)).collect::<Vec<_>>(),
                expected
            );
        }
        assert_eq!(
            next_after(&cron("5/2 * * * *", None), 5 * MINUTE_MS).unwrap(),
            65 * MINUTE_MS
        );
        assert_eq!(
            next_after(&ScheduleCadence::Every { every_ms: 300_000 }, 678).unwrap(),
            300_678
        );
    }

    #[test]
    fn day_fields_and_sparse_dates() {
        for (expr, after, expected) in [
            ("15 9 * * 1-5", "2026-01-05T09:14:30", "2026-01-05T09:15:00"),
            ("0 9 1 * 1", "2026-10-17T00:00:00", "2026-10-19T09:00:00"),
            ("0 9 1 * 1", "2026-10-30T10:00:00", "2026-11-01T09:00:00"),
            ("0 9 1 * *", "2026-10-17T00:00:00", "2026-11-01T09:00:00"),
            ("0 9 * * 1", "2026-10-17T00:00:00", "2026-10-19T09:00:00"),
            ("0 9 */2 * 1", "2026-10-19T09:00:00", "2026-11-09T09:00:00"),
            ("0 9 1-31 * 1", "2026-10-17T00:00:00", "2026-10-17T09:00:00"),
            ("0 9 1,15 * 5", "2026-10-17T00:00:00", "2026-10-23T09:00:00"),
            ("0 0 */31 4 1", "2030-04-01T00:00:00", "2041-04-01T00:00:00"),
            ("0 0 29 2 */7", "2032-02-29T00:00:00", "2060-02-29T00:00:00"),
            ("0 0 29 2 */7", "2088-02-29T00:00:00", "2128-02-29T00:00:00"),
            ("0 0 29 2 *", "2026-10-17T00:00:00", "2028-02-29T00:00:00"),
            ("0 0 29 2 *", "2028-02-29T00:00:00", "2032-02-29T00:00:00"),
            ("0 0 29 2 *", "2096-02-29T00:00:00", "2104-02-29T00:00:00"),
        ] {
            assert_eq!(
                next_after(&cron(expr, None), ms(after)).unwrap(),
                ms(expected),
                "{expr}"
            );
        }
        for expr in ["0 0 30 2 *", "0 0 31 2,4,6,9,11 *", "0 0 31 2,4,6,9,11 */2"] {
            let cadence = cron(expr, None);
            validate(&cadence).unwrap();
            assert_eq!(
                next_after(&cadence, 0).unwrap_err(),
                format!("Unable to compute next run time for cron expression: {expr}")
            );
        }
    }

    #[test]
    fn local_dates_gaps_and_folds() {
        let ny = "America/New_York";
        // Each second Sunday in March is a gap while the zone file still
        // supplies yearly transitions. The last offset then stays fixed.
        let gap = cron("30 2 8-14 3 */7", Some(ny));
        if let Ok(next) = next_after(&gap, ms("2026-01-01T00:00:00")) {
            assert!(next > ms("2030-03-14T00:00:00"));
        }
        for (zone, expr, after, expected) in [
            (
                "Asia/Tokyo",
                "0 9 * * *",
                "2026-01-04T23:59:30",
                "2026-01-05T00:00:00",
            ),
            (
                ny,
                "0 9 1 * 1",
                "2026-10-17T00:00:00",
                "2026-10-19T13:00:00",
            ),
            (
                ny,
                "0 9 * * 1-5",
                "2026-01-05T13:59:30",
                "2026-01-05T14:00:00",
            ),
            (
                ny,
                "0 9 * * 1-5",
                "2026-07-06T12:59:30",
                "2026-07-06T13:00:00",
            ),
            (
                ny,
                "30 1 1 11 *",
                "2026-11-01T05:29:30",
                "2026-11-01T05:30:00",
            ),
            (
                ny,
                "30 1 1 11 *",
                "2026-11-01T05:30:00",
                "2026-11-01T06:30:00",
            ),
            (
                ny,
                "30 2 14 3 *",
                "2026-03-14T06:30:00",
                "2028-03-14T06:30:00",
            ),
            (
                ny,
                "0 0 29 2 *",
                "2026-10-17T00:00:00",
                "2028-02-29T05:00:00",
            ),
            (
                ny,
                "0 0 31 2,4,6,9,11,12 *",
                "2026-10-17T00:00:00",
                "2026-12-31T05:00:00",
            ),
            (
                "Pacific/Kiritimati",
                "0 0 29 2 *",
                "2026-10-17T00:00:00",
                "2028-02-28T10:00:00",
            ),
            (
                "Pacific/Kiritimati",
                "0 0 1 1 *",
                "2026-12-30T23:59:00",
                "2026-12-31T10:00:00",
            ),
            (
                "Etc/GMT+12",
                "0 0 1 1 *",
                "2026-12-31T23:59:00",
                "2027-01-01T12:00:00",
            ),
        ] {
            assert_eq!(
                next_after(&cron(expr, Some(zone)), ms(after)).unwrap(),
                ms(expected),
                "{zone} {expr}"
            );
        }
    }
}
