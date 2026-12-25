//! The composer (upstream `composer/index.tsx`, `composer/input/input.tsx` and
//! `panels/agent-tracks.tsx`): the pills above the box, then the rounded box with the
//! attachment tray, the auto-growing text and the toolbar (attach, model, effort, permission
//! mode and provider toggles on the left; the context ring and the send / stop disc on the
//! right).

mod context_details;
mod fullscreen;
mod queue;

use std::path::PathBuf;
use std::sync::Mutex;

use rune::{Color, El, Icon, Key, KeyEvent, SurfaceFit, Tx, col, el, icon, row, text};
use rune_kit::{Kit, Menu, MenuItem, Placement, TextArea};

use super::plugin_controls;
use super::tracks::PillPane;
use crate::completion::{self, ClientCommand, Popup, Row, Source};
use crate::composer::{
    self, AttachmentKind, ComposerAttachment, ConfigChange, ControlTarget, ControlsView, Density,
    UploadStatus,
};
use crate::i18n::{Lang, tr, trf};
use crate::icons;
use crate::plugin_composer::PillOwner;
use crate::state::{
    ComposerDraftKey, ShellMenu, State, interrupt_selected_agent, set_open_menu, split_host_plugin,
};
use crate::theme::{self, Theme, metrics, type_scale};
use crate::view::ScrollBarExt;

/// The text input's key: ⌘L focuses it.
pub(crate) const COMPOSER_INPUT_KEY: &str = "composer";
/// Upstream ja `composer.input.placeholder.desktop`.
const PLACEHOLDER: &str = "エージェントにメッセージ、@ファイル、/コマンドや/スキルを入力";
/// Upstream ja `composer.input.placeholder.mobile`: the placeholder of a composer too narrow
/// for the desktop one.
const PLACEHOLDER_COMPACT: &str = "メッセージ、@ファイル、/コマンド";
/// Upstream ja `composer.attachments.dropFilesHere`.
const DROP_FILES_HERE: &str = "ここにファイルをドロップ";
/// Upstream ja `message.attachments.file`: a file pill's type without an extension.
const FILE_TYPE_FALLBACK: &str = "ファイル";
/// Upstream ja `composer.input.accessibilityLabel`.
const INPUT_LABEL: &str = "エージェントにメッセージ...";
/// Upstream ja `composer.input.focusHint` with the mac shortcut.
#[cfg(test)]
const FOCUS_HINT: &str = "⌘Lでフォーカス";
/// Upstream `palette.red[600]`, the stop disc.
const STOP_RED: &str = "#dc2626";
/// Upstream `palette.yellow[400]`: fast mode on.
const FAST_ON: &str = "#fbbf24";
/// Upstream `palette.purple[500]`: Ultracode on.
const ULTRACODE_ON: &str = "#a855f7";
/// Upstream `palette.amber[500]`: the context ring from 70%.
const RING_WARNING: &str = "#f59e0b";
const DISC: f32 = 28.0;
/// Upstream `POINTER_OVERHANG` (`composer/input/toolbar-rails.ts`).
const TOOLBAR_OVERHANG: f32 = 6.0;
/// The default maximum rows of the composer input before it scrolls.
const MAX_INPUT_ROWS: usize = 8;

/// Key prefix for a composer's controls: a split pane's composer carries its pane id whether
/// focused or not, and the composer of a remote view carries its host.
#[derive(Clone)]
pub(super) struct Keys {
    pane: Option<u64>,
    remote_server: Option<String>,
}

impl Keys {
    fn pane(id: Option<u64>) -> Self {
        Self {
            pane: id,
            remote_server: None,
        }
    }

    fn remote(server_id: &str) -> Self {
        Self {
            pane: None,
            remote_server: Some(server_id.to_owned()),
        }
    }

    fn for_owner(owner: &ComposerDraftKey, pane: Option<u64>) -> Self {
        match owner.server_id.as_deref() {
            Some(server_id) if owner.chat.is_none() => Self::remote(server_id),
            _ => Self::pane(pane),
        }
    }

    pub(super) fn get(&self, key: &str) -> String {
        if let Some(server_id) = &self.remote_server {
            return format!("remote-composer-{server_id}-{key}");
        }
        super::pane_key(self.pane, key)
    }

    fn pane_id(&self) -> Option<u64> {
        if self.remote_server.is_some() {
            return None;
        }
        self.pane
    }
}

/// The composer column: pills, queue feedback, and the box. `toolbar_width` is the toolbar's
/// width at the last layout, which picks how much of the toolbar shows.
pub(crate) fn composer(
    state: &State,
    t: &Theme,
    chrome: super::Chrome,
    layer: &mut Vec<El>,
    pane: Option<u64>,
) -> El {
    let Some(key) = state.selected_composer_key() else {
        return el();
    };
    let keys = Keys::for_owner(&key, pane);
    if state.compose.fullscreen && !key.is_remote() {
        return fullscreen::editor(state, t, chrome, keys, &key);
    }
    let toolbar_width = chrome.composer_toolbar;
    let kit = theme::kit(t.dark);
    let view = composer::controls_view(state);
    let creating = state.compose.creating.contains_key(&key);
    let mut column = super::content_width(col().key(keys.get("composer-area"))).gap(10.0);
    // Upstream renders the agent tracks in the agent panel only, not on a draft, nor in a
    // plugin's chat.
    if !key.is_draft() && key.chat.is_none() {
        let pane = PillPane {
            id: pane,
            focused: true,
        };
        let pills = if key.is_remote() {
            remote_pills(state, pane, t, layer)
        } else {
            let agent = state.selected_agent();
            agent.and_then(|agent| pills_row(state, &agent.id, pane, t, layer))
        };
        column = column.children(pills);
    }
    if !key.is_draft()
        && let Some(track) = queue::track(state, &key, t)
    {
        column.push_child(track);
    }
    if let Some(notice) = composer::selected_notice(state) {
        column.push_child(
            text(notice)
                .key(keys.get("composer-notice"))
                .role("status")
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .w_full()
                .px(4.0),
        );
    }
    if let Some(error) = failed_edits(state, &key, &keys, t) {
        column.push_child(error);
    }
    if let Some(banner) = switch_banner(state, &key, &keys, t) {
        column.push_child(banner);
    }

    let mut boxed = col()
        .key(keys.get("composer-box"))
        .role("form")
        .label("Prompt composer and submission controls")
        .w_full()
        .fill(t.surface1)
        .border(
            1.0,
            if state.composer.focused {
                t.border_focus
            } else {
                t.border_accent
            },
        )
        .radius(16.0)
        .pt(16.0)
        .px(16.0)
        .pb(12.0)
        .gap(12.0);
    if creating {
        boxed = boxed.opacity(0.6);
    }
    if let Some(attachments) = state.compose.attachments.get(&key)
        && !attachments.is_empty()
    {
        boxed.push_child(attachment_tray(
            state,
            attachments,
            creating,
            t,
            keys.clone(),
        ));
    }
    boxed.push_child(text_surface(
        state,
        t,
        creating,
        chrome,
        keys.clone(),
        &key,
        toolbar_width,
        chrome.editor_rows,
        true,
    ));
    boxed.push_child(toolbar(
        state,
        view.as_ref(),
        toolbar_width,
        t,
        &kit,
        layer,
        keys,
        &key,
        true,
    ));
    column.child(boxed)
}

/// Settings the agent did not take after a provider switch, to try again or drop.
fn failed_edits(state: &State, key: &ComposerDraftKey, keys: &Keys, t: &Theme) -> Option<El> {
    let message = composer::provider_switch::failed_edits(state, key)?;
    let lang = state.settings.lang();
    let button = |name: &str, label: &'static str, action: fn(&mut State, &ComposerDraftKey)| {
        let owner = key.clone();
        row()
            .key(keys.get(name))
            .role("button")
            .label(tr(lang, label))
            .focusable(true)
            .h(28.0)
            .px(8.0)
            .radius(6.0)
            .center_y()
            .hover_fill(t.surface2)
            .on_press(move |state: &mut State| action(state, &owner))
            .child(
                text(tr(lang, label))
                    .font(type_scale::sm())
                    .color(t.foreground),
            )
    };
    Some(
        row()
            .key(keys.get("composer-error"))
            .role("alert")
            .label(message)
            .w_full()
            .center_y()
            .gap(8.0)
            .pl(12.0)
            .pr(6.0)
            .py(4.0)
            .fill(t.surface1)
            .radius(6.0)
            .border(1.0, t.border)
            .child(
                text(message)
                    .font(type_scale::sm())
                    .color(t.destructive)
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .wrap(),
            )
            .child(button(
                "composer-error-retry",
                "再試行",
                composer::provider_switch::retry_failed_edits,
            ))
            .child(button(
                "composer-error-dismiss",
                "閉じる",
                composer::provider_switch::dismiss_failed_edits,
            )),
    )
}

/// The provider the next message moves the agent to, with a way back.
fn switch_banner(state: &State, key: &ComposerDraftKey, keys: &Keys, t: &Theme) -> Option<El> {
    let message = composer::provider_switch::banner(state, key)?;
    let owner = key.clone();
    Some(
        row()
            .key(keys.get("composer-provider-switch"))
            .role("status")
            .label(message.clone())
            .w_full()
            .center_y()
            .gap(8.0)
            .pl(12.0)
            .pr(6.0)
            .py(4.0)
            .fill(t.surface1)
            .radius(6.0)
            .border(1.0, t.border)
            .child(icon(&icons::ARROW_RIGHT_LEFT, metrics::ICON_SM).color(t.foreground_muted))
            .child(
                text(message)
                    .font(type_scale::sm())
                    .color(t.foreground_muted)
                    .grow(1.0)
                    .shrink()
                    .truncate(),
            )
            .child(
                row()
                    .key(keys.get("composer-provider-switch-cancel"))
                    .role("button")
                    .label(tr(state.settings.lang(), "キャンセル"))
                    .focusable(true)
                    .h(28.0)
                    .px(8.0)
                    .radius(6.0)
                    .center_y()
                    .hover_fill(t.surface2)
                    .on_press(move |state: &mut State| {
                        composer::provider_switch::clear(state, &owner);
                    })
                    .child(
                        text(tr(state.settings.lang(), "キャンセル"))
                            .font(type_scale::sm())
                            .color(t.foreground),
                    ),
            ),
    )
}

/// An unfocused split pane's composer: the pane owner's own draft in the same `TextArea` as
/// the active composer, attachment chips and a live toolbar whose controls target the pane's
/// own agent, in the pane's box and toolbar height. Pressing the text focuses the pane
/// (swapping the active draft through `sync_composer_owner`) and its editor keeps the same
/// owner-scoped key, so the click lands on that editor. An owner whose composer was fullscreen
/// shows its own fullscreen panel instead (except for a remote composer, which never goes
/// fullscreen).
pub(crate) fn inactive_composer(
    state: &State,
    owner: &ComposerDraftKey,
    id: Option<u64>,
    t: &Theme,
    chrome: super::Chrome,
    layer: &mut Vec<El>,
) -> El {
    if !owner.is_remote() && state.compose.fullscreen_owners.contains(owner) {
        return fullscreen::inactive_editor(state, owner, id, t, chrome);
    }
    let kit = theme::kit(t.dark);
    let view = composer::controls_view_for_owner(state, owner);
    let creating = state.compose.creating.contains_key(owner);
    let keys = Keys::for_owner(owner, id);
    // Each pane's toolbar picks its density from its own width and its own previous density.
    // Until its first layout, assume the most folded width rather than borrowing the focused
    // composer's width.
    let pane_width = chrome.pane_toolbar_width(id);
    let owner_press = owner.clone();
    let mut column = super::content_width(
        col()
            .key(keys.get("composer-area"))
            .gap(10.0)
            .cursor(rune::Cursor::Text)
            // Act on the press itself, before the pane swap replaces this surface, so the
            // focus request lands on the real editor in the same interaction.
            .press_on_down()
            .on_press_tx(move |state: &mut State, tx: &mut Tx| {
                if let Some(id) = id {
                    state.focus_pane(id);
                }
                state.activate_composer_owner(&owner_press);
                let input_key = state.composer_input_key(&owner_press);
                tx.focus(&input_key, false);
            }),
    );
    if !owner.is_draft() && !owner.is_remote() && owner.chat.is_none() {
        let pane = PillPane { id, focused: false };
        column = column.children(state.with_tracks_of(&owner.agent_id, || {
            pills_row(state, &owner.agent_id, pane, t, layer)
        }));
    }
    let mut boxed = col()
        .key(keys.get("composer-box"))
        .role("form")
        .label("Prompt composer and submission controls")
        .w_full()
        .fill(t.surface1)
        .border(1.0, t.border_accent)
        .radius(16.0)
        .pt(16.0)
        .px(16.0)
        .pb(12.0)
        .gap(12.0);
    if creating {
        boxed = boxed.opacity(0.6);
    }
    if let Some(attachments) = state.compose.attachments.get(owner)
        && !attachments.is_empty()
    {
        boxed.push_child(attachment_tray(
            state,
            attachments,
            creating,
            t,
            keys.clone(),
        ));
    }
    boxed.push_child(text_surface(
        state,
        t,
        creating,
        chrome,
        keys.clone(),
        owner,
        pane_width,
        None,
        false,
    ));
    boxed.push_child(toolbar(
        state,
        view.as_ref(),
        pane_width,
        t,
        &kit,
        layer,
        keys,
        owner,
        false,
    ));
    column.push_child(boxed);
    column
}

/// The fullscreen panel of an unfocused pane whose tab has no active composer (a new-tab
/// draft), when its owner was fullscreen; `None` otherwise.
pub(crate) fn inactive_fullscreen_editor(
    state: &State,
    owner: &ComposerDraftKey,
    id: Option<u64>,
    t: &Theme,
    chrome: super::Chrome,
) -> Option<El> {
    (!owner.is_remote() && state.compose.fullscreen_owners.contains(owner))
        .then(|| fullscreen::inactive_editor(state, owner, id, t, chrome))
}

/// The inactive composer's trailing send disc: same size and place as the active toolbar's,
/// without acting on the selected composer.
fn send_silhouette(t: &Theme) -> El {
    el().size(DISC, DISC)
        .radius(DISC / 2.0)
        .center()
        .fill(t.accent)
        .opacity(0.5)
        .child(icon(&icons::ARROW_UP, metrics::ICON_MD).color(t.accent_foreground))
}

