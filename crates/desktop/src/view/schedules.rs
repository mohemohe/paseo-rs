use super::{Chrome, El, State, Theme, col};

pub(crate) fn schedules_pane(_state: &State, _t: &Theme, _chrome: Chrome) -> El {
    col().grow(1.0).h_full()
}
