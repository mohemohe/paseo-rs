//! When to check for, download and install releases, following upstream's updater.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

use rune::Tx;

use super::install::{Installation, Staged};
use super::pacing::{self, Pacing};
use super::{AvailableUpdate, CHECK_INTERVAL, Download};
use crate::live::WindowRole;
use crate::preferences::UpdateMode;
use crate::state::State;

/// What happens to the release in `AppUpdate::available`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Stage {
    /// Not downloaded.
    #[default]
    Available,
    Downloading(u8),
    Ready(Staged),
    Installing,
    /// The app is replaced, but this process still runs the old one.
    Installed,
    Failed(String),
}

/// What the settings page says about checking for a release.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum CheckStatus {
    #[default]
    NotChecked,
    /// The user asked for this check. Automatic ones are silent.
    Checking,
    UpToDate,
    Failed(String),
}

/// How long quitting waits for the feed before it leaves the update for the next time.
const QUIT_CHECK_WAIT: Duration = Duration::from_secs(5);

type CheckResult = Result<Option<AvailableUpdate>, String>;

pub(crate) enum Work {
    Progress(u8),
    Prepared(Result<Staged, String>),
    Installed(Result<(), String>),
}

#[derive(Default)]
pub(crate) struct AppUpdate {
    /// A newer published release.
    pub available: Option<AvailableUpdate>,
    pub stage: Stage,
    pub status: CheckStatus,
    /// When the last check the user asked for ended, in Unix milliseconds.
    pub last_checked: Option<i64>,
    /// The callout the user closed.
    pub dismissed: Option<String>,
    /// When the next automatic check is due. Set only in the live app.
    pub next_check: Option<Instant>,
    pub pacing: Pacing,
    /// The last release seen in an unbroken line of paced ones since the downloaded one.
    staged_head: Option<String>,
    check: Option<Receiver<CheckResult>>,
    work: Option<Receiver<Work>>,
    /// The download was not started by the user.
    quiet: bool,
    /// The user chose to download and install, so do both without asking again.
    install_when_ready: bool,
    /// The user is being asked about unsaved files before the installation or restart.
    confirming: bool,
    /// How many unsaved files the user chose to discard for the installation.
    discarded: usize,
}

impl AppUpdate {
    /// Identifies what the callout says, so that closing it hides nothing else.
    pub(crate) fn callout_key(&self) -> Option<String> {
        let version = &self.available.as_ref()?.version;
        let stage = match self.stage {
            Stage::Available | Stage::Ready(_) | Stage::Installed => "available",
            Stage::Downloading(_) | Stage::Installing => "installing",
            Stage::Failed(_) => "error",
        };
        Some(format!("{stage}:{version}"))
    }

    /// Whether the sidebar tells the user about the update. A download the user did not ask
    /// for stays quiet until it is ready.
    pub(crate) fn shows_callout(&self) -> bool {
        let quiet = matches!(self.stage, Stage::Downloading(_)) && self.quiet;
        !quiet && self.available.is_some() && self.callout_key() != self.dismissed
    }

    pub(crate) fn busy(&self) -> bool {
        matches!(self.stage, Stage::Downloading(_) | Stage::Installing)
    }
}

fn spawn<T: Send + 'static>(
    work: impl FnOnce(std::sync::mpsc::Sender<T>) + Send + 'static,
) -> Receiver<T> {
    let (send, receive) = channel();
    std::thread::spawn(move || work(send));
    receive
}

