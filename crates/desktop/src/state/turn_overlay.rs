//! Only one turn's menu or statistics card can be open in the timeline.

use rune::Tx;

/// The composer element whose details share this overlay; split panes prefix it.
pub(crate) const CONTEXT_DETAILS: &str = "composer-context";

#[derive(Clone, Debug, Default)]
pub(crate) enum TurnOverlay {
    #[default]
    Closed,
    Fork(String),
    Rewind(String),
    Stats {
        key: String,
        trigger: bool,
        surface: bool,
        focused: bool,
        close_at: Option<f64>,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum StatsSource {
    Trigger,
    Surface,
    Focus,
}

impl TurnOverlay {
    pub(crate) fn dismiss(&mut self) -> bool {
        !matches!(std::mem::take(self), Self::Closed)
    }

    /// Closes what is open for Escape. `false` lets the key go on: the context details open
    /// under a pointer that merely rests beside Stop, and Escape there still means the agent.
    pub(crate) fn escape(&mut self) -> bool {
        let hovered = matches!(self, Self::Stats { key, focused: false, .. }
            if key.ends_with(CONTEXT_DETAILS));
        self.dismiss() && !hovered
    }

    pub(crate) fn shows_stats(&self, footer: &str) -> bool {
        matches!(self, Self::Stats { key, .. } if key == footer)
    }

    pub(crate) fn open_stats(&mut self, footer: &str) {
        *self = Self::Stats {
            key: footer.to_owned(),
            trigger: false,
            surface: false,
            focused: false,
            close_at: None,
        };
    }

    /// A leave can race the next enter (and an old card's unmount can follow a new
    /// trigger's enter). Track these separately so crossing the 8 pt gap never flickers.
    pub(crate) fn stats_changed(
        &mut self,
        footer: &str,
        source: StatsSource,
        active: bool,
        tx: &mut Tx,
    ) {
        if !self.shows_stats(footer) {
            // The fork menu is modal while mounted. If its running turn completed
            // underneath it, the next trigger can replace the unmounted menu.
            if !active || matches!(source, StatsSource::Surface) {
                return;
            }
            self.open_stats(footer);
        }
        let Self::Stats {
            trigger,
            surface,
            focused,
            close_at,
            ..
        } = self
        else {
            return;
        };
        match source {
            StatsSource::Trigger => *trigger = active,
            StatsSource::Surface => *surface = active,
            StatsSource::Focus => *focused = active && tx.focus_visible(),
        }
        if *trigger || *surface || *focused {
            *close_at = None;
        } else if close_at.is_none() {
            let due = tx.clock() + 0.1;
            *close_at = Some(due);
            tx.wake_at(due);
        }
    }

    pub(crate) fn expire(&mut self, seconds: f64) -> bool {
        matches!(self, Self::Stats { close_at: Some(due), .. } if seconds >= *due) && self.dismiss()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statistics_grace_allows_pointer_transit_and_ignores_stale_leaves() {
        let mut overlay = TurnOverlay::default();
        let tx = &mut Tx::default();
        overlay.stats_changed("a", StatsSource::Trigger, true, tx);
        assert!(overlay.shows_stats("a"));
        overlay.stats_changed("a", StatsSource::Trigger, false, tx);
        assert!(!overlay.expire(0.099));
        overlay.stats_changed("a", StatsSource::Surface, true, tx);
        assert!(!overlay.expire(0.1));
        overlay.stats_changed("b", StatsSource::Trigger, true, tx);
        overlay.stats_changed("a", StatsSource::Surface, false, tx);
        assert!(!overlay.expire(0.1));
        assert!(overlay.shows_stats("b"));
        overlay.stats_changed("b", StatsSource::Trigger, false, tx);
        assert!(overlay.expire(0.1));
        assert!(!overlay.shows_stats("b"));
    }
}
