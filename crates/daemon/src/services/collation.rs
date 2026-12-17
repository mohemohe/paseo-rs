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

pub fn compare_names(a: &str, b: &str) -> Ordering {
    compare_strings(&a.to_lowercase(), &b.to_lowercase())
}

pub fn compare_strings(a: &str, b: &str) -> Ordering {
    static COLLATOR: OnceLock<CollatorBorrowed<'static>> = OnceLock::new();
    let collator = COLLATOR.get_or_init(|| {
        Collator::try_new(host_locale().clone().into(), Default::default())
            .expect("compiled ICU collation data")
    });
    collator.compare(a, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_ignore_case_and_group_accents() {
        assert_eq!(compare_names("a", "B"), Ordering::Less);
        assert_eq!(compare_names("B", "c"), Ordering::Less);
        assert_eq!(compare_names("B", "b"), Ordering::Equal);
        assert_eq!(compare_names("e", "é"), Ordering::Less);
        assert_eq!(compare_names("é", "f"), Ordering::Less);
    }
}