/// Runs on every poll of the live app. The work happens on background threads and the
/// channels are only polled here, so rendering never waits on the network.
pub(crate) fn poll(state: &mut State, tx: &mut Tx) -> bool {
    let mut changed = false;
    match state.update.check.as_ref().map(Receiver::try_recv) {
        None | Some(Err(TryRecvError::Empty)) => {}
        Some(result) => {
            state.update.check = None;
            let result = result.unwrap_or_else(|_| Err("the update check stopped".to_owned()));
            changed |= checked(state, result);
        }
    }
    changed |= poll_work(state, tx);

    let now = Instant::now();
    if state.update.check.is_none() && state.update.next_check.is_some_and(|next| now >= next) {
        state.update.next_check = Some(now + CHECK_INTERVAL);
        if state.quit_guard.role == WindowRole::Primary {
            check_if_due(state);
        } else {
            // Only the primary window asks, however many are open.
            changed |= take_known(state);
        }
    }
    if state.update.work.is_some() {
        tx.wake_after(Duration::from_millis(250));
    } else if state.update.check.is_some() {
        // Poll less often than the local editor checks: the request waits on the network,
        // and this wake redraws an idle window.
        tx.wake_after(Duration::from_millis(500));
    } else if let Some(next) = state.update.next_check {
        let remaining = next.saturating_duration_since(now);
        if !remaining.is_zero() {
            tx.wake_after(remaining);
        }
    }
    changed
}

fn check_if_due(state: &mut State) {
    // A download that is not under way needs the check to start it.
    let update = &state.update;
    let unprepared = state.settings.update_mode == UpdateMode::Automatic
        && update
            .available
            .as_ref()
            .is_some_and(|update| update.install.is_some())
        && matches!(update.stage, Stage::Available | Stage::Failed(_));
    let due = unprepared
        || update
            .pacing
            .check_is_due(crate::pull_request::now_millis());
    if due && state.settings.update_mode != UpdateMode::Off {
        start_check(state);
    }
}

fn start_check(state: &mut State) {
    state.update.check = Some(spawn(|send| {
        let _ = send.send(super::check());
    }));
}

/// Settings → アプリ情報 → 確認.
pub(crate) fn check_now(state: &mut State) {
    state.update.status = CheckStatus::Checking;
    if state.update.check.is_none() && state.live_mode {
        start_check(state);
    }
}

fn shared(state: &State) -> std::sync::MutexGuard<'_, Option<AvailableUpdate>> {
    let update = &state.quit_guard.update;
    update
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Shows in a project window what the primary one found. A release that the user looked up in
/// this window stays while the primary one waits for its turn in the rollout.
fn take_known(state: &mut State) -> bool {
    let Some(known) = shared(state).clone() else {
        return false;
    };
    let known = Some(AvailableUpdate {
        install: None,
        ..known
    });
    let changed = state.update.available != known;
    state.update.available = known;
    changed
}

/// Leaves out a release that this app does not take by itself yet.
fn admitted(state: &mut State, update: AvailableUpdate) -> Option<AvailableUpdate> {
    let update_state = &mut state.update;
    let known = update_state.available.as_ref();
    if known.is_some_and(|known| known.version == update.version) {
        return Some(update);
    }
    let rollout = update.rollout.as_ref();
    if let (Stage::Ready(_), Some(head)) = (&update_state.stage, &update_state.staged_head)
        && pacing::holds(head, &update.version, rollout)
    {
        update_state.staged_head = Some(update.version);
        return update_state.available.clone();
    }
    let now = crate::pull_request::now_millis();
    let admits = update_state.pacing.admits(&update.version, rollout, now);
    admits.then_some(update)
}