/// Upstream AutocompletePopover. Keep the input focused while the list sits above
/// the box, with the best match at the bottom, nearest the caret.
pub(super) fn autocomplete(
    lang: Lang,
    popup: &Popup,
    width: f32,
    compact: bool,
    t: &Theme,
    box_key: &str,
    prefix: &str,
) -> El {
    let panel = col()
        .key(format!("{prefix}composer-autocomplete"))
        .anchored_fit(box_key, rune::Side::Top, rune::Align::Start, 12.0)
        .w(width)
        .max_h(220.0)
        .radius(12.0)
        .fill(t.surface1)
        .border(1.0, t.border_accent)
        .border_layout()
        .shadow(4.0, 12.0, Color::BLACK.alpha(0.15))
        .preserve_focus_on_press(true);
    if popup.loading || popup.rows.is_empty() {
        let message = match (popup.files, popup.loading) {
            (true, true) => tr(lang, "ワークスペースを検索中..."),
            (true, false) => tr(lang, "ファイルまたはディレクトリが見つかりません"),
            (false, true) => tr(lang, "コマンドを読み込み中..."),
            (false, false) => tr(lang, "コマンドが見つかりません"),
        };
        return panel.child(
            row()
                .role("status")
                .min_h(44.0)
                .center_y()
                .gap(8.0)
                .px(12.0)
                .children(
                    popup
                        .loading
                        .then(|| icon(&icons::LOADER_CIRCLE, 14.0).color(t.foreground_muted)),
                )
                .child(
                    text(message)
                        .font(type_scale::sm())
                        .color(t.foreground_muted),
                ),
        );
    }

    let rows = popup.rows.iter().enumerate().map(|(index, entry)| {
        let item = autocomplete_row(lang, entry, width, compact, t);
        let item = if index == popup.selected {
            item.fill(t.surface2)
        } else {
            item
        };
        item.key(format!("{prefix}composer-autocomplete-{index}"))
            .preserve_focus_on_press(true)
            .focus_selected(popup.selected == index)
            .on_press_tx(move |state: &mut State, tx: &mut Tx| completion::accept(state, index, tx))
    });
    panel
        .role("listbox")
        .label(if popup.files {
            tr(lang, "ファイル")
        } else {
            tr(lang, "コマンド")
        })
        .active_descendant(format!("{prefix}composer-autocomplete-{}", popup.selected))
        .child(
            col()
                .key(format!("{prefix}composer-autocomplete-list"))
                .w_full()
                .shrink()
                .min_h(0.0)
                .scroll(rune::ScrollSpec { stick_bottom: true })
                .child(col().w_full().py(4.0).children(rows))
                .with_scroll_bar(t),
        )
}

static SQUARE_SLASH: Icon = Icon {
    name: "composer-square-slash",
    view: 24.0,
    body: r#"<g fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"><rect x="3" y="3" width="18" height="18" rx="2"/><path d="M9 15l6-6"/></g>"#,
};

fn autocomplete_row(lang: Lang, entry: &Row, width: f32, compact: bool, t: &Theme) -> El {
    use paseo_protocol::{DirectorySuggestionKind, SlashCommandKind};

    // Drop provider decorations from the displayed text only.
    let clean = |value: &str| value.replace(['⚡', '\u{fe0f}'], "").trim().to_owned();
    let (glyph, label, hint, description, tag) = match entry {
        Row::File(file) => {
            let glyph = match file.kind {
                DirectorySuggestionKind::Directory => &icons::FOLDER,
                DirectorySuggestionKind::File => &icons::FILE,
            };
            (glyph, file.path.clone(), String::new(), String::new(), None)
        }
        Row::Command(command, source) => {
            let skill = command.kind == Some(SlashCommandKind::Skill);
            (
                if matches!(source, Source::Plugin(_)) {
                    &icons::PUZZLE
                } else if *source == Source::App {
                    match completion::client_command(&command.name) {
                        Some(ClientCommand::Exit) => &icons::ARCHIVE,
                        _ => &icons::SQUARE_PEN,
                    }
                } else if skill {
                    &icons::SPARKLES
                } else {
                    &SQUARE_SLASH
                },
                format!("/{}", clean(&command.name)),
                clean(&command.argument_hint),
                clean(&command.description),
                match source {
                    Source::Plugin(plugin) => Some(plugin.as_str()),
                    Source::App => Some("Paseo"),
                    Source::Agent => skill.then(|| tr(lang, "スキル")),
                },
            )
        }
    };
    let mut item = row()
        .role("option")
        .label(if description.is_empty() {
            label.clone()
        } else {
            format!("{label}, {description}")
        })
        .w_full()
        .min_h(36.0)
        .center_y()
        .px(12.0)
        .py(8.0)
        .gap(8.0)
        .hover_fill(t.surface2)
        .child(
            el().size(16.0, 16.0)
                .center()
                .child(icon(glyph, 14.0).color(t.foreground_muted)),
        )
        .child(
            text(label)
                .font(type_scale::base())
                .color(t.foreground)
                .max_w(width * 0.6)
                .truncate(),
        );
    if !compact && !hint.is_empty() {
        item.push_child(
            text(hint)
                .font(type_scale::sm().mono())
                .color(t.foreground_muted)
                .max_w(width * 0.3)
                .truncate(),
        );
    }
    if !description.is_empty() || tag.is_some() {
        item.push_child(
            text(description)
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .grow(1.0)
                .min_w(0.0)
                .shrink()
                .truncate(),
        );
    }
    if let Some(tag) = tag {
        item.push_child(
            text(tag)
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .fill(t.surface3)
                .radius(4.0)
                .px(4.0),
        );
    }
    item
}

/// Pills above the box (upstream `ComposerTrackBar`).
fn pills_row(
    state: &State,
    agent: &str,
    pane: PillPane,
    t: &Theme,
    layer: &mut Vec<El>,
) -> Option<El> {
    let lang = state.settings.lang();
    let workspace = state.selected_workspace()?;
    let mut pills = Vec::new();
    super::tracks::append(state, pane, t, layer, &mut pills);
    let owner = PillOwner {
        server: crate::state::displayed_host(state).unwrap_or_default(),
        workspace: &workspace.id,
        agent,
    };
    super::plugin_pills::append(state, owner, pane, t, layer, &mut pills);
    if let Some(diff) = workspace
        .diff_stat
        .filter(|diff| diff.additions > 0 || diff.deletions > 0)
    {
        let mut diff_pill = pill(pane.key("composer-diff-pill"), t)
            .gap(4.0)
            .child(
                text(format!("+{}", diff.additions))
                    .font(type_scale::sm())
                    .color(t.status_success),
            )
            .child(
                text(format!("-{}", diff.deletions))
                    .font(type_scale::sm())
                    .color(t.status_danger),
            );
        diff_pill = diff_pill
            .role("button")
            .hover_fill(t.surface2)
            .label(tr(lang, "変更タブを開く"))
            .help(tr(lang, "変更タブを開く"))
            .focusable(true)
            .on_press(move |state: &mut State| {
                pane.focus(state);
                state.open_changes();
            });
        pills.push(diff_pill);
    }
    track_bar(pills, pane, t)
}

/// The pills of the open agent of another host. What needs a subscription there shows once that
/// host is displayed.
fn remote_pills(state: &State, pane: PillPane, t: &Theme, layer: &mut Vec<El>) -> Option<El> {
    let mut pills = Vec::new();
    super::tracks::append_remote(state, pane, t, layer, &mut pills);
    if let Some(owner) = state.pill_owner() {
        super::plugin_pills::append(state, owner, pane, t, layer, &mut pills);
    }
    track_bar(pills, pane, t)
}

fn track_bar(pills: Vec<El>, pane: PillPane, t: &Theme) -> Option<El> {
    if pills.is_empty() {
        return None;
    }
    Some(
        row()
            .key(pane.key("composer-track-scroll"))
            .w_full()
            .scroll_x()
            // HorizontalScrollBoundaryShades uses a 24 pt linear ramp and a 1 pt edge epsilon.
            .scroll_fade(rune::ScrollFade::strength(24.0).linear().full_at(1.0))
            .scroll_margin(24.0)
            .child(
                row()
                    .key(pane.key("composer-pills"))
                    .gap(4.0)
                    .center_y()
                    .children(pills),
            )
            .with_scroll_bar_x(t),
    )
}

/// Upstream `composerPillStyles.body`.
pub(super) fn pill(key: impl Into<String>, t: &Theme) -> El {
    row()
        .key(key)
        .min_h(32.0)
        .px(12.0)
        .py(4.0)
        .gap(8.0)
        .center_y()
        .radius(16.0)
        .border(1.0, t.border_accent)
        .fill(t.surface1)
}

/// Files dropped anywhere on `pane` (the conversation column, upstream's `FileDropZone` around
/// the agent panel) go to its composer; while a drag is over it, upstream's
/// `FileDropBackdrop` dims the pane and asks for the drop.
pub(crate) fn file_drop_zone(pane: El, state: &State, t: &Theme) -> El {
    file_drop_zone_inner(pane, state, None, None, t)
}

/// File drop for an unfocused split pane: files go to that pane's own composer owner.
pub(crate) fn file_drop_zone_for_owner(
    pane: El,
    state: &State,
    owner: ComposerDraftKey,
    pane_id: Option<u64>,
    t: &Theme,
) -> El {
    file_drop_zone_inner(pane, state, Some(owner), pane_id, t)
}

fn file_drop_zone_inner(
    pane: El,
    state: &State,
    owner: Option<ComposerDraftKey>,
    pane_id: Option<u64>,
    t: &Theme,
) -> El {
    let lang = state.settings.lang();
    let drop_pane = pane_id.unwrap_or(u64::MAX);
    let drop_owner = owner.clone();
    let accepts_owner = owner.clone();
    let mut pane = pane
        .on_drop_files(move |state: &mut State, paths: &[PathBuf], _tx: &mut Tx| {
            state.compose.drop_hover = false;
            state.compose.drop_hover_pane = None;
            match &drop_owner {
                Some(key) => composer::add_paths_for(state, key.clone(), paths),
                None => composer::add_paths(state, paths),
            }
        })
        .accepts_drag(move |state: &State, _paths| match &accepts_owner {
            Some(key) => composer::accepts_files_for(state, key),
            None => composer::accepts_files(state),
        })
        .on_drop_hover(move |state: &mut State, over: bool, _tx: &mut Tx| {
            state.compose.drop_hover = over;
            state.compose.drop_hover_pane = over.then_some(drop_pane);
        });
    if state.compose.drop_hover && state.compose.drop_hover_pane == Some(drop_pane) {
        pane.push_child(
            col()
                .key(super::pane_key(pane_id, "file-drop-backdrop"))
                .role("status")
                .label(tr(lang, DROP_FILES_HERE))
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .center()
                .gap(8.0)
                .child(
                    el().pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                        .fill(t.surface0)
                        .opacity(0.7),
                )
                .child(icon(&icons::UPLOAD, 32.0).color(t.foreground))
                .child(
                    text(tr(lang, DROP_FILES_HERE))
                        .font(type_scale::base_medium())
                        .color(t.foreground),
                ),
        );
    }
    pane
}

fn attachment_tray(
    state: &State,
    attachments: &[ComposerAttachment],
    locked: bool,
    t: &Theme,
    keys: Keys,
) -> El {
    row()
        .key(keys.get("composer-attachments"))
        .w_full()
        .flex_wrap()
        .gap(8.0)
        .children(
            attachments
                .iter()
                .map(|attachment| attachment_pill(state, attachment, locked, t, keys.clone())),
        )
}

/// Upstream `getFileTypeLabel`: the upper-cased extension, or ja `message.attachments.file`.
fn file_type_label(lang: Lang, name: &str) -> String {
    name.rsplit_once('.')
        .map(|(_, extension)| extension.to_uppercase())
        .filter(|extension| !extension.is_empty())
        .unwrap_or_else(|| tr(lang, FILE_TYPE_FALLBACK).to_owned())
}

/// Upstream `AttachmentPill`: a 48 pt thumbnail or a labelled file row, with a remove badge
/// (none while `locked`: a draft creating its agent keeps the attachments it was sent with).
fn attachment_pill(
    state: &State,
    attachment: &ComposerAttachment,
    locked: bool,
    t: &Theme,
    keys: Keys,
) -> El {
    let lang = state.settings.lang();
    let id = attachment.id;
    // Upstream ja `composer.attachments.removeImage` / `removeFile`.
    let review = matches!(&attachment.kind, AttachmentKind::Restored { value, .. }
        if matches!(**value, paseo_protocol::AgentAttachment::Review { .. }));
    let remove_label = match &attachment.kind {
        AttachmentKind::Restored { .. } if attachment.restored_image_path().is_some() => {
            tr(lang, "画像添付ファイルを削除")
        }
        AttachmentKind::Restored { .. } if review => tr(lang, "レビュー添付ファイルを削除"),
        AttachmentKind::Image(_) => tr(lang, "画像添付ファイルを削除"),
        AttachmentKind::WorkspaceFile { .. }
        | AttachmentKind::File { .. }
        | AttachmentKind::Restored { .. } => tr(lang, "ファイル添付ファイルを削除"),
    };
    let body = match &attachment.kind {
        AttachmentKind::Image(_) | AttachmentKind::WorkspaceFile { .. } => {
            sent_attachment(state, attachment, crate::state::displayed_host(state), t)
        }
        AttachmentKind::Restored { .. } => {
            sent_attachment(state, attachment, crate::state::displayed_host(state), t)
        }
        AttachmentKind::File { status, .. } => {
            let (subtitle, subtitle_color) = match status {
                UploadStatus::Waiting => (
                    tr(lang, "再接続を待っています…").to_owned(),
                    t.foreground_muted,
                ),
                UploadStatus::Uploading(_) => {
                    (tr(lang, "アップロード中…").to_owned(), t.foreground_muted)
                }
                UploadStatus::Uploaded(_) => {
                    (file_type_label(lang, &attachment.name), t.foreground_muted)
                }
                UploadStatus::Failed(message) => (message.clone(), t.status_danger),
            };
            file_label(&attachment.name, subtitle, subtitle_color, t)
        }
    };
    // Upstream shows the remove badge while the pill is hovered (or its badge focused).
    let mut pill = el()
        .key(keys.get(&format!("composer-attachment-{id}")))
        .role("group")
        .label(attachment.name.clone())
        .hover_group()
        .child(body);
    if review {
        pill = pill
            .role("button")
            .label(tr(lang, "レビュー添付ファイルを開く"))
            .focusable(true)
            .on_press(|state: &mut State| state.open_working_diff(""));
    }
    if locked {
        return pill;
    }
    pill.child(
        el().key(keys.get(&format!("composer-attachment-{id}-remove")))
            .role("button")
            .label(remove_label)
            .help(remove_label)
            .focusable(true)
            .pin(Some(-8.0), Some(-8.0), None, None)
            .size(24.0, 24.0)
            .center()
            .radius(12.0)
            .fill(t.surface2)
            .border(1.0, t.border)
            .child(icon(&icons::X, 12.0).color(t.foreground_muted))
            .group_opacity(0.0, 1.0)
            .on_press(move |state: &mut State| composer::remove_attachment(state, id)),
    )
}

