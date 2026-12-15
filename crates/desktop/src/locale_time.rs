//! Local calendar timestamps for prompts and turn completion.

use crate::timeline::format_message_timestamp;
use rune::LocalTime;
use std::sync::atomic::{AtomicBool, Ordering};

static FIXED: AtomicBool = AtomicBool::new(cfg!(test));

/// Call before rendering headless scenes. This fixes the locale, preserving local time.
pub(crate) fn set_fixed_locale_for_tests() {
    FIXED.store(true, Ordering::Relaxed);
}

pub(crate) fn format_prompt_timestamp(millis: i64, now_millis: i64) -> String {
    #[cfg(target_os = "macos")]
    if !FIXED.load(Ordering::Relaxed) {
        return system_time(
            millis,
            template(millis, now_millis, LocalTime::at),
            now_millis,
        );
    }
    format_message_timestamp(millis, now_millis, LocalTime::at)
}

#[cfg(any(target_os = "macos", test))]
fn template(millis: i64, now_millis: i64, local: impl Fn(i64) -> LocalTime) -> &'static str {
    // Use each instant's own offset across daylight saving changes.
    let day = |ms: i64| (ms.div_euclid(1000) + i64::from(local(ms).offset)).div_euclid(86_400);
    match day(now_millis) - day(millis) {
        0 => "jmm",
        1..=6 => "EEEEjmm",
        _ => "yMMMdjmm",
    }
}

#[cfg(target_os = "macos")]
#[derive(Default)]
struct TimeCache {
    epoch: i64,
    formatters: std::collections::HashMap<&'static str, Box<dyn Fn(i64) -> String>>,
    labels: std::collections::HashMap<(i64, &'static str), String>,
}

#[cfg(target_os = "macos")]
impl TimeCache {
    fn format(&mut self, millis: i64, pattern: &'static str, now: i64) -> String {
        use objc2_foundation::{NSDate, NSDateFormatter, NSLocale, NSString};
        // Refresh both locale and time zone preferences within five minutes.
        let epoch = now.div_euclid(300_000);
        if self.epoch != epoch {
            self.epoch = epoch;
            self.formatters.clear();
            self.labels.clear();
        }
        let key = (millis, pattern);
        if let Some(label) = self.labels.get(&key) {
            return label.clone();
        }
        let format = self.formatters.entry(pattern).or_insert_with(|| {
            let formatter = NSDateFormatter::new();
            formatter.setLocale(Some(&NSLocale::autoupdatingCurrentLocale()));
            formatter.setLocalizedDateFormatFromTemplate(&NSString::from_str(pattern));
            Box::new(move |ms| {
                let date = NSDate::dateWithTimeIntervalSince1970(ms as f64 / 1000.);
                formatter.stringFromDate(&date).to_string()
            })
        });
        let label = format(millis);
        if self.labels.len() >= 4096 {
            self.labels.clear();
        }
        self.labels.insert(key, label.clone());
        label
    }
}

#[cfg(target_os = "macos")]
fn system_time(millis: i64, pattern: &'static str, now: i64) -> String {
    thread_local! {
        static CACHE: std::cell::RefCell<TimeCache> = Default::default();
    }
    CACHE.with_borrow_mut(|cache| cache.format(millis, pattern, now))
}

pub(crate) fn iso8601_now() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let millis = now.subsec_millis();
    let seconds = now.as_secs();
    let days = seconds / 86_400;
    let time = seconds % 86_400;
    // Civil date from days since the epoch (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        time / 3_600,
        time % 3_600 / 60,
        time % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    const DAY: i64 = 86_400_000;

    #[test]
    fn fixed_matches_timeline() {
        set_fixed_locale_for_tests();
        let at = 5 * 60_000;
        for now in [at, DAY, 6 * DAY, 7 * DAY, -DAY] {
            assert_eq!(
                format_prompt_timestamp(at, now),
                format_message_timestamp(at, now, LocalTime::at)
            );
        }
    }

    #[test]
    fn local_calendar_boundaries() {
        let jst = |ms| LocalTime::at_offset(ms, 9 * 3600);
        let midnight = -9 * 3_600_000;
        assert_eq!(template(midnight, midnight + DAY - 1, jst), "jmm");
        assert_eq!(template(midnight - 1, midnight, jst), "EEEEjmm");
        assert_eq!(template(midnight, midnight + 6 * DAY, jst), "EEEEjmm");
        assert_eq!(template(midnight, midnight + 7 * DAY, jst), "yMMMdjmm");
        assert_eq!(template(midnight, midnight - 1, jst), "yMMMdjmm");
        assert_eq!(
            template(-1, DAY - 3_600_000, |ms| LocalTime::at_offset(
                ms,
                if ms < 0 { 3600 } else { 0 }
            )),
            "jmm"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn cache_reuses_templates_and_expires_labels() {
        let mut cache = TimeCache::default();
        let first = cache.format(0, "jmm", 0);
        assert_eq!(cache.format(0, "jmm", 1), first);
        cache.format(1, "jmm", 2);
        assert_eq!((cache.formatters.len(), cache.labels.len()), (1, 2));
        cache.format(0, "EEEEjmm", 3);
        assert_eq!((cache.formatters.len(), cache.labels.len()), (2, 3));
        cache.format(0, "jmm", 300_000);
        assert_eq!((cache.formatters.len(), cache.labels.len()), (1, 1));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn system_clock_includes_minutes() {
        let millis = 1_800_000_000_000;
        let minute = format!("{:02}", LocalTime::at(millis).minute);
        for pattern in ["jmm", "EEEEjmm", "yMMMdjmm"] {
            let output = system_time(millis, pattern, millis);
            assert!(output.contains(&minute), "{output:?}");
        }
    }
}