pub(crate) fn checked(state: &mut State, mut result: CheckResult) -> bool {
    if state.update.status == CheckStatus::Checking {
        state.update.last_checked = Some(crate::pull_request::now_millis());
    } else if let Ok(update) = &mut result {
        state
            .update
            .pacing
            .checked(crate::pull_request::now_millis());
        *update = update.take().and_then(|update| admitted(state, update));
    }
    let status = match &result {
        Ok(Some(_)) => CheckStatus::NotChecked,
        Ok(None) => CheckStatus::UpToDate,
        Err(error) if state.update.status == CheckStatus::Checking => {
            CheckStatus::Failed(error.clone())
        }
        Err(_) => state.update.status.clone(),
    };
    let mut changed = state.update.status != status;
    state.update.status = status;
    // An installation in progress is past the point where the feed matters.
    let (Ok(mut available), false) = (result, state.update.stage == Stage::Installing) else {
        return changed;
    };
    if state.quit_guard.role == WindowRole::Primary {
        *shared(state) = available.clone();
    } else if let Some(update) = &mut available {
        // One window per app installs the update.
        update.install = None;
    }
    if state.update.available != available {
        let same_release = matches!(
            (&state.update.available, &available),
            (Some(old), Some(new)) if old.version == new.version
        );
        state.update.available = available;
        changed = true;
        if !same_release {
            // Dropping the receiver also stops a download of the older release.
            state.update.work = None;
            state.update.install_when_ready = false;
            state.update.stage = Stage::Available;
            state.update.staged_head = None;
        }
    }
    let waiting = matches!(state.update.stage, Stage::Available | Stage::Failed(_));
    if waiting && state.settings.update_mode == UpdateMode::Automatic {
        changed |= download_quietly(state);
    }
    changed
}

/// Settings → アプリ情報 → 自動更新.
pub(crate) fn set_mode(state: &mut State, mode: UpdateMode) {
    crate::state::update_settings(state, |settings| settings.update_mode = mode);
    if mode == UpdateMode::Automatic && state.update.stage == Stage::Available {
        download_quietly(state);
    }
    if mode != UpdateMode::Off && state.update.next_check.is_some() {
        state.update.next_check = Some(Instant::now());
    }
}

fn download_quietly(state: &mut State) -> bool {
    state.update.install_when_ready = false;
    let started = start_download(state);
    state.update.quiet = started;
    started
}

/// Downloads the release if this app can install it.
fn start_download(state: &mut State) -> bool {
    let Some(update) = &state.update.available else {
        return false;
    };
    let Some((installation, download)) = update.install.clone() else {
        return false;
    };
    let version = update.version.clone();
    state.update.quiet = false;
    state.update.stage = Stage::Downloading(0);
    if state.live_mode {
        state.update.work = Some(spawn(move |send| {
            let progress = |percent| send.send(Work::Progress(percent)).is_ok();
            let prepared = super::install::prepare(&installation, &version, &download, &progress);
            let _ = send.send(Work::Prepared(prepared));
        }));
    }
    true
}

fn poll_work(state: &mut State, tx: &mut Tx) -> bool {
    let mut changed = false;
    while let Some(result) = state.update.work.as_ref().map(Receiver::try_recv) {
        match result {
            Err(TryRecvError::Empty) => break,
            Err(TryRecvError::Disconnected) => state.update.work = None,
            Ok(work) => changed |= worked(state, work, tx),
        }
    }
    changed
}

fn worked(state: &mut State, work: Work, tx: &mut Tx) -> bool {
    let stage = match work {
        Work::Progress(percent) => Stage::Downloading(percent),
        Work::Prepared(Ok(staged)) => {
            state.update.staged_head = Some(staged.version().to_owned());
            state.update.stage = Stage::Ready(staged);
            if state.update.install_when_ready {
                request_restart(state, tx);
            }
            return true;
        }
        Work::Installed(Ok(())) => {
            state.update.stage = Stage::Installed;
            // More files may have been edited while the app was being replaced.
            if crate::tab_menu::unsaved_files(state) > state.update.discarded {
                request_restart(state, tx);
            } else {
                restart(state, tx);
            }
            return true;
        }
        Work::Prepared(Err(error)) | Work::Installed(Err(error)) => Stage::Failed(error),
    };
    let changed = state.update.stage != stage;
    state.update.stage = stage;
    changed
}

