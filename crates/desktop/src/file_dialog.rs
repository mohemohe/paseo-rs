//! Native file dialogs. They run off the UI thread, which would otherwise stop drawing the window
//! below them. [`poll`] applies what the user chose.
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};

use crate::state::State;

type Apply = Box<dyn FnOnce(&mut State) + Send>;

pub(crate) struct Dialogs {
    chosen: Sender<Apply>,
    results: Receiver<Apply>,
}

impl Default for Dialogs {
    fn default() -> Self {
        let (chosen, results) = channel();
        Self { chosen, results }
    }
}

/// Shows `dialog` and calls `apply` with its result unless the user cancels.
pub(crate) fn open(
    state: &State,
    dialog: impl FnOnce() -> Option<PathBuf> + Send + 'static,
    apply: impl FnOnce(&mut State, PathBuf) + Send + 'static,
) {
    if cfg!(test) || rune::is_headless() {
        return;
    }
    let chosen = state.dialogs.chosen.clone();
    let waker = state.compose.waker();
    std::thread::spawn(move || {
        let Some(path) = dialog() else { return };
        let apply: Apply = Box::new(move |state| apply(state, path));
        if chosen.send(apply).is_ok()
            && let Some(waker) = waker
        {
            waker();
        }
    });
}

pub(crate) fn poll(state: &mut State) -> bool {
    let chosen: Vec<_> = state.dialogs.results.try_iter().collect();
    let changed = !chosen.is_empty();
    for apply in chosen {
        apply(state);
    }
    changed
}