/// Upstream `AttachmentThumbnail` in its `AttachmentFrame`: a 48 pt image, or the empty frame
/// until its pixels arrive or decoding fails.
pub(crate) fn image_thumbnail(
    lang: Lang,
    thumbnail: Option<&composer::Thumbnail>,
    t: &Theme,
) -> El {
    let frame = el()
        .size(composer::THUMBNAIL_POINTS, composer::THUMBNAIL_POINTS)
        .radius(6.0)
        .border(1.0, t.border_accent)
        .fill(t.surface2);
    match thumbnail {
        Some(image) if image.failed() => frame.center().child(
            icon(&icons::IMAGE, metrics::ICON_MD)
                .color(t.foreground_muted)
                .label(tr(lang, "画像を読み込めません")),
        ),
        Some(image) => frame.pixels_fit(&image.pixels, SurfaceFit::Fill),
        None => frame,
    }
}

pub(super) fn lightbox(
    lang: Lang,
    source: &composer::Lightbox,
    (width, height): (f32, f32),
    t: &Theme,
    layer: &mut Vec<El>,
) {
    use composer::Lightbox;
    let content = match source {
        Lightbox::Ready(image) | Lightbox::Zoomed(image, _) => match image.size() {
            Some(size) => {
                let view = zoom::Viewport::new([width, height], size);
                let transform = source.transform();
                let [x, y, w, h] = view.rect(transform);
                let pixels = el()
                    .size(w, h)
                    .pin(Some(x), Some(y), None, None)
                    .pixels_fit(image.pixels(), SurfaceFit::Fill);
                el().size(width, height)
                    .hover_group()
                    .clip_rounded(0.0)
                    .child(
                        lightbox_canvas(view, transform)
                            .size(width, height)
                            .child(pixels),
                    )
                    .child(lightbox_toolbar(view, transform, lang, t).group_opacity(0.0, 1.0))
            }
            None => icon(&icons::IMAGE, 32.0)
                .color(Color::WHITE)
                .label(tr(lang, "画像を読み込めません")),
        },
        _ => icon(&icons::LOADER_CIRCLE, 32.0)
            .color(Color::WHITE)
            .key("lightbox-spinner")
            .sequence(
                rune::Sequence::new(super::workspace::RING_TURN)
                    .repeating()
                    .fps(30.0),
            ),
    };
    let close = super::icon_button(
        "lightbox-close",
        &icons::X,
        tr(lang, "画像を閉じる"),
        36.0,
        20.0,
        t.foreground,
        t,
    )
    .fill(t.surface2)
    .radius(18.0)
    .pin(None, Some(8.0), Some(8.0), None)
    .on_press(composer::close_lightbox);
    rune_kit::headless::Dialog::new("attachment-lightbox")
        .open(true)
        .label(tr(lang, "画像プレビュー"))
        .scrim(el().fill(Color::BLACK).opacity(0.8))
        .content(
            col()
                .min_w(52.0)
                .min_h(52.0)
                .center()
                .child(content)
                .child(close),
        )
        .on_close(composer::close_lightbox)
        .build(layer);
}

use super::zoom_geometry as zoom;

fn update_zoom(state: &mut State, update: impl FnOnce(zoom::Transform) -> zoom::Transform) {
    if let Some(source) = &mut state.compose.lightbox {
        source.set_transform(update(source.transform()));
    }
}

fn lightbox_canvas(view: zoom::Viewport, transform: zoom::Transform) -> El {
    let canvas = el()
        .key("lightbox-canvas")
        .on_layout(|state: &mut State, _| update_zoom(state, |_| zoom::FIT))
        .on_wheel(move |state: &mut State, event, _| {
            update_zoom(state, |t| {
                if event.touch {
                    view.pan(t, [event.dx, event.dy])
                } else {
                    // Rune reports content travel, opposite to DOM deltaY.
                    let factor = (event.dy * 0.01).exp().clamp(zoom::OUT, zoom::IN);
                    view.zoom(t, factor, [event.x, event.y])
                }
            });
            true
        })
        .on_magnify(move |state: &mut State, event, _| {
            update_zoom(state, |t| {
                view.zoom(t, 1.0 + event.delta, [event.x, event.y])
            });
            true
        })
        .on_drag(move |state: &mut State, drag, _| {
            use rune::Phase;
            match drag.phase {
                Phase::Down => drag.set_data_xy(transform.offset),
                Phase::Move => {
                    if drag.dx.hypot(drag.dy) > 3.0 {
                        drag.data = 1.0;
                    }
                    update_zoom(state, |t| {
                        view.pan(
                            zoom::Transform {
                                offset: drag.data_xy(),
                                ..t
                            },
                            [drag.dx, drag.dy],
                        )
                    });
                }
                Phase::Up => {
                    if drag.escaped() {
                        composer::close_lightbox(state);
                    } else if !drag.cancelled() && drag.data == 0.0 && drag.dx.hypot(drag.dy) <= 3.0
                    {
                        if !view.contains(transform, [drag.x, drag.y]) {
                            composer::close_lightbox(state);
                        } else if drag.clicks == 2 {
                            update_zoom(state, |_| zoom::FIT);
                        }
                    }
                }
            }
        });
    if view.can_pan(transform) {
        canvas.cursor(rune::Cursor::Grab)
    } else {
        canvas
    }
}

fn lightbox_toolbar(view: zoom::Viewport, transform: zoom::Transform, lang: Lang, t: &Theme) -> El {
    let above_fit = transform.scale > zoom::FIT.scale;
    let button = |key: &str, glyph, label: &str, enabled| {
        super::icon_button(key, glyph, label, 32., 16., t.foreground, t)
            .fill(t.surface2)
            .focusable(enabled)
            .disabled(!enabled)
            .opacity(if enabled { 1.0 } else { 0.5 })
    };
    let zoom_in = button(
        "lightbox-in",
        &icons::PLUS,
        "+",
        transform.scale < zoom::MAX,
    )
    .on_press(move |state: &mut State| {
        update_zoom(state, |t| view.zoom(t, zoom::IN, view.center()))
    });
    let zoom_out = super::action_button(
        "lightbox-out",
        "−",
        "−",
        above_fit,
        t.surface2,
        t.foreground,
        move |state, _| update_zoom(state, |t| view.zoom(t, zoom::OUT, view.center())),
    )
    .size(32., 32.)
    .px(0.);
    let reset = button(
        "lightbox-fit",
        &icons::SQUARE,
        tr(lang, "リセット"),
        above_fit,
    )
    .on_press(|state: &mut State| update_zoom(state, |_| zoom::FIT));
    row()
        .gap(4.0)
        .pin(None, Some(8.0), Some(52.0), None)
        // Absorb presses on disabled controls and gaps above the backdrop.
        .on_press(|_: &mut State| {})
        .focusable(false)
        .child(zoom_in)
        .child(zoom_out)
        .child(reset)
}

/// Upstream `AttachmentLabel` in its `AttachmentFrame`: a file's icon, name and subtitle.
pub(crate) fn file_label(name: &str, subtitle: String, subtitle_color: Color, t: &Theme) -> El {
    resource_label(
        name,
        subtitle,
        subtitle_color,
        t,
        icon(&icons::FILE_TEXT, metrics::ICON_SM).color(t.foreground_muted),
    )
}

fn resource_label(name: &str, subtitle: String, subtitle_color: Color, t: &Theme, glyph: El) -> El {
    row()
        .h(composer::THUMBNAIL_POINTS)
        .max_w(260.0)
        .px(12.0)
        .gap(8.0)
        .center_y()
        .radius(6.0)
        .border(1.0, t.border_accent)
        .fill(t.surface1)
        // Upstream `ThemedFileText` at `ICON_SIZE.sm` in an 18 pt label slot.
        .child(el().size(18.0, 18.0).center().child(glyph))
        .child(
            col()
                .shrink()
                .min_w(0.0)
                .child(
                    text(name.to_owned())
                        .font(type_scale::base())
                        .color(t.foreground)
                        .truncate(),
                )
                .child(
                    text(subtitle)
                        .font(type_scale::sm())
                        .color(subtitle_color)
                        .truncate(),
                ),
        )
}

fn attachment_icon<'a>(
    state: &'a State,
    provider: &str,
    source_id: Option<&str>,
    label: &str,
) -> Option<&'a paseo_plugin_ui::PluginIcon> {
    let mut sources = state
        .workspace_plugins()
        .filter(|plugin| split_host_plugin(&plugin.plugin_id).0 == provider)
        .flat_map(|plugin| &plugin.attachment_sources);
    let source = if let Some(id) = source_id {
        sources.find(|source| source.id == id)?
    } else {
        // Queued messages retain only the label. Match the picker's ambiguity check.
        let mut matches = sources.filter(|source| source.title == label);
        let first = matches.next()?;
        if matches.any(|other| other.id != first.id) {
            return None;
        }
        first
    };
    source.icon.as_ref()
}

fn attachment_glyph(
    state: &State,
    source: Option<&paseo_plugin_ui::PluginIcon>,
    size: f32,
    t: &Theme,
) -> El {
    crate::plugin_icons::glyph_with_fallback(state, source, size, t.foreground_muted, &icons::PLUG)
}

/// The thumbnail or file label of an attachment shown read-only (in a sent message).
pub(crate) fn sent_attachment(
    state: &State,
    attachment: &ComposerAttachment,
    server_id: Option<&str>,
    t: &Theme,
) -> El {
    let lang = state.settings.lang();
    use paseo_protocol::AgentAttachment;
    if let AttachmentKind::Restored {
        value, source_id, ..
    } = &attachment.kind
    {
        if let Some(path) = attachment.restored_image_path() {
            let path = path.to_owned();
            let key = composer::message_image_key(server_id, &path);
            let owned_server = server_id.map(str::to_owned);
            return image_thumbnail(lang, state.compose.message_thumbnails.get(&key), t)
                .key(format!("attachment-image-{}", attachment.id))
                .role("button")
                .focusable(true)
                .label(tr(lang, "画像を開く"))
                .on_press(move |state: &mut State| {
                    composer::open_message_image(state, owned_server.as_deref(), path.clone())
                });
        }
        let symbol = |glyph| icon(glyph, metrics::ICON_SM).color(t.foreground_muted);
        let resource = match value.as_ref() {
            AgentAttachment::ForgeIssue { .. } => {
                Some((symbol(&icons::CIRCLE_DOT), tr(lang, "イシュー")))
            }
            AgentAttachment::ForgeChangeRequest { .. } => {
                Some((symbol(&icons::GIT_PULL_REQUEST), "PR"))
            }
            AgentAttachment::Review { comments, .. } => {
                let count = match comments.len() {
                    1 => tr(lang, "1件のコメント").to_owned(),
                    count => trf(lang, "{0}件のコメント", &[&count.to_string()]),
                };
                return resource_label(
                    tr(lang, "レビュー"),
                    count,
                    t.foreground_muted,
                    t,
                    symbol(&icons::MESSAGE_CIRCLE),
                );
            }
            AgentAttachment::Text {
                external_resource: Some(meta),
                ..
            } => Some((
                attachment_glyph(
                    state,
                    attachment_icon(
                        state,
                        &meta.provider,
                        source_id.as_deref(),
                        &meta.provider_label,
                    ),
                    metrics::ICON_SM,
                    t,
                ),
                meta.provider_label.as_str(),
            )),
            _ => None,
        };
        if let Some((glyph, label)) = resource {
            return resource_label(
                &attachment.name,
                label.to_owned(),
                t.foreground_muted,
                t,
                glyph,
            );
        }
    }
    match &attachment.kind {
        AttachmentKind::Image(image) => {
            let source = image.source.clone();
            image_thumbnail(lang, state.compose.thumbnails.get(&attachment.id), t)
                .key(format!("attachment-image-{}", attachment.id))
                .role("button")
                .focusable(true)
                .label(tr(lang, "画像を開く"))
                .on_press(move |state: &mut State| composer::open_image(state, &source))
        }
        AttachmentKind::WorkspaceFile { .. }
        | AttachmentKind::File { .. }
        | AttachmentKind::Restored { .. } => file_label(
            &attachment.name,
            file_type_label(lang, &attachment.name),
            t.foreground_muted,
            t,
        ),
    }
}

/// The placeholder for a composer whose text is `width` points wide at the last layout, and
/// whether the focus hint (`hint`: the composer is empty and unfocused) shows beside it: the
/// desktop placeholder, else upstream's compact one, and without the hint should even that not
/// fit beside it.
#[cfg(test)]
pub(crate) fn placeholder(lang: Lang, width: Option<f32>, hint: bool) -> (&'static str, bool) {
    placeholder_with_hint(lang, width, hint, tr(lang, FOCUS_HINT))
}

fn placeholder_with_hint(
    lang: Lang,
    width: Option<f32>,
    hint: bool,
    focus_hint: &str,
) -> (&'static str, bool) {
    let desktop = tr(lang, PLACEHOLDER);
    let compact = tr(lang, PLACEHOLDER_COMPACT);
    let Some(width) = width else {
        return (desktop, hint);
    };
    let hint_width = if hint {
        rune::text::measure(focus_hint, &[], type_scale::sm(), None).0 + 8.0
    } else {
        0.0
    };
    // A few points for the caret.
    let fits = |text: &str, beside: f32| {
        rune::text::measure(text, &[], type_scale::content(), None).0 + beside + 4.0 <= width
    };
    if fits(desktop, hint_width) {
        (desktop, hint)
    } else if fits(compact, hint_width) {
        (compact, hint)
    } else {
        (compact, false)
    }
}