/// The main button of the callout and of the settings row.
pub(crate) fn act(state: &mut State, tx: &mut Tx) {
    match state.update.stage {
        Stage::Available => {
            state.update.install_when_ready = true;
            if !start_download(state)
                && let Some(update) = &state.update.available
            {
                let url = update.url.clone();
                crate::sidebar_actions::open_help_link(state, &url);
            }
        }
        // Retrying a quiet download is no request to restart.
        Stage::Failed(_) => {
            start_download(state);
        }
        Stage::Ready(_) | Stage::Installed => request_restart(state, tx),
        Stage::Downloading(_) | Stage::Installing => {}
    }
}

/// Updating ends in a restart, so it asks about unsaved files as quitting does.
fn request_restart(state: &mut State, tx: &mut Tx) {
    state.update.discarded = 0;
    match crate::tab_menu::request_quit(state) {
        rune::QuitResponse::Quit => restart(state, tx),
        rune::QuitResponse::Defer => state.update.confirming = true,
    }
}

/// Continues after the question about unsaved files. Returns whether it was about an update.
pub(crate) fn confirmed(state: &mut State, tx: &mut Tx) -> bool {
    let confirming = std::mem::take(&mut state.update.confirming);
    if confirming {
        state.update.discarded = crate::tab_menu::unsaved_files(state);
        restart(state, tx);
    }
    confirming
}

pub(crate) fn cancelled(state: &mut State) {
    state.update.confirming = false;
    state.update.install_when_ready = false;
}

/// This app quits for the release that replaces it.
static REPLACED: AtomicBool = AtomicBool::new(false);

/// Whether the app comes back at once as another release, so its daemon leaves the terminals to
/// the daemon of that one (upstream `keepsTerminalsOnStop`).
pub(crate) fn is_replaced() -> bool {
    REPLACED.load(Ordering::SeqCst)
}

/// Installs the downloaded release, or starts the installed one.
fn restart(state: &mut State, tx: &mut Tx) {
    match std::mem::take(&mut state.update.stage) {
        Stage::Ready(staged) => {
            state.update.stage = Stage::Installing;
            if state.live_mode {
                state.update.work = Some(spawn(move |send| {
                    let _ = send.send(Work::Installed(staged.install()));
                }));
            }
        }
        Stage::Installed => {
            state.update.stage = Stage::Installed;
            if state.live_mode {
                REPLACED.store(true, Ordering::SeqCst);
            }
            let installation = state.update.available.as_ref();
            match installation.and_then(|update| update.install.as_ref()) {
                Some((installation, _)) => installation.relaunch(tx),
                None => tx.relaunch(),
            }
        }
        stage => state.update.stage = stage,
    }
}

/// What is left of an update when the app quits.
pub(crate) enum Unfinished {
    /// The downloaded release and the last one seen since that leaves it.
    Install(Staged, String),
    Installing(Receiver<Work>),
}

/// A downloaded release is installed when the app quits, unless the user wants to choose when.
pub(crate) fn unfinished(state: &mut State) -> Option<Unfinished> {
    match &state.update.stage {
        Stage::Ready(staged) if state.settings.update_mode == UpdateMode::Automatic => {
            let head = state.update.staged_head.clone();
            let head = head.unwrap_or_else(|| staged.version().to_owned());
            Some(Unfinished::Install(staged.clone(), head))
        }
        Stage::Installing => state.update.work.take().map(Unfinished::Installing),
        _ => None,
    }
}

impl Unfinished {
    /// Runs on a background thread while the app quits.
    pub(crate) fn finish(self) {
        match self {
            Self::Install(staged, head) => {
                if still_published(staged.version(), &head, super::check)
                    && let Err(error) = staged.install()
                {
                    eprintln!("could not install the update: {error}");
                }
            }
            Self::Installing(work) => while work.recv().is_ok() {},
        }
    }
}

