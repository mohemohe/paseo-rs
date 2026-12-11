//! Native Rune desktop application shell for Paseo.
//!
//! Responsibility: own the desktop process's reusable state, view function, daemon
//! bridge startup, and startup entry point. Headless scenes keep deterministic mock
//! state; the real app connects to or starts a daemon on a dedicated bridge thread.
//!
//! MVP boundary: plugin client execution is confined to dedicated worker threads. Network,
//! agent, daemon, Boa, and blocking work must never move onto the Rune UI thread.
#![forbid(unsafe_code)]

pub mod bridge;
mod live;
mod plugin_panel;
mod plugin_view;
mod scenes;
pub mod state;
mod view;

use std::time::Duration;

use rune::AppSpec;

pub use state::State;
pub use view::view;

/// Builds the application specification, including deterministic headless scenes.
pub fn spec() -> AppSpec<State> {
    AppSpec::<State> {
        scenes: scenes::SCENES,
        ..AppSpec::new("Paseo", (1280.0, 800.0), State::default, view)
    }
}

/// Starts the real Rune application. The bridge hooks are deliberately absent from
/// [`spec`] so headless scenes and tests cannot start network or daemon work.
pub fn start() {
    let mut spec = spec();
    if !rune::is_headless() {
        spec.setup = Some(live::setup);
        spec.poll = Some(live::poll);
    }
    rune::App::new(spec)
        .on_quit_cleanup(Duration::from_secs(4), live::quit_cleanup)
        .run();
}

#[cfg(test)]
mod tests;
