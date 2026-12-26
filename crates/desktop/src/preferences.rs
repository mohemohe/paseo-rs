//! Desktop preferences share the upstream AsyncStorage keys and JSON value shapes.
use crate::plugin_themes::{self, PluginThemeSnapshot};
use crate::sidebar_layout::{Collapsed, Grouping, SidebarLayout, Sort, preferred_width};
use crate::theme::Palette;
use serde::Deserialize as _;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

mod shared;

const CHANGES_KEY: &str = "@paseo:changes-preferences";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum DiffLayout {
    #[default]
    Unified,
    Split,
}

#[derive(Default, serde::Deserialize, serde::Serialize)]
struct ChangesPreferences {
    #[serde(default)]
    layout: DiffLayout,
    #[serde(
        default,
        rename = "hideWhitespace",
        skip_serializing_if = "std::ops::Not::not"
    )]
    hide_whitespace: bool,
    #[serde(flatten)]
    other: Map<String, Value>,
}

const SHORTCUTS_KEY: &str = "@paseo:keyboard-shortcut-overrides";
const DRAFTS_KEY: &str = "paseo-drafts";
pub(crate) const REVIEW_DRAFTS_KEY: &str = "@paseo:review-draft-store";
pub const CREATE_AGENT_PREFERENCES_KEY: &str = "@paseo:create-agent-preferences";
pub const APP_SETTINGS_KEY: &str = "@paseo:app-settings";
pub const ONBOARDING_KEY: &str = "@paseo:onboarding";
pub const HOST_LABELS_KEY: &str = "@paseo:host-labels";
pub const HOST_APPEARANCE_KEY: &str = "@paseo:host-appearance";
pub const PREFERRED_EDITOR_LEGACY_KEY: &str = "@paseo:preferred-editor";
const PLUGIN_APPROVALS_KEY: &str = "@paseo:plugin-execution-approvals";
const PLUGIN_APPROVAL_BYPASS_KEY: &str = "@paseo:plugin-execution-approval-bypass";
const EXTERNAL_PROTOCOLS_KEY: &str = "@paseo:external-protocols";
const PANEL_STATE_KEY: &str = "panel-state";
pub(crate) const SIDEBAR_VIEW_KEY: &str = "sidebar-view";
pub(crate) const SIDEBAR_ORDER_KEY: &str = "sidebar-project-workspace-order";
const SIDEBAR_COLLAPSED_KEY: &str = "sidebar-collapsed-sections";

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SidebarOrder {
    pub(crate) project_order: Vec<String>,
    pub(crate) pinned_workspace_order: Vec<String>,
    pub(crate) workspace_order_by_project: BTreeMap<String, Vec<String>>,
}

pub fn preferred_editor_key(server_id: &str, project_id: &str) -> String {
    let pair = serde_json::to_string(&[server_id, project_id]).expect("strings serialize to JSON");
    format!("{PREFERRED_EDITOR_LEGACY_KEY}:{pair}")
}

#[derive(Debug, Default)]
pub struct PreferenceStore {
    /// Shared by every window, unlike the other preferences.
    external_protocols_path: Option<PathBuf>,
    path: Option<PathBuf>,
    values: Map<String, Value>,
    corrupt: bool,
    /// Set in the app, where several windows use the file. It replaces `path`.
    shared: Option<shared::Link>,
}

impl PreferenceStore {
    fn changes_preferences(&self) -> ChangesPreferences {
        self.get(CHANGES_KEY)
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_default()
    }

    pub(crate) fn diff_layout(&self) -> DiffLayout {
        self.changes_preferences().layout
    }

    pub(crate) fn toggle_diff_layout(&mut self) {
        let mut changes = self.changes_preferences();
        changes.layout = match changes.layout {
            DiffLayout::Unified => DiffLayout::Split,
            DiffLayout::Split => DiffLayout::Unified,
        };
        self.set(CHANGES_KEY, json!(changes));
    }

    pub(crate) fn hides_whitespace(&self) -> bool {
        self.changes_preferences().hide_whitespace
    }

    pub(crate) fn toggle_whitespace(&mut self) {
        let mut changes = self.changes_preferences();
        changes.hide_whitespace = !changes.hide_whitespace;
        self.set(CHANGES_KEY, json!(changes));
    }

    pub fn default_path(home: &Path) -> PathBuf {
        home.join("desktop/storage.json")
    }
    pub(crate) fn cache_dir(home: &Path) -> PathBuf {
        home.join("desktop/cache")
    }
    pub fn in_memory() -> Self {
        Self::default()
    }
    /// Every window writes only the keys it changes, and follows the others with `sync`.
    pub(crate) fn load_for_window(path: PathBuf) -> Self {
        let (link, values, corrupt) = shared::Link::open(&path, || {
            let store = Self::load(path.clone());
            (store.values, store.corrupt)
        });
        Self {
            external_protocols_path: Some(path.with_file_name("external-protocols.json")),
            path: None,
            values,
            corrupt,
            shared: Some(link),
        }
    }

    pub(crate) fn set_waker(&self, waker: rune::Waker) {
        if let Some(shared) = &self.shared {
            shared.set_waker(waker);
        }
    }

    /// Takes over what other windows changed, and returns the keys.
    pub(crate) fn sync(&mut self) -> BTreeSet<String> {
        let Some(values) = self.shared.as_mut().and_then(shared::Link::changed) else {
            return BTreeSet::new();
        };
        self.corrupt = false;
        let before = std::mem::replace(&mut self.values, values);
        let keys = before.keys().chain(self.values.keys());
        keys.filter(|key| before.get(*key) != self.values.get(*key))
            .cloned()
            .collect()
    }