#[allow(clippy::too_many_arguments)]
fn text_surface(
    state: &State,
    t: &Theme,
    creating: bool,
    chrome: super::Chrome,
    keys: Keys,
    owner: &ComposerDraftKey,
    toolbar_width: Option<f32>,
    editor_rows: Option<usize>,
    live: bool,
) -> El {
    let lang = state.settings.lang();
    let kit = theme::composer_kit(t.dark);
    let input_key = state.composer_input_key(owner);
    // The toolbar hangs into the box's padding on both sides; the text does not.
    let width = toolbar_width.map(|width| width - 2.0 * TOOLBAR_OVERHANG);
    let focus_hint = crate::shortcuts::binding(crate::shortcuts::COMPOSER)
        .keys(&state.prefs)
        .map(|keys| crate::i18n::trf(lang, "{0}でフォーカス", &[&keys]))
        .unwrap_or_default();
    let chat = state.chats.composer(owner);
    let editor = state.composer_editor_snapshot(owner);
    let focused = live && state.composer.focused;
    let (placeholder, hint) = placeholder_with_hint(
        lang,
        width,
        !focus_hint.is_empty() && !focused && editor.text.is_empty(),
        &focus_hint,
    );
    let placeholder = chat
        .and_then(|chat| chat.placeholder)
        .unwrap_or_else(|| placeholder.to_owned());
    let (min_rows, max_rows) = editor_rows.map_or((1, MAX_INPUT_ROWS), |rows| (rows, rows));
    let edit_owner = owner.clone();
    let change_owner = owner.clone();
    let submit_owner = owner.clone();
    let key_owner = owner.clone();
    let paste_owner = owner.clone();
    let input = TextArea::new(&editor)
        .plain()
        .auto_grow(min_rows, max_rows)
        .scroll_bar_styled(super::scroll_bar_style(t))
        .width(None)
        .placeholder(placeholder)
        .label(tr(lang, INPUT_LABEL))
        // Upstream keeps the input editable while disconnected; only sending waits for the
        // daemon (`composer::can_send`).
        .read_only(creating)
        .return_inserts_newline(
            state.settings.send_shortcut == crate::preferences::SendShortcut::ModEnter,
        )
        .on_edit(move |state: &mut State| state.composer_mut_for(&edit_owner))
        .on_change(move |state: &mut State, tx: &mut Tx| {
            state.composer_changed_for(&change_owner, tx)
        })
        .on_submit(move |state: &mut State, tx: &mut Tx| {
            if state.activate_composer_owner(&submit_owner) {
                composer::submit(state, tx);
            }
        })
        .on_key_preview(move |state: &mut State, event: &KeyEvent, tx: &mut Tx| {
            composer_key_preview_for(state, &key_owner, event, tx)
        })
        .on_input_paste(
            move |state: &mut State, content: &rune::ClipboardContent, tx: &mut Tx| {
                composer::paste_for(state, &paste_owner, content, tx)
            },
        )
        .build(&kit)
        .key(input_key.clone())
        .grow(1.0)
        .shrink()
        .min_w(0.0);
    let mut surface = row()
        .key(keys.get("composer-text"))
        .w_full()
        .min_h(46.0)
        .items_start()
        .child(input);
    // Reserve the glyph rail even before the button appears, so wrapping stays stable.
    if chrome.window_width < 600.0 && !state.compose.fullscreen {
        surface = surface.pr(36.0);
    }
    let lines = if live {
        chrome.composer_lines
    } else {
        rune::memo::layout_with(&input_key, |rect| {
            (rect[3] / type_scale::content().line_height).round() as usize
        })
        .unwrap_or(1)
    };
    if !state.compose.fullscreen
        && !state.compose.fullscreen_owners.contains(owner)
        && !owner.is_remote()
        && !editor.text.is_empty()
        && composer::can_expand(
            chrome.window_width,
            creating,
            state.open_menu.is_some()
                || state.command_center.is_some()
                || state.compose.drop_hover
                || completion::popup(state).is_some(),
            lines,
        )
    {
        surface.push_child(fullscreen::toggle(lang, t, false, keys.clone(), input_key));
    }
    if hint {
        surface.push_child(
            text(focus_hint)
                .key(keys.get("composer-focus-hint"))
                .font(type_scale::sm())
                .color(t.foreground_muted)
                .opacity(0.5)
                .pl(8.0)
                .pt(2.0),
        );
    }
    surface
}

/// Key handling for `owner`'s focused input: make its pane active first, and never run the
/// selected composer's handling for another pane's input.
fn composer_key_preview_for(
    state: &mut State,
    owner: &ComposerDraftKey,
    event: &KeyEvent,
    tx: &mut Tx,
) -> bool {
    if !state.composer_is_selected(owner) && !state.activate_composer_owner(owner) {
        // Editing keys still reach this input's own editor; send and interrupt keys are
        // swallowed rather than reaching the selected composer.
        return matches!(event.key, Key::Enter | Key::Escape);
    }
    composer_key_preview(state, event, tx)
}

/// Intercept Mod+Enter before TextArea handles plain Enter. Escape interrupts.
fn composer_key_preview(state: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    if state.open_menu.is_none() && completion::key(state, event, tx) {
        return true;
    }
    if event.key == Key::Escape && composer::exit_fullscreen(state) {
        return true;
    }
    if state.open_menu.is_none() && composer::recall_prompt(state, event, tx) {
        return true;
    }
    if matches!(event.key, Key::Enter) && (event.mods.cmd || event.mods.ctrl) && !event.mods.shift {
        composer::submit_modified(state, tx);
        return true;
    }
    if crate::shortcuts::matches(crate::shortcuts::INTERRUPT, state, event, tx)
        && (agent_running(state) || composer::can_withdraw(state))
    {
        interrupt_selected_agent(state);
        return true;
    }
    false
}

fn agent_running(state: &State) -> bool {
    if let Some(view) = state.active_remote() {
        return view.session.status.can_interrupt();
    }
    state
        .selected_composer_key()
        .is_some_and(|key| !key.is_draft())
        && state
            .composer_agent()
            .is_some_and(|agent| agent.status.can_interrupt())
}

/// Whether `owner`'s composer opened `menu`; `menu_owner` is `None` for the selected composer,
/// as menus opened by shortcuts or test setup are.
fn menu_is_open(state: &State, menu: ShellMenu, owner: &ComposerDraftKey) -> bool {
    if state.open_menu != Some(menu) {
        return false;
    }
    match &state.compose.menu_owner {
        Some(menu_owner) => menu_owner == owner,
        None => state.selected_composer_key().as_ref() == Some(owner),
    }
}

fn toggle_menu(state: &mut State, menu: ShellMenu, owner: &ComposerDraftKey) {
    // A draft whose agent is being created keeps the choices it was sent with.
    if state.compose.creating.contains_key(owner) {
        set_open_menu(state, None);
        return;
    }
    if menu_is_open(state, menu, owner) {
        set_open_menu(state, None);
    } else {
        set_open_menu(state, None);
        set_open_menu(state, Some(menu));
        state.compose.menu_owner = Some(owner.clone());
    }
}

/// A palette colour, or `fallback` should the literal not parse.
pub(super) fn palette(value: &str, fallback: Color) -> Color {
    rune::color::hex(value).unwrap_or(fallback)
}

impl Density {
    const LADDER: [Self; 5] = [
        Self::Full,
        Self::Condensed,
        Self::Tight,
        Self::Compact,
        Self::IconOnly,
    ];

    fn carets(self) -> bool {
        self == Self::Full
    }

    fn thinking_label(self) -> bool {
        self == Self::Full
    }

    fn mode_label(self) -> bool {
        self <= Self::Condensed
    }

    fn model_label(self) -> bool {
        self != Self::IconOnly
    }

    fn folded(self) -> bool {
        self >= Self::Compact
    }

    fn aggregate_toggles(self) -> bool {
        self != Self::Full
    }
}

const PILL_CHROME: f32 = 8.0 * 2.0 + metrics::ICON_MD + 4.0;

fn compact_pill_width(label: &str) -> f32 {
    PILL_CHROME + rune::text::measure(label, &[], type_scale::base(), None).0
}

/// A labelled control's width: padding, glyph, gap, label and, with a caret, gap and caret.
pub(super) fn labelled_width(label: &str, caret: bool) -> f32 {
    let chrome = PILL_CHROME;
    let font = type_scale::base();
    // Preserve the existing 14 pt breakpoints, including when settings fold into the model menu.
    let width = if font.size == type_scale::BASE.size {
        label
            .chars()
            .map(|c| if c.is_ascii() { 7.5 } else { 14.0 })
            .sum::<f32>()
    } else {
        rune::text::measure(label, &[], font, None).0
    };
    chrome + width + if caret { 4.0 + metrics::ICON_SM } else { 0.0 }
}

