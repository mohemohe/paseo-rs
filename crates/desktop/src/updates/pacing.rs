//! Keeps frequent releases calm: automatic checks run at most every few hours, a paced release
//! reaches the apps gradually, and none is installed right after another one (upstream
//! `app-update-pacing.ts` and `app-update-rollout.ts`).

use std::hash::{BuildHasher, Hasher};
use std::path::PathBuf;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

const HOUR: i64 = 60 * 60 * 1000;
const CHECK_INTERVAL: i64 = 6 * HOUR;
const COOLDOWN: i64 = 24 * HOUR;
const CANARY_PERCENT: f64 = 5.;
const MAX_CANARY_HOURS: f64 = 8.;
/// A release from further ahead than this means that the local clock is wrong.
const CLOCK_SKEW_HOURS: f64 = 2.;

const LAST_CHECK: &str = "lastAutoCheckAt";
const LAST_VERSION: &str = "lastVersionSeen";
const LAST_UPDATE: &str = "lastAutoUpdateAt";
const INSTALL_ID: &str = "installId";

/// How a release reaches the apps that update by themselves. The others get it at once.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Rollout {
    pub hours: f64,
    /// In Unix milliseconds.
    pub published: Option<i64>,
}

/// Used by the primary window only. A problem with the saved state never keeps the app from an update.
#[derive(Default)]
pub(crate) struct Pacing {
    path: Option<PathBuf>,
    saved: Map<String, Value>,
}

impl Pacing {
    pub(crate) fn open(path: PathBuf, version: &str, now: i64) -> Self {
        let saved = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Map<String, Value>>(&bytes).ok())
            .unwrap_or_default();
        let mut pacing = Self {
            path: Some(path),
            saved,
        };
        pacing.start(version, now);
        pacing
    }

    fn start(&mut self, version: &str, now: i64) {
        let mut next = self.saved.clone();
        if next.get(INSTALL_ID).and_then(Value::as_str).is_none() {
            let random = || {
                let state = std::collections::hash_map::RandomState::new();
                state.build_hasher().finish()
            };
            let id = format!("{:016x}{:016x}", random(), random());
            next.insert(INSTALL_ID.to_owned(), json!(id));
        }
        // An older build that also starts now and then does not restart the cooldown.
        let before = next.get(LAST_VERSION).and_then(Value::as_str);
        let parse = |version: &str| semver::Version::parse(version).ok();
        let (before, running) = (before.and_then(parse), parse(version));
        if before
            .as_ref()
            .is_none_or(|before| running.as_ref() > Some(before))
        {
            next.insert(LAST_VERSION.to_owned(), json!(version));
            if before.is_some() {
                next.insert(LAST_UPDATE.to_owned(), json!(now));
            }
        }
        self.store(next);
    }

    /// What cannot be written is dropped, or the same update would be noted at every start.
    fn store(&mut self, next: Map<String, Value>) {
        if next == self.saved {
            return;
        }
        if let Some(path) = &self.path
            && let Err(error) = paseo_core::write_json_file_atomic(path, &next)
        {
            eprintln!("paseo-desktop: cannot write {}: {error}", path.display());
            return;
        }
        self.saved = next;
    }

    /// Whether `now` is within `duration` of the noted time. A time in the future comes from a
    /// clock that was moved back.
    fn within(&self, key: &str, now: i64, duration: i64) -> bool {
        let since = self.saved.get(key).and_then(Value::as_i64);
        since.is_some_and(|since| (0..duration).contains(&(now - since)))
    }

    pub(crate) fn check_is_due(&self, now: i64) -> bool {
        !self.within(LAST_CHECK, now, CHECK_INTERVAL)
    }

    pub(crate) fn checked(&mut self, now: i64) {
        let mut next = self.saved.clone();
        next.insert(LAST_CHECK.to_owned(), json!(now));
        self.store(next);
    }

    /// Whether this app may take a release by itself already.
    pub(crate) fn admits(&self, version: &str, rollout: Option<&Rollout>, now: i64) -> bool {
        let Some(rollout) = rollout else {
            return true;
        };
        if self.within(LAST_UPDATE, now, COOLDOWN) {
            return false;
        }
        let (Some(published), Some(id)) = (
            rollout.published,
            self.saved.get(INSTALL_ID).and_then(Value::as_str),
        ) else {
            return true;
        };
        let age = (now - published) as f64 / HOUR as f64;
        age < -CLOCK_SKEW_HOURS || bucket(id, version) * 100. < admitted_percent(rollout.hours, age)
    }
}

/// The share of the apps that take a release by themselves: a few at first, then all by the end.
fn admitted_percent(hours: f64, age: f64) -> f64 {
    let canary = MAX_CANARY_HOURS.min(hours / 2.);
    if age >= hours {
        100.
    } else if age <= canary {
        CANARY_PERCENT
    } else {
        CANARY_PERCENT + (100. - CANARY_PERCENT) * (age - canary) / (hours - canary)
    }
}