    pub fn load(path: PathBuf) -> Self {
        let result = fs::read(&path).and_then(|bytes| {
            serde_json::from_slice::<Map<String, Value>>(&bytes).map_err(io::Error::from)
        });
        let mut store = Self::in_memory();
        match result {
            Ok(values) => store.values = values,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                eprintln!("paseo-desktop: cannot read {}: {e}", path.display());
                store.corrupt = true;
            }
        }
        store.external_protocols_path = Some(path.with_file_name("external-protocols.json"));
        store.path = Some(path);
        store
    }
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.values.get(key)
    }
    pub fn set(&mut self, key: &str, value: Value) {
        let _ = self.edit(key, Some(value));
    }
    pub fn remove(&mut self, key: &str) {
        let _ = self.edit(key, None);
    }
    // Only explicit mutations may replace an unreadable file, even for a no-op removal.
    fn edit(&mut self, key: &str, value: Option<Value>) -> io::Result<()> {
        match value.clone() {
            Some(value) => self.values.insert(key.to_owned(), value),
            None => self.values.remove(key),
        };
        let written = match (&mut self.shared, &self.path) {
            (Some(shared), _) => shared.write(key, value),
            (None, Some(path)) => paseo_core::write_json_file_atomic(path, &self.values),
            (None, None) => return Ok(()),
        };
        match &written {
            Ok(()) => self.corrupt = false,
            Err(e) => eprintln!("paseo-desktop: cannot write the preferences: {e}"),
        }
        written
    }
    // Zustand's AsyncStorage entry is itself a JSON string. Leave unreadable or
    // newer data untouched, even when another preference could be saved.
    fn draft_document(&self) -> Option<Value> {
        if self.corrupt {
            return None;
        }
        let doc: Value = match self.get(DRAFTS_KEY) {
            None => json!({"version":5,"state":{"drafts":{},"createModalDraft":null}}),
            Some(raw) => serde_json::from_str(raw.as_str()?).ok()?,
        };
        (doc["version"] == 5 && doc["state"]["drafts"].is_object()).then_some(doc)
    }

    /// Upstream's review draft store, another zustand entry.
    fn review_document(&self) -> Option<Value> {
        let doc: Value = serde_json::from_str(self.get(REVIEW_DRAFTS_KEY)?.as_str()?).ok()?;
        (doc["version"] == 2).then_some(doc)
    }

    pub(crate) fn review_drafts(&self) -> crate::review::Drafts {
        self.review_document()
            .and_then(|mut doc| serde_json::from_value(doc["state"]["drafts"].take()).ok())
            .unwrap_or_default()
    }

    pub(crate) fn save_review_drafts(&mut self, drafts: &crate::review::Drafts) {
        if self.corrupt {
            return;
        }
        let doc = json!({"state":{"drafts":drafts},"version":2});
        self.set(REVIEW_DRAFTS_KEY, Value::String(doc.to_string()));
    }

    pub(crate) fn agent_draft(&self, key: &str) -> Option<String> {
        let doc = self.draft_document()?;
        let record = &doc["state"]["drafts"][key];
        if record["lifecycle"] != "active" {
            return None;
        }
        record["input"]["text"].as_str().map(str::to_owned)
    }

    pub(crate) fn save_agent_draft(&mut self, key: &str, text: &str) {
        let Some(mut doc) = self.draft_document() else {
            return;
        };
        let drafts = doc["state"]["drafts"].as_object_mut().unwrap();
        if text.is_empty() {
            if drafts.remove(key).is_none() {
                return;
            }
        } else {
            let version = drafts
                .get(key)
                .and_then(|r| r["version"].as_u64())
                .unwrap_or(0);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            drafts.insert(
                key.to_owned(),
                json!({
                    "input":{"text":text,"attachments":[]}, "lifecycle":"active",
                    "updatedAt":now.as_millis(), "version":version.saturating_add(1)
                }),
            );
        }
        self.set(DRAFTS_KEY, Value::String(doc.to_string()));
    }

    pub(crate) fn create_agent_preferences(&self) -> &Value {
        self.get(CREATE_AGENT_PREFERENCES_KEY)
            .unwrap_or(&Value::Null)
    }

    // Merge only explicit picks. The live effort picker also remembers the current
    // model, while the draft picker only updates that model's thinking entry.
    pub(crate) fn remember_agent_choices(
        &mut self,
        provider: &str,
        model: Option<&str>,
        mode: Option<&str>,
        thinking: Option<(&str, &str)>,
    ) {
        self.remember_for_provider(provider, |changes| {
            if let Some(model) = model {
                changes["model"] = json!(model);
            }
            if let Some(mode) = mode {
                changes["mode"] = json!(mode);
            }
            if let Some((model, effort)) = thinking {
                object(&mut changes["thinkingByModel"])[model] = json!(effort);
            }
        });
    }

    /// The last value of a provider's option, for the agents set up later.
    pub(crate) fn remember_agent_option(&mut self, provider: &str, key: &str, on: bool) {
        self.remember_for_provider(provider, |changes| {
            object(&mut changes["options"])[key] = json!(on);
        });
    }

    fn remember_for_provider(&mut self, provider: &str, change: impl FnOnce(&mut Value)) {
        if self.corrupt {
            return;
        }
        let mut value = self.create_agent_preferences().clone();
        let root = object(&mut value);
        root["provider"] = json!(provider);
        let providers = object(&mut root["providerPreferences"]);
        change(object(&mut providers[provider]));
        self.set(CREATE_AGENT_PREFERENCES_KEY, value);
    }

    // The runtime owns a separate preference file so UI writes cannot overwrite plugin edits.
    pub(crate) fn save_device_setting(&mut self, key: String, value: Value) -> Result<(), String> {
        if self.corrupt {
            return Err("Cannot overwrite unreadable plugin settings".into());
        }
        let before = self.values.get(&key).cloned();
        self.edit(&key, Some(value)).map_err(|error| {
            match before {
                Some(before) => self.values.insert(key, before),
                None => self.values.remove(&key),
            };
            error.to_string()
        })
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = &String> {
        self.values.keys()
    }

    /// Removes a value the plugin runtimes keep, without touching the file when there is none.
    pub(crate) fn forget(&mut self, key: &str) {
        if self.values.contains_key(key) {
            self.remove(key);
        }
    }

    // The store already holds the startup snapshot. Read it directly so dispatch,
    // help and Settings always see the same overrides, including explicit nulls.
    pub(crate) fn shortcut_overrides(&self) -> Option<&Map<String, Value>> {
        self.get(SHORTCUTS_KEY)?.as_object()
    }

    pub(crate) fn set_shortcut(&mut self, id: &str, combo: Option<String>) {
        let mut entries = self.shortcut_overrides().cloned().unwrap_or_default();
        entries.insert(id.to_owned(), json!(combo));
        self.set(SHORTCUTS_KEY, Value::Object(entries));
    }

    pub(crate) fn reset_shortcut(&mut self, id: Option<&str>) {
        if let Some(id) = id {
            let mut entries = self.shortcut_overrides().cloned().unwrap_or_default();
            entries.remove(id);
            self.set(SHORTCUTS_KEY, Value::Object(entries));
        } else {
            self.remove(SHORTCUTS_KEY);
        }
    }

    pub fn app_settings(&self) -> AppSettings {
        AppSettings::parse(self.get(APP_SETTINGS_KEY).unwrap_or(&Value::Null))
    }
    pub fn set_app_settings(&mut self, settings: &AppSettings) {
        let mut value = self.get(APP_SETTINGS_KEY).cloned().unwrap_or_default();
        let mut patch = settings.to_json();
        // A fresh defaults object must not overwrite a language already on disk.
        // An explicit selection of "system" is a real change and must be saved.
        if !settings.language_explicit && settings.language == "system" {
            patch.as_object_mut().unwrap().remove("language");
        }
        merge(&mut value, patch);
        self.set(APP_SETTINGS_KEY, value);
    }

    // Match upstream's per-host decisions. Existing installations without an
    // explicit decision are unreviewed, just like newly installed plugins.
    pub fn plugin_approval(&self, server_id: &str, plugin_id: &str) -> Option<bool> {
        match self.plugin_decisions(server_id)?.get(plugin_id)?.as_str()? {
            "approved" => Some(true),
            "declined" => Some(false),
            _ => None,
        }
    }

    /// Runs every plugin without asking. Saved decisions stay, and apply again once this is off.
    pub fn plugin_approval_bypass(&self) -> bool {
        self.get(PLUGIN_APPROVAL_BYPASS_KEY) == Some(&Value::Bool(true))
    }

    pub fn set_plugin_approval_bypass(&mut self, enabled: bool) {
        if !enabled {
            self.remove(PLUGIN_APPROVAL_BYPASS_KEY);
            return;
        }
        // Like upstream, fail closed when the opt-in cannot be saved.
        let saved = self.edit(PLUGIN_APPROVAL_BYPASS_KEY, Some(Value::Bool(true)));
        if saved.is_err() {
            self.values.remove(PLUGIN_APPROVAL_BYPASS_KEY);
        }
    }

    /// The schemes whose links open in another application without asking, sorted. They are read
    /// from their own file each time, so that every window follows an approval and a reset.
    pub fn external_protocols(&self) -> Vec<String> {
        let saved;
        let allowed = match &self.external_protocols_path {
            Some(path) => {
                saved = fs::read(path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
                saved
                    .as_ref()
                    .filter(|saved| saved["version"] == 1)
                    .map(|saved| &saved["allowedProtocols"])
            }
            None => self.get(EXTERNAL_PROTOCOLS_KEY),
        };
        let mut protocols: Vec<String> = allowed
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|protocol| crate::external_links::is_external_protocol(protocol))
            .map(str::to_owned)
            .collect();
        protocols.sort();
        protocols.dedup();
        protocols
    }

    pub fn allow_external_protocol(&mut self, protocol: &str) {
        let mut protocols = self.external_protocols();
        protocols.push(protocol.to_owned());
        protocols.sort();
        protocols.dedup();
        self.save_external_protocols(protocols);
    }

    pub fn reset_external_protocols(&mut self) -> bool {
        self.save_external_protocols(Vec::new())
    }

    fn save_external_protocols(&mut self, protocols: Vec<String>) -> bool {
        let Some(path) = &self.external_protocols_path else {
            self.set(EXTERNAL_PROTOCOLS_KEY, protocols.into());
            return true;
        };
        // Upstream's `external-protocols.json`.
        let saved = json!({"version": 1, "allowedProtocols": protocols});
        paseo_core::write_json_file_atomic(path, &saved)
            .inspect_err(|e| eprintln!("paseo-desktop: cannot write {}: {e}", path.display()))
            .is_ok()
    }

    pub fn approved_plugin_ids(&self, server_id: &str) -> BTreeSet<String> {
        let Some(decisions) = self.plugin_decisions(server_id) else {
            return BTreeSet::new();
        };
        decisions
            .iter()
            .filter(|(_, decision)| decision.as_str() == Some("approved"))
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub fn set_plugin_approval(
        &mut self,
        server_id: &str,
        plugin_id: &str,
        decision: Option<bool>,
    ) {
        if server_id.is_empty()
            || plugin_id.is_empty()
            || self.plugin_approval(server_id, plugin_id) == decision
        {
            return;
        }
        let mut decisions = self
            .plugin_decisions(server_id)
            .cloned()
            .unwrap_or_default();
        if let Some(allowed) = decision {
            decisions.insert(
                plugin_id.to_owned(),
                Value::from(if allowed { "approved" } else { "declined" }),
            );
        } else {
            decisions.remove(plugin_id);
        }
        self.save_plugin_decisions(server_id, decisions);
    }

    pub fn prune_plugin_approvals(
        &mut self,
        server_id: &str,
        installed: &BTreeSet<String>,
    ) -> bool {
        let Some(decisions) = self.plugin_decisions(server_id) else {
            return false;
        };
        if decisions.keys().all(|id| installed.contains(id)) {
            return false;
        }
        let mut remaining = decisions.clone();
        remaining.retain(|id, _| installed.contains(id));
        self.save_plugin_decisions(server_id, remaining);
        true
    }

    fn plugin_decisions(&self, server_id: &str) -> Option<&Map<String, Value>> {
        self.get(PLUGIN_APPROVALS_KEY)?.get(server_id)?.as_object()
    }

    fn save_plugin_decisions(&mut self, server_id: &str, decisions: Map<String, Value>) {
        let mut hosts = match self.get(PLUGIN_APPROVALS_KEY) {
            Some(Value::Object(map)) => map.clone(),
            _ => Map::new(),
        };
        if decisions.is_empty() {
            hosts.remove(server_id);
        } else {
            hosts.insert(server_id.to_owned(), Value::Object(decisions));
        }
        let hosts = (!hosts.is_empty()).then_some(Value::Object(hosts));
        let _ = self.edit(PLUGIN_APPROVALS_KEY, hosts);
    }

    // Upstream Zustand stores wrap their fields in { state, version }. Accept a
    // bare state object too, and keep unrelated panel settings and filters.
    fn persisted_state(&self, key: &str) -> &Value {
        let value = self.get(key).unwrap_or(&Value::Null);
        value.get("state").unwrap_or(value)
    }

    fn update_persisted_state(&mut self, key: &str, version: u32, fields: Value) {
        let mut record = self
            .get(key)
            .cloned()
            .unwrap_or_else(|| json!({ "state": {}, "version": version }));
        if let Some(state) = record.get_mut("state") {
            merge(state, fields);
        } else {
            merge(&mut record, fields);
        }
        self.set(key, record);
    }

    pub(crate) fn sidebar_layout(&self) -> SidebarLayout {
        let panel = self.persisted_state(PANEL_STATE_KEY);
        let view = self.persisted_state(SIDEBAR_VIEW_KEY);
        let collapsed = self.persisted_state(SIDEBAR_COLLAPSED_KEY);
        let groups = collapsed
            .get("collapsedWorkspaceGroupKeys")
            .unwrap_or(&collapsed["collapsedStatusGroupKeys"]);
        SidebarLayout {
            width: panel["sidebarWidth"]
                .as_f64()
                .map(|width| preferred_width(width as f32))
                .unwrap_or(crate::theme::metrics::SIDEBAR_WIDTH),
            grouping: serde_json::from_value(view["groupMode"].clone()).unwrap_or_default(),
            sort: serde_json::from_value(view["workspaceSort"].clone()).unwrap_or_default(),
            show_background: view["showBackground"].as_bool().unwrap_or_default(),
            host_filters: sidebar_host_filters(view),
            project_filters: serde_json::from_value(view["projectFilters"].clone())
                .unwrap_or_default(),
            label_filters: serde_json::from_value::<Vec<String>>(
                view["labelFilter"]["labels"].clone(),
            )
            .unwrap_or_default()
            .iter()
            .map(|label| paseo_protocol::workspace_label_key(label))
            .collect(),
            collapsed: Collapsed {
                projects: serde_json::from_value(collapsed["collapsedProjectKeys"].clone())
                    .unwrap_or_default(),
                groups: serde_json::from_value(groups.clone()).unwrap_or_default(),
                pinned: collapsed["collapsedPinned"].as_bool().unwrap_or_default(),
                workspaces: collapsed["collapsedWorkspaces"]
                    .as_bool()
                    .unwrap_or_default(),
            },
        }
    }

    pub(crate) fn sidebar_order(&self) -> SidebarOrder {
        // Project view keys may end in a space that belongs to the directory name.
        fn keys(value: &Value) -> Vec<String> {
            let mut seen = BTreeSet::new();
            value
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|key| !key.trim().is_empty() && seen.insert(*key))
                .map(str::to_owned)
                .collect()
        }
        let state = self.persisted_state(SIDEBAR_ORDER_KEY);
        SidebarOrder {
            project_order: keys(&state["projectOrder"]),
            pinned_workspace_order: keys(&state["pinnedWorkspaceOrder"]),
            workspace_order_by_project: state["workspaceOrderByProject"]
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(project, _)| !project.trim().is_empty())
                .map(|(project, order)| (project.clone(), keys(order)))
                .collect(),
        }
    }

    pub(crate) fn set_sidebar_order(&mut self, order: &SidebarOrder) {
        // Discovery can trigger a write without an explicit edit.
        if !self.corrupt {
            self.update_persisted_state(SIDEBAR_ORDER_KEY, 3, json!(order));
        }
    }

    pub(crate) fn set_sidebar_width(&mut self, layout: &SidebarLayout) {
        self.update_persisted_state(
            PANEL_STATE_KEY,
            17,
            json!({ "sidebarWidth": preferred_width(layout.width) }),
        );
    }

    pub(crate) fn set_sidebar_grouping(&mut self, grouping: Grouping) {
        self.update_persisted_state(SIDEBAR_VIEW_KEY, 8, json!({ "groupMode": grouping }));
    }

    pub(crate) fn set_sidebar_sort(&mut self, sort: Sort) {
        self.update_persisted_state(SIDEBAR_VIEW_KEY, 8, json!({ "workspaceSort": sort }));
    }

    pub(crate) fn set_sidebar_background(&mut self, show: bool) {
        self.update_persisted_state(SIDEBAR_VIEW_KEY, 8, json!({ "showBackground": show }));
    }

    pub(crate) fn set_sidebar_host_filters(&mut self, filters: &[String]) {
        self.update_persisted_state(SIDEBAR_VIEW_KEY, 8, json!({ "hostFilters": filters }));
    }

    pub(crate) fn set_sidebar_project_filters(&mut self, filters: &[String]) {
        self.update_persisted_state(SIDEBAR_VIEW_KEY, 8, json!({ "projectFilters": filters }));
    }

    pub(crate) fn set_sidebar_label_filters(&mut self, filters: &[String]) {
        self.update_persisted_state(
            SIDEBAR_VIEW_KEY,
            8,
            json!({ "labelFilter": { "labels": filters } }),
        );
    }

    pub(crate) fn set_sidebar_collapsed(&mut self, layout: &SidebarLayout) {
        let collapsed = &layout.collapsed;
        self.update_persisted_state(
            SIDEBAR_COLLAPSED_KEY,
            0,
            json!({
                "collapsedProjectKeys": collapsed.projects,
                "collapsedWorkspaceGroupKeys": collapsed.groups,
                "collapsedPinned": collapsed.pinned,
                "collapsedWorkspaces": collapsed.workspaces,
            }),
        );
    }
}