/// Upstream `resolveComposerControlDensity`: keep the current step until 12 pt below
/// its floor, and require 12 pt spare before widening. The first measurement is neutral.
fn density(
    view: &ControlsView,
    plugins: &[plugin_controls::Part<'_>],
    available: f32,
    current: Option<Density>,
) -> (Density, f32) {
    const HYSTERESIS: f32 = 12.0;
    const GAP: f32 = 4.0;
    const FAMILY_WIDTH: f32 = 56.0;
    let slot = metrics::TOOLBAR_BUTTON;
    let thinking = view.thinking_label().unwrap_or_default();
    let mode = view.mode_label().unwrap_or_default();
    for step in Density::LADDER {
        // Reserve attachment and any separate settings first. The model can use the rest.
        let mut remaining =
            available - slot - GAP - plugin_controls::width(plugins, step.carets(), GAP);
        if !step.folded() {
            if view.model_loading || !view.thinking.is_empty() {
                remaining -= GAP
                    + if step.thinking_label() {
                        labelled_width(&thinking, step.carets())
                    } else {
                        slot
                    };
            }
            if !view.modes.is_empty() {
                remaining -= GAP
                    + if step.mode_label() {
                        labelled_width(&mode, step.carets())
                    } else {
                        slot
                    };
            }
            let toggles = if step.aggregate_toggles() {
                view.toggles.len().min(1)
            } else {
                view.toggles.len()
            };
            remaining -= (slot + GAP) * toggles as f32;
        }
        let floor = match step {
            Density::Full | Density::Condensed => labelled_width(&view.model_label, step.carets()),
            Density::Tight | Density::Compact => labelled_width("", false) + FAMILY_WIDTH,
            Density::IconOnly => slot,
        };
        let required = match current {
            Some(previous) if step < previous => floor + HYSTERESIS,
            Some(previous) if step == previous => floor - HYSTERESIS,
            _ => floor,
        };
        if remaining >= required {
            return (step, remaining);
        }
    }
    (Density::IconOnly, slot)
}

/// Focuses the clicked composer's pane when it is not already focused.
pub(super) fn focus_toolbar_pane(state: &mut State, pane: Option<u64>) {
    if pane.is_none_or(|pane| !state.chats.contains(pane)) {
        state.release_chat();
    }
    if let Some(pane) = pane {
        state.focus_pane(pane);
    }
}

#[allow(clippy::too_many_arguments)]
fn toolbar(
    state: &State,
    view: Option<&ControlsView>,
    toolbar_width: Option<f32>,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
    keys: Keys,
    owner: &ComposerDraftKey,
    live: bool,
) -> El {
    let lang = state.settings.lang();
    if state.chats.plain(owner) {
        let send = if live {
            primary_disc(state, t, keys.clone())
        } else {
            send_silhouette(t)
        };
        return row()
            .key(keys.get("composer-toolbar"))
            .mx(-TOOLBAR_OVERHANG)
            .min_h(metrics::TOOLBAR_BUTTON)
            .center_y()
            .justify_end()
            .child(send);
    }
    let mut right = row().key(keys.get("composer-actions")).gap(4.0).center_y();
    // Reserve both icon buttons, both discs and the three gaps before showing the meter.
    const WITH_RING: f32 = 2.0 * metrics::TOOLBAR_BUTTON + 2.0 * DISC + 4.0 + 8.0 + 4.0;
    let mut actions_width = DISC;
    if live {
        let ring = view
            .filter(|_| toolbar_width.is_none_or(|width| width >= WITH_RING))
            .and_then(|view| context_details::context_ring(state, view, t, &keys, layer));
        if let Some(ring) = ring {
            right.push_child(ring);
            actions_width += 4.0 + DISC;
        }
        right.push_child(primary_disc(state, t, keys.clone()));
    } else {
        right.push_child(send_silhouette(t));
    }

    let mut left = row()
        .key(keys.get("composer-controls"))
        .gap(4.0)
        .center_y()
        .shrink()
        .min_w(0.0)
        .clip_rounded(0.0);
    // While a draft's agent is being created its controls stay as they were sent.
    let locked = state.compose.creating.contains_key(owner);
    let mut controls = vec![attach_menu(state, t, kit, layer, keys.clone(), owner)];
    let plugins = if live {
        plugin_controls::parts(state, false)
    } else {
        Vec::new()
    };
    let mut labels = true;
    if let Some(view) = view {
        // The focused composer keeps its own previous density; each unfocused pane remembers
        // its own, so the focused toolbar's hysteresis cannot move an unfocused one.
        // The focused composer's keys are shared with its inputs, so they omit the pane id;
        // recover the focused pane for its own density when it is a local composer (#548).
        let pane = keys.pane_id().or_else(|| {
            (live && !owner.is_remote())
                .then(|| {
                    state
                        .workspace_tabs
                        .get(&owner.workspace_id)
                        .map(|layout| layout.focused_pane_id)
                })
                .flatten()
        });
        let stored = pane.and_then(|pane| state.pane_toolbar_density(&owner.workspace_id, pane));
        // A pane always starts from its own saved density, focused or not, so the previous
        // focus's density cannot pull it across a hysteresis boundary; an unmeasured pane
        // starts neutral. Only a composer without a pane id falls back to the shared value.
        let previous = if pane.is_some() {
            stored
        } else if live {
            state.compose.toolbar_density
        } else {
            None
        };
        // Before the first layout the full toolbar is assumed; the next frame corrects it.
        let (density, model_width) = toolbar_width.map_or((Density::Full, 0.0), |width| {
            density(view, &plugins, width - actions_width - 8.0, previous)
        });
        labels = density.carets();
        let measured = toolbar_width.map(|_| density);
        let hidden_menu = (menu_is_open(state, ShellMenu::ComposerThinking, owner)
            || menu_is_open(state, ShellMenu::ComposerMode, owner))
            && density.folded()
            || menu_is_open(state, ShellMenu::ComposerFeatures, owner)
                && (density.folded() || !density.aggregate_toggles());
        let changed = measured != previous;
        // The focused pane also records its measured density under its pane id, so losing
        // focus does not fall back to a stale or unset value on the next frame.
        let save_pane = pane.is_some() && measured.is_some() && stored != measured;
        // Key the layout effect by step so consecutive resizes each commit their
        // density without remounting the actual controls or disturbing focus.
        let commit = if live {
            changed || hidden_menu || save_pane
        } else {
            measured.is_some() && (changed || hidden_menu)
        };
        if commit {
            let key = keys.get(&format!("composer-density-{density:?}-{hidden_menu}"));
            let workspace = owner.workspace_id.clone();
            left.push_child(
                el().key(key)
                    .pin(Some(0.0), None, None, Some(0.0))
                    .size(0.0, 0.0)
                    .on_mount(move |state: &mut State, tx| {
                        if live {
                            state.compose.toolbar_density = measured;
                        }
                        if let (Some(pane), Some(density)) = (pane, measured) {
                            state.set_pane_toolbar_density(&workspace, pane, density);
                        }
                        if hidden_menu {
                            set_open_menu(state, None);
                        } else {
                            // The current view already uses this density.
                            tx.live_only();
                        }
                    }),
            );
        }
        let mut model = model_menu(
            state,
            view,
            density,
            model_width,
            t,
            kit,
            layer,
            keys.clone(),
            owner,
        );
        // In the 12 pt tolerance band let the model label truncate before clipping
        // the trailing controls.
        if measured.is_some() && density.model_label() {
            model = model.max_w(model_width);
        }
        controls.push(model);
        if !density.folded() {
            if view.model_loading || !view.thinking.is_empty() {
                controls.push(thinking_menu(
                    state,
                    view,
                    density,
                    t,
                    kit,
                    layer,
                    keys.clone(),
                    owner,
                ));
            }
            if !view.modes.is_empty() {
                controls.push(mode_menu(
                    state,
                    view,
                    density,
                    t,
                    kit,
                    layer,
                    keys.clone(),
                    owner,
                ));
            }
            if density.aggregate_toggles() {
                if !view.toggles.is_empty() {
                    controls.push(features_menu(
                        state,
                        view,
                        t,
                        kit,
                        layer,
                        keys.clone(),
                        owner,
                    ));
                }
            } else {
                for toggle in &view.toggles {
                    controls.push(toggle_button(lang, &view.target, toggle, t, keys.clone()));
                }
            }
        }
    }
    for part in &plugins {
        controls.push(plugin_controls::toolbar_control(
            state, part, labels, locked, t, layer,
        ));
    }
    for control in controls {
        left.push_child(if locked {
            control.disabled(true)
        } else {
            control
        });
    }
    // Upstream's pointer toolbar hangs 6 pt into the box's padding (`POINTER_OVERHANG`), which
    // puts each 16 pt glyph on the padding's rail.
    let mut bar = row()
        .key(keys.get("composer-toolbar"))
        .mx(-TOOLBAR_OVERHANG)
        .min_h(metrics::TOOLBAR_BUTTON)
        .gap(8.0)
        .center_y()
        .justify_between()
        .child(left)
        .child(right);
    if !live && let Some(pane) = keys.pane_id() {
        // Tell the pane's leaf observer that this press belongs to a toolbar button, which
        // focuses the pane on the click instead of here so the pressed key survives.
        bar = bar.on_any_press(move |state: &mut State, button, p, _| {
            if button == rune::PointerButton::Primary
                && (0.0..p.w).contains(&p.x)
                && (0.0..p.h).contains(&p.y)
            {
                state.compose.pane_toolbar_press = Some(pane);
            }
        });
    }
    bar
}

/// A 28 pt round toolbar slot holding a 16 pt glyph.
fn toolbar_icon(
    key: impl Into<String>,
    glyph: &'static Icon,
    label: &str,
    ink: Color,
    t: &Theme,
) -> El {
    toolbar_button(key, icon(glyph, metrics::ICON_MD).color(ink), label, t)
}

pub(super) fn toolbar_button(key: impl Into<String>, glyph: El, label: &str, t: &Theme) -> El {
    el().key(key)
        .role("button")
        .label(label)
        .help(label)
        .focusable(true)
        .size(metrics::TOOLBAR_BUTTON, metrics::TOOLBAR_BUTTON)
        .center()
        .radius(metrics::TOOLBAR_BUTTON / 2.0)
        .hover_fill(t.surface2)
        .child(glyph)
}

/// What a toolbar control shows besides its glyph.
#[derive(Clone, Copy)]
pub(super) struct PillParts {
    pub label: bool,
    pub caret: bool,
}

/// A labelled toolbar control: glyph, 14 pt muted label and a caret, 28 pt tall; with neither
/// label nor caret a 28 pt round slot.
pub(super) fn control_pill(
    key: impl Into<String>,
    glyph: El,
    label: String,
    help: &str,
    open: bool,
    parts: PillParts,
    t: &Theme,
) -> El {
    let mut pill = row()
        .key(key)
        .role("button")
        .label(format!("{help}: {label}"))
        .help(help)
        .focusable(true)
        .expanded(open)
        .h(metrics::TOOLBAR_BUTTON)
        .gap(4.0)
        .center_y()
        .radius(metrics::TOOLBAR_BUTTON / 2.0)
        .hover_fill(t.surface2)
        .child(glyph);
    if !parts.label && !parts.caret {
        return pill.w(metrics::TOOLBAR_BUTTON).center();
    }
    pill = pill.px(8.0);
    if parts.label {
        pill = pill.h(metrics::TOOLBAR_BUTTON.max(type_scale::base().line_height));
        pill.push_child(
            text(label)
                .font(type_scale::base())
                .color(t.foreground_muted)
                .truncate(),
        );
    }
    if parts.caret {
        pill.push_child(icon(&icons::CHEVRON_DOWN, metrics::ICON_SM).color(t.foreground_muted));
    }
    pill
}

fn attach_menu(
    state: &State,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
    keys: Keys,
    owner: &ComposerDraftKey,
) -> El {
    let lang = state.settings.lang();
    use composer::search::{self, Source};
    let open = menu_is_open(state, ShellMenu::ComposerAttach, owner);
    let searching = menu_is_open(state, ShellMenu::ComposerResources, owner);
    let pane = keys.pane_id();
    let owner_press = owner.clone();
    let trigger = toolbar_icon(
        keys.get("composer-attach"),
        &icons::PLUS,
        tr(lang, "添付ファイルを追加"),
        t.foreground_muted,
        t,
    )
    .expanded(open || searching)
    .on_press(move |state: &mut State| {
        // Attaching through an unfocused pane's composer makes that pane active first so the
        // picker and uploads resolve against its composer.
        focus_toolbar_pane(state, pane);
        toggle_menu(state, ShellMenu::ComposerAttach, &owner_press);
    });
    if searching && let Some(resources) = &state.compose.picker.resources {
        return picker::resources(state, resources, trigger, t, kit, layer, keys);
    }
    let mut menu = Menu::new(keys.get("composer-attach-menu"))
        .label(tr(lang, "添付ファイルを追加"))
        .trigger(trigger)
        .open(open)
        .placement(Placement::TopStart)
        .min_width(220.0)
        .item(
            MenuItem::new(tr(lang, "画像を追加"))
                .key("composer-attach-image")
                .lead(menu_glyph(&icons::IMAGE, t.foreground_muted))
                .on_select(|state: &mut State| composer::open_file_picker(state, true)),
        )
        .item(
            MenuItem::new(tr(lang, "ファイルをアップロード"))
                .key("composer-attach-file")
                .lead(menu_glyph(&icons::PAPERCLIP, t.foreground_muted))
                .on_select(|state: &mut State| composer::open_file_picker(state, false)),
        );
    if state.forge_search
        && !owner.is_remote()
        && let Some(cwd) = composer::forge_cwd(state)
    {
        let cwd = cwd.to_owned();
        menu = menu.item(
            MenuItem::new(tr(lang, "イシューまたはPRを追加"))
                .key("composer-attach-forge")
                .lead(menu_glyph(&icons::CIRCLE_DOT, t.foreground_muted))
                .on_select_tx(move |s: &mut State, tx| {
                    search::open(s, Source::Forge(cwd.clone()));
                    tx.focus("composer-picker-search", false);
                }),
        );
    }
    for plugin in state.workspace_plugins() {
        let plugin_id = split_host_plugin(&plugin.plugin_id).0;
        for source in &plugin.attachment_sources {
            let entry = Source::Plugin(plugin_id.to_owned(), Box::new(source.clone()));
            menu = menu.item(
                MenuItem::new(trf(lang, "{0}を添付", &[&source.title]))
                    .key(format!("composer-attach-plugin-{plugin_id}-{}", source.id))
                    .lead(attachment_glyph(
                        state,
                        source.icon.as_ref(),
                        metrics::ICON_MD,
                        t,
                    ))
                    .on_select_tx(move |s: &mut State, tx| {
                        search::open(s, entry.clone());
                        tx.focus("composer-picker-search", false);
                    }),
            );
        }
    }
    menu.on_close(|state: &mut State| {
        if state.open_menu == Some(ShellMenu::ComposerAttach) {
            set_open_menu(state, None)
        }
    })
    .build(kit, layer)
}

#[allow(clippy::too_many_arguments)]
fn model_menu(
    state: &State,
    view: &ControlsView,
    density: Density,
    model_width: f32,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
    keys: Keys,
    owner: &ComposerDraftKey,
) -> El {
    let lang = state.settings.lang();
    let open = menu_is_open(state, ShellMenu::ComposerModel, owner);
    let glyph = if view.model_loading {
        icon(&icons::LOADER_CIRCLE, metrics::ICON_MD)
            .key(keys.get(&format!("composer-model-{}", icons::LOADER_CIRCLE.name)))
            .color(t.foreground_muted)
    } else {
        crate::plugin_icons::agent_provider_glyph(
            &view.provider,
            state.settings_target_server_id(),
            metrics::ICON_MD,
            t.foreground_muted,
        )
        .key(keys.get(&format!(
            "composer-model-{}",
            crate::plugin_icons::agent_provider_key(&view.provider)
        )))
    };
    let help = if density.folded() {
        tr(lang, "エージェント設定")
    } else {
        tr(lang, "モデルを変更")
    };
    let trigger = control_pill(
        keys.get("composer-model"),
        glyph,
        if density == Density::Compact {
            view.compact_model_label(model_width, compact_pill_width)
        } else {
            view.model_label.clone()
        },
        help,
        open,
        PillParts {
            label: density.model_label(),
            caret: density.carets(),
        },
        t,
    );
    // A missing catalogue disables model and effort selection only.
    if !crate::model_browser::has_models(state, view)
        && (!density.folded()
            || (!view.model_loading && view.modes.is_empty() && view.toggles.is_empty()))
    {
        return trigger.disabled(true);
    }
    let owner_press = owner.clone();
    let pane = keys.pane_id();
    let trigger = trigger.on_press_tx(move |state: &mut State, tx: &mut Tx| {
        focus_toolbar_pane(state, pane);
        picker::toggle(state, ShellMenu::ComposerModel, &owner_press, tx)
    });
    if !open {
        return rune_kit::Popover::new(keys.get("composer-model-menu"))
            .trigger(trigger)
            .open(false)
            .build(kit, layer);
    }
    picker::models(state, view, density.folded(), trigger, t, kit, layer, keys)
}

#[allow(clippy::too_many_arguments)]
fn thinking_menu(
    state: &State,
    view: &ControlsView,
    density: Density,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
    keys: Keys,
    owner: &ComposerDraftKey,
) -> El {
    let lang = state.settings.lang();
    let open = menu_is_open(state, ShellMenu::ComposerThinking, owner);
    let trigger = control_pill(
        keys.get("composer-thinking"),
        icon(&icons::BRAIN, metrics::ICON_MD).color(t.foreground_muted),
        view.thinking_label().unwrap_or_default(),
        tr(lang, "思考モード"),
        open,
        PillParts {
            label: density.thinking_label(),
            caret: density.carets(),
        },
        t,
    );
    if view.model_loading || view.models.is_empty() {
        return trigger.disabled(true);
    }
    let owner_press = owner.clone();
    let pane = keys.pane_id();
    let trigger = trigger.on_press(move |state: &mut State| {
        focus_toolbar_pane(state, pane);
        toggle_menu(state, ShellMenu::ComposerThinking, &owner_press)
    });
    let menu = Menu::new(keys.get("composer-thinking-menu"))
        .label(tr(lang, "思考モード"))
        .trigger(trigger)
        .open(open)
        .placement(Placement::TopStart)
        .min_width(200.0);
    thinking_rows(menu, view, t, keys)
        .on_close(|state: &mut State| set_open_menu(state, None))
        .build(kit, layer)
}

fn thinking_rows(mut menu: Menu, view: &ControlsView, t: &Theme, keys: Keys) -> Menu {
    let target = view.target.clone();
    for choice in &view.thinking {
        let id = choice.id.clone();
        let target = target.clone();
        menu = menu.item(
            MenuItem::new(composer::localized_thinking_label(
                view.lang,
                &choice.id,
                &choice.label,
            ))
            .key(keys.get(&format!("composer-thinking-{}", choice.id)))
            .lead(menu_glyph(&icons::BRAIN, t.foreground_muted))
            .checked(view.thinking_id.as_deref() == Some(choice.id.as_str()))
            .on_select(move |state: &mut State| {
                composer::apply_change_target(
                    state,
                    &target,
                    ConfigChange::Thinking(Some(id.clone())),
                );
            }),
        );
    }
    menu
}

/// A dropdown row's glyph at upstream's `md` icon size (the kit's own row icon is 14 pt).
fn menu_glyph(glyph: &'static Icon, ink: Color) -> El {
    icon(glyph, metrics::ICON_MD).color(ink)
}

/// Upstream `MODE_ICONS`.
fn mode_icon(mode_id: &str) -> &'static Icon {
    match mode_id {
        "plan" => &icons::SHIELD_ELLIPSIS,
        "default" => &icons::SHIELD,
        "acceptEdits" => &icons::SHIELD_PLUS,
        "auto" => &icons::SHIELD_CHECK,
        "bypassPermissions" => &icons::SHIELD_OFF,
        _ => &icons::BOT,
    }
}

