//! Shared label picker for the sidebar context menu and the ⋮ dropdown.
//! Workspace descriptors and the catalog are independent subscriptions. Resolve
//! names when drawing so either stream can arrive first, including on reconnect.

use std::collections::{BTreeMap, BTreeSet};

use paseo_protocol::{
    WORKSPACE_LABEL_COLORS, WorkspaceLabelColor, WorkspaceLabelDefinition,
    normalize_workspace_label_name, workspace_label_key,
};
use rune::{
    Color, El, Key, KeyEvent, ScrollSpec, TextEdit, Tx, col, color::hex, el, icon, row, spacer,
    text,
};
use rune_kit::{Dialog, Kit, Loader, MenuEntry, MenuItem, TextInput};

use crate::bridge::{CatalogEvent, LabelOperation, WorkspaceAction};
use crate::i18n::{Lang, tr, trf};
use crate::sidebar_actions::send_workspace_action;
use crate::state::{State, Workspace, set_open_menu};
use crate::theme::{Theme, type_scale};
use crate::view::{ScrollBarExt, action_button, icon_button};
use crate::{icons, sidebar_archive};

const CREATE: &str = "workspace-label-picker-create";
const INPUT: &str = "workspace-label-picker-create-name";
const SUBMIT: &str = "workspace-label-picker-create-submit";

#[derive(Default)]
pub(crate) struct Labels {
    catalog: BTreeMap<String, WorkspaceLabelDefinition>,
    // Per workspace and normalized name, even if the menu is dismissed mid-request.
    pending: BTreeSet<(String, String)>,
    picker: Picker,
    // Independent of the row menu: closing the menu never resets the manager modal.
    manager: Manager,
}

impl Labels {
    pub(crate) fn has_catalog(&self) -> bool {
        !self.catalog.is_empty()
    }
}

#[derive(Default)]
struct Picker {
    open: bool,
    creating: bool,
    name: TextEdit,
    color: Option<WorkspaceLabelColor>,
    submitted: Option<String>,
    error: Option<String>,
}

/// The label manager modal: a view over the catalog, plus one draft at a time.
#[derive(Default)]
struct Manager {
    open: bool,
    search: TextEdit,
    editing: Option<WorkspaceLabelDefinition>,
    operation: Option<LabelOperation>,
    affected: Option<u64>,
    name: TextEdit,
    color: Option<WorkspaceLabelColor>,
    error: Option<String>,
}

pub(crate) fn catalog(state: &mut State, event: CatalogEvent) {
    match event {
        CatalogEvent::Snapshot(labels) => replace_catalog(state, labels),
        CatalogEvent::Managed {
            name,
            operation,
            result,
        } => {
            let manager = &mut state.labels.manager;
            if manager
                .editing
                .as_ref()
                .is_none_or(|label| label.name != name)
                || manager.operation.as_ref() != Some(&operation)
            {
                return;
            }
            manager.operation = None;
            match result {
                Ok(count) if operation == LabelOperation::Inspect => {
                    manager.affected = Some(count);
                }
                Ok(_) => {
                    manager.editing = None;
                    manager.affected = None;
                }
                Err(error) => {
                    manager.error = Some(if error.trim().is_empty() {
                        tr(state.settings.lang(), "ラベルを更新できません").into()
                    } else {
                        error
                    })
                }
            }
        }
    }
}

fn replace_catalog(state: &mut State, labels: Vec<WorkspaceLabelDefinition>) {
    state.labels.catalog = labels
        .into_iter()
        .map(|label| (workspace_label_key(&label.name), label))
        .collect();
}

/// Preserve the colors of rows still shown while offline. The next connection
/// supplies its own server-specific catalog, or resets it for an unsupported host.
pub(crate) fn disconnect(state: &mut State) {
    state.labels.pending.clear();
    let manager = &mut state.labels.manager;
    manager.operation = None;
    manager.affected = None;
}

/// The connected host changed: discard the manager's draft so it cannot be saved against
/// another daemon's label of the same name.
pub(crate) fn host_changed(state: &mut State) {
    state.labels.manager = Manager::default();
}

/// Resets only the row-menu picker. The manager modal owns its own lifecycle.
pub(crate) fn close(state: &mut State) {
    state.labels.picker = Picker::default();
}

fn open(state: &mut State, creating: bool) {
    state.labels.picker = Picker {
        open: true,
        creating,
        ..Picker::default()
    };
}

pub(crate) fn scene(state: &mut State, id: &str, create: bool) {
    let label = WorkspaceLabelDefinition {
        name: "test".into(),
        color: WorkspaceLabelColor::Violet,
    };
    if let Some(workspace) = state.workspaces.iter_mut().find(|ws| ws.id == id) {
        workspace.labels = vec![label.name.clone()];
    }
    replace_catalog(state, vec![label]);
    if create {
        open(state, true);
    }
}

fn online(state: &State) -> bool {
    state.row_actions.labels && state.is_connected()
}