/// Host filter ids from the current `hostFilters` array or the legacy single `hostFilter`
/// string (null or absent meant every host).
fn object(slot: &mut Value) -> &mut Value {
    if !slot.is_object() {
        *slot = json!({});
    }
    slot
}

fn sidebar_host_filters(view: &Value) -> Vec<String> {
    fn clean(values: impl IntoIterator<Item = String>) -> Vec<String> {
        let mut seen = BTreeSet::new();
        values
            .into_iter()
            .filter_map(|id| {
                let id = id.trim().to_owned();
                (!id.is_empty() && seen.insert(id.clone())).then_some(id)
            })
            .collect()
    }
    match view.get("hostFilters") {
        Some(Value::Array(values)) => {
            clean(values.iter().filter_map(Value::as_str).map(str::to_owned))
        }
        _ => clean(
            view.get("hostFilter")
                .and_then(Value::as_str)
                .map(str::to_owned),
        ),
    }
}

// Preserve unmodeled fields in nested objects too. Visibility is a user-editable map,
// so removed card IDs must not be merged back in.
fn merge(target: &mut Value, source: Value) {
    match (target, source) {
        (Value::Object(old), Value::Object(new)) => {
            for (key, value) in new {
                if matches!(key.as_str(), "cardVisibility" | "pluginThemeSnapshot") {
                    old.insert(key, value);
                } else {
                    merge(old.entry(key).or_insert(Value::Null), value);
                }
            }
        }
        (slot, value) => *slot = value,
    }
}

macro_rules! setting_enum {
    ($name:ident, $default:ident, $($variant:ident => $wire:literal),+ $(,)?) => {
        setting_enum!(pub $name, $default, $($variant => $wire),+);
    };
    ($vis:vis $name:ident, $default:ident, $($variant:ident => $wire:literal),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        $vis enum $name { $($variant),+ }

        impl Default for $name {
            fn default() -> Self { Self::$default }
        }

        impl $name {
            fn parse(value: &Value) -> Self {
                match value.as_str() {
                    $(Some($wire) => Self::$variant,)+
                    _ => Self::default(),
                }
            }

            pub(crate) fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $wire),+ }
            }
        }
    }
}

setting_enum!(WorkspaceTitleSource, Title, Title => "title", Branch => "branch");
setting_enum!(SidebarChecksDisplay, IconAndText, IconAndText => "iconAndText", Icon => "icon", None => "none");
setting_enum!(SidebarWorkspaceTrailing, Timestamp, Timestamp => "timestamp", Diff => "diff", None => "none");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SidebarRowItems {
    pub branch: bool,
    pub project: bool,
    pub host: bool,
    pub change_request: bool,
    pub services: bool,
    pub labels: bool,
    pub waiting_count: bool,
    pub heartbeats: bool,
}

impl SidebarRowItems {
    fn parse(v: &Value) -> Self {
        Self {
            branch: v["branch"].as_bool().unwrap_or(false),
            project: v["project"].as_bool().unwrap_or(false),
            host: v["host"].as_bool().unwrap_or(true),
            change_request: v["changeRequest"].as_bool().unwrap_or(true),
            services: v["services"]
                .as_bool()
                .or_else(|| v["scripts"].as_bool())
                .unwrap_or(true),
            labels: v["labels"].as_bool().unwrap_or(true),
            waiting_count: v["waitingCount"].as_bool().unwrap_or(true),
            heartbeats: v["heartbeats"].as_bool().unwrap_or(true),
        }
    }
}

setting_enum!(ThemeSetting, Auto, Auto => "auto", Light => "light", Dark => "dark", Zinc => "zinc", Midnight => "midnight", Claude => "claude", Ghostty => "ghostty", Nikus => "nikus", PureBlack => "pureBlack", Plugin => "plugin");
setting_enum!(ContentWidth, Default, Default => "default", Wide => "wide", Full => "full");
setting_enum!(SendShortcut, Enter, Enter => "enter", ModEnter => "mod-enter");
setting_enum!(ServiceUrlBehavior, Ask, Ask => "ask", InApp => "in-app", External => "external");
setting_enum!(PullRequestLocation, Explorer,
    Main => "main", Side => "side", Explorer => "explorer");