/// Whether the feed still names the downloaded release or a paced one that follows it: a withdrawn
/// one is not installed.
fn still_published(
    version: &str,
    head: &str,
    check: impl FnOnce() -> CheckResult + Send + 'static,
) -> bool {
    let checked = spawn(|send| {
        let _ = send.send(check());
    })
    .recv_timeout(QUIT_CHECK_WAIT);
    matches!(checked, Ok(Ok(Some(update)))
        if update.version == version
            || pacing::holds(head, &update.version, update.rollout.as_ref()))
}

fn example(version: &str) -> AvailableUpdate {
    AvailableUpdate {
        version: version.to_owned(),
        url: super::RELEASES_URL.to_owned(),
        rollout: None,
        install: Some((
            Installation::example(),
            Download {
                url: String::new(),
                size: 1,
                sha256: String::new(),
            },
        )),
    }
}

pub(crate) fn ready_scene(state: &mut State) {
    state.update.available = Some(example("9.9.9"));
    state.update.stage = Stage::Ready(Staged::example("9.9.9"));
}

#[cfg(test)]
mod tests {
    use rune::{Env, Runtime};

    use super::*;

    fn release(version: &str) -> CheckResult {
        Ok(Some(example(version)))
    }

    fn paced(version: &str) -> CheckResult {
        let rollout = Some(pacing::Rollout {
            hours: 18.,
            published: None,
        });
        Ok(Some(AvailableUpdate {
            rollout,
            ..example(version)
        }))
    }

    #[test]
    fn a_downloaded_release_stays_until_it_is_not_the_one_before() {
        let mut state = State::default();
        checked(&mut state, paced("0.2.0"));
        let mut rt = runtime(state);
        work(&mut rt, Work::Prepared(Ok(Staged::example("0.2.0"))));
        for next in ["0.2.1", "0.2.2"] {
            assert!(!checked(&mut rt.state, paced(next)));
            assert!(matches!(rt.state.update.stage, Stage::Ready(_)));
        }
        // A release was missed, which may have fixed the downloaded one.
        assert!(checked(&mut rt.state, paced("0.2.4")));
        assert_eq!(rt.state.update.stage, Stage::Downloading(0));
        work(&mut rt, Work::Prepared(Ok(Staged::example("0.2.4"))));
        // The user asked for the newest one.
        check_now(&mut rt.state);
        assert!(checked(&mut rt.state, paced("0.2.5")));
        assert_eq!(rt.state.update.available.as_ref().unwrap().version, "0.2.5");
    }

    fn runtime(state: State) -> Runtime<State> {
        let spec = crate::spec();
        let mut runtime = Runtime::new(state, spec.view, spec.size, Env::new(true, 1.0));
        runtime.frame(0.016);
        runtime
    }

    fn work(rt: &mut Runtime<State>, work: Work) {
        rt.update(|state, tx| {
            worked(state, work, tx);
        });
        rt.frame(0.016);
    }

    #[test]
    fn an_automatic_download_stays_quiet_until_it_can_be_installed() {
        let mut state = State::default();
        assert!(checked(&mut state, release("0.2.0")));
        assert_eq!(state.update.stage, Stage::Downloading(0));
        assert!(!state.update.shows_callout());
        // The next check finds the same release and leaves the download alone.
        assert!(!checked(&mut state, release("0.2.0")));

        let mut rt = runtime(state);
        assert!(rt.find("update-callout").is_none());
        work(&mut rt, Work::Prepared(Ok(Staged::example("0.2.0"))));
        assert!(matches!(rt.state.update.stage, Stage::Ready(_)));
        rt.click("update-callout-action");
        rt.frame(0.016);
        assert_eq!(rt.state.update.stage, Stage::Installing);
        // It is past the point where a check matters.
        checked(&mut rt.state, Ok(None));
        assert!(rt.state.update.available.is_some());
        assert_eq!(rt.state.update.stage, Stage::Installing);
    }