fn assign(state: &mut State, label: WorkspaceLabelDefinition, assigned: bool, creating: bool) {
    let Some(menu) = &state.row_menu else { return };
    let id = menu.workspace_id.clone();
    assign_workspace(state, id, label, assigned, creating);
}

pub(crate) fn choices<'a>(
    state: &'a State,
    workspace: &'a Workspace,
) -> impl Iterator<Item = (&'a str, &'a WorkspaceLabelDefinition, bool)> {
    state.labels.catalog.iter().map(move |(key, label)| {
        let checked = workspace
            .labels
            .iter()
            .any(|name| workspace_label_key(name) == *key);
        (key.as_str(), label, checked)
    })
}

pub(crate) fn assign_workspace(
    state: &mut State,
    id: String,
    label: WorkspaceLabelDefinition,
    assigned: bool,
    creating: bool,
) {
    let key = workspace_label_key(&label.name);
    if key.is_empty() || !online(state) || !state.labels.pending.insert((id.clone(), key.clone())) {
        return;
    }
    state.labels.picker.error = None;
    if creating {
        state.labels.picker.submitted = Some(key.clone());
    }
    if state.live_mode {
        if !send_workspace_action(
            state,
            WorkspaceAction::Label {
                workspace_id: id.clone(),
                label,
                assigned,
            },
        ) {
            let offline = tr(state.settings.lang(), "このホストはオフラインです。");
            finish(state, &id, &key, Err(offline.into()));
        }
    } else {
        // In scenes the two subscriptions are local, preserving an existing definition.
        if let Some(ws) = state.workspaces.iter_mut().find(|ws| ws.id == id) {
            if !assigned {
                ws.labels.retain(|name| workspace_label_key(name) != key);
            } else if !ws
                .labels
                .iter()
                .any(|name| workspace_label_key(name) == key)
            {
                let canonical = state.labels.catalog.entry(key.clone()).or_insert(label);
                ws.labels.push(canonical.name.clone());
            }
        }
        finish(state, &id, &key, Ok(Vec::new()));
    }
}

fn submit(state: &mut State, _: &mut Tx) {
    let picker = &state.labels.picker;
    if !picker.creating || picker.submitted.is_some() {
        return;
    }
    let label = WorkspaceLabelDefinition {
        name: normalize_workspace_label_name(&picker.name.text),
        color: picker.color.unwrap_or(WorkspaceLabelColor::Violet),
    };
    assign(state, label, true, true);
}

fn update(
    original: &WorkspaceLabelDefinition,
    name_text: &str,
    color: Option<WorkspaceLabelColor>,
) -> Option<LabelOperation> {
    let name = normalize_workspace_label_name(name_text);
    let color = color.filter(|&color| color != original.color);
    let changed = name != original.name;
    (!name.is_empty() && (changed || color.is_some())).then_some(LabelOperation::Update {
        new_name: changed.then_some(name),
        color,
    })
}

fn manager_save(state: &mut State) {
    let manager = &state.labels.manager;
    let Some(original) = &manager.editing else {
        return;
    };
    if let Some(operation) = update(original, &manager.name.text, manager.color) {
        manage(state, operation);
    }
}

fn manage(state: &mut State, operation: LabelOperation) {
    let manager = &state.labels.manager;
    let Some(original) = &manager.editing else {
        return;
    };
    if !online(state)
        || manager.operation.is_some()
        || (operation == LabelOperation::Delete) != manager.affected.is_some()
    {
        return;
    }
    let action = WorkspaceAction::ManageLabel {
        name: original.name.clone(),
        operation: operation.clone(),
    };
    let manager = &mut state.labels.manager;
    manager.operation = Some(operation);
    manager.affected = None;
    manager.error = None;
    if !send_workspace_action(state, action) {
        let error = tr(state.settings.lang(), "デーモンブリッジを利用できません").into();
        let manager = &mut state.labels.manager;
        manager.operation = None;
        manager.error = Some(error);
    }
}

/// Live assignments arrive on workspace_update. Avoid overwriting newer directory
/// data with a delayed reply to an earlier toggle on the same workspace.
pub(crate) fn finish(state: &mut State, id: &str, name: &str, result: Result<Vec<String>, String>) {
    let key = workspace_label_key(name);
    if !state.labels.pending.remove(&(id.to_owned(), key.clone())) {
        return;
    }
    if state
        .row_menu
        .as_ref()
        .is_none_or(|menu| menu.workspace_id != id)
        || !state.labels.picker.open
    {
        if let Err(message) = result {
            sidebar_archive::toast(state, message);
        }
        return;
    }
    let picker = &mut state.labels.picker;
    let created = picker.submitted.as_ref() == Some(&key);
    if created {
        picker.submitted = None;
    }
    match result {
        Ok(_) if created => open(state, false),
        Ok(_) => {}
        Err(message) => {
            picker.error = Some(if message.trim().is_empty() {
                tr(state.settings.lang(), "ラベルを更新できません").into()
            } else {
                message
            });
        }
    }
}

