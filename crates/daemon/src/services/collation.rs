use std::cmp::Ordering;
use std::sync::OnceLock;

use icu_collator::{Collator, CollatorBorrowed};
use icu_locale_core::Locale;

pub(super) fn host_locale() -> &'static Locale {
    static LOCALE: OnceLock<Locale> = OnceLock::new();
    LOCALE.get_or_init(read_host_locale)
}

fn read_host_locale() -> Locale {
    ["LC_ALL", "LC_COLLATE", "LANG"]
        .into_iter()
        .filter_map(|key| std::env::var(key).ok())
        .find(|value| !value.is_empty())
        .and_then(|value| value.split('.').next()?.replace('_', "-").parse().ok())
        .unwrap_or(Locale::UNKNOWN)
}

fn build_collator(locale: Locale) -> CollatorBorrowed<'static> {
    Collator::try_new(locale.into(), Default::default()).expect("compiled ICU collation data")
}

// Matches upstream `String(left).localeCompare(String(right))`: no case folding,
// so ICU's default tertiary strength orders lowercase before uppercase.
pub fn compare_names(a: &str, b: &str) -> Ordering {
    compare_strings(a, b)
}

pub fn compare_strings(a: &str, b: &str) -> Ordering {
    static COLLATOR: OnceLock<CollatorBorrowed<'static>> = OnceLock::new();
    let collator = COLLATOR.get_or_init(|| build_collator(host_locale().clone()));
    collator.compare(a, b)
}

#[cfg(test)]
fn compare_names_in(locale: &str, a: &str, b: &str) -> Ordering {
    let locale: Locale = locale.parse().expect("valid test locale");
    build_collator(locale).compare(a, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_LOCALE: &str = "en-US";

    #[test]
    fn names_group_accents_and_order_case_tertiary() {
        assert_eq!(compare_names_in(TEST_LOCALE, "a", "B"), Ordering::Less);
        assert_eq!(compare_names_in(TEST_LOCALE, "B", "c"), Ordering::Less);
        assert_eq!(compare_names_in(TEST_LOCALE, "b", "B"), Ordering::Less);
        assert_eq!(compare_names_in(TEST_LOCALE, "B", "b"), Ordering::Greater);
        assert_eq!(compare_names_in(TEST_LOCALE, "B", "B"), Ordering::Equal);
        assert_eq!(compare_names_in(TEST_LOCALE, "e", "é"), Ordering::Less);
        assert_eq!(compare_names_in(TEST_LOCALE, "é", "f"), Ordering::Less);
    }

    #[test]
    fn mixed_case_names_sort_like_locale_compare() {
        let mut names = ["B", "a", "b", "A", "c", "C"];
        names.sort_by(|a, b| compare_names_in(TEST_LOCALE, a, b));
        assert_eq!(names, ["a", "A", "b", "B", "c", "C"]);
    }
}