#[allow(clippy::too_many_arguments)]
fn mode_menu(
    state: &State,
    view: &ControlsView,
    density: Density,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
    keys: Keys,
    owner: &ComposerDraftKey,
) -> El {
    let lang = state.settings.lang();
    let open = menu_is_open(state, ShellMenu::ComposerMode, owner);
    let current = view.mode_id.as_deref().unwrap_or_default();
    let trigger = control_pill(
        keys.get("composer-mode"),
        icon(mode_icon(current), metrics::ICON_MD).color(t.foreground_muted),
        view.mode_label().unwrap_or_default(),
        tr(lang, "権限モードを変更"),
        open,
        PillParts {
            label: density.mode_label(),
            caret: density.carets(),
        },
        t,
    )
    .on_press_tx({
        let owner = owner.clone();
        let pane = keys.pane_id();
        move |state: &mut State, tx: &mut Tx| {
            focus_toolbar_pane(state, pane);
            picker::toggle(state, ShellMenu::ComposerMode, &owner, tx)
        }
    });
    if !open {
        return rune_kit::Popover::new(keys.get("composer-mode-menu"))
            .trigger(trigger)
            .open(false)
            .build(kit, layer);
    }
    picker::modes(state, view, trigger, t, kit, layer, keys)
}

mod picker;

/// The toggles folded into one Settings2 button (upstream's aggregated features, ja
/// `agentControls.features`), each a checkable row.
fn features_menu(
    state: &State,
    view: &ControlsView,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
    keys: Keys,
    owner: &ComposerDraftKey,
) -> El {
    let lang = state.settings.lang();
    let open = menu_is_open(state, ShellMenu::ComposerFeatures, owner);
    let any_on = view.toggles.iter().any(|toggle| toggle.value);
    let owner_press = owner.clone();
    let pane = keys.pane_id();
    let trigger = toolbar_icon(
        keys.get("composer-features"),
        &icons::SETTINGS_2,
        tr(lang, "エージェント機能を開く"),
        if any_on {
            t.foreground
        } else {
            t.foreground_muted
        },
        t,
    )
    .expanded(open)
    .on_press(move |state: &mut State| {
        focus_toolbar_pane(state, pane);
        toggle_menu(state, ShellMenu::ComposerFeatures, &owner_press)
    });
    let menu = Menu::new(keys.get("composer-features-menu"))
        .label(tr(lang, "機能"))
        .trigger(trigger)
        .open(open)
        .placement(Placement::TopStart)
        .min_width(200.0);
    feature_rows(lang, menu, view, t, keys)
        .on_close(|state: &mut State| set_open_menu(state, None))
        .build(kit, layer)
}

fn feature_rows(lang: Lang, mut menu: Menu, view: &ControlsView, t: &Theme, keys: Keys) -> Menu {
    menu = menu.group_label(tr(lang, "機能"));
    let target = view.target.clone();
    for toggle in &view.toggles {
        let key = toggle.key.clone();
        let target = target.clone();
        let glyph: &'static Icon = match toggle.key.as_str() {
            "fast_mode" => &icons::ZAP,
            "ultracode" => &icons::WORKFLOW,
            _ => &icons::SETTINGS_2,
        };
        menu = menu.item(
            MenuItem::new(toggle.label.clone())
                .key(keys.get(&format!("composer-feature-{}", toggle.key)))
                .lead(menu_glyph(glyph, t.foreground_muted))
                .checked(toggle.value)
                .on_select(move |state: &mut State| {
                    composer::toggle_option_target(state, &target, &key)
                }),
        );
    }
    menu
}

/// An icon-only provider toggle: muted when off, its highlight colour when on.
fn toggle_button(
    lang: Lang,
    target: &ControlTarget,
    toggle: &composer::ToggleControl,
    t: &Theme,
    keys: Keys,
) -> El {
    let (glyph, on_color): (&'static Icon, Color) = match toggle.key.as_str() {
        "fast_mode" => (&icons::ZAP, palette(FAST_ON, t.accent)),
        "ultracode" => (&icons::WORKFLOW, palette(ULTRACODE_ON, t.accent)),
        _ => (&icons::SETTINGS_2, t.accent),
    };
    let state_label = if toggle.value {
        tr(lang, "オン")
    } else {
        tr(lang, "オフ")
    };
    let label = toggle
        .tooltip
        .clone()
        .unwrap_or_else(|| format!("{}: {state_label}", toggle.label));
    let key = toggle.key.clone();
    let target = target.clone();
    let pane = keys.pane_id();
    toolbar_icon(
        keys.get(&format!("composer-toggle-{}", toggle.key)),
        glyph,
        &label,
        if toggle.value {
            on_color
        } else {
            t.foreground_muted
        },
        t,
    )
    .checked(toggle.value)
    .on_press(move |state: &mut State| {
        focus_toolbar_pane(state, pane);
        composer::toggle_option_target(state, &target, &key)
    })
}

static RING: Icon = Icon {
    name: "composer-context-ring",
    view: 16.0,
    body: r#"<circle cx="8" cy="8" r="6" stroke="currentColor" stroke-width="2" fill="none"/>"#,
};

/// The ring's progress arc, from 12 o'clock clockwise, quantised to 2% steps (as rune-kit's
/// `ProgressCircle`: an icon body must be static, so each step is built once).
fn arc_icon(fraction: f32) -> &'static Icon {
    static CACHE: Mutex<Vec<Option<&'static Icon>>> = Mutex::new(Vec::new());
    let step = (fraction.clamp(0.0, 1.0) * 50.0).round() as usize;
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if cache.len() < 51 {
        cache.resize(51, None);
    }
    if let Some(icon) = cache[step] {
        return icon;
    }
    let angle = step as f32 / 50.0 * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
    let (x, y) = (8.0 + 6.0 * angle.cos(), 8.0 + 6.0 * angle.sin());
    let large = u8::from(step > 25);
    let body: &'static str = match step {
        0 => "",
        50 => r#"<circle cx="8" cy="8" r="6" stroke="currentColor" stroke-width="2" fill="none"/>"#,
        _ => Box::leak(
            format!(
                r#"<path d="M8 2A6 6 0 {large} 1 {x:.3} {y:.3}" stroke="currentColor" stroke-width="2" stroke-linecap="round" fill="none"/>"#
            )
            .into_boxed_str(),
        ),
    };
    let icon: &'static Icon = Box::leak(Box::new(Icon {
        name: "composer-context-arc",
        view: 16.0,
        body,
    }));
    cache[step] = Some(icon);
    icon
}

/// Upstream `resolvePrimaryActionKind`: Send with content, Stop while the agent runs, else a
/// disabled Send (no voice mode here).
fn primary_disc(state: &State, t: &Theme, keys: Keys) -> El {
    let lang = state.settings.lang();
    let has_content = !state.composer.text.trim().is_empty()
        || state
            .selected_composer_key()
            .and_then(|key| state.compose.attachments.get(&key))
            .is_some_and(|attachments| !attachments.is_empty());
    let running = agent_running(state);
    if !has_content && running && !state.compose.fullscreen {
        let cancelling = match state.selected_composer_key().filter(|key| key.is_remote()) {
            Some(key) => {
                let server_id = key.server_id.as_deref().unwrap_or_default();
                state
                    .compose
                    .cancelling_remote
                    .contains(&(server_id.to_owned(), key.agent_id.clone()))
            }
            None => state
                .composer_agent()
                .is_some_and(|agent| state.compose.cancelling.contains(&agent.id)),
        };
        let enabled = state.is_connected() && !cancelling;
        let (label, glyph) = if cancelling {
            (
                tr(lang, "エージェントをキャンセル中"),
                icon(&icons::LOADER_CIRCLE, metrics::ICON_MD)
                    .key("interrupt-spinner")
                    .color(Color::WHITE)
                    .sequence(
                        rune::Sequence::new(super::workspace::RING_TURN)
                            .repeating()
                            .fps(30.0),
                    ),
            )
        } else {
            (
                tr(lang, "エージェントを停止"),
                el().size(12.0, 12.0).radius(1.5).fill(Color::WHITE),
            )
        };
        return el()
            .key(keys.get("interrupt"))
            .role("button")
            .label(label)
            .help(tr(lang, "中断"))
            .help_keys(["Esc"])
            .help_above()
            .help_delay(0.0)
            .disabled(!enabled)
            .focusable(enabled)
            .size(DISC, DISC)
            .center()
            .radius(DISC / 2.0)
            .fill(palette(STOP_RED, t.destructive))
            .child(glyph)
            .on_press(interrupt_selected_agent);
    }
    let can_send = composer::can_send(state);
    let label = if running {
        tr(lang, "送信して指示を追加")
    } else {
        tr(lang, "メッセージを送信")
    };
    let disc = el()
        .key(keys.get("send"))
        .role("button")
        .label(label)
        .help(label)
        .disabled(!can_send)
        .focusable(can_send)
        .size(DISC, DISC)
        .center()
        .radius(DISC / 2.0)
        .fill(t.accent)
        .opacity(if can_send { 1.0 } else { 0.5 })
        .child(icon(&icons::ARROW_UP, metrics::ICON_MD).color(t.accent_foreground));
    if can_send {
        disc.on_press_tx(|state: &mut State, tx: &mut Tx| composer::submit(state, tx))
    } else {
        disc
    }
}

#[cfg(test)]
mod tests {
    use rune::{Env, Runtime};

    use super::{
        COMPOSER_INPUT_KEY, Lang, MAX_INPUT_ROWS, PLACEHOLDER, PLACEHOLDER_COMPACT, placeholder,
    };
    use crate::state::State;
    use crate::theme::type_scale;

    #[test]
    fn attachment_pills_use_the_menu_source_icon() {
        let mut state = State::default();
        let source = paseo_plugin_ui::AttachmentSourceContribution {
            id: "tasks".into(),
            title: "Tasks".into(),
            icon: Some(paseo_plugin_ui::PluginIcon::Named("search".into())),
            picker_title: String::new(),
            search_placeholder: String::new(),
            method: "tasks.search".into(),
            output: None,
        };
        state
            .plugin_runtime_snapshots
            .push(crate::state::PluginRuntimeSnapshot {
                plugin_id: "tracker".into(),
                attachment_sources: vec![source.clone()],
                ..Default::default()
            });
        let lookup =
            |state: &State, id| super::attachment_icon(state, "tracker", id, "Tasks").cloned();
        assert_eq!(lookup(&state, None), source.icon);
        assert_eq!(lookup(&state, Some("missing")), None);
        assert_eq!(
            super::attachment_icon(&state, "other", Some("tasks"), "Tasks"),
            None
        );
        state.plugin_runtime_snapshots[0].attachment_sources.push(
            paseo_plugin_ui::AttachmentSourceContribution {
                id: "other".into(),
                icon: None,
                ..source.clone()
            },
        );
        assert_eq!(lookup(&state, None), None);
        assert_eq!(lookup(&state, Some("tasks")), source.icon);
    }

    #[test]
    fn english_composer_placeholders_and_buttons() {
        assert_eq!(
            placeholder(Lang::En, None, true),
            (
                "Message the agent, tag @files, or use /commands and /skills",
                true
            )
        );
        assert_eq!(
            placeholder(Lang::En, Some(1.), true),
            ("Message, @files, /commands", false)
        );
        let mut state = State::default();
        state.settings.set_language("en");
        let mut rt = Runtime::new(state, crate::view, (1280., 800.), Env::new(true, 1.));
        rt.frame(0.);
        rt.update(|state, _| crate::state::open_new_agent_tab(state));
        rt.frame(1. / 60.);
        let tree = rt.accessibility_tree();
        for (key, expected) in [
            ("composer-attach", "Add attachment"),
            ("send", "Send message"),
        ] {
            assert!(
                tree.nodes.iter().any(
                    |(_, node)| node.author_id() == Some(key) && node.label() == Some(expected)
                ),
                "{key}"
            );
        }
    }

    #[test]
    fn autocomplete_is_above_the_box_and_click_inserts_the_file() {
        let mut state = State::default();
        crate::scenes::composer_autocomplete_scene(&mut state);
        let popup = crate::completion::popup(&state).unwrap();
        let index = popup.selected;
        let crate::completion::Row::File(file) = &popup.rows[index] else {
            panic!("expected a workspace entry");
        };
        let path = file.path.clone();
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        let [x, y, w, h] = rt.presented("composer-autocomplete").unwrap().0;
        let [left, top, width, _] = rt.presented("composer-box").unwrap().0;
        assert!((46.0..=220.0).contains(&h));
        assert!((x - left).abs() < 1.0 && (w - width).abs() < 1.0);
        assert!((top - y - h - 12.0).abs() < 1.0);
        rt.click(&format!("composer-autocomplete-{index}"));
        assert_eq!(rt.state.composer.text, format!("\"{path}\""));
        assert!(crate::completion::popup(&rt.state).is_none());
    }

    #[test]
    fn t6_compact_effort_uses_rendered_width() {
        let mut view = super::composer::controls_view(&State::default()).unwrap();
        view.model_label = "iiiiiiiiiiiiiiii".into();
        let combined = format!("{} {}", view.model_label, view.thinking_label().unwrap());
        let measured =
            super::PILL_CHROME + rune::text::measure(&combined, &[], type_scale::base(), None).0;
        let estimate = super::labelled_width(&combined, false);
        assert!(measured < estimate);
        assert_eq!(
            view.compact_model_label((estimate + measured) / 2.0, super::compact_pill_width),
            combined
        );
    }

    #[test]
    fn full_toolbar_breakpoint_uses_measured_pill_labels_at_21_pt() {
        use super::{Density, composer, density, metrics, theme};

        let view = composer::controls_view(&State::default()).unwrap();
        let original = theme::appearance();
        theme::install_appearance(theme::Appearance {
            ui_base_font_size: 21.0,
            ..original
        });
        let labels = [
            view.model_label.clone(),
            view.thinking_label().unwrap(),
            view.mode_label().unwrap(),
        ];
        let mut width = metrics::TOOLBAR_BUTTON;
        for label in labels {
            width += 4.0
                + 16.0
                + metrics::ICON_MD
                + 8.0
                + metrics::ICON_SM
                + rune::text::measure(&label, &[], type_scale::base(), None).0;
        }
        width += view.toggles.len() as f32 * (4.0 + metrics::TOOLBAR_BUTTON);
        let below = density(&view, &[], width - 1.0, None).0;
        let above = density(&view, &[], width + 1.0, None).0;
        theme::install_appearance(original);
        assert_ne!(below, Density::Full);
        assert_eq!(above, Density::Full);
    }