/// Foreground pair from identity-colors.ts, in protocol order.
fn swatch(color: WorkspaceLabelColor, dark: bool) -> (&'static str, &'static str, Color) {
    use WorkspaceLabelColor::*;
    let (slug, label, light, night) = match color {
        Violet => ("violet", "紫", "#6d49b5", "#a392d5"),
        Sky => ("sky", "空色", "#3d6985", "#6aa6ce"),
        Emerald => ("emerald", "エメラルド", "#3e6e5d", "#6cae96"),
        Orange => ("orange", "オレンジ", "#845838", "#cc8f64"),
        Pink => ("pink", "ピンク", "#974168", "#d87da3"),
        Indigo => ("indigo", "藍", "#5251c2", "#9299d5"),
        Teal => ("teal", "青緑", "#3e6d6c", "#6cacab"),
        Red => ("red", "赤", "#9c4243", "#d88381"),
        Amber => ("amber", "琥珀", "#716239", "#b29d64"),
        Blue => ("blue", "青", "#39649e", "#7ba1d5"),
    };
    (
        slug,
        label,
        hex(if dark { night } else { light }).expect("identity color"),
    )
}

pub(crate) fn chips(state: &State, workspace: &Workspace, t: &Theme) -> Vec<El> {
    workspace
        .labels
        .iter()
        .filter_map(|name| state.labels.catalog.get(&workspace_label_key(name)))
        .map(|label| {
            let (_, _, ink) = swatch(label.color, t.dark);
            let tint = ink.alpha(if t.dark {
                0x29 as f32 / 255.0
            } else {
                0x1f as f32 / 255.0
            });
            row()
                .key(format!(
                    "workspace-label-chip-{}-{}",
                    workspace.id, label.name
                ))
                .h(16.0_f32.max(type_scale::sm().line_height))
                .px(6.0)
                .radius(8.0)
                .shrink()
                .min_w(0.0)
                .fill(tint)
                .child(
                    text(label.name.clone())
                        .font(type_scale::sm())
                        .color(ink)
                        .min_w(0.0)
                        .shrink()
                        .truncate(),
                )
        })
        .collect()
}

pub(crate) fn menu(state: &State, workspace: &Workspace, t: &Theme, kit: &Kit) -> MenuItem {
    let lang = state.settings.lang();
    let picker = &state.labels.picker;
    let mut entries = Vec::new();
    if picker.open
        && state
            .row_menu
            .as_ref()
            .is_some_and(|m| m.workspace_id == workspace.id)
    {
        for (key, label) in &state.labels.catalog {
            let checked = workspace
                .labels
                .iter()
                .any(|name| workspace_label_key(name) == *key);
            let pending = state
                .labels
                .pending
                .contains(&(workspace.id.clone(), key.clone()));
            let lead = if pending {
                Loader::new()
                    .size(16.0)
                    .color(t.foreground_muted)
                    .build(kit)
            } else {
                let (_, _, ink) = swatch(label.color, t.dark);
                el().size(14.0, 14.0)
                    .center()
                    .child(el().size(10.0, 10.0).radius(5.0).fill(ink))
            };
            let label = label.clone();
            entries.push(MenuEntry::item(
                MenuItem::new(label.name.clone())
                    .key(format!("workspace-label-picker-row-{}", label.name))
                    .lead(lead)
                    .checked(checked)
                    .disabled(!online(state) || pending)
                    .on_select(move |state: &mut State| {
                        if state.labels.picker.creating {
                            open(state, false);
                        }
                        assign(state, label.clone(), !checked, false);
                    }),
            ));
        }
        if !entries.is_empty() {
            entries.push(MenuEntry::Separator);
        }
        // No on_submenu hover toggle on the create row: this page takes keyboard
        // focus, so only an explicit press should open it.
        let form = if picker.creating {
            form_page(state, t, kit)
        } else {
            Vec::new()
        };
        entries.push(MenuEntry::item(
            MenuItem::new(tr(lang, "ラベルを作成"))
                .key(CREATE)
                .icon(&icons::PLUS)
                .disabled(!online(state))
                .submenu(form, picker.creating)
                .submenu_min_width(336.0)
                .on_select_tx(|state: &mut State, tx| {
                    open(state, true);
                    tx.focus_when_shown(INPUT, false);
                }),
        ));
        if !state.is_connected() {
            entries.push(MenuEntry::Label(
                tr(lang, "このホストはオフラインです。").into(),
            ));
        } else if !state.row_actions.labels {
            entries.push(MenuEntry::Label(
                tr(lang, "ラベルを使用するにはホストを更新してください。").into(),
            ));
        } else if !picker.creating
            && let Some(error) = &picker.error
        {
            entries.push(error_hint(error, t));
        }
    }
    MenuItem::new(tr(lang, "ラベル"))
        .key(format!("workspace-menu-labels-{}", workspace.id))
        .icon(&icons::TAG)
        .submenu(entries, picker.open)
        .submenu_min_width(180.0)
        .on_select(|state: &mut State| open(state, false))
        .on_submenu(|state: &mut State, visible| {
            if state.labels.picker.creating {
                return;
            }
            if visible {
                open(state, false);
            } else {
                close(state);
            }
        })
}