    #[test]
    fn a_download_the_user_starts_is_installed_when_it_is_ready() {
        let mut state = State::default();
        state.settings.update_mode = UpdateMode::Notify;
        checked(&mut state, release("0.2.0"));
        assert_eq!(state.update.stage, Stage::Available);
        let mut rt = runtime(state);
        rt.click("update-callout-action");
        rt.frame(0.016);
        assert_eq!(rt.state.update.stage, Stage::Downloading(0));
        assert!(rt.find("update-callout").is_some());

        work(&mut rt, Work::Prepared(Err("offline".into())));
        assert_eq!(rt.state.update.stage, Stage::Failed("offline".into()));
        rt.click("update-callout-action");
        assert_eq!(rt.state.update.stage, Stage::Downloading(0));
        work(&mut rt, Work::Prepared(Ok(Staged::example("0.2.0"))));
        assert_eq!(rt.state.update.stage, Stage::Installing);
    }

    #[test]
    fn retrying_a_quiet_download_does_not_restart_the_app() {
        let mut state = State::default();
        checked(&mut state, release("0.2.0"));
        let mut rt = runtime(state);
        work(&mut rt, Work::Prepared(Err("offline".into())));
        rt.click("update-callout-action");
        rt.frame(0.016);
        assert!(rt.find("update-callout").is_some());
        work(&mut rt, Work::Prepared(Ok(Staged::example("0.2.0"))));
        assert!(matches!(rt.state.update.stage, Stage::Ready(_)));
    }

    #[test]
    fn files_edited_during_the_installation_are_asked_about() {
        let mut state = State::default();
        state.update.available = Some(example("0.2.0"));
        state.update.stage = Stage::Installing;
        crate::state::file_tab::open_dirty_file(&mut state, "src/main.rs");
        let mut rt = runtime(state);
        work(&mut rt, Work::Installed(Ok(())));
        assert!(rt.state.update.confirming);
        rt.click("tab-cancel");
        rt.frame(0.016);
        assert_eq!(rt.state.update.stage, Stage::Installed);
        assert!(rt.find("update-callout-action").is_some());
    }

    #[test]
    fn unsaved_files_are_asked_about_before_the_restart() {
        let mut state = State::default();
        crate::state::file_tab::open_dirty_file(&mut state, "src/main.rs");
        ready_scene(&mut state);
        let mut rt = runtime(state);
        rt.click("update-callout-action");
        rt.frame(0.016);
        assert!(matches!(rt.state.update.stage, Stage::Ready(_)));
        rt.click("tab-cancel");
        rt.frame(0.016);
        assert!(!rt.state.update.confirming);

        rt.click("update-callout-action");
        rt.frame(0.016);
        rt.click("tab-archive");
        assert_eq!(rt.state.update.stage, Stage::Installing);
        // The same file is not asked about twice.
        work(&mut rt, Work::Installed(Ok(())));
        assert_eq!(rt.state.update.stage, Stage::Installed);
        assert!(!rt.state.update.confirming);
    }

    #[test]
    fn closing_the_callout_hides_it_until_something_changes() {
        let mut state = State::default();
        state.settings.update_mode = UpdateMode::Notify;
        checked(&mut state, release("0.2.0"));
        let mut rt = runtime(state);
        rt.click("update-callout-dismiss");
        rt.frame(0.016);
        assert!(rt.find("update-callout").is_none());
        checked(&mut rt.state, release("0.2.0"));
        assert!(!rt.state.update.shows_callout());
        checked(&mut rt.state, release("0.3.0"));
        assert!(rt.state.update.shows_callout());
    }

    #[test]
    fn a_project_window_leaves_the_installation_to_the_primary_one() {
        let mut state = State::default();
        state.quit_guard.role = WindowRole::Project;
        checked(&mut state, release("0.2.0"));
        assert_eq!(state.update.stage, Stage::Available);
        assert!(state.update.available.unwrap().install.is_none());

        // A window opened later knows what the primary one found.
        let mut primary = State::default();
        checked(&mut primary, release("0.2.0"));
        let mut project = State::default();
        project.quit_guard = primary.quit_guard.project();
        assert!(take_known(&mut project));
        assert!(!take_known(&mut project));
        let known = project.update.available.clone().unwrap();
        assert_eq!((&*known.version, known.install), ("0.2.0", None));
        checked(&mut primary, Ok(None));
        assert!(!take_known(&mut project));
        assert!(project.update.available.is_some());
    }

