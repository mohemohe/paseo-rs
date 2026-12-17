//! Shared label picker for the sidebar context menu and the ⋮ dropdown.
//! Workspace descriptors and the catalog are independent subscriptions. Resolve
//! names when drawing so either stream can arrive first, including on reconnect.

use std::collections::{BTreeMap, BTreeSet};

use paseo_protocol::{
    WORKSPACE_LABEL_COLORS, WorkspaceLabelColor, WorkspaceLabelDefinition,
    normalize_workspace_label_name, workspace_label_key,
};
use rune::{Color, El, Key, KeyEvent, TextEdit, Tx, color::hex, el, row, text};
use rune_kit::{Kit, Loader, MenuEntry, MenuItem, TextInput};

use crate::bridge::{CatalogEvent, LabelOperation, WorkspaceAction};
use crate::i18n::{tr, trf};
use crate::sidebar_actions::send_workspace_action;
use crate::state::{State, Workspace};
use crate::theme::{Theme, type_scale};
use crate::view::action_button;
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
}

#[derive(Default)]
struct Picker {
    open: bool,
    creating: bool,
    managing: bool,
    search: TextEdit,
    editing: Option<WorkspaceLabelDefinition>,
    operation: Option<LabelOperation>,
    affected: Option<u64>,
    name: TextEdit,
    color: Option<WorkspaceLabelColor>,
    submitted: Option<String>,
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
            let picker = &mut state.labels.picker;
            if picker
                .editing
                .as_ref()
                .is_none_or(|label| label.name != name)
                || picker.operation.as_ref() != Some(&operation)
            {
                return;
            }
            picker.operation = None;
            match result {
                Ok(count) if operation == LabelOperation::Inspect => picker.affected = Some(count),
                Ok(_) => picker.editing = None,
                Err(error) => {
                    picker.error = Some(if error.trim().is_empty() {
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
}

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
    if picker.managing {
        if let Some(operation) = update(picker) {
            manage(state, operation);
        }
        return;
    }
    if !picker.creating || picker.submitted.is_some() {
        return;
    }
    let label = WorkspaceLabelDefinition {
        name: normalize_workspace_label_name(&picker.name.text),
        color: picker.color.unwrap_or(WorkspaceLabelColor::Violet),
    };
    assign(state, label, true, true);
}

fn update(picker: &Picker) -> Option<LabelOperation> {
    let original = picker.editing.as_ref()?;
    let name = normalize_workspace_label_name(&picker.name.text);
    let color = picker.color.filter(|&color| color != original.color);
    let changed = name != original.name;
    (!name.is_empty() && (changed || color.is_some())).then_some(LabelOperation::Update {
        new_name: changed.then_some(name),
        color,
    })
}

fn manage(state: &mut State, operation: LabelOperation) {
    let picker = &state.labels.picker;
    let Some(original) = &picker.editing else {
        return;
    };
    if !online(state)
        || picker.operation.is_some()
        || (operation == LabelOperation::Delete) != picker.affected.is_some()
    {
        return;
    }
    let action = WorkspaceAction::ManageLabel {
        name: original.name.clone(),
        operation: operation.clone(),
    };
    let picker = &mut state.labels.picker;
    picker.operation = Some(operation);
    picker.affected = None;
    picker.error = None;
    if !send_workspace_action(state, action) {
        state.labels.picker.operation = None;
        state.labels.picker.error =
            Some(tr(state.settings.lang(), "デーモンブリッジを利用できません").into());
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
                        if state.labels.picker.creating || state.labels.picker.managing {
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
        if picker.managing || !state.labels.catalog.is_empty() {
            let page = if picker.managing {
                manager_page(state, t, kit)
            } else {
                Vec::new()
            };
            entries.push(MenuEntry::Separator);
            entries.push(MenuEntry::item(
                MenuItem::new(tr(lang, "ラベルを管理…"))
                    .key("sidebar-label-manage")
                    .disabled(!online(state))
                    .submenu(page, picker.managing)
                    .submenu_min_width(356.0)
                    .on_select(|s: &mut State| {
                        open(s, false);
                        s.labels.picker.managing = true;
                    }),
            ));
        }
        if !state.is_connected() {
            entries.push(MenuEntry::Label(
                tr(lang, "このホストはオフラインです。").into(),
            ));
        } else if !state.row_actions.labels {
            entries.push(MenuEntry::Label(
                tr(lang, "ラベルを使用するにはホストを更新してください。").into(),
            ));
        } else if !picker.creating
            && !picker.managing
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
            if state.labels.picker.creating || state.labels.picker.managing {
                return;
            }
            if visible {
                open(state, false);
            } else {
                close(state);
            }
        })
}

fn manager_back(state: &mut State) {
    let picker = &mut state.labels.picker;
    if picker.operation.is_some() || picker.affected.take().is_some() {
        return;
    }
    picker.error = None;
    if picker.editing.take().is_none() {
        open(state, false);
    }
}

fn manager_page(state: &State, t: &Theme, kit: &Kit) -> Vec<MenuEntry> {
    let lang = state.settings.lang();
    let picker = &state.labels.picker;
    let mut entries = Vec::new();
    if let Some(original) = &picker.editing {
        if let Some(count) = picker.affected {
            let title = trf(lang, "{0}を削除しますか？", &[&original.name]);
            let message = if count == 1 {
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
            };
            entries.push(MenuEntry::Label(title));
            entries.push(MenuEntry::Custom(
                el().key("workspace-label-manager-count")
                    .role("note")
                    .label(message.clone())
                    .child(
                        text(message)
                            .max_w(320.0)
                            .wrap()
                            .color(t.foreground)
                            .font(type_scale::base()),
                    ),
            ));
            let cancel = tr(lang, "キャンセル");
            let delete = tr(lang, "削除する");
            entries.push(MenuEntry::Custom(
                row()
                    .gap(8.0)
                    .child(action_button(
                        "workspace-label-manager-cancel",
                        cancel,
                        cancel,
                        true,
                        t.surface3,
                        t.foreground,
                        |s, _| manager_back(s),
                    ))
                    .child(action_button(
                        "workspace-label-manager-confirm",
                        delete,
                        delete,
                        online(state),
                        t.destructive,
                        Color::WHITE,
                        |s, _| manage(s, LabelOperation::Delete),
                    )),
            ));
            return entries;
        }
        entries.push(MenuEntry::Label(tr(lang, "ラベルを編集").into()));
        entries.extend(form_page(state, t, kit));
    } else {
        entries.push(MenuEntry::Label(tr(lang, "ラベルを管理").into()));
        entries.push(MenuEntry::Custom(
            TextInput::new(&picker.search)
                .placeholder(tr(lang, "ラベルを検索"))
                .width(None)
                .height(28.0)
                .on_edit(|s: &mut State| &mut s.labels.picker.search)
                .on_key(back)
                .build(kit)
                .key("workspace-label-manager-search"),
        ));
        let query = workspace_label_key(&picker.search.text);
        for (key, label) in &state.labels.catalog {
            if !key.contains(&query) {
                continue;
            }
            let label = label.clone();
            let (_, _, ink) = swatch(label.color, t.dark);
            entries.push(MenuEntry::Custom(
                row()
                    .key(format!("workspace-label-manager-edit-{}", label.name))
                    .role("button")
                    .label(label.name.clone())
                    .focusable(true)
                    .h(32.0)
                    .gap(8.0)
                    .center_y()
                    .hover_fill(t.interaction_highlight)
                    .child(el().size(10.0, 10.0).radius(5.0).fill(ink))
                    .child(
                        text(label.name.clone())
                            .font(type_scale::base())
                            .color(t.foreground)
                            .truncate(),
                    )
                    .on_press_tx(move |s: &mut State, tx| {
                        let picker = &mut s.labels.picker;
                        picker.name = TextEdit::new(&label.name);
                        picker.color = Some(label.color);
                        picker.editing = Some(label.clone());
                        tx.focus_when_shown("workspace-label-manager-name", false);
                    }),
            ));
        }
        if state.labels.catalog.is_empty() {
            entries.push(MenuEntry::Label(
                tr(lang, "このホストにラベルはありません。").into(),
            ));
        }
    }
    if let Some(error) = &picker.error {
        entries.push(error_hint(error, t));
    }
    let back = tr(lang, "戻る");
    entries.push(MenuEntry::Custom(action_button(
        "workspace-label-manager-back",
        back,
        back,
        picker.operation.is_none(),
        t.surface3,
        t.foreground,
        |s, _| manager_back(s),
    )));
    entries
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
    if state.labels.picker.managing {
        manager_back(state);
        return true;
    }
    open(state, false);
    tx.focus(CREATE, true);
    true
}

fn form_page(state: &State, t: &Theme, kit: &Kit) -> Vec<MenuEntry> {
    let lang = state.settings.lang();
    let picker = &state.labels.picker;
    let pending = picker.submitted.is_some() || picker.operation.is_some();
    let disabled = pending || !online(state);
    let field = TextInput::new(&picker.name)
        .placeholder(tr(
            lang,
            if picker.managing {
                "名前"
            } else {
                "ラベル名"
            },
        ))
        .width(None)
        .height(28.0)
        .autofocus()
        .disabled(disabled)
        .on_edit(|state: &mut State| &mut state.labels.picker.name)
        .on_key(back)
        .on_submit(submit)
        .build(kit)
        .key(if picker.managing {
            "workspace-label-manager-name"
        } else {
            INPUT
        });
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
    if picker.managing {
        let delete = tr(lang, "削除する");
        let save = tr(lang, "保存");
        return vec![
            MenuEntry::Custom(field),
            MenuEntry::Label(tr(lang, "色").into()),
            MenuEntry::Custom(colors),
            MenuEntry::Custom(
                row()
                    .gap(8.0)
                    .child(action_button(
                        "workspace-label-manager-delete",
                        delete,
                        delete,
                        !disabled,
                        t.destructive,
                        Color::WHITE,
                        |s, _| manage(s, LabelOperation::Inspect),
                    ))
                    .child(action_button(
                        "workspace-label-manager-save",
                        save,
                        save,
                        !disabled && update(picker).is_some(),
                        t.surface3,
                        t.foreground,
                        submit,
                    )),
            ),
        ];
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