/// The sidebar display menu's Labels page (upstream `LabelFilterPage`): every label as a filter
/// toggle, the unlabelled workspaces, then the manager.
pub(crate) fn labels_page(state: &State, t: &Theme) -> Vec<MenuEntry> {
    let lang = state.settings.lang();
    let selected = &state.sidebar_layout.label_filters;
    let option = |key: String, name: String, id: &str, mark: El| {
        let checked = selected.contains(&key);
        MenuEntry::item(
            MenuItem::new(name)
                .key(format!("sidebar-label-filter-{id}"))
                .lead(el().size(14.0, 14.0).center().child(mark))
                .checked(checked)
                .on_select(move |state: &mut State| state.toggle_sidebar_label_filter(&key)),
        )
    };
    let mut entries: Vec<_> = state
        .labels
        .catalog
        .iter()
        .map(|(key, label)| {
            let (_, _, ink) = swatch(label.color, t.dark);
            let mark = el().size(10.0, 10.0).radius(5.0).fill(ink);
            option(key.clone(), label.name.clone(), key, mark)
        })
        .collect();
    entries.push(option(
        String::new(),
        tr(lang, "ラベルなし").to_owned(),
        "unlabelled",
        icon(&icons::CIRCLE, 11.0).color(t.foreground_muted),
    ));
    if !selected.is_empty() {
        entries.push(MenuEntry::Separator);
        entries.push(MenuEntry::item(
            MenuItem::new(tr(lang, "フィルターをクリア"))
                .key("sidebar-label-filter-clear")
                .on_select(|state: &mut State| state.set_sidebar_label_filters(Vec::new())),
        ));
    }
    entries.push(MenuEntry::Separator);
    entries.push(MenuEntry::item(
        MenuItem::new(tr(lang, "ラベルを管理…"))
            .key("sidebar-label-manage")
            .on_select(|state: &mut State| {
                set_open_menu(state, None);
                open_manager(state);
            }),
    ));
    entries
}

fn open_manager(state: &mut State) {
    state.labels.manager = Manager {
        open: true,
        ..Manager::default()
    };
}

fn close_manager(state: &mut State) {
    state.labels.manager = Manager::default();
}

fn manager_edit(state: &mut State, label: WorkspaceLabelDefinition) {
    let manager = &mut state.labels.manager;
    if manager.operation.is_some() {
        return;
    }
    manager.name = TextEdit::new(&label.name);
    manager.color = Some(label.color);
    manager.editing = Some(label);
    manager.error = None;
    manager.affected = None;
}

fn manager_back(state: &mut State) {
    let manager = &mut state.labels.manager;
    if manager.operation.is_some() || manager.affected.take().is_some() {
        return;
    }
    manager.error = None;
    manager.editing = None;
    manager.name = TextEdit::default();
    manager.color = None;
}