/// The place of this app in the rollout, from 0 to 1. Each release has another order.
fn bucket(id: &str, version: &str) -> f64 {
    let digest = Sha256::digest(format!("{id}:{version}"));
    let first = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
    f64::from(first) / 2f64.powi(32)
}

/// Whether `next` directly follows `previous` on the same minor line.
fn is_next_patch(previous: &str, next: &str) -> bool {
    let parse = |version: &str| semver::Version::parse(version).ok();
    let (Some(previous), Some(next)) = (parse(previous), parse(next)) else {
        return false;
    };
    previous.pre.is_empty()
        && next.pre.is_empty()
        && (previous.major, previous.minor, previous.patch + 1)
            == (next.major, next.minor, next.patch)
}

/// Whether a downloaded release stays when the feed names `version`, so that an app that is
/// seldom restarted does not download every release. `head` is the last release seen in an
/// unbroken line of paced ones: a missing one may have been a fix of the downloaded one.
pub(crate) fn holds(head: &str, version: &str, rollout: Option<&Rollout>) -> bool {
    rollout.is_some() && (version == head || is_next_patch(head, version))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    fn open(home: &std::path::Path, version: &str, now: i64) -> Pacing {
        Pacing::open(home.join("pacing.json"), version, now)
    }

    fn rollout(hours: f64, age: f64) -> Rollout {
        Rollout {
            hours,
            published: Some(NOW - (age * HOUR as f64) as i64),
        }
    }

    #[test]
    fn automatic_checks_are_spaced_across_restarts() {
        let home = tempfile::tempdir().unwrap();
        let mut pacing = open(home.path(), "0.1.0", NOW);
        assert!(pacing.check_is_due(NOW));
        pacing.checked(NOW);
        let pacing = open(home.path(), "0.1.0", NOW + HOUR);
        assert!(!pacing.check_is_due(NOW + HOUR));
        assert!(pacing.check_is_due(NOW + 6 * HOUR));
        // The clock was moved back.
        assert!(pacing.check_is_due(NOW - HOUR));
    }

    #[test]
    fn an_updated_app_waits_a_day_for_the_next_paced_release() {
        let home = tempfile::tempdir().unwrap();
        let old = rollout(18., 100.);
        assert!(open(home.path(), "0.1.0", NOW).admits("0.3.0", Some(&old), NOW));
        let pacing = open(home.path(), "0.2.0", NOW);
        assert!(!pacing.admits("0.3.0", Some(&old), NOW + HOUR));
        assert!(pacing.admits("0.3.0", None, NOW + HOUR));
        assert!(pacing.admits("0.3.0", Some(&old), NOW + 24 * HOUR));
        // An older build and the return to the newer one are no updates.
        open(home.path(), "0.1.0", NOW + 48 * HOUR);
        let pacing = open(home.path(), "0.2.0", NOW + 48 * HOUR);
        assert!(pacing.admits("0.3.0", Some(&old), NOW + 48 * HOUR));
    }

    #[test]
    fn a_paced_release_reaches_a_growing_share_of_the_apps() {
        assert_eq!(admitted_percent(18., 0.), 5.);
        assert_eq!(admitted_percent(18., 8.), 5.);
        assert_eq!(admitted_percent(18., 13.), 52.5);
        assert_eq!(admitted_percent(18., 18.), 100.);
        assert_eq!(admitted_percent(4., 3.), 52.5);
        let apps = |rollout: &Rollout| {
            (0..1000)
                .filter(|id| {
                    let saved = Map::from_iter([(INSTALL_ID.to_owned(), json!(id.to_string()))]);
                    let pacing = Pacing { path: None, saved };
                    pacing.admits("0.2.0", Some(rollout), NOW)
                })
                .count()
        };
        assert!((20..90).contains(&apps(&rollout(18., 1.))));
        assert!((450..600).contains(&apps(&rollout(18., 13.))));
        assert_eq!(apps(&rollout(18., 19.)), 1000);
        assert_eq!(apps(&rollout(18., -3.)), 1000);
    }

    #[test]
    fn only_the_paced_release_that_follows_leaves_a_downloaded_one() {
        let paced = rollout(18., 0.);
        assert!(holds("0.2.0", "0.2.0", Some(&paced)));
        assert!(holds("0.2.0", "0.2.1", Some(&paced)));
        assert!(!holds("0.2.0", "0.2.2", Some(&paced)));
        assert!(!holds("0.2.0", "0.3.0", Some(&paced)));
        assert!(!holds("0.2.0", "0.2.1", None));
    }
}