setting_enum!(SendBehavior, Steer, Interrupt => "interrupt", Steer => "steer", Queue => "queue");
setting_enum!(pub(crate) TurnDisplayMode, All,
    CollapseTurns => "collapseTurns", All => "full", CollapseToolCalls => "collapseToolCalls");
setting_enum!(pub(crate) UpdateMode, Automatic,
    Automatic => "automatic", Notify => "notify", Off => "off");
setting_enum!(UsageDisplay, Used, Used => "used", Remaining => "remaining");
setting_enum!(SyntaxThemeId, One,
    Github => "github", Catppuccin => "catppuccin",
    Dracula => "dracula", TokyoNight => "tokyo-night", One => "one",
    Nord => "nord", Gruvbox => "gruvbox", Solarized => "solarized");

/// What opens in the main panel or in the workspace's side panel, as the user chooses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum OpenSource {
    ExplorerFiles,
    Diffs,
    ChatFiles,
    DiffFiles,
    Subagents,
}

impl OpenSource {
    pub const ALL: [Self; 5] = [
        Self::ExplorerFiles,
        Self::Diffs,
        Self::ChatFiles,
        Self::DiffFiles,
        Self::Subagents,
    ];

    fn key(self) -> &'static str {
        match self {
            Self::ExplorerFiles => "explorerFiles",
            Self::Diffs => "diffs",
            Self::ChatFiles => "chatFiles",
            Self::DiffFiles => "diffFiles",
            Self::Subagents => "subagents",
        }
    }
}

impl ContentWidth {
    pub fn max_width(self) -> Option<f32> {
        match self {
            Self::Default => Some(820.),
            Self::Wide => Some(1200.),
            Self::Full => None,
        }
    }
}

impl SyntaxThemeId {
    pub const ALL: [Self; 8] = [
        Self::Github,
        Self::Catppuccin,
        Self::Dracula,
        Self::TokyoNight,
        Self::One,
        Self::Nord,
        Self::Gruvbox,
        Self::Solarized,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Github => "GitHub",
            Self::Catppuccin => "Catppuccin",
            Self::Dracula => "Dracula",
            Self::TokyoNight => "Tokyo Night",
            Self::One => "One",
            Self::Nord => "Nord",
            Self::Gruvbox => "Gruvbox",
            Self::Solarized => "Solarized",
        }
    }
}

pub fn sanitize_font_family(input: &str) -> Option<String> {
    // Match JavaScript trim() and String.length (UTF-16 code units).
    let trimmed =
        input.trim_matches(|c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}'));
    if trimmed.encode_utf16().count() > 200 {
        return None;
    }
    let mut quote = None;
    let mut escaped = false;
    for c in trimmed.chars() {
        match c {
            '\0'..='\x1f' | ';' | '{' | '}' | '<' | '>' => return None,
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            _ if quote == Some(c) => quote = None,
            _ if quote.is_some() => {}
            '\'' | '"' => quote = Some(c),
            '(' | ')' | '[' | ']' | '/' | '*' => return None,
            _ => {}
        }
    }
    (quote.is_none() && !escaped).then(|| trimmed.to_owned())
}

#[derive(Clone, Debug, PartialEq)]
pub struct UsagePin {
    pub source_id: String,
    pub window_id: Option<String>,
    pub balance_id: Option<String>,
}

impl UsagePin {
    fn parse(v: &Value) -> Option<Self> {
        let source_id = v["sourceId"].as_str()?.to_owned();
        let window_id = v["windowId"].as_str().map(str::to_owned);
        let balance_id = v["balanceId"].as_str().map(str::to_owned);
        (window_id.is_some() != balance_id.is_some()).then_some(Self {
            source_id,
            window_id,
            balance_id,
        })
    }