/// The manager modal, mounted at the root layer so no sidebar menu owns its lifetime.
pub(crate) fn manager_overlay(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    let manager = &state.labels.manager;
    if !manager.open {
        return;
    }
    let lang = state.settings.lang();
    let enabled = online(state) && manager.operation.is_none();
    let busy = manager.operation.is_some();
    let editing = manager.editing.as_ref();
    let confirming = editing.is_some() && manager.affected.is_some();
    let title = match editing {
        Some(original) if confirming => trf(lang, "{0}を削除しますか？", &[&original.name]),
        Some(_) => tr(lang, "ラベルを編集").to_owned(),
        None => tr(lang, "ラベルを管理").to_owned(),
    };
    let mut header = row().w_full().center_y().gap(6.0).px(14.0).py(10.0);
    if editing.is_some() && !confirming {
        header = header.child(
            icon_button(
                "workspace-label-manager-back",
                &icons::ARROW_LEFT,
                tr(lang, "戻る"),
                28.0,
                16.0,
                t.foreground_muted,
                t,
            )
            .disabled(busy)
            .on_press(manager_back),
        );
    }
    header = header
        .child(
            text(title.clone())
                .font(type_scale::lg())
                .color(t.foreground)
                .shrink()
                .truncate(),
        )
        .child(spacer())
        .child(
            icon_button(
                "workspace-label-manager-close",
                &icons::X,
                tr(lang, "閉じる"),
                28.0,
                16.0,
                t.foreground_muted,
                t,
            )
            .disabled(busy)
            .on_press(close_manager),
        );
    let mut body = col()
        .key("workspace-label-manager-body")
        .w_full()
        .child(header);
    let mut footer = None;
    if confirming {
        let count = manager.affected.unwrap_or_default();
        let message = delete_message(lang, count);
        body.push_child(
            el().key("workspace-label-manager-count")
                .role("note")
                .label(message.clone())
                .w_full()
                .px(16.0)
                .py(12.0)
                .child(
                    text(message)
                        .w_full()
                        .wrap()
                        .color(t.foreground)
                        .font(type_scale::base()),
                ),
        );
        if let Some(error) = &manager.error {
            body.push_child(manager_error(error, t));
        }
        let cancel = tr(lang, "キャンセル");
        let delete = tr(lang, "削除する");
        footer = Some(
            row()
                .w_full()
                .gap(8.0)
                .child(action_button(
                    "workspace-label-manager-cancel",
                    cancel,
                    cancel,
                    !busy,
                    t.surface3,
                    t.foreground,
                    |s, _| manager_back(s),
                ))
                .child(spacer())
                .child(action_button(
                    "workspace-label-manager-confirm",
                    delete,
                    delete,
                    enabled,
                    t.destructive,
                    Color::WHITE,
                    |s, _| manage(s, LabelOperation::Delete),
                )),
        );
    } else if let Some(original) = editing {
        let field_label = tr(lang, "名前");
        let dirty = update(original, &manager.name.text, manager.color).is_some();
        let name_input = TextInput::new(&manager.name)
            .label(field_label)
            .placeholder(field_label)
            .width(None)
            .read_only(!enabled)
            .on_edit(|state: &mut State| &mut state.labels.manager.name)
            .on_submit(|state: &mut State, _| manager_save(state))
            .build(kit)
            .key("workspace-label-manager-name");
        let mut form = col()
            .key("workspace-label-manager-edit")
            .w_full()
            .px(16.0)
            .py(12.0)
            .gap(12.0)
            .child(
                col()
                    .gap(6.0)
                    .child(
                        text(field_label)
                            .font(type_scale::sm())
                            .color(t.foreground_muted),
                    )
                    .child(name_input),
            )
            .child(
                col()
                    .gap(6.0)
                    .child(
                        text(tr(lang, "色"))
                            .font(type_scale::sm())
                            .color(t.foreground_muted),
                    )
                    .child(manager_swatches(state, t)),
            );
        if let Some(error) = &manager.error {
            form = form.child(manager_error(error, t));
        }
        body.push_child(form);
        let delete = tr(lang, "削除する");
        let save = tr(lang, "保存");
        footer = Some(
            row()
                .w_full()
                .gap(8.0)
                .child(action_button(
                    "workspace-label-manager-delete",
                    delete,
                    delete,
                    enabled,
                    t.destructive,
                    Color::WHITE,
                    |s, _| manage(s, LabelOperation::Inspect),
                ))
                .child(spacer())
                .child(action_button(
                    "workspace-label-manager-save",
                    save,
                    save,
                    enabled && dirty,
                    t.surface3,
                    t.foreground,
                    |s, _| manager_save(s),
                )),
        );
    } else {
        let search = tr(lang, "ラベルを検索");
        body.push_child(
            row()
                .w_full()
                .px(8.0)
                .py(4.0)
                .border_sides([0.0, 0.0, 1.0, 0.0], t.border)
                .child(
                    TextInput::new(&manager.search)
                        .label(search)
                        .placeholder(search)
                        .leading_icon(&icons::SEARCH)
                        .plain()
                        .width(None)
                        .read_only(busy)
                        .on_edit(|state: &mut State| &mut state.labels.manager.search)
                        .build(kit)
                        .key("workspace-label-manager-search"),
                ),
        );
        let query = manager.search.text.trim().to_lowercase();
        let mut list = col()
            .key("workspace-label-manager-list")
            .role("list")
            .label(tr(lang, "ラベルを管理"))
            .w_full()
            .gap(2.0);
        let mut shown = 0;
        for label in state.labels.catalog.values() {
            if !query.is_empty() && !label.name.to_lowercase().contains(&query) {
                continue;
            }
            shown += 1;
            list.push_child(manager_row(label, enabled, t));
        }
        if shown == 0 {
            list.push_child(
                text(tr(lang, "このホストにラベルはありません。"))
                    .role("status")
                    .w_full()
                    .wrap()
                    .px(10.0)
                    .py(10.0)
                    .font(type_scale::base())
                    .color(t.foreground_muted),
            );
        }
        body.push_child(
            col()
                .key("workspace-label-manager-scroll")
                .w_full()
                .max_h(320.0)
                .padding(6.0)
                .scroll(ScrollSpec::default())
                .child(list)
                .with_scroll_bar(t),
        );
        if !state.is_connected() {
            body.push_child(manager_hint(tr(lang, "このホストはオフラインです。"), t));
        } else if !state.row_actions.labels {
            body.push_child(manager_hint(
                tr(lang, "ラベルを使用するにはホストを更新してください。"),
                t,
            ));
        }
        if let Some(error) = &manager.error {
            body.push_child(manager_error(error, t));
        }
    }
    let mut dialog = Dialog::new("workspace-label-manager", title)
        .open(true)
        .header(false)
        .width(480.0)
        .fit()
        .click_outside(!busy)
        .close_disabled(busy)
        .child(body)
        .on_close(close_manager);
    if let Some(footer) = footer {
        dialog = dialog.footer(footer);
    }
    dialog.build(kit, layer);
}

