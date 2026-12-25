//! Workspace split geometry, tab ownership and projection onto the active composer.
use super::*;
use WorkspaceTabSlot as Slot;
use serde::{Deserialize, Serialize};

const MAX_DEPTH: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitDirection {
    Horizontal,
    Vertical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneDirection {
    Left,
    Right,
    Up,
    Down,
}

/// Node ids are local to one workspace.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceLayout<P = Pane> {
    pub root: SplitNode<P>,
    pub focused_pane_id: u64,
    /// The pane that supporting views open in, once something did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_pane_id: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SplitNode<P = Pane> {
    Pane(P),
    Group {
        id: u64,
        direction: SplitDirection,
        children: Vec<SplitNode<P>>,
        sizes: Vec<f64>,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pane {
    pub id: u64,
    pub slots: Vec<Slot>,
    pub selected: Option<Slot>,
    // Relocation returns to the most recently focused surviving tab.
    pub(super) history: Vec<Slot>,
}

impl Default for WorkspaceLayout {
    fn default() -> Self {
        Self {
            root: SplitNode::Pane(Pane::default()),
            focused_pane_id: 0,
            side_pane_id: None,
        }
    }
}

impl<P> SplitNode<P> {
    // Share the tree shape with storage while keeping transient slots out of the file.
    pub(super) fn map_panes<Q>(&self, f: &mut impl FnMut(&P) -> Q) -> SplitNode<Q> {
        match self {
            Self::Pane(p) => SplitNode::Pane(f(p)),
            Self::Group {
                id,
                direction,
                children,
                sizes,
            } => SplitNode::Group {
                id: *id,
                direction: *direction,
                sizes: sizes.clone(),
                children: children.iter().map(|child| child.map_panes(f)).collect(),
            },
        }
    }
}

impl Pane {
    pub(super) fn select(&mut self, slot: Option<Slot>) {
        if self.selected == slot {
            return;
        }
        if let Some(previous) = self.selected.take()
            && self.slots.contains(&previous)
        {
            self.history.retain(|s| s != &previous);
            self.history.push(previous);
        }
        self.selected = slot;
    }

    pub(super) fn repair_selection(&mut self) {
        self.history.retain(|s| self.slots.contains(s));
        if self
            .selected
            .as_ref()
            .is_none_or(|s| !self.slots.contains(s))
        {
            self.selected = self
                .slots
                .iter()
                .find(|s| matches!(s, Slot::Agent(_)))
                .or_else(|| {
                    self.slots
                        .iter()
                        .find(|s| !matches!(s, Slot::PendingAgent(_)))
                })
                .or_else(|| self.slots.first())
                .cloned();
        }
    }

    fn detach(&mut self, index: usize) -> Slot {
        let slot = self.slots.remove(index);
        self.history
            .retain(|s| s != &slot && self.slots.contains(s));
        // The pane goes on showing another tab.
        if self.selected.as_ref().is_none_or(|shown| *shown == slot) {
            self.selected = self
                .history
                .pop()
                .or_else(|| self.slots.get(index).or_else(|| self.slots.last()).cloned());
        }
        slot
    }
}

fn normalize(sizes: &mut [f64]) {
    let total: f64 = sizes.iter().sum();
    let n = sizes.len() as f64;
    if !total.is_finite() || total <= 0.0 {
        sizes.fill(1.0 / n);
        return;
    }
    for size in sizes.iter_mut() {
        *size /= total;
    }
    // Redistribute only the deficit of undersized children, preserving relative
    // proportions above the floor. Wide groups must still sum to one.
    let floor = 0.05_f64.min(0.5 / n);
    if sizes.iter().any(|s| *s < floor) {
        let excess: f64 = sizes.iter().map(|s| (s - floor).max(0.0)).sum();
        for size in sizes {
            *size = floor + (*size - floor).max(0.0) * (1.0 - floor * n) / excess;
        }
    }
}

impl SplitNode {
    pub(super) fn leaves(&self) -> impl Iterator<Item = &Pane> {
        let mut stack = vec![self];
        std::iter::from_fn(move || {
            while let Some(node) = stack.pop() {
                match node {
                    Self::Pane(pane) => return Some(pane),
                    Self::Group { children, .. } => stack.extend(children.iter().rev()),
                }
            }
            None
        })
    }

    fn for_each_pane_mut(&mut self, f: &mut impl FnMut(&mut Pane)) {
        match self {
            Self::Pane(p) => f(p),
            Self::Group { children, .. } => {
                for child in children {
                    child.for_each_pane_mut(f);
                }
            }
        }
    }

    fn id(&self) -> u64 {
        match self {
            Self::Pane(p) => p.id,
            Self::Group { id, .. } => *id,
        }
    }

    pub(super) fn pane(&self, target: u64) -> Option<&Pane> {
        match self.pane_node(target)? {
            Self::Pane(pane) => Some(pane),
            Self::Group { .. } => None,
        }
    }

    fn pane_node(&self, target: u64) -> Option<&Self> {
        match self {
            Self::Pane(pane) => (pane.id == target).then_some(self),
            Self::Group { children, .. } => children.iter().find_map(|c| c.pane_node(target)),
        }
    }

    fn node_mut(&mut self, target: u64) -> Option<&mut Self> {
        if self.id() == target {
            return Some(self);
        }
        match self {
            Self::Pane(_) => None,
            Self::Group { children, .. } => children.iter_mut().find_map(|c| c.node_mut(target)),
        }
    }

    fn max_id(&self) -> u64 {
        match self {
            Self::Pane(p) => p.id,
            Self::Group { id, children, .. } => {
                children.iter().map(Self::max_id).fold(*id, u64::max)
            }
        }
    }

    fn depth(&self) -> usize {
        match self {
            Self::Pane(_) => 1,
            Self::Group { children, .. } => 1 + children.iter().map(Self::depth).max().unwrap_or(0),
        }
    }

    fn split(&mut self, target: u64, axis: SplitDirection, new_id: u64, depth: usize) -> bool {
        let new_pane = || {
            Self::Pane(Pane {
                id: new_id,
                ..Default::default()
            })
        };
        match self {
            Self::Pane(p) if p.id == target && depth < MAX_DEPTH => {
                let old = std::mem::take(p);
                *self = Self::Group {
                    id: new_id + 1,
                    direction: axis,
                    children: vec![Self::Pane(old), new_pane()],
                    sizes: vec![0.5, 0.5],
                };
                true
            }
            Self::Group {
                children,
                direction,
                sizes,
                ..
            } => {
                if *direction == axis
                    && let Some(i) = children.iter().position(|c| c.id() == target)
                {
                    children.insert(i + 1, new_pane());
                    sizes[i] /= 2.0;
                    sizes.insert(i + 1, sizes[i]);
                    normalize(sizes);
                    return true;
                }
                children
                    .iter_mut()
                    .any(|c| c.split(target, axis, new_id, depth + 1))
            }
            _ => false,
        }
    }

    // Upstream prefers the previous sibling's last leaf, then the next one's first.
    fn remove(&mut self, target: u64) -> Option<(Pane, u64)> {
        let Self::Group {
            children, sizes, ..
        } = self
        else {
            return None;
        };
        let Some(i) = children.iter().position(|c| c.id() == target) else {
            return children.iter_mut().find_map(|c| c.remove(target));
        };
        let Self::Pane(removed) = children.remove(i) else {
            unreachable!()
        };
        let fallback = if i > 0 {
            children[i - 1].leaves().last()
        } else {
            children[0].leaves().next()
        }?
        .id;
        sizes.remove(i);
        if children.len() == 1 {
            *self = children.remove(0);
        } else {
            normalize(sizes);
        }
        Some((removed, fallback))
    }

    pub(super) fn validate(&mut self, ids: &mut BTreeSet<u64>, depth: usize) -> bool {
        if depth > MAX_DEPTH || !ids.insert(self.id()) {
            return false;
        }
        if let Self::Group {
            sizes, children, ..
        } = self
        {
            if children.len() < 2 || children.len() != sizes.len() {
                return false;
            }
            normalize(sizes);
            return children.iter_mut().all(|c| c.validate(ids, depth + 1));
        }
        true
    }
}

impl WorkspaceLayout {
    /// Leaves in display order, paired with whether each has keyboard focus.
    pub fn panes(&self) -> impl Iterator<Item = (&Pane, bool)> {
        self.root
            .leaves()
            .map(|p| (p, self.focused_pane_id == p.id))
    }

    pub fn focused(&self) -> &Pane {
        self.root.pane(self.focused_pane_id).expect("focused leaf")
    }

    pub(super) fn pane_mut(&mut self, id: u64) -> Option<&mut Pane> {
        match self.root.node_mut(id)? {
            SplitNode::Pane(pane) => Some(pane),
            _ => None,
        }
    }

    pub(crate) fn focused_mut(&mut self) -> &mut Pane {
        self.pane_mut(self.focused_pane_id).expect("focused leaf")
    }

    pub(super) fn remove_pane(&mut self, id: u64) -> Option<Pane> {
        let (removed, fallback) = self.root.remove(id)?;
        if id == self.focused_pane_id {
            self.focused_pane_id = fallback;
        }
        // A later pane may reuse the id.
        self.side_pane_id.take_if(|side| *side == id);
        Some(removed)
    }

    /// Prune only panes that lost their last tab. A workspace's implicit
    /// empty composer can already occupy a pane without any explicit slots.
    pub(crate) fn update_panes(&mut self, mut update: impl FnMut(&mut Pane)) -> Vec<u64> {
        let mut emptied = Vec::new();
        self.root.for_each_pane_mut(&mut |pane| {
            let occupied = !pane.slots.is_empty();
            update(pane);
            pane.repair_selection();
            if occupied && pane.slots.is_empty() {
                emptied.push(pane.id);
            }
        });
        for &id in &emptied {
            self.remove_pane(id);
        }
        emptied
    }

    pub(super) fn prune_empty(&mut self) {
        // Beside the side pane alone, an empty one is where the draft without a tab shows.
        let only_side = self
            .root
            .leaves()
            .all(|p| p.slots.is_empty() || Some(p.id) == self.side_pane_id);
        let empty: Vec<_> = self
            .root
            .leaves()
            .filter(|p| p.slots.is_empty())
            .map(|p| p.id)
            .skip(usize::from(only_side))
            .collect();
        for id in empty {
            self.remove_pane(id);
        }
    }
}

// Normalized bounds, indexed by horizontal and vertical axis.
#[derive(Clone, Copy)]
struct Bounds {
    start: [f64; 2],
    end: [f64; 2],
}

impl SplitNode {
    fn bounds(&self, area: Bounds, panes: &mut Vec<(u64, Bounds)>) {
        match self {
            Self::Pane(p) => panes.push((p.id, area)),
            Self::Group {
                direction,
                children,
                sizes,
                ..
            } => {
                let axis = usize::from(*direction == SplitDirection::Vertical);
                let mut child_area = area;
                for (child, size) in children.iter().zip(sizes) {
                    child_area.end[axis] =
                        child_area.start[axis] + size * (area.end[axis] - area.start[axis]);
                    child.bounds(child_area, panes);
                    child_area.start[axis] = child_area.end[axis];
                }
            }
        }
    }
}

impl WorkspaceLayout {
    fn adjacent(&self, direction: PaneDirection) -> Option<u64> {
        use PaneDirection::*;
        let mut panes = Vec::new();
        self.root.bounds(
            Bounds {
                start: [0.; 2],
                end: [1.; 2],
            },
            &mut panes,
        );
        let &(_, current) = panes.iter().find(|(id, _)| *id == self.focused_pane_id)?;
        let axis = usize::from(matches!(direction, Up | Down));
        let cross = 1 - axis;
        panes
            .into_iter()
            .filter_map(|(id, area)| {
                let primary = match direction {
                    Left | Up => current.start[axis] - area.end[axis],
                    Right | Down => area.start[axis] - current.end[axis],
                };
                if id == self.focused_pane_id || primary < -1e-6 {
                    return None;
                }
                // A signed gap ranks separated panes by distance, overlapping ones
                // by greatest overlap, then nearest perpendicular center.
                let gap = current.start[cross].max(area.start[cross])
                    - current.end[cross].min(area.end[cross]);
                let center = ((current.start[cross] + current.end[cross])
                    - (area.start[cross] + area.end[cross]))
                    .abs();
                Some((primary, gap, center, id))
            })
            .min_by(|a, b| a.partial_cmp(b).expect("finite normalized bounds"))
            .map(|v| v.3)
    }
}

impl State {
    pub fn selected_workspace_layout(&self) -> Option<&WorkspaceLayout> {
        self.workspace_tabs.get(&self.selected_workspace)
    }

    // Explorer is separate from the workspace split tree.
    pub(crate) fn can_maximize_pane(&self) -> bool {
        !self.focus_mode()
            && self
                .selected_workspace_layout()
                .is_some_and(|l| matches!(l.root, SplitNode::Group { .. }))
    }

    pub(crate) fn maximized_pane(&self) -> Option<&SplitNode> {
        let (ws, id) = self.layout.maximized_pane.as_ref()?;
        if ws != &self.selected_workspace || !self.can_maximize_pane() {
            return None;
        }
        let layout = self.selected_workspace_layout()?;
        if layout.focused_pane_id != *id {
            return None;
        }
        layout.root.pane_node(*id)
    }

    pub(crate) fn toggle_pane_maximized(&mut self, id: u64) {
        if self.can_maximize_pane()
            && self
                .selected_workspace_layout()
                .is_some_and(|l| l.focused_pane_id == id)
        {
            self.layout.maximized_pane = (self.maximized_pane().map(SplitNode::id) != Some(id))
                .then(|| (self.selected_workspace.clone(), id));
        }
    }

    pub fn visible_agent_ids(&self) -> impl Iterator<Item = &str> {
        self.selected_workspace_layout()
            .into_iter()
            .flat_map(|layout| self.maximized_pane().unwrap_or(&layout.root).leaves())
            .filter_map(|p| p.selected.as_ref()?.listed_agent())
    }

    pub(super) fn reconcile_maximized_pane(&mut self) {
        if let Some((ws, _)) = &self.layout.maximized_pane
            && ws == &self.selected_workspace
            && self.maximized_pane().is_none()
        {
            self.layout.maximized_pane = None;
        }
    }

    pub(crate) fn pane_changed(&mut self) {
        self.history_controls.reopening = None;
        self.reconcile_pane_focus();
    }

    // A directory update can select the restored agent before its refresh reply arrives.
    // Only explicit navigation cancels the pending history request.
    pub(super) fn reconcile_pane_focus(&mut self) {
        self.tab_actions = Default::default();
        self.tab_drag = None;
        self.open_menu = None;
        self.compose.pending_selection = None;
        self.layout.dirty = true;
        self.restore_workspace_tab();
        self.sync_composer_owner();
        self.notify_selected_agent();
        self.notify_plugin_workspace();
    }

    /// Only Right and Down create panes. Other directions leave state unchanged.
    pub fn split_pane(&mut self, direction: PaneDirection) -> bool {
        let axis = match direction {
            PaneDirection::Right => SplitDirection::Horizontal,
            PaneDirection::Down => SplitDirection::Vertical,
            _ => return false,
        };
        let workspace = self.selected_workspace.clone();
        let Some(layout) = self.workspace_tabs.get_mut(&workspace) else {
            return false;
        };
        let max = layout.root.max_id();
        if max > u64::MAX - 2 || !layout.root.split(layout.focused_pane_id, axis, max + 1, 1) {
            return false;
        }
        self.keep_implicit_composer();
        // The new id may have belonged to a closed pane; do not inherit its density (#549).
        self.forget_pane_toolbar_density(&workspace, max + 1);
        self.focus_new_pane(max + 1);
        open_new_agent_tab(self);
        self.notify_selected_agent();
        true
    }

    /// Leaves the focused pane for one that has no tab yet.
    fn focus_new_pane(&mut self, id: u64) {
        self.workspace_tabs
            .get_mut(&self.selected_workspace)
            .unwrap()
            .focused_pane_id = id;
        self.selected_agent.clear();
        self.tab_actions = Default::default();
        self.tab_drag = None;
    }

    /// The pane at the workspace's right edge where supporting views open, made when there is
    /// none (upstream `ensureSidePane`). A new one is empty: the caller gives it a tab.
    pub(super) fn ensure_side_pane(&mut self) -> Option<u64> {
        let workspace = self.selected_workspace.clone();
        let layout = self.workspace_tabs.entry(workspace.clone()).or_default();
        if let Some(id) = layout.side_pane_id {
            return Some(id);
        }
        let max = layout.root.max_id();
        if max > u64::MAX - 2 || layout.root.depth() >= MAX_DEPTH {
            return None;
        }
        self.keep_implicit_composer();
        self.forget_pane_toolbar_density(&workspace, max + 1);
        let layout = self.workspace_tabs.get_mut(&workspace)?;
        let main = std::mem::replace(&mut layout.root, SplitNode::Pane(Pane::default()));
        layout.root = SplitNode::Group {
            id: max + 2,
            direction: SplitDirection::Horizontal,
            children: vec![
                main,
                SplitNode::Pane(Pane {
                    id: max + 1,
                    ..Default::default()
                }),
            ],
            sizes: vec![0.7, 0.3],
        };
        layout.side_pane_id = Some(max + 1);
        self.layout.dirty = true;
        Some(max + 1)
    }

    /// Focuses the side pane for a tab about to open there. One that is open already shows where
    /// it is, and a narrow window has no room beside (upstream `openWorkspaceTargetAtLocation`).
    pub(crate) fn focus_side_pane_for(&mut self, tab: &Slot) {
        if self.narrow_window.get() == Some(true) || self.selected_workspace().is_none() {
            return;
        }
        let open = |slot: &Slot| {
            slot == tab || slot.agent_id().is_some() && slot.agent_id() == tab.agent_id()
        };
        let layout = self.selected_workspace_layout();
        if layout.is_some_and(|l| l.panes().any(|(pane, _)| pane.slots.iter().any(open))) {
            return;
        }
        self.remember_workspace_tab();
        let Some(id) = self.ensure_side_pane() else {
            return;
        };
        let layout = &self.workspace_tabs[&self.selected_workspace];
        if layout
            .root
            .pane(id)
            .is_some_and(|pane| !pane.slots.is_empty())
        {
            self.focus_pane(id);
        } else {
            self.focus_new_pane(id);
            self.notify_selected_agent();
        }
    }

    /// Focuses the side pane with the tab in it, taking an open tab there from its pane.
    pub(crate) fn move_to_side_pane(&mut self, tab: &Slot) {
        self.focus_side_pane_for(tab);
        let owner = self.selected_workspace_layout().and_then(|layout| {
            let (pane, _) = layout.panes().find(|(pane, _)| pane.slots.contains(tab))?;
            Some((pane.id, pane.slots.iter().position(|slot| slot == tab)?))
        });
        let Some((source, index)) = owner else {
            return;
        };
        if self.narrow_window.get() == Some(true) {
            return;
        }
        let Some(side) = self.ensure_side_pane().filter(|side| *side != source) else {
            return;
        };
        let workspace = self.selected_workspace.clone();
        let layout = self.workspace_tabs.get_mut(&workspace).unwrap();
        let pane = layout.pane_mut(source).expect("owner pane");
        let slot = pane.detach(index);
        let emptied = pane.slots.is_empty();
        if emptied {
            layout.remove_pane(source);
        }
        layout.focused_pane_id = side;
        let pane = layout.focused_mut();
        pane.slots.push(slot.clone());
        pane.select(Some(slot));
        if emptied {
            self.forget_pane_toolbar_density(&workspace, source);
        }
        self.pane_changed();
    }

    /// Gives the composer of a pane without tabs one of its own, so that it stays with the pane.
    fn keep_implicit_composer(&mut self) {
        let layout = self.selected_workspace_layout();
        if layout.is_some_and(|layout| layout.focused().slots.is_empty()) {
            let key = ComposerDraftKey::empty_workspace(&self.selected_workspace);
            if !self.compose.creating.contains_key(&key) && !self.pristine_draft(&key) {
                let mut draft = self.compose.drafts.remove(&key);
                if let Some(draft) = &mut draft {
                    // A pending reply still targets the implicit workspace key.
                    draft.controls_model = None;
                }
                let attachments = self.compose.attachments.remove(&key);
                open_draft_tab(self, draft);
                let owner = self.selected_composer_key().unwrap();
                if self.compose.fullscreen_owners.remove(&key) {
                    self.compose.fullscreen_owners.insert(owner.clone());
                }
                if let Some(mut editor) = self.parked_composers.remove(&key) {
                    editor.focused = self.composer.focused;
                    self.composer = editor;
                    self.composer_drafts.remove(&key);
                } else if let Some(text) = self.composer_drafts.remove(&key) {
                    self.composer.replace_text(text);
                }
                if let Some(attachments) = attachments {
                    self.compose.attachments.insert(owner, attachments);
                }
            }
        }
    }

    pub fn focus_pane(&mut self, id: u64) -> bool {
        if self.chats.contains(id) {
            return self.focus_chat(id);
        }
        let Some(layout) = self.workspace_tabs.get_mut(&self.selected_workspace) else {
            return false;
        };
        if id == layout.focused_pane_id || layout.root.pane(id).is_none() {
            return false;
        }
        layout.focused_pane_id = id;
        self.pane_changed();
        true
    }

    pub fn focus_adjacent_pane(&mut self, direction: PaneDirection) -> bool {
        self.selected_workspace_layout()
            .and_then(|l| l.adjacent(direction))
            .is_some_and(|id| self.focus_pane(id))
    }

    // A Rust new-agent tab can own real work. Only a pristine one stands in
    // for upstream's disposable new_tab.
    fn placeholder(&self, pane: &Pane) -> Option<ComposerDraftKey> {
        let [Slot::Other(WorkspaceTab::NewAgent { id })] = pane.slots.as_slice() else {
            return None;
        };
        let key = ComposerDraftKey::draft_tab(&self.selected_workspace, *id);
        (self.pristine_draft(&key) && !self.compose.creating.contains_key(&key)).then_some(key)
    }

    fn pristine_draft(&self, key: &ComposerDraftKey) -> bool {
        self.composer_is_empty(key)
            && self.compose.drafts.get(key).is_none_or(|d| {
                d.fork.is_none()
                    && d.provider.is_none()
                    && d.model.is_none()
                    && d.thinking_option_id.is_none()
                    && d.mode_id.is_none()
                    && d.options.is_empty()
            })
    }

    pub fn move_active_tab_to_adjacent_pane(&mut self, direction: PaneDirection) -> bool {
        let Some(layout) = self.selected_workspace_layout() else {
            return false;
        };
        let Some(target) = layout.adjacent(direction) else {
            return false;
        };
        let Some(active) = self.active_slot() else {
            return false;
        };
        if matches!(active, Slot::PendingAgent(_)) {
            return false;
        }
        let Some(index) = layout.focused().slots.iter().position(|s| s == &active) else {
            return false;
        };
        if self.placeholder(layout.focused()).is_some() {
            return self.close_pane();
        }
        let placeholder = layout.root.pane(target).and_then(|p| self.placeholder(p));
        let layout = self
            .workspace_tabs
            .get_mut(&self.selected_workspace)
            .unwrap();
        let source = layout.focused_pane_id;
        let slot = layout.focused_mut().detach(index);
        let emptied = layout.focused().slots.is_empty();
        if emptied {
            layout.remove_pane(source);
        }
        layout.focused_pane_id = target;
        let pane = layout.focused_mut();
        if let Some(key) = placeholder {
            pane.slots.clear();
            self.compose.forget_draft(&key);
            self.parked_composers.remove(&key);
            self.compose.fullscreen_owners.remove(&key);
        }
        pane.slots.push(slot.clone());
        pane.select(Some(slot));
        if emptied {
            let ws = self.selected_workspace.clone();
            self.forget_pane_toolbar_density(&ws, source);
        }
        self.pane_changed();
        true
    }

    pub fn close_pane(&mut self) -> bool {
        let Some(layout) = self.selected_workspace_layout() else {
            return false;
        };
        if layout.panes().nth(1).is_none() {
            return false;
        }
        let placeholder = self.placeholder(layout.focused());
        if placeholder.is_none() && !layout.focused().slots.is_empty() {
            return crate::tab_menu::request_pane_close(self);
        }
        let workspace = self.selected_workspace.clone();
        let removed = {
            let layout = self.workspace_tabs.get_mut(&workspace).unwrap();
            layout.remove_pane(layout.focused_pane_id)
        };
        if let Some(pane) = removed {
            self.forget_pane_toolbar_density(&workspace, pane.id);
        }
        if let Some(key) = &placeholder {
            self.compose.forget_draft(key);
        }
        self.pane_changed();
        // Switching away from the closed pane parks its editor; release it after the sync.
        if let Some(key) = placeholder {
            self.parked_composers.remove(&key);
            self.compose.fullscreen_owners.remove(&key);
        }
        true
    }

    pub fn resize_split(&mut self, group_id: u64, sizes: &[f64]) -> bool {
        let Some(SplitNode::Group { sizes: current, .. }) = self
            .workspace_tabs
            .get_mut(&self.selected_workspace)
            .and_then(|l| l.root.node_mut(group_id))
        else {
            return false;
        };
        if sizes.len() != current.len() || sizes.iter().any(|s| !s.is_finite()) {
            return false;
        }
        let mut next: Vec<_> = sizes.iter().map(|s| s.max(0.0)).collect();
        normalize(&mut next);
        if *current == next {
            return false;
        }
        *current = next;
        self.layout.dirty = true;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PaneDirection::*;

    const WS: &str = "ws-paseo";
    const A: &str = "agent-claude";
    const B: &str = "agent-review";

    fn focused(s: &State) -> u64 {
        s.selected_workspace_layout().unwrap().focused_pane_id
    }

    fn group(s: &State) -> (u64, &[f64]) {
        let SplitNode::Group { id, sizes, .. } = &s.workspace_tabs[WS].root else {
            panic!()
        };
        (*id, sizes)
    }

    fn two_agents() -> State {
        let mut s = State::default();
        assert!(s.split_pane(Right));
        assert!(s.focus_adjacent_pane(Left));
        assert!(s.move_active_tab_to_adjacent_pane(Right));
        assert_eq!(s.visible_agent_ids().collect::<Vec<_>>(), [B, A]);
        assert_eq!(s.selected_workspace_tabs(), [Slot::Agent(A.into())]);
        s
    }

    #[test]
    fn pane_reconciliation_clears_maximized_id_before_reuse() {
        let mut s = two_agents();
        let id = focused(&s);
        s.toggle_pane_maximized(id);
        assert!(s.maximized_pane().is_some());
        // An archive can complete after the user switches workspaces.
        s.selected_workspace = s.workspaces[1].id.clone();
        s.workspaces[0].agents.retain(|agent| agent.id != A);
        s.reconcile_workspace_tabs();
        s.selected_workspace = WS.into();
        assert!(s.layout.maximized_pane.is_none());
        assert!(s.split_pane(Right));
        assert_eq!(focused(&s), id);
        assert!(s.maximized_pane().is_none());
    }

    #[test]
    fn split_panes_maximize_is_transient_and_workspace_scoped() {
        let mut s = two_agents();
        let id = focused(&s);
        s.toggle_pane_maximized(id);
        assert_eq!(s.visible_agent_ids().collect::<Vec<_>>(), [A]);
        s.workspace_tabs
            .insert("other".into(), s.workspace_tabs[WS].clone());
        s.selected_workspace = "other".into();
        assert!(s.maximized_pane().is_none());
        s.selected_workspace = WS.into();
        assert!(s.maximized_pane().is_some());
        s.toggle_focus_mode();
        assert!(!s.can_maximize_pane());
        s.toggle_focus_mode();
        assert!(s.maximized_pane().is_none());
    }

    #[test]
    fn split_panes_maximize_restores_on_focus_change() {
        let mut s = two_agents();
        let id = focused(&s);
        s.toggle_pane_maximized(id);
        assert!(!s.focus_adjacent_pane(Right));
        assert!(s.maximized_pane().is_some());
        assert!(s.focus_adjacent_pane(Left));
        assert_ne!(focused(&s), id);
        assert!(s.layout.maximized_pane.is_none());

        s.toggle_pane_maximized(focused(&s));
        assert!(s.maximized_pane().is_some());
        select_agent(&mut s, WS, A);
        assert_eq!(focused(&s), id);
        assert!(s.layout.maximized_pane.is_none());

        s.toggle_pane_maximized(id);
        assert!(s.maximized_pane().is_some());
        assert!(s.split_pane(Right));
        assert_ne!(focused(&s), id);
        assert!(s.layout.maximized_pane.is_none());
    }

    #[test]
    fn split_panes_maximize_clears_on_collapse_or_target_removal() {
        for remove_target in [false, true] {
            let mut s = State::default();
            assert!(s.split_pane(Right));
            if remove_target {
                assert!(s.split_pane(Down));
            }
            let id = focused(&s);
            s.toggle_pane_maximized(id);
            assert!(s.maximized_pane().is_some());
            s.workspace_tabs
                .get_mut(WS)
                .unwrap()
                .remove_pane(if remove_target { id } else { 0 })
                .unwrap();
            s.pane_changed();
            assert!(s.layout.maximized_pane.is_none());
            assert_eq!(s.can_maximize_pane(), remove_target);
        }
    }

    #[test]
    fn split_extends_wraps_and_limits_depth() {
        let mut s = State::default();
        assert!(!s.split_pane(Left));
        assert!(!s.close_pane());
        assert!(s.split_pane(Right));
        assert!(s.split_pane(Right));
        assert_eq!(group(&s).1, &[0.5, 0.25, 0.25]);
        for d in [Down, Right, Down] {
            assert!(s.split_pane(d));
        }
        let before = s.workspace_tabs.clone();
        assert!(!s.split_pane(Right));
        assert_eq!(s.workspace_tabs, before);
        assert!(s.split_pane(Down));
        assert_eq!(s.workspace_tabs[WS].panes().count(), 7);
    }

    #[test]
    fn focus_switches_drafts_and_external_selection_finds_owner() {
        let mut s = State::default();
        let left = focused(&s);
        s.selected_composer_mut().replace_text("left");
        assert!(s.split_pane(Right));
        let right = focused(&s);
        assert!(matches!(
            s.active_tab,
            ActiveTab::Other(WorkspaceTab::NewAgent { .. })
        ));
        assert!(s.selected_agent().is_none());
        assert_eq!(s.composer.text, "");
        s.selected_composer_mut().replace_text("right");
        assert!(!s.focus_pane(right));
        assert!(!s.focus_pane(999));
        assert!(s.focus_pane(left));
        assert_eq!(s.composer.text, "left");
        assert!(s.focus_adjacent_pane(Right));
        assert_eq!(s.composer.text, "right");
        assert!(!s.focus_adjacent_pane(Right));
        assert!(!s.move_active_tab_to_adjacent_pane(Up));
        select_workspace(&mut s, "ws-plugins");
        select_agent(&mut s, WS, A);
        assert_eq!(focused(&s), left);
        assert_eq!(s.composer.text, "left");
        assert!(s.focus_pane(right));
        assert_eq!(s.composer.text, "right");
        assert_eq!(s.workspace_tabs[WS].panes().filter(|(_, f)| *f).count(), 1);
    }

    #[test]
    fn split_panes_keep_each_composer_caret_and_undo() {
        let mut s = State::default();
        let left = focused(&s);
        s.selected_composer_mut().insert("left");
        s.selected_composer_mut().set_caret(2);
        assert!(s.split_pane(Right));
        let right = focused(&s);
        assert_eq!(s.composer.text, "");
        s.selected_composer_mut().insert("right");
        assert!(s.focus_pane(left));
        assert_eq!(s.composer.text, "left");
        assert_eq!((s.composer.anchor, s.composer.focus), (2, 2));
        s.composer.undo();
        assert_eq!(s.composer.text, "");
        assert!(s.focus_pane(right));
        assert_eq!(s.composer.text, "right");
        s.composer.undo();
        assert_eq!(s.composer.text, "");
    }

    #[test]
    fn split_panes_keep_fullscreen_per_pane() {
        let mut s = State::default();
        let left = focused(&s);
        s.compose.fullscreen = true;
        assert!(s.split_pane(Right));
        let right = focused(&s);
        assert!(!s.compose.fullscreen);
        assert!(s.focus_pane(left));
        assert!(s.compose.fullscreen);
        assert!(s.focus_pane(right));
        assert!(!s.compose.fullscreen);
    }

    #[test]
    fn externally_replaced_parked_draft_wins_over_parked_editor() {
        let mut s = State::default();
        let left = focused(&s);
        s.selected_composer_mut().insert("left");
        s.selected_composer_mut().set_caret(2);
        assert!(s.split_pane(Right));
        let left_key = ComposerDraftKey::new(WS, A);
        s.set_composer_text(&left_key, "x".to_owned());
        assert!(s.focus_pane(left));
        assert_eq!(s.composer.text, "x");
        assert_eq!((s.composer.anchor, s.composer.focus), (1, 1));
    }

    #[test]
    fn split_moves_implicit_draft_editing_state_to_its_tab() {
        let mut s = State::default();
        let mut rows = s.workspaces.clone();
        rows[0].agents.clear();
        s.replace_live_workspaces(rows);
        let left = focused(&s);
        let old_key = s.selected_composer_key().unwrap();
        assert_eq!(old_key, ComposerDraftKey::empty_workspace(WS));
        s.selected_composer_mut().insert("draft");
        s.selected_composer_mut().set_caret(2);
        s.compose.fullscreen = true;
        assert!(s.split_pane(Right));
        let new_key = match s.workspace_tabs[WS]
            .root
            .pane(left)
            .unwrap()
            .selected
            .clone()
        {
            Some(Slot::Other(WorkspaceTab::NewAgent { id })) => ComposerDraftKey::draft_tab(WS, id),
            other => panic!("unexpected left pane selection: {other:?}"),
        };
        assert_eq!(s.parked_composers[&new_key].text, "draft");
        assert!(s.compose.fullscreen_owners.contains(&new_key));
        assert!(!s.parked_composers.contains_key(&old_key));
        assert!(!s.compose.fullscreen_owners.contains(&old_key));
        assert_eq!(s.composer.text, "");
        assert!(s.focus_pane(left));
        assert_eq!(s.composer.text, "draft");
        assert_eq!((s.composer.anchor, s.composer.focus), (2, 2));
        assert!(s.compose.fullscreen);
        s.composer.undo();
        assert_eq!(s.composer.text, "");
    }

    #[test]
    fn discarded_placeholder_releases_parked_editor_and_fullscreen() {
        let mut s = State::default();
        assert!(s.split_pane(Right));
        let right = focused(&s);
        let key = s.selected_composer_key().unwrap();
        assert!(key.is_draft());
        s.compose.fullscreen = true;
        assert!(s.focus_adjacent_pane(Left));
        assert!(s.parked_composers.contains_key(&key));
        assert!(s.compose.fullscreen_owners.contains(&key));
        assert!(s.focus_pane(right));
        assert!(s.close_pane());
        assert!(!s.parked_composers.contains_key(&key));
        assert!(!s.compose.fullscreen_owners.contains(&key));

        let mut s = State::default();
        assert!(s.split_pane(Right));
        let key = s.selected_composer_key().unwrap();
        assert!(key.is_draft());
        s.compose.fullscreen = true;
        assert!(s.focus_adjacent_pane(Left));
        assert!(s.parked_composers.contains_key(&key));
        assert!(s.compose.fullscreen_owners.contains(&key));
        assert!(s.move_active_tab_to_adjacent_pane(Right));
        assert!(!s.parked_composers.contains_key(&key));
        assert!(!s.compose.fullscreen_owners.contains(&key));
    }

    #[test]
    fn resize_changes_geometric_neighbour_and_clamps() {
        let mut s = State::default();
        let left = focused(&s);
        s.split_pane(Right);
        let top = focused(&s);
        s.split_pane(Down);
        let bottom = focused(&s);
        let SplitNode::Group { children, .. } = &s.workspace_tabs[WS].root else {
            panic!()
        };
        let id = children[1].id();
        assert!(!s.resize_split(id, &[1.]));
        assert!(!s.resize_split(top, &[1., 2.]));
        assert!(!s.resize_split(id, &[1., f64::NAN]));
        assert!(s.resize_split(id, &[1., 3.]));
        assert!(s.focus_pane(left));
        assert!(s.focus_adjacent_pane(Right));
        assert_eq!(focused(&s), bottom);
        assert!(s.focus_adjacent_pane(Up));
        assert_eq!(focused(&s), top);
        assert!(s.focus_adjacent_pane(Down));
        assert!(s.resize_split(id, &[1., 0.]));
        assert!(s.focus_adjacent_pane(Left));
        assert!(s.focus_adjacent_pane(Right));
        assert_eq!(focused(&s), top);
        let SplitNode::Group { sizes, .. } = s
            .workspace_tabs
            .get_mut(WS)
            .unwrap()
            .root
            .node_mut(id)
            .unwrap()
        else {
            panic!()
        };
        assert!((sizes[0] - 0.95).abs() < 1e-12);
        assert!((sizes[1] - 0.05).abs() < 1e-12);
        assert!((sizes.iter().sum::<f64>() - 1.).abs() < 1e-12);
    }

    #[test]
    fn move_preserves_recent_selection_and_collapses_empty_source() {
        let mut s = State::default();
        open_plugin_panel_tab(&mut s, "p", "panel");
        let panel = s.active_tab.clone();
        select_agent(&mut s, WS, A);
        s.split_pane(Right);
        s.focus_adjacent_pane(Left);
        assert!(s.move_active_tab_to_adjacent_pane(Right));
        assert!(s.focus_adjacent_pane(Left));
        assert_eq!(s.active_tab, panel);
        assert!(s.focus_adjacent_pane(Right));
        assert!(s.move_active_tab_to_adjacent_pane(Left));
        assert_eq!(s.workspace_tabs[WS].panes().count(), 1);
        assert_eq!(s.selected_agent, A);
        assert_eq!(
            s.selected_workspace_tabs().last(),
            Some(&Slot::Agent(A.into()))
        );
        assert!(s.split_pane(Down));
        assert!(s.move_active_tab_to_adjacent_pane(Up));
        assert_eq!(s.selected_workspace_tabs().len(), 3);
    }

    #[test]
    fn close_pane_removes_placeholder_immediately_and_protects_last_pane() {
        let mut s = State::default();
        let original = s.selected_workspace_tabs().to_vec();
        assert!(s.split_pane(Down));
        assert!(s.close_pane());
        assert_eq!(s.selected_workspace_tabs(), original);
        assert!(!s.close_pane());
        assert_eq!(s.selected_workspace_tabs(), original);
    }

    #[test]
    fn close_last_tab_collapses_and_navigation_stays_local() {
        let mut s = two_agents();
        assert!(s.select_adjacent_workspace_tab(1));
        assert_eq!(s.selected_agent, A);
        assert!(s.close_active_tab());
        assert_eq!(s.workspace_tabs[WS].panes().count(), 1);
        assert_eq!(s.selected_agent, B);
        s.split_pane(Down);
        assert!(s.close_active_tab());
        assert_eq!(s.workspace_tabs[WS].panes().count(), 1);
        assert_eq!(s.selected_agent, B);
    }

    #[test]
    fn reconcile_routes_new_agents_and_prunes_departures() {
        let mut s = two_agents();
        let right = focused(&s);
        let mut rows = s.workspaces.clone();
        rows[0].agents.push(AgentSession {
            id: "new".into(),
            ..Default::default()
        });
        s.replace_live_workspaces(rows.clone());
        assert_eq!(
            s.selected_workspace_tabs(),
            [Slot::Agent(A.into()), Slot::Agent("new".into())]
        );
        select_workspace(&mut s, "ws-plugins");
        rows[0].agents.push(AgentSession {
            id: "inactive".into(),
            ..Default::default()
        });
        s.replace_live_workspaces(rows.clone());
        select_workspace(&mut s, WS);
        assert_eq!(focused(&s), right);
        assert_eq!(s.selected_workspace_tabs().len(), 2);
        rows[0].agents.retain(|a| a.id == B || a.id == "inactive");
        s.replace_live_workspaces(rows);
        assert_eq!(s.workspace_tabs[WS].panes().count(), 1);
        assert_eq!(s.selected_agent, B);
        assert_eq!(
            s.selected_workspace_tabs(),
            [Slot::Agent(B.into()), Slot::Agent("inactive".into())]
        );
    }

    #[test]
    fn promoted_draft_releases_pending_controls_request() {
        let mut s = State::default();
        let mut rows = s.workspaces.clone();
        rows[0].agents.clear();
        s.replace_live_workspaces(rows);
        s.live_mode = true;
        let old = s.selected_composer_key().unwrap();
        let draft = s.compose.drafts.entry(old.clone()).or_default();
        draft.model = Some("selected".into());
        draft.controls_model = Some(draft.model.clone());
        assert!(s.split_pane(Right));
        assert!(s.focus_adjacent_pane(Left));
        let new = s.selected_composer_key().unwrap();
        assert_ne!(old, new);
        let draft = &s.compose.drafts[&new];
        assert_eq!(draft.model.as_deref(), Some("selected"));
        assert_eq!(draft.controls_model, None);
    }

    #[test]
    fn implicit_empty_composer_survives_split_and_directory_refresh() {
        let mut s = State::default();
        let mut rows = s.workspaces.clone();
        rows[0].agents.clear();
        s.replace_live_workspaces(rows.clone());
        assert!(s.selected_workspace_tabs().is_empty());
        s.selected_composer_mut().replace_text("workspace draft");
        assert!(s.split_pane(Right));
        s.replace_live_workspaces(rows);
        assert!(s.focus_adjacent_pane(Left));
        assert_eq!(s.composer.text, "workspace draft");
        assert!(s.focus_adjacent_pane(Right));
        assert!(s.close_pane());
        assert_eq!(s.composer.text, "workspace draft");
    }

    #[test]
    fn cancelling_close_keeps_implicit_draft_after_agent_arrives() {
        let mut s = State::default();
        let rows = s.workspaces.clone();
        let mut empty = rows.clone();
        empty[0].agents.clear();
        s.replace_live_workspaces(empty);
        s.selected_composer_mut().replace_text("keep me");
        let attachment = composer::ComposerAttachment {
            id: 1,
            name: "note.txt".into(),
            size: 3,
            mime_type: "text/plain".into(),
            kind: composer::AttachmentKind::File {
                path: "note.txt".into(),
                status: composer::UploadStatus::Waiting,
            },
        };
        s.compose.attachments.insert(
            ComposerDraftKey::empty_workspace(WS),
            vec![attachment.clone()],
        );
        assert!(s.split_pane(Right));
        assert!(s.focus_adjacent_pane(Left));
        let ActiveTab::Other(tab) = s.active_tab.clone() else {
            panic!()
        };
        assert!(s.close_pane());
        assert!(s.focus_adjacent_pane(Right));
        assert!(s.focus_adjacent_pane(Left));
        s.replace_live_workspaces(rows);
        assert!(
            s.selected_workspace_tabs()
                .contains(&Slot::Other(tab.clone()))
        );
        select_workspace_tab(&mut s, &tab);
        assert_eq!(s.composer.text, "keep me");
        assert_eq!(
            s.compose.attachments[&s.selected_composer_key().unwrap()],
            [attachment]
        );
    }

    #[test]
    fn directory_removal_projects_browser_without_changing_focus() {
        for split in [false, true] {
            let mut s = if split {
                two_agents()
            } else {
                State::default()
            };
            let pane = focused(&s);
            s.open_browser_tab(None);
            let browser = s.active_tab.clone();
            select_agent(&mut s, WS, A);
            let mut rows = s.workspaces.clone();
            rows[0].agents.retain(|a| split && a.id == B);
            s.replace_live_workspaces(rows);
            assert_eq!(focused(&s), pane);
            assert_eq!(s.active_tab, browser);
            assert!(s.selected_agent.is_empty());
            assert_eq!(s.composer_owner, s.selected_composer_key());
        }
    }

    #[test]
    fn failed_archive_returns_to_original_pane_without_stealing_focus() {
        let mut s = two_agents();
        let right = focused(&s);
        open_plugin_panel_tab(&mut s, "p", "panel");
        let (tx, _rx) = std::sync::mpsc::channel();
        s.live_mode = true;
        s.bridge_commands = Some(tx);
        assert!(crate::tab_menu::close(&mut s, Slot::Agent(A.into())));
        assert!(s.focus_adjacent_pane(Left));
        s.finish_tab_archive(A, Some("failed".into()));
        assert_eq!(s.selected_agent, B);
        assert_eq!(s.selected_workspace_tabs(), [Slot::Agent(B.into())]);
        open_plugin_panel_tab(&mut s, "p", "panel");
        assert_eq!(focused(&s), right);
        assert_eq!(s.selected_workspace_tabs().len(), 2);
        assert_eq!(s.selected_workspace_tabs()[0], Slot::Agent(A.into()));
    }

    #[test]
    fn late_creation_replaces_an_unfocused_draft_in_place() {
        let mut s = State::default();
        s.split_pane(Right);
        let right = focused(&s);
        let key = s.selected_composer_key().unwrap();
        s.focus_adjacent_pane(Left);
        composer::agent_created(&mut s, WS, &key.agent_id, "created");
        assert_eq!(
            s.workspace_tabs[WS].panes().last().unwrap().0.slots,
            [Slot::PendingAgent("created".into())]
        );
        let mut rows = s.workspaces.clone();
        rows[0].agents.push(AgentSession {
            id: "created".into(),
            ..Default::default()
        });
        s.replace_live_workspaces(rows);
        assert_eq!(s.selected_agent, A);
        assert_eq!(s.selected_workspace_tabs().len(), 2);
        assert_eq!(s.visible_agent_ids().collect::<Vec<_>>(), [A, "created"]);
        select_agent(&mut s, WS, "created");
        assert_eq!(focused(&s), right);
        assert_eq!(s.selected_workspace_tabs(), [Slot::Agent("created".into())]);
    }
}