    fn to_json(&self) -> Value {
        let mut value = json!({"sourceId": self.source_id});
        if let Some(id) = &self.window_id {
            value["windowId"] = json!(id);
        } else if let Some(id) = &self.balance_id {
            value["balanceId"] = json!(id);
        }
        value
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SidebarFooterItem {
    pub key: String,
    pub visible: bool,
}

impl SidebarFooterItem {
    fn parse(v: &Value) -> Option<Self> {
        Some(Self {
            key: v["key"].as_str()?.to_owned(),
            visible: v["visible"].as_bool()?,
        })
    }

    /// One invalid entry drops the whole list, as upstream's schema does.
    fn parse_list(v: &Value) -> Vec<Self> {
        v.as_array()
            .and_then(|items| items.iter().map(Self::parse).collect())
            .unwrap_or_default()
    }

    fn to_json(&self) -> Value {
        json!({"key":self.key,"visible":self.visible})
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct NotificationEvents {
    pub agent_permission: bool,
    pub agent_error: bool,
    pub agent_finished: bool,
    pub terminal_needs_input: bool,
    pub terminal_finished: bool,
}

impl Default for NotificationEvents {
    fn default() -> Self {
        Self::parse(&Value::Null)
    }
}

impl NotificationEvents {
    fn parse(v: &Value) -> Self {
        Self {
            agent_permission: v["agentPermission"].as_bool().unwrap_or(true),
            agent_error: v["agentError"].as_bool().unwrap_or(true),
            agent_finished: v["agentFinished"].as_bool().unwrap_or(false),
            terminal_needs_input: v["terminalNeedsInput"].as_bool().unwrap_or(true),
            terminal_finished: v["terminalFinished"].as_bool().unwrap_or(false),
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "agentPermission": self.agent_permission,
            "agentError": self.agent_error,
            "agentFinished": self.agent_finished,
            "terminalNeedsInput": self.terminal_needs_input,
            "terminalFinished": self.terminal_finished,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PluginNotificationPrefs {
    pub enabled: bool,
    pub muted: Vec<String>,
}

impl Default for PluginNotificationPrefs {
    fn default() -> Self {
        Self::parse(&Value::Null)
    }
}

impl PluginNotificationPrefs {
    fn parse(v: &Value) -> Self {
        Self {
            enabled: v["enabled"].as_bool().unwrap_or(true),
            muted: serde_json::from_value(v["muted"].clone()).unwrap_or_default(),
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "muted": self.muted,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct NotificationPrefs {
    pub enabled: bool,
    pub events: NotificationEvents,
    pub plugins: PluginNotificationPrefs,
}

impl Default for NotificationPrefs {
    fn default() -> Self {
        Self::parse(&Value::Null)
    }
}

impl NotificationPrefs {
    fn parse(v: &Value) -> Self {
        Self {
            enabled: v["enabled"].as_bool().unwrap_or(true),
            events: NotificationEvents::parse(&v["events"]),
            plugins: PluginNotificationPrefs::parse(&v["plugins"]),
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "events": self.events.to_json(),
            "plugins": self.plugins.to_json(),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct UsagePrefs {
    pub display_as: UsageDisplay,
    pub pins: Option<Vec<UsagePin>>,
    pub server_id: Option<String>,
    pub card_order: Vec<String>,
    pub card_visibility: BTreeMap<String, bool>,
}

impl Default for UsagePrefs {
    fn default() -> Self {
        Self::parse(&Value::Null)
    }
}

impl UsagePrefs {
    fn parse(v: &Value) -> Self {
        Self {
            display_as: UsageDisplay::parse(&v["displayAs"]),
            pins: v["pins"]
                .as_array()
                .and_then(|a| a.iter().map(UsagePin::parse).collect()),
            server_id: v["serverId"].as_str().map(str::to_owned),
            card_order: serde_json::from_value(v["cardOrder"].clone()).unwrap_or_default(),
            card_visibility: serde_json::from_value(v["cardVisibility"].clone())
                .unwrap_or_default(),
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "displayAs": self.display_as.as_str(),
            "pins": self.pins.as_ref().map(|a| a.iter().map(UsagePin::to_json).collect::<Vec<_>>()),
            "serverId": self.server_id,
            "cardOrder": self.card_order,
            "cardVisibility": self.card_visibility,
        })
    }
}

/// The plugin sidebar items the user hid, each with whether it is the footer's.
pub(crate) type HiddenSidebarItems = std::collections::BTreeSet<(bool, String)>;

#[derive(Clone, Debug, PartialEq)]
pub struct AppSettings {
    pub language: String,
    language_explicit: bool,
    pub theme: ThemeSetting,
    /// The theme `ThemeSetting::Plugin` selects.
    pub(crate) plugin_theme_id: Option<String>,
    /// It as it was last applied.
    pub(crate) plugin_theme_snapshot: Option<PluginThemeSnapshot>,
    /// The palette in place of the two default ones, which `sanitize` builds.
    pub(crate) palette: Option<Palette>,
    pub ui_base_font_size: f32,
    pub content_font_size: f32,
    pub code_font_size: f32,
    pub mono_font_family: String,
    pub content_width: ContentWidth,
    pub syntax_theme: SyntaxThemeId,
    pub send_shortcut: SendShortcut,
    pub service_url_behavior: ServiceUrlBehavior,
    pub pull_request_location: PullRequestLocation,
    /// What opens in the side panel; the rest opens in the main one.
    pub(crate) open_in_side_pane: BTreeSet<OpenSource>,
    pub send_behavior: SendBehavior,
    pub(crate) turn_display_mode: TurnDisplayMode,
    pub chat_outline_enabled: bool,
    pub auto_expand_reasoning: bool,
    pub vim_keybindings: bool,
    pub(crate) update_mode: UpdateMode,
    pub notifications: NotificationPrefs,
    pub usage: UsagePrefs,
    pub workspace_title_source: WorkspaceTitleSource,
    pub sidebar_checks_display: SidebarChecksDisplay,
    pub sidebar_workspace_trailing: SidebarWorkspaceTrailing,
    pub sidebar_row_items: SidebarRowItems,
    /// Plugin row badges by `<plugin>/<item>`. One that was never toggled shows.
    pub sidebar_plugin_row_badge_items: BTreeMap<String, bool>,
    /// The panel that opens a kind of file, by `ext:<extension>` or `name:<filename>`.
    pub(crate) file_panel_associations: BTreeMap<String, String>,
    pub sidebar_footer_items: Vec<SidebarFooterItem>,
    /// The order and visibility of the rows above the workspace list, as upstream stores them.
    pub sidebar_nav_items: Vec<SidebarFooterItem>,
    /// `<plugin>/<view>` of the plugin's view shown for the workspace list.
    pub sidebar_view: Option<String>,
}

/// The chat display that was the default when the settings `v` were saved.
fn saved_chat_display_default(v: &Value) -> &str {
    match v["chatDisplayDefault"].as_str() {
        Some(default) => default,
        // Versions before `chatDisplayDefault`: the later ones wrote `chatDisplayChosen`.
        None if v["chatDisplayChosen"] == true => "collapseToolCalls",
        None => "collapseTurns",
    }
}

impl Default for AppSettings {
    fn default() -> Self {
        Self::parse(&Value::Null)
    }
}

impl AppSettings {
    pub(crate) fn set_language(&mut self, language: &str) {
        self.language = language.to_owned();
        self.language_explicit = true;
    }

    /// Effective display language, including the system and snapshot defaults.
    pub fn lang(&self) -> crate::i18n::Lang {
        crate::i18n::resolve(&self.language)
    }

    fn parse(v: &Value) -> Self {
        let mut settings = Self {
            language_explicit: v["language"].is_string(),
            language: v["language"].as_str().unwrap_or("system").to_owned(),
            theme: ThemeSetting::parse(&v["theme"]),
            plugin_theme_id: v["pluginThemeId"].as_str().map(str::to_owned),
            plugin_theme_snapshot: PluginThemeSnapshot::deserialize(&v["pluginThemeSnapshot"]).ok(),
            palette: None,
            ui_base_font_size: v["uiBaseFontSize"].as_f64().unwrap_or(14.) as f32,
            content_font_size: v["contentFontSize"].as_f64().unwrap_or(15.) as f32,
            code_font_size: v["codeFontSize"].as_f64().unwrap_or(12.) as f32,
            mono_font_family: v["monoFontFamily"].as_str().unwrap_or_default().to_owned(),
            content_width: ContentWidth::parse(&v["contentWidth"]),
            syntax_theme: SyntaxThemeId::parse(&v["syntaxTheme"]),
            send_shortcut: SendShortcut::parse(&v["sendShortcut"]),
            service_url_behavior: ServiceUrlBehavior::parse(&v["serviceUrlBehavior"]),
            pull_request_location: PullRequestLocation::parse(&v["pullRequestOpenLocation"]),
            open_in_side_pane: OpenSource::ALL
                .into_iter()
                .filter(|source| v["openInSidePane"][source.key()] == true)
                .collect(),
            send_behavior: SendBehavior::parse(&v["sendBehavior"]),
            // Every saved file names the mode, chosen or not. One that names the default of the
            // version that saved it follows the current default.
            turn_display_mode: if v["chatDisplay"] == saved_chat_display_default(v) {
                TurnDisplayMode::default()
            } else {
                TurnDisplayMode::parse(&v["chatDisplay"])
            },
            chat_outline_enabled: v["chatOutlineEnabled"].as_bool().unwrap_or(true),
            auto_expand_reasoning: v["autoExpandReasoning"].as_bool().unwrap_or(false),
            vim_keybindings: v["vimKeybindings"].as_bool().unwrap_or(false),
            update_mode: UpdateMode::parse(&v["updateMode"]),
            notifications: NotificationPrefs::parse(&v["notifications"]),
            usage: UsagePrefs::parse(&v["usage"]),
            workspace_title_source: WorkspaceTitleSource::parse(&v["workspaceTitleSource"]),
            sidebar_checks_display: SidebarChecksDisplay::parse(&v["sidebarChecksDisplay"]),
            sidebar_workspace_trailing: SidebarWorkspaceTrailing::parse(
                &v["sidebarWorkspaceTrailing"],
            ),
            sidebar_row_items: SidebarRowItems::parse(&v["sidebarRowItems"]),
            sidebar_plugin_row_badge_items: v["sidebarPluginRowBadgeItems"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(key, shown)| Some((key.clone(), shown.as_bool()?)))
                .collect(),
            file_panel_associations: v["filePanelAssociations"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(key, panel)| Some((key.clone(), panel.as_str()?.to_owned())))
                .collect(),
            sidebar_footer_items: SidebarFooterItem::parse_list(&v["sidebarFooterItems"]),
            sidebar_nav_items: SidebarFooterItem::parse_list(&v["sidebarNavItems"]),
            sidebar_view: v["sidebarView"].as_str().map(str::to_owned),
        };
        settings.sanitize();
        settings
    }

    fn to_json(&self) -> Value {
        json!({
            "language": self.language,
            "theme": self.theme.as_str(),
            "pluginThemeId": self.plugin_theme_id,
            "pluginThemeSnapshot": self.plugin_theme_snapshot,
            "uiBaseFontSize": self.ui_base_font_size as u32,
            "contentFontSize": self.content_font_size as u32,
            "codeFontSize": self.code_font_size as u32,
            "monoFontFamily": self.mono_font_family,
            "contentWidth": self.content_width.as_str(),
            "syntaxTheme": self.syntax_theme.as_str(),
            "sendShortcut": self.send_shortcut.as_str(),
            "serviceUrlBehavior": self.service_url_behavior.as_str(),
            "pullRequestOpenLocation": self.pull_request_location.as_str(),
            "openInSidePane": OpenSource::ALL
                .map(|source| (source.key().to_owned(), self.open_in_side_pane.contains(&source)))
                .into_iter()
                .collect::<BTreeMap<_, _>>(),
            "sendBehavior": self.send_behavior.as_str(),
            "chatDisplay": self.turn_display_mode.as_str(),
            "chatDisplayDefault": TurnDisplayMode::default().as_str(),
            "chatOutlineEnabled": self.chat_outline_enabled,
            "autoExpandReasoning": self.auto_expand_reasoning,
            "vimKeybindings": self.vim_keybindings,
            "updateMode": self.update_mode.as_str(),
            "notifications": self.notifications.to_json(),
            "usage": self.usage.to_json(),
            "workspaceTitleSource": self.workspace_title_source.as_str(),
            "sidebarChecksDisplay": self.sidebar_checks_display.as_str(),
            "sidebarWorkspaceTrailing": self.sidebar_workspace_trailing.as_str(),
            "sidebarRowItems": {
                "branch": self.sidebar_row_items.branch,
                "project": self.sidebar_row_items.project,
                "host": self.sidebar_row_items.host,
                "changeRequest": self.sidebar_row_items.change_request,
                "services": self.sidebar_row_items.services,
                "labels": self.sidebar_row_items.labels,
                "waitingCount": self.sidebar_row_items.waiting_count,
                "heartbeats": self.sidebar_row_items.heartbeats,
            },
            "sidebarPluginRowBadgeItems": self.sidebar_plugin_row_badge_items,
            "filePanelAssociations": self.file_panel_associations,
            "sidebarFooterItems": self.sidebar_footer_items.iter().map(SidebarFooterItem::to_json).collect::<Vec<_>>(),
            "sidebarView": self.sidebar_view,
            "sidebarNavItems": self.sidebar_nav_items.iter().map(SidebarFooterItem::to_json).collect::<Vec<_>>(),
        })
    }

    pub(crate) fn plugin_row_badge_visible(&self, key: &str) -> bool {
        self.sidebar_plugin_row_badge_items.get(key) != Some(&false)
    }

    /// The slot right of a title holds one thing; picking what it shows empties it.
    pub(crate) fn toggle_sidebar_trailing(&mut self, choice: SidebarWorkspaceTrailing) {
        self.sidebar_workspace_trailing = if self.sidebar_workspace_trailing == choice {
            SidebarWorkspaceTrailing::None
        } else {
            choice
        };
    }

    pub(crate) fn sanitize(&mut self) {
        fn size(n: f32, default: f32, min: f32, max: f32) -> f32 {
            if n.is_nan() {
                default
            } else {
                n.round().clamp(min, max)
            }
        }
        self.ui_base_font_size = size(self.ui_base_font_size, 14., 10., 21.);
        self.content_font_size = size(self.content_font_size, 15., 10., 21.);
        self.code_font_size = size(self.code_font_size, 12., 9., 22.);
        self.mono_font_family = sanitize_font_family(&self.mono_font_family).unwrap_or_default();
        if self.theme != ThemeSetting::Plugin {
            self.plugin_theme_snapshot = None;
        }
        let theme = self.plugin_theme_snapshot.as_ref();
        self.palette = theme
            .map(|theme| plugin_themes::palette(&theme.contribution))
            .or_else(|| crate::theme_variants::palette(self.theme));
    }

    /// Stores the shown rows' order. Rows that are not available now, such as those of a plugin
    /// that is not running, keep their places (upstream `toPreferences`).
    pub(crate) fn set_sidebar_nav_items(&mut self, items: Vec<SidebarFooterItem>) {
        Self::store_sidebar_items(&mut self.sidebar_nav_items, items);
    }

    /// The same for the footer's rows and icons.
    pub(crate) fn set_sidebar_footer_items(&mut self, items: Vec<SidebarFooterItem>) {
        Self::store_sidebar_items(&mut self.sidebar_footer_items, items);
    }

    fn store_sidebar_items(stored: &mut Vec<SidebarFooterItem>, items: Vec<SidebarFooterItem>) {
        let available: std::collections::HashSet<_> =
            items.iter().map(|item| item.key.clone()).collect();
        let mut seen = std::collections::HashSet::new();
        let mut remaining = items.into_iter();
        let mut next = Vec::new();
        for item in std::mem::take(stored) {
            if !seen.insert(item.key.clone()) {
                continue;
            }
            if available.contains(&item.key) {
                next.extend(remaining.next());
            } else {
                next.push(item);
            }
        }
        next.extend(remaining);
        *stored = next;
    }

    pub(crate) fn hidden_sidebar_items(&self) -> HiddenSidebarItems {
        let lists = [
            (false, &self.sidebar_nav_items),
            (true, &self.sidebar_footer_items),
        ];
        let hidden = lists.into_iter().flat_map(|(footer, items)| {
            let hidden = items
                .iter()
                .filter(|item| !item.visible && item.key.starts_with("plugin:"));
            hidden.map(move |item| (footer, item.key.clone()))
        });
        hidden.collect()
    }

    pub fn usage_in_sidebar(&self) -> bool {
        !self
            .sidebar_footer_items
            .iter()
            .any(|i| i.key == "usage" && !i.visible)
    }
    pub fn set_usage_in_sidebar(&mut self, visible: bool) {
        let mut found = false;
        for item in &mut self.sidebar_footer_items {
            if item.key == "usage" {
                item.visible = visible;
                found = true;
            }
        }
        if !found {
            self.sidebar_footer_items.push(SidebarFooterItem {
                key: "usage".into(),
                visible,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{
        State, ThemePreference, apply_preference_store, set_theme_preference, update_settings,
    };

    #[test]
    fn diff_layout_defaults_to_unified_and_survives_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("storage.json");
        let mut prefs = PreferenceStore::load(path.clone());
        assert_eq!(prefs.diff_layout(), DiffLayout::Unified);
        prefs.set(CHANGES_KEY, json!({"wrapLines": true}));
        assert_eq!(prefs.diff_layout(), DiffLayout::Unified);
        prefs.toggle_diff_layout();
        let mut prefs = PreferenceStore::load(path.clone());
        assert_eq!(prefs.diff_layout(), DiffLayout::Split);
        assert_eq!(
            prefs.get(CHANGES_KEY),
            Some(&json!({"wrapLines": true, "layout": "split"}))
        );
        prefs.toggle_diff_layout();
        prefs.toggle_whitespace();
        let mut prefs = PreferenceStore::load(path);
        assert_eq!(prefs.diff_layout(), DiffLayout::Unified);
        assert_eq!(
            prefs.get(CHANGES_KEY),
            Some(&json!({"wrapLines": true, "layout": "unified", "hideWhitespace": true}))
        );
        prefs.toggle_whitespace();
        assert!(!prefs.hides_whitespace());
    }

    #[test]
    fn settings_font_family_validation() {
        assert_eq!(sanitize_font_family(" \t\u{feff}\n").as_deref(), Some(""));
        for valid in ["'JetBrains Mono', monospace", r#""A\"B()[]/*""#, r"A\/B\\"] {
            assert_eq!(
                sanitize_font_family(&format!(" {valid} ")).as_deref(),
                Some(valid)
            );
        }
        for invalid in ["'Mono", "\"Mono", "Mono\\", r"'Mono\'", "'A;B'", "A\tB"] {
            assert_eq!(sanitize_font_family(invalid), None, "{invalid:?}");
        }
        for c in ";{}<>()[]/*".chars() {
            assert_eq!(sanitize_font_family(&format!("A{c}B")), None);
        }
        let limit = "😀".repeat(100);
        assert!(sanitize_font_family(&limit).is_some());
        assert!(sanitize_font_family(&format!("{limit}a")).is_none());
    }

    #[test]
    fn sidebar_display_defaults_and_partial_settings_round_trip() {
        let mut store = PreferenceStore::in_memory();
        let s = store.app_settings();
        assert_eq!(
            s.sidebar_row_items,
            SidebarRowItems {
                branch: false,
                project: false,
                host: true,
                change_request: true,
                services: true,
                labels: true,
                waiting_count: true,
                heartbeats: true,
            }
        );
        assert_eq!(s.sidebar_checks_display, SidebarChecksDisplay::IconAndText);
        assert_eq!(s.workspace_title_source, WorkspaceTitleSource::Title);
        assert_eq!(
            s.sidebar_workspace_trailing,
            SidebarWorkspaceTrailing::Timestamp
        );
        store.set(
            APP_SETTINGS_KEY,
            json!({
                "sidebarRowItems": {"branch": true, "host": false, "labels": 0, "extra": 42},
                "sidebarChecksDisplay": "icon", "workspaceTitleSource": "branch",
                "sidebarWorkspaceTrailing": "invalid", "future": true
            }),
        );
        let mut s = store.app_settings();
        assert!(
            s.sidebar_row_items.branch && !s.sidebar_row_items.host && s.sidebar_row_items.labels
        );
        assert_eq!(s.sidebar_checks_display, SidebarChecksDisplay::Icon);
        assert_eq!(s.workspace_title_source, WorkspaceTitleSource::Branch);
        assert_eq!(
            s.sidebar_workspace_trailing,
            SidebarWorkspaceTrailing::Timestamp
        );
        s.sidebar_workspace_trailing = SidebarWorkspaceTrailing::Diff;
        store.set_app_settings(&s);
        assert_eq!(store.app_settings(), s);
        let raw = store.get(APP_SETTINGS_KEY).unwrap();
        assert_eq!(raw["sidebarRowItems"]["extra"], 42);
        assert_eq!(raw["future"], true);
    }

    #[test]
    fn shortcut_overrides_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = PreferenceStore::default_path(dir.path());
        let mut store = PreferenceStore::load(path.clone());
        store.set(APP_SETTINGS_KEY, json!({"future": true}));
        store.set_shortcut("unknown", Some("Cmd+Y".into()));
        store.set_shortcut("agent-interrupt", None);
        let mut loaded = PreferenceStore::load(path.clone());
        assert_eq!(
            loaded.get("@paseo:keyboard-shortcut-overrides"),
            Some(&json!({"unknown":"Cmd+Y","agent-interrupt":null}))
        );
        loaded.reset_shortcut(Some("agent-interrupt"));
        let mut loaded = PreferenceStore::load(path.clone());
        assert_eq!(loaded.get(SHORTCUTS_KEY), Some(&json!({"unknown":"Cmd+Y"})));
        loaded.reset_shortcut(None);
        let loaded = PreferenceStore::load(path);
        assert!(loaded.shortcut_overrides().is_none());
        assert_eq!(loaded.get(APP_SETTINGS_KEY), Some(&json!({"future":true})));
    }

    #[test]
    fn create_agent_choices_round_trip_and_preserve_unrelated_preferences() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("storage.json");
        let mut store = PreferenceStore::load(path.clone());
        let mut expected = json!({
            "provider":"claude",
            "providerPreferences":{
                "claude":{"mode":"plan"},
                "codex":{
                    "model":"old","thinkingByModel":{"old":"low"},
                    "options":{"service_tier":"fast"},"future":true
                }
            },
            "favoriteModels":[{"provider":"codex","modelId":"old"}],
            "isolation":"worktree","launchTarget":{"kind":"chat"},"future":{"flag":1}
        });
        store.set(CREATE_AGENT_PREFERENCES_KEY, expected.clone());
        store.remember_agent_choices("codex", Some("new"), None, None);
        store.remember_agent_choices("codex", None, Some("full"), None);
        store.remember_agent_choices("codex", None, None, Some(("new", "high")));
        expected["provider"] = json!("codex");
        let codex = &mut expected["providerPreferences"]["codex"];
        codex["model"] = json!("new");
        codex["mode"] = json!("full");
        codex["thinkingByModel"]["new"] = json!("high");
        let restored = PreferenceStore::load(path);
        assert_eq!(
            restored.get("@paseo:create-agent-preferences"),
            Some(&expected)
        );
    }

    #[test]
    fn chat_display_round_trips_and_defaults() {
        for (wire, mode) in [
            ("full", TurnDisplayMode::All),
            ("collapseToolCalls", TurnDisplayMode::CollapseToolCalls),
            ("collapseTurns", TurnDisplayMode::CollapseTurns),
        ] {
            let settings = AppSettings {
                turn_display_mode: mode,
                ..AppSettings::default()
            };
            let saved = settings.to_json();
            assert_eq!(saved["chatDisplay"], wire);
            assert_eq!(AppSettings::parse(&saved).turn_display_mode, mode);
        }
        for value in [
            json!({}),
            json!({"chatDisplay":"unknown"}),
            json!({"chatDisplay":false}),
            // Defaults that earlier versions saved.
            json!({"chatDisplay":"collapseTurns"}),
            json!({"chatDisplay":"collapseToolCalls","chatDisplayChosen":true}),
        ] {
            assert_eq!(
                AppSettings::parse(&value).turn_display_mode,
                TurnDisplayMode::All
            );
        }
        // Modes that earlier versions saved as a choice.
        for (value, mode) in [
            (
                json!({"chatDisplay":"collapseToolCalls"}),
                TurnDisplayMode::CollapseToolCalls,
            ),
            (
                json!({"chatDisplay":"collapseTurns","chatDisplayChosen":true}),
                TurnDisplayMode::CollapseTurns,
            ),
        ] {
            assert_eq!(AppSettings::parse(&value).turn_display_mode, mode);
        }
    }

    #[test]
    fn sidebar_layout_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = PreferenceStore::default_path(dir.path());
        let mut store = PreferenceStore::load(path.clone());
        assert_eq!(store.sidebar_layout(), SidebarLayout::default());
        store.set("panel-state", json!({"state": {"treeRailWidth": 220}}));
        store.set("sidebar-view", json!({"state": {"hostFilters": ["h"]}}));
        store.set(
            "sidebar-collapsed-sections",
            json!({"state": {"collapsedPlugins": true}}),
        );
        let layout = SidebarLayout {
            width: 453.5,
            grouping: Grouping::Project,
            // Temporarily incompatible with Project, but must survive the switch.
            sort: Sort::StatusChange,
            show_background: true,
            host_filters: vec!["h".to_owned()],
            project_filters: vec!["p".to_owned()],
            label_filters: vec!["bug".to_owned(), String::new()],
            collapsed: Collapsed {
                projects: ["p".to_owned()].into(),
                groups: ["running".to_owned()].into(),
                pinned: true,
                workspaces: true,
            },
        };
        store.set_sidebar_grouping(layout.grouping);
        store.set_sidebar_sort(layout.sort);
        store.set_sidebar_background(layout.show_background);
        store.set_sidebar_project_filters(&layout.project_filters);
        store.set_sidebar_label_filters(&layout.label_filters);
        store.set_sidebar_collapsed(&layout);
        assert_eq!(store.sidebar_layout().width, 320.);
        store.set_sidebar_width(&layout);
        let restored = PreferenceStore::load(path);
        assert_eq!(restored.sidebar_layout(), layout);
        assert_eq!(
            restored.get("panel-state").unwrap(),
            &json!({"state": {"sidebarWidth": 453.5, "treeRailWidth": 220}})
        );
        assert_eq!(
            restored.get("sidebar-view").unwrap(),
            &json!({"state": {
                "groupMode": "project", "workspaceSort": "statusChange",
                "showBackground": true, "hostFilters": ["h"], "projectFilters": ["p"],
                "labelFilter": {"labels": ["bug", ""]}
            }})
        );
        assert_eq!(
            restored.get("sidebar-collapsed-sections").unwrap(),
            &json!({"state": {
                "collapsedProjectKeys": ["p"], "collapsedWorkspaceGroupKeys": ["running"],
                "collapsedPinned": true, "collapsedWorkspaces": true, "collapsedPlugins": true
            }})
        );
    }

    #[test]
    fn sidebar_order_and_manual_sort_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = PreferenceStore::default_path(dir.path());
        let mut store = PreferenceStore::load(path.clone());
        assert_eq!(store.sidebar_order(), SidebarOrder::default());
        let project = "remote:github.com/acme/app";
        let order = SidebarOrder {
            project_order: vec![project.into(), "local:srv:/app ".into()],
            pinned_workspace_order: vec!["srv:pin".into()],
            workspace_order_by_project: BTreeMap::from([(
                project.into(),
                vec!["srv:b".into(), "srv:a".into()],
            )]),
        };
        store.set_sidebar_order(&order);
        store.set_sidebar_sort(Sort::Manual);
        store.set_sidebar_grouping(Grouping::None);
        let mut restored = PreferenceStore::load(path);
        assert_eq!(restored.sidebar_order(), order);
        assert_eq!(
            restored.get("sidebar-project-workspace-order"),
            Some(&json!({"version": 3, "state": {
                "projectOrder": [project, "local:srv:/app "],
                "pinnedWorkspaceOrder": ["srv:pin"],
                "workspaceOrderByProject": {"remote:github.com/acme/app": ["srv:b", "srv:a"]}
            }}))
        );
        assert_eq!(
            restored.persisted_state(SIDEBAR_VIEW_KEY)["workspaceSort"],
            "manual"
        );
        assert_eq!(restored.sidebar_layout().effective_sort(), Sort::Created);
        restored.set_sidebar_grouping(Grouping::Project);
        assert_eq!(restored.sidebar_layout().effective_sort(), Sort::Manual);
    }

    #[test]
    fn sidebar_order_preserves_unknown_fields_and_exact_keys() {
        let mut store = PreferenceStore::in_memory();
        store.set(
            SIDEBAR_ORDER_KEY,
            json!({"version": 3, "extra": 1, "state": {
                "future": true, "projectOrder": ["p ", "p ", "", "p"]
            }}),
        );
        let mut order = store.sidebar_order();
        assert_eq!(order.project_order, ["p ", "p"]);
        order.pinned_workspace_order.push("srv:pin".into());
        store.set_sidebar_order(&order);
        assert_eq!(store.get(SIDEBAR_ORDER_KEY).unwrap()["extra"], 1);
        assert_eq!(store.persisted_state(SIDEBAR_ORDER_KEY)["future"], true);
        assert_eq!(store.sidebar_order(), order);
    }

    #[test]
    fn sidebar_edits_preserve_legacy_version_and_envelope() {
        let mut store = PreferenceStore::in_memory();
        store.set(
            SIDEBAR_VIEW_KEY,
            json!({"version": 4, "extra": true, "state": {"hostFilter": "h"}}),
        );
        store.set_sidebar_background(true);
        assert_eq!(
            store.get(SIDEBAR_VIEW_KEY),
            Some(&json!({
                "version": 4, "extra": true, "state": {"hostFilter": "h", "showBackground": true}
            }))
        );
        let mut fresh = PreferenceStore::in_memory();
        fresh.set_sidebar_background(true);
        assert_eq!(fresh.get(SIDEBAR_VIEW_KEY).unwrap()["version"], 8);
    }

    #[test]
    fn sidebar_edits_preserve_unsupported_choices_until_explicitly_changed() {
        let mut store = PreferenceStore::in_memory();
        store.set(
            SIDEBAR_VIEW_KEY,
            json!({"state": {"groupMode": "future", "workspaceSort": "futureSort"}}),
        );
        let mut state = State::default();
        apply_preference_store(&mut state, store);
        assert_eq!(state.sidebar_layout.sort, Sort::Created);

        state.set_sidebar_background(true);
        assert_eq!(
            state.prefs.persisted_state(SIDEBAR_VIEW_KEY),
            &json!({"groupMode": "future", "workspaceSort": "futureSort", "showBackground": true})
        );
        state.set_sidebar_grouping(Grouping::None);
        assert_eq!(
            state.prefs.persisted_state(SIDEBAR_VIEW_KEY)["workspaceSort"],
            "futureSort"
        );
        state.set_sidebar_sort(Sort::Created);
        assert_eq!(
            state.prefs.persisted_state(SIDEBAR_VIEW_KEY),
            &json!({"groupMode": "none", "workspaceSort": "created", "showBackground": true})
        );
    }

    #[test]
    fn sidebar_host_filters_default_load_current_and_legacy_shapes() {
        let mut store = PreferenceStore::in_memory();
        assert!(store.sidebar_layout().host_filters.is_empty());

        store.set(SIDEBAR_VIEW_KEY, json!({"state": {"hostFilter": "legacy"}}));
        assert_eq!(store.sidebar_layout().host_filters, ["legacy"]);

        store.set(
            SIDEBAR_VIEW_KEY,
            json!({"state": {"hostFilter": "legacy", "hostFilters": ["a", " a ", "", "b"]}}),
        );
        assert_eq!(store.sidebar_layout().host_filters, ["a", "b"]);

        store.set(
            SIDEBAR_VIEW_KEY,
            json!({"state": {"hostFilter": "legacy", "hostFilters": []}}),
        );
        assert!(store.sidebar_layout().host_filters.is_empty());

        store.set_sidebar_host_filters(&["x".into(), "y".into()]);
        assert_eq!(store.sidebar_layout().host_filters, ["x", "y"]);
        assert_eq!(
            store.persisted_state(SIDEBAR_VIEW_KEY)["hostFilters"],
            json!(["x", "y"])
        );
        let mut fresh = PreferenceStore::in_memory();
        fresh.set_sidebar_host_filters(&["x".into()]);
        assert_eq!(fresh.get(SIDEBAR_VIEW_KEY).unwrap()["version"], 8);
        assert_eq!(fresh.sidebar_layout().host_filters, ["x"]);
    }

    #[test]
    fn sidebar_layout_parses_independent_fields_and_legacy_groups() {
        let mut store = PreferenceStore::in_memory();
        store.set("panel-state", json!({"state": {"sidebarWidth": 900}}));
        store.set(
            "sidebar-view",
            json!({"state": {"groupMode": "none", "workspaceSort": "manual", "showBackground": 1}}),
        );
        store.set(
            "sidebar-collapsed-sections",
            json!({"state": {"collapsedProjectKeys": [42], "collapsedStatusGroupKeys": ["done"]}}),
        );
        let layout = store.sidebar_layout();
        assert_eq!(layout.width, 600.);
        assert_eq!(layout.grouping, Grouping::None);
        assert_eq!(layout.sort, Sort::Manual);
        assert_eq!(layout.effective_sort(), Sort::Created);
        assert!(!layout.show_background);
        assert!(layout.collapsed.projects.is_empty());
        assert!(layout.collapsed.groups.contains("done"));
    }

    #[test]
    fn defaults_on_empty_store() {
        let s = PreferenceStore::in_memory().app_settings();
        assert_eq!(s, AppSettings::default());
        assert_eq!(s.theme, ThemeSetting::Auto);
        assert_eq!(
            (s.ui_base_font_size, s.content_font_size, s.code_font_size),
            (14., 15., 12.)
        );
        assert!(s.usage_in_sidebar());
        assert!(s.chat_outline_enabled);
        assert_eq!(s.usage.pins, None);
        assert!(s.notifications.events.agent_permission);
        assert!(!s.notifications.events.agent_finished);
        assert_eq!(s.syntax_theme, SyntaxThemeId::One);
    }
    #[test]
    fn lenient_fields() {
        let mut p = PreferenceStore::in_memory();
        p.set(
            APP_SETTINGS_KEY,
            json!({
                "theme":"dark","sendBehavior":"bad","uiBaseFontSize":5,"contentFontSize":16.5,
                "codeFontSize":50,"monoFontFamily":"bad;","syntaxTheme":"tokyo-night",
                "notifications":{"events":{"agentError":"bad","terminalFinished":true}},
                "usage":{"displayAs":"remaining","pins":[{}]}
            }),
        );
        let s = p.app_settings();
        assert_eq!(s.theme, ThemeSetting::Dark);
        assert_eq!(s.send_behavior, SendBehavior::Steer);
        assert_eq!(s.syntax_theme, SyntaxThemeId::TokyoNight);
        assert_eq!(
            (s.ui_base_font_size, s.content_font_size, s.code_font_size),
            (10., 17., 22.)
        );
        assert_eq!(s.mono_font_family, "");
        assert!(s.notifications.events.agent_error && s.notifications.events.terminal_finished);
        assert_eq!(s.usage.display_as, UsageDisplay::Remaining);
        assert_eq!(s.usage.pins, None);
    }
    #[test]
    fn pull_request_location_round_trip() {
        use PullRequestLocation::*;
        let mut store = PreferenceStore::in_memory();
        for (choice, key) in [(Main, "main"), (Side, "side"), (Explorer, "explorer")] {
            let mut settings = store.app_settings();
            assert_eq!(settings.pull_request_location, Explorer);
            settings.pull_request_location = choice;
            store.set_app_settings(&settings);
            assert_eq!(
                store.get(APP_SETTINGS_KEY).unwrap()["pullRequestOpenLocation"],
                key
            );
            assert_eq!(store.app_settings().pull_request_location, choice);
            store.set(APP_SETTINGS_KEY, json!({}));
        }
    }

    #[test]
    fn open_in_side_pane_round_trip() {
        let mut store = PreferenceStore::in_memory();
        let mut settings = store.app_settings();
        assert!(settings.open_in_side_pane.is_empty());
        settings.open_in_side_pane.insert(OpenSource::ChatFiles);
        store.set_app_settings(&settings);
        assert_eq!(
            store.get(APP_SETTINGS_KEY).unwrap()["openInSidePane"],
            json!({
                "explorerFiles": false,
                "diffs": false,
                "chatFiles": true,
                "diffFiles": false,
                "subagents": false,
            })
        );
        assert_eq!(store.app_settings(), settings);
    }

    #[test]
    fn file_panel_associations_round_trip() {
        let mut store = PreferenceStore::in_memory();
        let mut settings = store.app_settings();
        assert!(settings.file_panel_associations.is_empty());
        settings
            .file_panel_associations
            .insert("ext:md".into(), "plugin:notes/panel".into());
        store.set_app_settings(&settings);
        assert_eq!(
            store.get(APP_SETTINGS_KEY).unwrap()["filePanelAssociations"],
            json!({ "ext:md": "plugin:notes/panel" })
        );
        assert_eq!(store.app_settings(), settings);
    }

    #[test]
    fn service_url_behavior_round_trip() {
        use ServiceUrlBehavior::*;
        let mut store = PreferenceStore::in_memory();
        assert_eq!(store.app_settings().service_url_behavior, Ask);
        store.set(APP_SETTINGS_KEY, json!({"serviceUrlBehavior":"unknown"}));
        assert_eq!(store.app_settings().service_url_behavior, Ask);
        for (choice, key) in [(InApp, "in-app"), (External, "external"), (Ask, "ask")] {
            let mut settings = store.app_settings();
            settings.service_url_behavior = choice;
            store.set_app_settings(&settings);
            assert_eq!(
                store.get(APP_SETTINGS_KEY).unwrap()["serviceUrlBehavior"],
                key
            );
            assert_eq!(store.app_settings().service_url_behavior, choice);
        }
    }

    #[test]
    fn language_round_trip() {
        let mut store = PreferenceStore::in_memory();
        assert_eq!(store.app_settings().language, "system");
        for language in ["en", "ja", "future", "system"] {
            let mut settings = store.app_settings();
            settings.language = language.into();
            store.set_app_settings(&settings);
            assert_eq!(store.get(APP_SETTINGS_KEY).unwrap()["language"], language);
            assert_eq!(store.app_settings().language, language);
        }
    }

    #[test]
    fn preserves_unknown_fields() {
        let mut p = PreferenceStore::in_memory();
        p.set(
            APP_SETTINGS_KEY,
            json!({"language":"ja","usage":{"future":42,"cardVisibility":{"x":false}}}),
        );
        p.set_app_settings(&AppSettings::default());
        let v = p.get(APP_SETTINGS_KEY).unwrap();
        assert_eq!(v["language"], "ja");
        assert_eq!(v["usage"]["future"], 42);
        assert_eq!(v["usage"]["cardVisibility"], json!({}));
        assert_eq!(v["usage"].get("pins"), Some(&Value::Null));
    }
    #[test]
    fn theme_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = PreferenceStore::default_path(dir.path());
        let mut p = PreferenceStore::load(path.clone());
        assert!(!path.exists());
        let pins = json!([{"sourceId":"s","windowId":"w"},{"sourceId":"t","balanceId":"b"}]);
        p.set(APP_SETTINGS_KEY, json!({"usage":{"pins":pins}}));
        let mut state = State::default();
        apply_preference_store(&mut state, p);
        update_settings(&mut state, |s| {
            s.theme = ThemeSetting::Dark;
            s.mono_font_family = " Mono ".into();
            s.code_font_size = 30.;
            s.set_usage_in_sidebar(false);
        });
        assert_eq!(state.settings.code_font_size, 22.);
        assert_eq!(state.settings.mono_font_family, "Mono");
        let mut restored = State::default();
        apply_preference_store(&mut restored, PreferenceStore::load(path.clone()));
        assert_eq!(restored.settings, state.settings);
        assert_eq!(restored.theme_preference, ThemePreference::Dark);
        assert!(!restored.settings.usage_in_sidebar());
        assert_eq!(
            restored.prefs.get(APP_SETTINGS_KEY).unwrap()["usage"]["pins"],
            pins
        );
        restored.prefs.remove(APP_SETTINGS_KEY);
        assert!(PreferenceStore::load(path).get(APP_SETTINGS_KEY).is_none());
    }
    #[test]
    fn selecting_current_theme_preserves_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("storage.json");
        fs::write(&path, "{").unwrap();
        let mut state = State::default();
        apply_preference_store(&mut state, PreferenceStore::load(path.clone()));

        set_theme_preference(&mut state, ThemePreference::System);
        assert_eq!(fs::read_to_string(&path).unwrap(), "{");

        set_theme_preference(&mut state, ThemePreference::Dark);
        assert_eq!(
            PreferenceStore::load(path).app_settings().theme,
            ThemeSetting::Dark
        );
    }
    #[test]
    fn corrupt_file_waits_for_explicit_edit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("storage.json");
        for raw in ["{", "[]", "null"] {
            fs::write(&path, raw).unwrap();
            let mut p = PreferenceStore::load(path.clone());
            assert!(p.corrupt);
            p.save_agent_draft("agent:server:id", "unsent");
            assert!(p.get(DRAFTS_KEY).is_none());
            assert_eq!(p.app_settings(), AppSettings::default());
            assert_eq!(fs::read_to_string(&path).unwrap(), raw);
            p.set("x", json!(1));
            assert_eq!(
                PreferenceStore::load(path.clone()).get("x"),
                Some(&json!(1))
            );
        }
    }
    #[test]
    fn editor_key() {
        assert_eq!(
            preferred_editor_key("srv", "proj"),
            r#"@paseo:preferred-editor:["srv","proj"]"#
        );
    }
    #[test]
    fn theme_updates_memory() {
        let mut state = State::default();
        set_theme_preference(&mut state, ThemePreference::Light);
        assert_eq!(state.settings.theme, ThemeSetting::Light);
        assert_eq!(state.prefs.get(APP_SETTINGS_KEY).unwrap()["theme"], "light");
    }
}