    #[test]
    fn the_settings_page_chooses_how_to_update() {
        let mut state = State::default();
        state.settings.update_mode = UpdateMode::Off;
        crate::state::open_settings(&mut state);
        crate::state::select_settings_section(&mut state, crate::state::SettingsSection::About);
        let mut rt = runtime(state);
        assert!(rt.find("settings-update-install").is_none());
        rt.click("settings-update-check");
        assert_eq!(rt.state.update.status, CheckStatus::Checking);
        rt.update(|state, _| {
            checked(state, Ok(None));
        });
        rt.frame(0.016);
        let shown = |rt: &Runtime<State>| {
            rt.elements().iter().any(|element| {
                element
                    .text
                    .as_deref()
                    .is_some_and(|text| text.starts_with("アプリは最新です。最終確認: "))
            })
        };
        assert!(shown(&rt));
        rt.click("settings-update-check");
        // Only the automatic mode downloads by itself.
        checked(&mut rt.state, release("0.2.0"));
        assert_eq!(rt.state.update.stage, Stage::Available);
        rt.frame(0.016);
        rt.click("settings-update-mode-automatic");
        assert_eq!(rt.state.settings.update_mode, UpdateMode::Automatic);
        assert_eq!(rt.state.update.stage, Stage::Downloading(0));
        work(&mut rt, Work::Prepared(Ok(Staged::example("0.2.0"))));
        rt.click("settings-update-install");
        assert_eq!(rt.state.update.stage, Stage::Installing);
    }

    #[test]
    fn a_downloaded_release_is_installed_on_quit_only_in_the_automatic_mode() {
        let mut state = State::default();
        checked(&mut state, release("0.2.0"));
        assert!(unfinished(&mut state).is_none());
        state.update.stage = Stage::Ready(Staged::example("0.2.0"));
        assert!(matches!(
            unfinished(&mut state),
            Some(Unfinished::Install(staged, _)) if staged.version() == "0.2.0"
        ));
        state.settings.update_mode = UpdateMode::Notify;
        assert!(unfinished(&mut state).is_none());

        // Quitting lets an installation that is under way end.
        let (send, receive) = channel();
        state.update.stage = Stage::Installing;
        state.update.work = Some(receive);
        let installing = unfinished(&mut state).unwrap();
        send.send(Work::Installed(Ok(()))).unwrap();
        drop(send);
        installing.finish();
    }

    #[test]
    fn a_withdrawn_release_is_not_installed_on_quit() {
        let published = |check: fn() -> CheckResult| still_published("0.2.0", "0.2.0", check);
        assert!(published(|| release("0.2.0")));
        assert!(published(|| paced("0.2.1")));
        assert!(!published(|| release("0.2.1")));
        assert!(!published(|| Ok(None)));
        assert!(!published(|| Err("offline".into())));
    }

    #[test]
    fn a_failed_check_is_reported_only_to_the_user_who_asked() {
        let mut state = State::default();
        checked(&mut state, release("0.2.0"));
        assert!(!checked(&mut state, Err("offline".into())));
        assert!(state.update.available.is_some());
        assert_eq!(state.update.last_checked, None);
        check_now(&mut state);
        assert!(checked(&mut state, Err("offline".into())));
        assert!(state.update.last_checked.is_some());
        assert_eq!(state.update.status, CheckStatus::Failed("offline".into()));
        // A feed that catches up with this build hides the release again.
        assert!(checked(&mut state, Ok(None)));
        assert_eq!(state.update.available, None);
        assert_eq!(state.update.status, CheckStatus::UpToDate);
    }
}