    /// The width of the composer's text input and the placeholder it shows, in a window `width`
    /// points wide.
    fn shown_placeholder(width: f32) -> (f32, (&'static str, bool)) {
        let mut rt = Runtime::new(
            State::default(),
            crate::view,
            (width, 700.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        let rect = |key: &str| {
            rt.elements()
                .into_iter()
                .find(|element| element.key.as_deref() == Some(key))
                .unwrap_or_else(|| panic!("missing {key}"))
                .rect
        };
        let text = rect("composer-text")[2];
        let input = rect("input")[2];
        let shown = placeholder(Lang::Ja, Some(text), true);
        assert_eq!(
            rt.find("composer-focus-hint").is_some(),
            shown.1,
            "{width} pt window"
        );
        (input, shown)
    }

    #[test]
    fn the_placeholder_fits_its_input_or_shortens_to_upstreams_compact_one() {
        for width in [1280.0, 820.0, 700.0] {
            let (input, (shown, _)) = shown_placeholder(width);
            let needed = rune::text::measure(shown, &[], type_scale::content(), None).0;
            assert!(
                needed <= input,
                "{width} pt window: {shown:?} needs {needed} pt of the input's {input} pt"
            );
        }
        assert_eq!(shown_placeholder(1280.0).1, (PLACEHOLDER, true));
        assert_eq!(shown_placeholder(820.0).1, (PLACEHOLDER_COMPACT, true));
        assert_eq!(shown_placeholder(700.0).1, (PLACEHOLDER_COMPACT, false));
        assert_eq!(placeholder(Lang::Ja, None, true), (PLACEHOLDER, true));
    }

    #[test]
    fn inactive_pane_toolbar_targets_its_own_agent() {
        use crate::composer::{ConfigChange, mock_agent_config};
        use crate::state::ComposerDraftKey;
        use crate::state::MockOutgoingAction;
        use crate::state::PaneDirection::{Left, Right};

        let mut state = State::default();
        assert!(state.split_pane(Right));
        assert!(state.focus_adjacent_pane(Left));
        assert!(state.move_active_tab_to_adjacent_pane(Right));
        let left_owner = ComposerDraftKey::new("ws-paseo", "agent-review");
        let right_owner = ComposerDraftKey::new("ws-paseo", "agent-claude");
        state.set_composer_text(&left_owner, "left draft".to_owned());
        state.set_composer_text(&right_owner, "right draft".to_owned());
        state.agent_by_id_mut("agent-review").unwrap().config =
            mock_agent_config("high", false, false);
        assert_eq!(state.selected_agent, "agent-claude");
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.settle_all();

        assert!(rt.find("pane-0-composer-toolbar").is_some());
        assert!(rt.find("pane-0-composer-model").is_some());
        assert!(rt.find("pane-0-composer-thinking").is_some());
        assert!(rt.find("pane-0-composer-mode").is_some());

        // Pressing inside the unfocused pane focuses it and opens its own model menu.
        rt.click("pane-0-composer-model");
        rt.settle_all();
        assert_eq!(rt.state.selected_agent, "agent-review");
        rt.click("pane-0-composer-model-claude-sonnet-5-5");
        rt.settle_all();
        rt.frame(0.0);

        // The change applies to the pane's agent, not the previously focused one.
        let review = rt
            .state
            .workspaces
            .iter()
            .flat_map(|workspace| workspace.agents.iter())
            .find(|agent| agent.id == "agent-review")
            .unwrap();
        assert_eq!(review.config.model.as_deref(), Some("claude-sonnet-5-5"));
        let claude = rt
            .state
            .workspaces
            .iter()
            .flat_map(|workspace| workspace.agents.iter())
            .find(|agent| agent.id == "agent-claude")
            .unwrap();
        assert_eq!(claude.config.model.as_deref(), Some("claude-opus-5-5"));
        assert!(rt.state.outgoing_actions.iter().any(|action| matches!(
            action,
            MockOutgoingAction::AgentConfigChanged { agent_id, change }
                if agent_id == "agent-review"
                    && *change == ConfigChange::Model(Some("claude-sonnet-5-5".to_owned()))
        )));
        assert_eq!(rt.state.composer_text(&left_owner), "left draft");
        assert_eq!(rt.state.composer_text(&right_owner), "right draft");

        // Effort and mode changes made for a specific agent leave the other pane alone.
        crate::composer::apply_change_for(
            &mut rt.state,
            "agent-review",
            ConfigChange::Mode("plan".to_owned()),
        );
        crate::composer::apply_change_for(
            &mut rt.state,
            "agent-review",
            ConfigChange::Thinking(Some("low".to_owned())),
        );
        let review = rt
            .state
            .workspaces
            .iter()
            .flat_map(|workspace| workspace.agents.iter())
            .find(|agent| agent.id == "agent-review")
            .unwrap();
        assert_eq!(review.config.mode_id.as_deref(), Some("plan"));
        assert_eq!(review.config.thinking_option_id.as_deref(), Some("low"));
        let claude = rt
            .state
            .workspaces
            .iter()
            .flat_map(|workspace| workspace.agents.iter())
            .find(|agent| agent.id == "agent-claude")
            .unwrap();
        assert_eq!(claude.config.mode_id.as_deref(), Some("auto"));
        assert_eq!(claude.config.thinking_option_id.as_deref(), Some("high"));
    }

    #[test]
    fn inactive_pane_toolbar_folds_to_its_own_width() {
        use crate::composer::mock_agent_config;
        use crate::state::PaneDirection::{Left, Right};

        let mut state = State::default();
        assert!(state.split_pane(Right));
        assert!(state.focus_adjacent_pane(Left));
        assert!(state.move_active_tab_to_adjacent_pane(Right));
        state.agent_by_id_mut("agent-review").unwrap().config =
            mock_agent_config("high", false, false);
        assert_eq!(state.selected_agent, "agent-claude");
        let group = match &state.selected_workspace_layout().unwrap().root {
            crate::state::SplitNode::Group { id, .. } => *id,
            _ => panic!("expected a split group"),
        };
        // Focus stays on the wide right pane while the left pane is much narrower.
        assert!(state.resize_split(group, &[0.25, 0.75]));
        assert_eq!(
            state.selected_workspace_layout().unwrap().focused_pane_id,
            1
        );

        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.settle_all();

        assert!(rt.find("pane-0-composer-toolbar").is_some());
        assert!(rt.find("pane-0-composer-model").is_some());
        assert!(
            rt.find("pane-0-composer-thinking").is_none(),
            "the narrow unfocused pane folds its thinking control"
        );
        assert!(
            rt.find("pane-0-composer-mode").is_none(),
            "the narrow unfocused pane folds its mode control"
        );
        assert!(rt.find("pane-1-composer-thinking").is_some());
        assert!(rt.find("pane-1-composer-mode").is_some());
    }

    #[test]
    fn inactive_pane_density_ignores_the_focused_panes_hysteresis() {
        use crate::composer::{Density, mock_agent_config};
        use crate::state::PaneDirection::{Left, Right};

        let mut state = State::default();
        state.sidebar_open = false;
        assert!(state.split_pane(Right));
        assert!(state.focus_adjacent_pane(Left));
        assert!(state.move_active_tab_to_adjacent_pane(Right));
        state.agent_by_id_mut("agent-review").unwrap().config =
            mock_agent_config("high", false, false);
        assert_eq!(state.selected_agent, "agent-claude");
        let group = match &state.selected_workspace_layout().unwrap().root {
            crate::state::SplitNode::Group { id, .. } => *id,
            _ => panic!("expected a split group"),
        };
        // The unfocused left pane is 312 pt wide (its 260 pt toolbar sits in the
        // Tight/Compact hysteresis band); the focused right pane starts at 397 pt.
        assert!(state.resize_split(group, &[312.0, 397.0]));
        let mut rt = Runtime::new(state, crate::view, (714.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.settle_all();
        assert_eq!(rt.presented("pane-0-composer-toolbar").unwrap().0[2], 260.0);
        assert_eq!(rt.state.compose.toolbar_density, Some(Density::Tight));
        assert!(rt.find("pane-0-composer-mode").is_some());
        assert!(rt.find("pane-0-composer-thinking").is_some());

        // Shrink only the focused pane (the left pane keeps its 312 pt width) until the
        // focused toolbar folds to Compact.
        rt.update(move |state, _| {
            assert!(state.resize_split(group, &[312.0, 327.0]));
        });
        rt.set_viewport((644.0, 800.0), 1.0);
        rt.frame(1.0 / 60.0);
        rt.settle_all();
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.compose.toolbar_density, Some(Density::Compact));
        assert_eq!(rt.presented("pane-0-composer-toolbar").unwrap().0[2], 260.0);
        // The unfocused pane's own previous density and unchanged width keep it Tight.
        assert!(rt.find("pane-0-composer-mode").is_some());
        assert!(rt.find("pane-0-composer-thinking").is_some());
        assert!(rt.find("pane-0-composer-model").is_some());
        assert_eq!(
            rt.state.pane_toolbar_density("ws-paseo", 0),
            Some(Density::Tight)
        );
    }

    #[test]
    fn focused_pane_toolbar_density_is_recorded_for_its_pane() {
        use crate::composer::{Density, mock_agent_config};
        use crate::state::PaneDirection::{Left, Right};

        let mut state = State::default();
        state.sidebar_open = false;
        assert!(state.split_pane(Right));
        assert!(state.focus_adjacent_pane(Left));
        assert!(state.move_active_tab_to_adjacent_pane(Right));
        state.agent_by_id_mut("agent-review").unwrap().config =
            mock_agent_config("high", false, false);
        let group = match &state.selected_workspace_layout().unwrap().root {
            crate::state::SplitNode::Group { id, .. } => *id,
            _ => panic!("expected a split group"),
        };
        assert!(state.resize_split(group, &[312.0, 397.0]));
        let mut rt = Runtime::new(state, crate::view, (714.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.settle_all();

        let shared = rt.state.compose.toolbar_density.expect("focused density");
        assert_eq!(
            rt.state.pane_toolbar_density("ws-paseo", 1),
            Some(shared),
            "the focused pane's density is also stored under its pane id"
        );

        // Shrink only the focused pane until it folds; the focused pane records the new
        // density too, so losing focus starts from what it showed while focused.
        rt.update(move |state, _| {
            assert!(state.resize_split(group, &[312.0, 327.0]));
        });
        rt.set_viewport((644.0, 800.0), 1.0);
        rt.frame(1.0 / 60.0);
        rt.settle_all();
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.compose.toolbar_density, Some(Density::Compact));
        assert_eq!(
            rt.state.pane_toolbar_density("ws-paseo", 1),
            Some(Density::Compact)
        );
    }

    #[test]
    fn focused_pane_density_uses_its_own_saved_value_after_focus_moves() {
        use crate::composer::{Density, mock_agent_config};
        use crate::state::PaneDirection::{Left, Right};

        let mut state = State::default();
        state.sidebar_open = false;
        assert!(state.split_pane(Right));
        assert!(state.focus_adjacent_pane(Left));
        assert!(state.move_active_tab_to_adjacent_pane(Right));
        state.agent_by_id_mut("agent-review").unwrap().config =
            mock_agent_config("high", false, false);
        assert_eq!(state.selected_agent, "agent-claude");
        let group = match &state.selected_workspace_layout().unwrap().root {
            crate::state::SplitNode::Group { id, .. } => *id,
            _ => panic!("expected a split group"),
        };
        assert!(state.resize_split(group, &[312.0, 397.0]));
        let mut rt = Runtime::new(state, crate::view, (714.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.settle_all();
        assert_eq!(rt.presented("pane-0-composer-toolbar").unwrap().0[2], 260.0);
        assert_eq!(
            rt.state.pane_toolbar_density("ws-paseo", 0),
            Some(Density::Tight)
        );

        // Focus the left pane (260 pt toolbar) so it folds to Compact, while the unfocused
        // right pane sits at 340 pt (a 288 pt toolbar, in the focused Tight/Compact band).
        rt.update(move |state, _| {
            assert!(state.focus_pane(0));
            assert!(state.resize_split(group, &[312.0, 340.0]));
        });
        rt.set_viewport((657.0, 800.0), 1.0);
        rt.frame(1.0 / 60.0);
        rt.settle_all();
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.compose.toolbar_density, Some(Density::Compact));
        assert_eq!(
            rt.state.pane_toolbar_density("ws-paseo", 0),
            Some(Density::Compact)
        );
        assert_eq!(
            rt.state.pane_toolbar_density("ws-paseo", 1),
            Some(Density::Tight)
        );

        // Moving focus to the right pane starts from its own saved Tight density rather than
        // the left pane's shared Compact, so its unchanged width keeps it Tight.
        rt.update(|state, _| {
            assert!(state.focus_pane(1));
        });
        rt.frame(1.0 / 60.0);
        rt.settle_all();
        rt.frame(1.0 / 60.0);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.presented("pane-1-composer-toolbar").unwrap().0[2], 288.0);
        assert_eq!(
            rt.state.pane_toolbar_density("ws-paseo", 1),
            Some(Density::Tight)
        );
        assert!(rt.find("pane-1-composer-mode").is_some());
        assert!(rt.find("pane-1-composer-thinking").is_some());
    }

    #[test]
    fn inactive_pane_toolbar_click_survives_a_frame_before_release() {
        use crate::composer::{ConfigChange, mock_agent_config};
        use crate::state::PaneDirection::{Left, Right};
        use crate::state::{MockOutgoingAction, ShellMenu};

        let mut state = State::default();
        assert!(state.split_pane(Right));
        assert!(state.focus_adjacent_pane(Left));
        assert!(state.move_active_tab_to_adjacent_pane(Right));
        state.agent_by_id_mut("agent-review").unwrap().config =
            mock_agent_config("high", false, false);
        assert_eq!(state.selected_agent, "agent-claude");
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.settle_all();

        // A real press can span frames, so the pane may focus before the release. The model
        // button must keep its press and open the pane's own menu.
        let (x, y) = rt
            .find("pane-0-composer-model")
            .expect("inactive model button");
        rt.pointer_down(x, y);
        rt.frame(0.0);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert_eq!(rt.state.selected_agent, "agent-review");
        assert_eq!(rt.state.open_menu, Some(ShellMenu::ComposerModel));
        assert!(rt.find("pane-0-composer-model-claude-sonnet-5-5").is_some());
        rt.click("pane-0-composer-model-claude-sonnet-5-5");
        rt.settle_all();
        rt.frame(0.0);
        let review = rt
            .state
            .workspaces
            .iter()
            .flat_map(|workspace| workspace.agents.iter())
            .find(|agent| agent.id == "agent-review")
            .unwrap();
        assert_eq!(review.config.model.as_deref(), Some("claude-sonnet-5-5"));
        assert!(rt.state.outgoing_actions.iter().any(|action| matches!(
            action,
            MockOutgoingAction::AgentConfigChanged { agent_id, change }
                if agent_id == "agent-review"
                    && *change == ConfigChange::Model(Some("claude-sonnet-5-5".to_owned()))
        )));

        // The newly unfocused pane's mode button opens its menu across the frame too.
        let (x, y) = rt
            .find("pane-1-composer-mode")
            .expect("inactive mode button");
        rt.pointer_down(x, y);
        rt.frame(0.0);
        rt.pointer_up(x, y);
        rt.frame(0.0);
        assert_eq!(rt.state.selected_agent, "agent-claude");
        assert_eq!(rt.state.open_menu, Some(ShellMenu::ComposerMode));
        rt.click("pane-1-composer-mode-plan");
        rt.settle_all();
        rt.frame(0.0);
        let claude = rt
            .state
            .workspaces
            .iter()
            .flat_map(|workspace| workspace.agents.iter())
            .find(|agent| agent.id == "agent-claude")
            .unwrap();
        assert_eq!(claude.config.mode_id.as_deref(), Some("plan"));
    }

    #[test]
    fn both_split_panes_draw_their_composer_as_a_text_area() {
        use crate::state::ComposerDraftKey;
        use crate::state::PaneDirection::{Left, Right};

        let mut state = State::default();
        assert!(state.split_pane(Right));
        assert!(state.focus_adjacent_pane(Left));
        assert!(state.move_active_tab_to_adjacent_pane(Right));
        let left_owner = ComposerDraftKey::new("ws-paseo", "agent-review");
        let right_owner = ComposerDraftKey::new("ws-paseo", "agent-claude");
        state.set_composer_text(&right_owner, "right draft".to_owned());
        state.set_composer_text(
            &left_owner,
            (1..=20)
                .map(|line| format!("line {line}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.settle_all();
        assert!(rt.find("pane-0-composer").is_some());
        assert!(rt.find("pane-1-composer").is_some());
        assert!(rt.find("pane-0-composer-draft").is_none());
        assert!(rt.find("pane-1-composer-draft").is_none());
        let inputs: Vec<_> = rt
            .elements()
            .into_iter()
            .filter(|el| el.key.as_deref() == Some("input") && el.role == "textbox")
            .collect();
        assert_eq!(inputs.len(), 2, "both panes render a real TextArea");
        let input_text = |pane: &str| {
            inputs
                .iter()
                .find(|el| el.path.split('/').any(|segment| segment == pane))
                .and_then(|el| el.text.clone())
        };
        assert!(
            input_text("pane-0")
                .as_deref()
                .is_some_and(|text| text.starts_with("line 1")),
            "the unfocused pane's TextArea shows its own draft"
        );
        assert_eq!(input_text("pane-1").as_deref(), Some("right draft"));
        let line = type_scale::content().line_height;
        let height = rt.presented("pane-0-composer").expect("left composer").0[3];
        assert!(
            height <= 8.0 * line + 1.0,
            "a 20-line draft should clamp to 8 rows: {height} pt (line {line} pt)"
        );
    }

    #[test]
    fn clicking_an_unfocused_composer_focuses_its_own_editor() {
        use crate::state::ComposerDraftKey;
        use crate::state::PaneDirection::{Left, Right};
        use rune::{Key, KeyEvent};

        let mut state = State::default();
        assert!(state.split_pane(Right));
        assert!(state.focus_adjacent_pane(Left));
        assert!(state.move_active_tab_to_adjacent_pane(Right));
        let left_owner = ComposerDraftKey::new("ws-paseo", "agent-review");
        let right_owner = ComposerDraftKey::new("ws-paseo", "agent-claude");
        state.set_composer_text(&left_owner, "left draft".to_owned());
        state.set_composer_text(&right_owner, "right draft".to_owned());
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.settle_all();
        assert_eq!(rt.state.selected_agent, "agent-claude");

        rt.click("pane-0-composer");
        rt.settle_all();
        rt.frame(0.0);
        assert_eq!(rt.state.selected_agent, "agent-review");
        assert_eq!(rt.state.composer.text, "left draft");
        let editor = rt
            .elements()
            .into_iter()
            .find(|el| el.key.as_deref() == Some("pane-0-composer"))
            .expect("left composer editor")
            .path;
        assert!(
            rt.elements()
                .iter()
                .any(|el| el.focused && el.path.starts_with(&editor)),
            "clicking the unfocused TextArea focuses its editor"
        );

        rt.key(KeyEvent::from(Key::Text("!".into())));
        rt.frame(0.0);
        assert_eq!(rt.state.composer_text(&left_owner), "left draft!");
        assert_eq!(rt.state.composer_text(&right_owner), "right draft");
        assert_eq!(rt.state.composer.text, "left draft!");
    }

    #[test]
    fn keyboard_focus_on_an_inactive_composer_activates_its_pane_before_sending() {
        use crate::state::ComposerDraftKey;
        use crate::state::MockOutgoingAction;
        use crate::state::PaneDirection::{Left, Right};
        use rune::{Key, KeyEvent};

        let mut state = State::default();
        state.sidebar_open = false;
        assert!(state.split_pane(Right));
        assert!(state.focus_adjacent_pane(Left));
        assert!(state.move_active_tab_to_adjacent_pane(Right));
        let left_owner = ComposerDraftKey::new("ws-paseo", "agent-review");
        let right_owner = ComposerDraftKey::new("ws-paseo", "agent-claude");
        state.set_composer_text(&left_owner, "left draft".to_owned());
        state.set_composer_text(&right_owner, "right draft".to_owned());
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.settle_all();
        assert_eq!(rt.state.selected_agent, "agent-claude");
        assert_eq!(rt.state.composer.text, "right draft");

        // Move keyboard focus into the unfocused pane's TextArea without a pointer press.
        rt.update(|_, tx| tx.focus("pane-0-composer", false));
        rt.frame(0.0);
        rt.settle_all();
        assert_eq!(rt.state.selected_agent, "agent-review");
        assert_eq!(rt.state.composer.text, "left draft");
        assert!(
            rt.state.composer.focused,
            "the keyboard-focused editor keeps its focused flag"
        );
        let editor = rt
            .elements()
            .into_iter()
            .find(|el| el.key.as_deref() == Some("pane-0-composer"))
            .expect("left composer editor")
            .path;
        assert!(
            rt.elements()
                .iter()
                .any(|el| el.focused && el.path.starts_with(&editor)),
            "keyboard focus stays on the left composer's editor"
        );

        rt.key(KeyEvent::from(Key::Enter));
        rt.frame(0.0);
        rt.settle_all();
        assert!(
            rt.state.outgoing_actions.iter().any(|action| matches!(
                action,
                MockOutgoingAction::PromptSubmitted { agent_id, prompt, .. }
                    if agent_id == "agent-review" && prompt == "left draft"
            )),
            "the focused pane's draft is sent: {:?}",
            rt.state.outgoing_actions
        );
        assert!(!rt.state.outgoing_actions.iter().any(|action| matches!(
            action,
            MockOutgoingAction::PromptSubmitted { agent_id, .. } if agent_id == "agent-claude"
        )));
        assert_eq!(rt.state.composer_text(&right_owner), "right draft");
    }

    #[test]
    fn unfocused_pane_edit_does_not_change_another_drafts() {
        use crate::state::ComposerDraftKey;
        use crate::state::PaneDirection::{Left, Right};

        let mut state = State::default();
        assert!(state.split_pane(Right));
        assert!(state.focus_adjacent_pane(Left));
        assert!(state.move_active_tab_to_adjacent_pane(Right));
        let left_owner = ComposerDraftKey::new("ws-paseo", "agent-review");
        let right_owner = ComposerDraftKey::new("ws-paseo", "agent-claude");
        state.set_composer_text(&left_owner, "left draft".to_owned());
        state.set_composer_text(&right_owner, "right draft".to_owned());
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.settle_all();
        assert_eq!(rt.state.selected_agent, "agent-claude");
        rt.update(|state, tx| {
            assert_eq!(state.composer.text, "right draft");
            state.composer_mut_for(&left_owner).insert("!");
            assert_eq!(state.composer.text, "right draft");
            state.composer_changed_for(&left_owner, tx);
            assert_eq!(state.composer.text, "right draft");
        });
        rt.frame(0.0);
        assert_eq!(rt.state.composer_text(&left_owner), "left draft!");
        assert_eq!(rt.state.composer_text(&right_owner), "right draft");
        assert_eq!(rt.state.composer.text, "right draft");
    }

    fn element_by_suffix(rt: &Runtime<State>, suffix: &str) -> rune::runtime::ElementInfo {
        rt.elements()
            .into_iter()
            .find(|el| el.path.ends_with(suffix))
            .unwrap_or_else(|| panic!("missing element ending with {suffix}"))
    }

    #[test]
    fn composer_scroll_bar_shows_past_auto_grow_cap_and_drags_without_losing_focus() {
        let make_lines = |n: usize| {
            (1..=n)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n")
        };

        let mut rt = Runtime::new(
            State::default(),
            crate::view,
            (1280.0, 800.0),
            Env::new(true, 1.0),
        );
        rt.set_system_scroll_bars(rune::ScrollBars::WhenScrolling);
        rt.frame(0.0);
        rt.settle_all();
        assert_eq!(
            element_by_suffix(
                &rt,
                "/composer/scroll-scroll-area/scroll-bar/thumb-slot/thumb"
            )
            .rect[3],
            0.0,
            "empty composer shows no thumb"
        );

        // At exactly MAX_INPUT_ROWS (8 lines), the text fits without scrolling.
        rt.update(|state, _| state.composer.replace_text(make_lines(MAX_INPUT_ROWS)));
        rt.frame(0.0);
        rt.settle_all();
        assert_eq!(
            element_by_suffix(
                &rt,
                "/composer/scroll-scroll-area/scroll-bar/thumb-slot/thumb"
            )
            .rect[3],
            0.0,
            "8-line composer fits at MAX_INPUT_ROWS without a thumb"
        );

        // Exceeding MAX_INPUT_ROWS caps height, shows the always-visible bar, and allows dragging
        // without blurring the editor or moving the caret.
        rt.update(|state, _| state.composer.replace_text(make_lines(20)));
        rt.frame(0.0);
        rt.click(COMPOSER_INPUT_KEY);
        rt.update(|state, _| state.composer.set_caret(3));
        rt.settle_all();
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }

        let line = type_scale::content().line_height;
        let composer_h = rt.presented(COMPOSER_INPUT_KEY).expect("composer").0[3];
        assert!(
            composer_h <= MAX_INPUT_ROWS as f32 * line + 1.0,
            "20-line draft should cap at {MAX_INPUT_ROWS} rows: {composer_h} pt (line {line} pt)"
        );
        let bar = element_by_suffix(&rt, "/composer/scroll-scroll-area/scroll-bar");
        let thumb = element_by_suffix(
            &rt,
            "/composer/scroll-scroll-area/scroll-bar/thumb-slot/thumb",
        );
        assert!(
            bar.opacity > 0.95,
            "scroll bar stays visible under WhenScrolling: {}",
            bar.opacity
        );
        assert!(
            thumb.rect[3] > 0.0,
            "overflowing composer shows a non-zero thumb: {:?}",
            thumb.rect
        );

        let before_y = element_by_suffix(&rt, "/composer/scroll-scroll-area/scroll/input").rect[1];
        let cx = thumb.rect[0] + thumb.rect[2] * 0.5;
        let cy = thumb.rect[1] + thumb.rect[3] * 0.5;
        rt.pointer_move(cx, cy);
        rt.pointer_down(cx, cy);
        rt.pointer_move(cx, cy + 40.0);
        rt.frame(1.0 / 60.0);
        rt.pointer_up(cx, cy + 40.0);
        rt.frame(1.0 / 60.0);

        let after_y = element_by_suffix(&rt, "/composer/scroll-scroll-area/scroll/input").rect[1];
        assert!(
            after_y < before_y - 10.0,
            "dragging thumb scrolls composer content: {before_y} -> {after_y}"
        );
        assert!(
            rt.state.composer.focused,
            "dragging composer scroll bar must not blur editor"
        );
        assert_eq!(
            rt.state.composer.range(),
            (3, 3),
            "dragging composer scroll bar must not move caret"
        );

        // Shrinking back under the cap hides the thumb again.
        rt.update(|state, _| state.composer.replace_text("short".to_owned()));
        rt.frame(0.0);
        rt.settle_all();
        assert_eq!(
            element_by_suffix(
                &rt,
                "/composer/scroll-scroll-area/scroll-bar/thumb-slot/thumb"
            )
            .rect[3],
            0.0,
            "short composer hides the thumb again"
        );
    }

    #[test]
    fn fullscreen_composer_shows_scroll_bar_when_content_overflows() {
        let mut state = State::default();
        state.compose.fullscreen = true;
        state.composer.replace_text(
            (1..=60)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let mut rt = Runtime::new(state, crate::view, (599.0, 500.0), Env::new(true, 1.0));
        rt.set_system_scroll_bars(rune::ScrollBars::WhenScrolling);
        rt.frame(0.0);
        rt.settle_all();
        for _ in 0..4 {
            rt.frame(1.0 / 60.0);
        }

        let bar = element_by_suffix(&rt, "/composer/scroll-scroll-area/scroll-bar");
        let thumb = element_by_suffix(
            &rt,
            "/composer/scroll-scroll-area/scroll-bar/thumb-slot/thumb",
        );
        assert!(
            bar.opacity > 0.95,
            "fullscreen scroll bar stays visible under WhenScrolling: {}",
            bar.opacity
        );
        assert!(
            thumb.rect[3] > 0.0,
            "overflowing fullscreen composer shows a non-zero thumb: {:?}",
            thumb.rect
        );
    }
}