fn delete_message(lang: Lang, count: u64) -> String {
    if count == 1 {
        tr(
            lang,
            "このホストの1個のワークスペースからラベルを削除します。",
        )
        .to_owned()
    } else {
        trf(
            lang,
            "このホストの{0}個のワークスペースからラベルを削除します。",
            &[&count.to_string()],
        )
    }
}

fn manager_row(label: &WorkspaceLabelDefinition, enabled: bool, t: &Theme) -> El {
    let (_, _, ink) = swatch(label.color, t.dark);
    let label = label.clone();
    let row_el = row()
        .key(format!("workspace-label-manager-edit-{}", label.name))
        .role("button")
        .label(label.name.clone())
        .disabled(!enabled)
        .focusable(enabled)
        .w_full()
        .min_h(32.0)
        .gap(8.0)
        .px(10.0)
        .center_y()
        .radius(6.0)
        .child(el().size(10.0, 10.0).radius(5.0).fill(ink))
        .child(
            text(label.name.clone())
                .font(type_scale::base())
                .color(t.foreground)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
        .child(icon(&icons::PENCIL, 14.0).color(t.foreground_muted));
    if enabled {
        row_el
            .hover_fill(t.interaction_highlight)
            .on_press_tx(move |state: &mut State, tx| {
                manager_edit(state, label.clone());
                tx.focus_when_shown("workspace-label-manager-name", false);
            })
    } else {
        row_el
    }
}

fn manager_swatches(state: &State, t: &Theme) -> El {
    let manager = &state.labels.manager;
    let lang = state.settings.lang();
    let enabled = online(state) && manager.operation.is_none();
    let mut colors = row()
        .key("workspace-label-manager-colors")
        .gap(12.0)
        .py(8.0)
        .center();
    for color in WORKSPACE_LABEL_COLORS {
        let (slug, name, ink) = swatch(color, t.dark);
        let selected = manager.color.unwrap_or(WorkspaceLabelColor::Violet) == color;
        let dot = el()
            .key(format!("workspace-label-swatch-{slug}"))
            .role("radio")
            .label(tr(lang, name))
            .checked(selected)
            .focusable(enabled)
            .size(20.0, 20.0)
            .radius(10.0)
            .fill(ink)
            .disabled(!enabled)
            .on_press(move |state: &mut State| {
                state.labels.manager.color = Some(color);
            });
        colors.push_child(if selected {
            dot.border(2.0, t.foreground)
        } else {
            dot
        });
    }
    colors
}

fn manager_error(message: &str, t: &Theme) -> El {
    el().key("workspace-label-manager-error")
        .role("alert")
        .label(message.to_owned())
        .w_full()
        .px(16.0)
        .py(10.0)
        .child(
            text(message.to_owned())
                .w_full()
                .wrap()
                .font(type_scale::sm())
                .color(t.status_danger),
        )
}

fn manager_hint(message: &str, t: &Theme) -> El {
    text(message.to_owned())
        .role("status")
        .w_full()
        .wrap()
        .px(16.0)
        .py(10.0)
        .font(type_scale::sm())
        .color(t.foreground_muted)
}

fn error_hint(message: &str, t: &Theme) -> MenuEntry {
    MenuEntry::Custom(
        el().key("workspace-label-picker-error")
            .role("alert")
            .label(message.to_owned())
            .padding(8.0)
            .child(
                text(message.to_owned())
                    .font(type_scale::sm())
                    .color(t.status_danger)
                    .max_w(304.0)
                    .wrap(),
            ),
    )
}

fn back(state: &mut State, event: &KeyEvent, tx: &mut Tx) -> bool {
    if event.key != Key::Escape {
        return false;
    }
    open(state, false);
    tx.focus(CREATE, true);
    true
}

fn form_page(state: &State, t: &Theme, kit: &Kit) -> Vec<MenuEntry> {
    let lang = state.settings.lang();
    let picker = &state.labels.picker;
    let pending = picker.submitted.is_some();
    let disabled = pending || !online(state);
    let field = TextInput::new(&picker.name)
        .placeholder(tr(lang, "ラベル名"))
        .width(None)
        .height(28.0)
        .autofocus()
        .disabled(disabled)
        .on_edit(|state: &mut State| &mut state.labels.picker.name)
        .on_key(back)
        .on_submit(submit)
        .build(kit)
        .key(INPUT);
    let mut colors = row()
        .key("workspace-label-picker-create-colors")
        .gap(12.0)
        .py(8.0)
        .center();
    for color in WORKSPACE_LABEL_COLORS {
        let (slug, name, ink) = swatch(color, t.dark);
        let selected = picker.color.unwrap_or(WorkspaceLabelColor::Violet) == color;
        let dot = el()
            .key(format!("workspace-label-swatch-{slug}"))
            .role("radio")
            .label(tr(lang, name))
            .checked(selected)
            .focusable(!disabled)
            .size(20.0, 20.0)
            .radius(10.0)
            .fill(ink)
            .disabled(disabled)
            .on_key(back)
            .on_press(move |state: &mut State| state.labels.picker.color = Some(color));
        colors.push_child(if selected {
            dot.border(2.0, t.foreground)
        } else {
            dot
        });
    }
    let key = workspace_label_key(&picker.name.text);
    let can_submit = !disabled
        && !key.is_empty()
        && state.row_menu.as_ref().is_some_and(|menu| {
            !state
                .labels
                .pending
                .contains(&(menu.workspace_id.clone(), key))
        });
    let label = if pending {
        tr(lang, "作成中…")
    } else {
        tr(lang, "作成")
    };
    // Selecting a regular menu item closes ancestor submenus before the
    // callback. Both Return and a click must preserve the draft through errors.
    let button = row()
        .key(SUBMIT)
        .role("menuitem")
        .label(label)
        .disabled(!can_submit)
        .focusable(can_submit)
        .h(28.0_f32.max(type_scale::base().line_height))
        .px(10.0)
        .gap(8.0)
        .center_y()
        .radius(4.0)
        .hover_fill(t.interaction_highlight)
        .children(pending.then(|| {
            Loader::new()
                .size(16.0)
                .color(t.foreground_muted)
                .build(kit)
        }))
        .child(text(label).font(type_scale::base()).color(if can_submit {
            t.foreground
        } else {
            t.foreground_muted
        }))
        .on_key(back)
        .on_press_tx(submit);
    let mut entries = vec![
        MenuEntry::Custom(field),
        MenuEntry::Custom(colors),
        MenuEntry::Separator,
        MenuEntry::Custom(button),
    ];
    if let Some(error) = &picker.error {
        entries.push(error_hint(error, t));
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::BridgeCommand;
    use rune::{Env, Runtime};

    const ID: &str = "ws-paseo";

    fn picker() -> Runtime<State> {
        let mut state = State::default();
        scene(&mut state, ID, false);
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.click("workspace-ws-paseo-menu-button");
        rt.click("workspace-menu-labels-ws-paseo");
        rt
    }

    fn key(rt: &mut Runtime<State>, key: Key) {
        rt.key(KeyEvent::from(key));
        rt.frame(1.0 / 60.0);
    }

    #[test]
    fn checked_rows_stay_open_and_create_focuses_the_field() {
        let mut rt = picker();
        let chip = "workspace-label-chip-ws-paseo-test";
        assert!(rt.find(chip).is_some());
        rt.click("workspace-label-picker-row-test");
        assert!(rt.find(chip).is_none());
        rt.click("workspace-label-picker-row-test");
        assert!(rt.find(chip).is_some());
        rt.click(CREATE);
        assert!(rt.state.labels.picker.name.focused);
        key(&mut rt, Key::Enter);
        assert!(rt.find(INPUT).is_some());
        for color in WORKSPACE_LABEL_COLORS {
            let (slug, _, _) = swatch(color, true);
            assert!(rt.find(&format!("workspace-label-swatch-{slug}")).is_some());
        }
        key(&mut rt, Key::Text("  Urgent   fix ".into()));
        key(&mut rt, Key::Enter);
        assert!(rt.find(INPUT).is_none());
        assert!(rt.find("workspace-label-picker-row-Urgent fix").is_some());
        assert_eq!(
            rt.state.labels.catalog["urgent fix"].color,
            WorkspaceLabelColor::Violet
        );
        rt.click(CREATE);
        key(&mut rt, Key::Text("QA".into()));
        rt.click("workspace-label-swatch-teal");
        rt.click(SUBMIT);
        assert_eq!(
            rt.state.labels.catalog["qa"].color,
            WorkspaceLabelColor::Teal
        );
        assert_eq!(
            rt.state.selected_workspace().unwrap().labels,
            ["test", "Urgent fix", "QA"]
        );
        rt.click(CREATE);
        key(&mut rt, Key::Escape);
        assert!(rt.find(INPUT).is_none());
        assert!(rt.find(CREATE).is_some());
    }

    #[test]
    fn context_picker_targets_the_clicked_workspace() {
        let mut state = State::default();
        scene(&mut state, ID, false);
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let (x, y) = rt.find("workspace-ws-plugins").unwrap();
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(1.0 / 60.0);
        rt.click("workspace-menu-labels-ws-plugins");
        rt.click("workspace-label-picker-row-test");
        assert!(rt.find("workspace-label-chip-ws-plugins-test").is_some());
        assert!(rt.find("workspace-label-chip-ws-paseo-test").is_some());
        assert_eq!(rt.state.selected_workspace, ID);
    }

    #[test]
    fn pending_names_are_scoped_and_failures_preserve_the_draft() {
        let mut rt = picker();
        let (tx, rx) = std::sync::mpsc::channel();
        rt.state.live_mode = true;
        rt.state.bridge_commands = Some(tx);
        let label = rt.state.labels.catalog["test"].clone();
        assign(&mut rt.state, label.clone(), false, false);
        assign(&mut rt.state, label.clone(), false, false);
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::WorkspaceAction(WorkspaceAction::Label {
                workspace_id: ID.into(),
                label: label.clone(),
                assigned: false,
            })
        );
        assert!(rx.try_recv().is_err());
        finish(&mut rt.state, ID, "TEST", Ok(vec![]));
        assert!(rt.state.labels.pending.is_empty());
        rt.click(CREATE);
        key(&mut rt, Key::Text("Follow   up".into()));
        key(&mut rt, Key::Enter);
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::WorkspaceAction(WorkspaceAction::Label {
                workspace_id: ID.into(),
                label: WorkspaceLabelDefinition {
                    name: "Follow up".into(),
                    color: WorkspaceLabelColor::Violet
                },
                assigned: true,
            })
        );
        finish(&mut rt.state, ID, "Follow up", Err("failed".into()));
        assert_eq!(rt.state.labels.picker.name.text, "Follow   up");
        assert_eq!(rt.state.labels.picker.error.as_deref(), Some("failed"));
        rt.state.row_actions.labels = false;
        assign(&mut rt.state, label, false, false);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn manager_draft_is_discarded_when_the_host_changes() {
        let mut state = State::default();
        crate::state::apply_server_info(
            &mut state,
            crate::state::ServerInfoView {
                server_id: "old".into(),
                ..Default::default()
            },
            crate::state::ServerInfoRole::Manager,
        );
        scene(&mut state, ID, false);
        open_manager(&mut state);
        let label = state.labels.catalog["test"].clone();
        manager_edit(&mut state, label);
        state.labels.manager.name = TextEdit::new("renamed");
        crate::state::apply_server_info(
            &mut state,
            crate::state::ServerInfoView {
                server_id: "new".into(),
                ..Default::default()
            },
            crate::state::ServerInfoRole::Manager,
        );
        let (tx, rx) = std::sync::mpsc::channel();
        state.live_mode = true;
        state.bridge_commands = Some(tx);
        state.connection = crate::state::ConnectionStatus::Connected {
            endpoint: "test".into(),
        };
        state.row_actions.labels = true;
        manager_save(&mut state);
        assert!(state.labels.manager.editing.is_none());
        assert!(rx.try_iter().all(|command| !matches!(
            command,
            BridgeCommand::WorkspaceAction(WorkspaceAction::ManageLabel { .. })
        )));
    }

    #[test]
    fn manager_modal_searches_and_back_returns_to_list() {
        let mut state = State::default();
        scene(&mut state, ID, false);
        let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.click("sidebar-display");
        rt.click("sidebar-display-labels");
        rt.click("sidebar-label-manage");
        assert!(rt.find("workspace-label-manager-search").is_some());
        rt.click("workspace-label-manager-search");
        key(&mut rt, Key::Text("nomatch".into()));
        assert!(rt.find("workspace-label-manager-edit-test").is_none());
        let empty = tr(rt.state.settings.lang(), "このホストにラベルはありません。");
        assert!(
            rt.accessibility_tree()
                .nodes
                .iter()
                .any(|(_, node)| node.label() == Some(empty))
        );
        rt.state.labels.manager.search = TextEdit::new("");
        rt.frame(1.0 / 60.0);
        rt.click("workspace-label-manager-edit-test");
        assert_eq!(
            rt.state
                .labels
                .manager
                .editing
                .as_ref()
                .map(|label| label.name.as_str()),
            Some("test")
        );
        rt.state.labels.manager.name = TextEdit::new("   ");
        rt.frame(1.0 / 60.0);
        assert!(
            rt.accessibility_tree()
                .nodes
                .iter()
                .any(
                    |(_, node)| node.author_id() == Some("workspace-label-manager-save")
                        && node.is_disabled()
                )
        );
        rt.click("workspace-label-manager-back");
        assert!(rt.state.labels.manager.editing.is_none());
        assert!(rt.find("workspace-label-manager-search").is_some());
        rt.state.labels.manager.search = TextEdit::new("retained");
        rt.click("workspace-label-manager-close");
        assert!(!rt.state.labels.manager.open);
        assert!(rt.state.labels.manager.search.text.is_empty());
    }

    #[test]
    fn descriptor_names_join_canonical_catalog_by_key_in_either_order() {
        let mut state = State::default();
        state.workspaces[0].labels = vec![" unknown ".into(), "ReView  Me".into()];
        let count =
            |state: &State| chips(state, &state.workspaces[0], crate::theme::theme(true)).len();
        assert_eq!(count(&state), 0);
        let label = |name: &str| WorkspaceLabelDefinition {
            name: name.into(),
            color: WorkspaceLabelColor::Red,
        };
        replace_catalog(
            &mut state,
            vec![label("Review Me"), label("z"), label("alpha")],
        );
        assert_eq!(
            state
                .labels
                .catalog
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["alpha", "review me", "z"]
        );
        assert_eq!(count(&state), 1);
        state.workspaces[0].labels.push("ALPHA".into());
        assert_eq!(count(&state), 2);
        replace_catalog(&mut state, vec![]);
        assert_eq!(count(&state), 0);
    }
}
