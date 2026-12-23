use crate::metrics::ClaudeResultMeter;
use crate::wire::{
    ClaudeAssistantMessage, ClaudeInboundFrame, ClaudeResultMessage, ClaudeResultSubtype,
    ClaudeStreamEvent, ClaudeSystemInit, ClaudeUserOutputMessage, json_map_to_btree,
};
use paseo_protocol::OptionalNullable;
use paseo_protocol::{
    AgentMode, AgentPermissionRequest, AgentStreamEvent, AgentTimelineItem, AgentUsage,
    CompactionStatus, CompactionTrigger, McpToolIdentity, NotificationLevel, PermissionRequestKind,
    ToolCallDetail, ToolCallStatus,
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

const INTERRUPTED_TURN_REASON: &str = "Turn interrupted";
const DEFAULT_STREAM_MESSAGE_ID: &str = "claude-message";
const MAX_RETIRED_CANCELED_TURNS: usize = 4;
const MAX_RETIRED_MESSAGE_IDS_PER_TURN: usize = 32;
const MAX_GENERATION_MEMBERSHIP_REPLAYS: usize = 32;
const MAX_OWNERSHIP_CONSUMED_REPLAY_TURNS: usize = 32;
const MAX_CANCELED_TOOL_EVIDENCE: usize = 64;
const MAX_SETTLED_TOOL_REPLAYS: usize = 64;

pub(crate) const PROVIDER: &str = "claude";

/// A Claude account limit, independent of per-turn context usage.
#[derive(Clone, Debug, PartialEq)]
pub struct ObservedUsageWindow {
    pub id: &'static str,
    pub used_pct: f64,
    pub resets_at_ms: Option<i64>,
}

pub(crate) fn rate_limit_usage(info: &Value) -> Vec<ObservedUsageWindow> {
    fn valid_numbers(value: &Value) -> bool {
        ["utilization", "resetsAt"].iter().all(|key| {
            value
                .get(key)
                .is_none_or(|v| v.as_f64().is_some_and(f64::is_finite))
        })
    }
    fn window(name: &str, value: &Value) -> Option<ObservedUsageWindow> {
        let id = match name {
            "five_hour" => "five_hour",
            "seven_day" => "weekly",
            _ => return None,
        };
        let utilization = value.get("utilization")?.as_f64()?;
        if !valid_numbers(value) {
            return None;
        }
        Some(ObservedUsageWindow {
            id,
            used_pct: (utilization * 10_000.0).round() / 100.0,
            resets_at_ms: value["resetsAt"].as_f64().map(|s| (s * 1000.0) as i64),
        })
    }
    if !info.is_object()
        || !valid_numbers(info)
        || info.get("rateLimitType").is_some_and(|v| !v.is_string())
        || info.get("unifiedWindows").is_some_and(|v| !v.is_object())
    {
        return Vec::new();
    }
    let mut windows = Vec::new();
    if let Some(unified) = info["unifiedWindows"].as_object() {
        windows.extend(unified.iter().filter_map(|(key, value)| window(key, value)));
    }
    if let Some(top) = info["rateLimitType"]
        .as_str()
        .and_then(|key| window(key, info))
        && !windows.iter().any(|w| w.id == top.id)
    {
        windows.push(top);
    }
    windows
}

/// Upstream `readClaudeMcpTool`: reads a configured server name or splits at the first `__`.
fn read_claude_mcp_tool(tool_name: &str, server_names: &[String]) -> Option<Box<McpToolIdentity>> {
    let qualified = tool_name.strip_prefix("mcp__")?;
    let mut configured: Option<(&str, usize)> = None;
    for server in server_names {
        let prefix = claude_mcp_server_prefix(server);
        if qualified.starts_with(&prefix)
            && configured.is_none_or(|(_, length)| prefix.len() > length)
        {
            configured = Some((server, prefix.len()));
        }
    }
    if let Some((server, length)) = configured {
        let tool = &qualified[length..];
        return (!tool.is_empty()).then(|| {
            Box::new(McpToolIdentity {
                server: server.to_owned(),
                tool: tool.to_owned(),
            })
        });
    }
    let separator = qualified.find("__")?;
    let tool = &qualified[separator + 2..];
    (separator > 0 && !tool.is_empty()).then(|| {
        Box::new(McpToolIdentity {
            server: qualified[..separator].to_owned(),
            tool: tool.to_owned(),
        })
    })
}

fn claude_mcp_server_prefix(server: &str) -> String {
    let mut prefix = String::new();
    for unit in server.encode_utf16() {
        let character = char::from_u32(u32::from(unit)).unwrap_or('_');
        if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
            prefix.push(character);
        } else {
            prefix.push('_');
        }
    }
    prefix.push_str("__");
    prefix
}

fn timeline(item: AgentTimelineItem, turn_id: Option<String>) -> AgentStreamEvent {
    AgentStreamEvent::Timeline {
        provider: PROVIDER.to_string(),
        item: Box::new(item),
        turn_id,
        turn_metrics: None,
    }
}

/// Parent and child streams each have independent timeline, tool and usage state.
pub struct ClaudeEventTranslator {
    pub(crate) image_store: Option<crate::ProviderImageStore>,
    mcp_server_names: Vec<String>,
    subagents: crate::subagents::Tracker,
    session_id: Option<String>,
    configured_model: Option<String>,
    current_mode: Option<String>,
    context_max: Option<f64>,
    request_usage: Option<RequestUsage>,
    last_used: Option<f64>,
    result_meter: ClaudeResultMeter,
    compaction_marker_open: bool,
    awaiting_compaction_summary: bool,
    compacted_context_tokens: Option<f64>,
    turn_open: bool,
    active_turn_id: Option<String>,
    tagged_turn_awaiting_init: Option<String>,
    ownership_consumed_turn_ids: HashSet<String>,
    ownership_consumed_turn_order: VecDeque<String>,
    prompt_generation_memberships: BTreeMap<String, u64>,
    pending_interrupts: BTreeMap<String, PendingInterrupt>,
    interruption_records: Vec<TurnInterruption>,
    released_deferred_result_settlement: ReleasedDeferredSettlement,
    assembler: TimelineAssembler,
    pub(crate) tools: HashMap<String, ToolEntry>,
    settled_tool_ids: HashSet<String>,
    settled_tool_order: VecDeque<String>,
    result_cleanup_tool_ids: Vec<String>,
    stream_tool_indexes: HashMap<u64, String>,
    logged_unknown_frames: HashSet<(Option<String>, Option<String>)>,
    awaiting_previous_result: bool,
    seen_stream_event_ids: HashSet<String>,
    emitted_assistant_text: bool,
    turn_generation: u64,
    ordered_prompt_turn_ids: Option<Vec<String>>,
    successor_output_evidence: Option<SuccessorOutputEvidence>,
    retired_canceled_turns: Vec<RetiredCanceledTurn>,
    canceled_tool_evidence: VecDeque<(String, u64)>,
    /// Results so far (upstream `completedResultTurns`): only the first one's whole-request
    /// totals describe the context window.
    completed_result_turns: u64,
}

// Keep the advertised modes in sync with daemon/services/agent/config.rs.
fn claude_modes() -> Vec<AgentMode> {
    let mode = |id: &str, label: &str, description: &str, icon: &str, tier: &str| AgentMode {
        id: id.to_owned(),
        label: label.to_owned(),
        description: Some(description.to_owned()),
        icon: Some(icon.to_owned()),
        color_tier: Some(tier.to_owned()),
        is_unattended: None,
    };
    vec![
        mode(
            "plan",
            "Plan Mode",
            "Analyze the codebase without executing tools or edits",
            "ShieldEllipsis",
            "planning",
        ),
        mode(
            "default",
            "Always Ask",
            "Prompts for permission the first time a tool is used",
            "Shield",
            "safe",
        ),
        mode(
            "acceptEdits",
            "Accept File Edits",
            "Automatically approves edit-focused tools without prompting",
            "ShieldPlus",
            "moderate",
        ),
        mode(
            "auto",
            "Auto mode",
            "Uses a model classifier to review permission prompts automatically",
            "ShieldCheck",
            "moderate",
        ),
    ]
}

#[derive(Default)]
struct RequestUsage {
    input: Option<f64>,
    creation: Option<f64>,
    read: Option<f64>,
    output: Option<f64>,
}

impl RequestUsage {
    fn merge(&mut self, usage: &Value) {
        let count = |key: &str| {
            usage
                .get(key)
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite() && *n >= 0.0)
        };
        self.input = count("input_tokens").or(self.input);
        self.creation = count("cache_creation_input_tokens").or(self.creation);
        self.read = count("cache_read_input_tokens").or(self.read);
        self.output = count("output_tokens").or(self.output);
    }

    fn total(&self) -> Option<f64> {
        let total: f64 = [self.input, self.creation, self.read, self.output]
            .into_iter()
            .flatten()
            .sum();
        (total.is_finite() && total > 0.0).then_some(total)
    }
}

/// The context window a result's turn used (upstream `buildResultUsage`): the last usage
/// iteration's total (`readActiveUsageTokens`), else, for the session's first result only, the
/// result's whole-request totals (`readLegacyResultUsageTokens`), which later results sum over
/// every request of the turn.
fn result_context_window_used_tokens(
    usage: &BTreeMap<String, Value>,
    first_result: bool,
) -> Option<f64> {
    let active = usage
        .get("iterations")
        .and_then(Value::as_array)
        .and_then(|iterations| iterations.iter().rev().find_map(Value::as_object))
        .and_then(|iteration| usage_token_total(|key| iteration.get(key)));
    active.or_else(|| {
        first_result
            .then(|| usage_token_total(|key| usage.get(key)))
            .flatten()
    })
}

/// Upstream `readUsageTokenTotal`: input, cache creation, cache read and output tokens, or
/// nothing when they add up to zero.
fn usage_token_total<'a>(field: impl Fn(&str) -> Option<&'a Value>) -> Option<f64> {
    let total: f64 = [
        "input_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
        "output_tokens",
    ]
    .into_iter()
    .map(|key| {
        field(key)
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
            .unwrap_or(0.0)
    })
    .sum();
    (total > 0.0).then_some(total)
}

#[derive(Debug)]
struct RetiredCanceledTurn {
    turn_id: Option<String>,
    generation: u64,
    message_ids: Vec<String>,
    active_stream_message_id: Option<String>,
    unowned_stream_guard: bool,
}

impl RetiredCanceledTurn {
    fn new(turn_id: Option<String>, generation: u64) -> Self {
        Self {
            turn_id,
            generation,
            message_ids: Vec::new(),
            active_stream_message_id: None,
            unowned_stream_guard: true,
        }
    }

    fn push_message_id(&mut self, message_id: String) {
        if self
            .message_ids
            .iter()
            .any(|retired| retired == &message_id)
        {
            return;
        }
        self.message_ids.push(message_id);
        while self.message_ids.len() > MAX_RETIRED_MESSAGE_IDS_PER_TURN {
            self.message_ids.remove(0);
        }
    }

    fn merge(&mut self, other: RetiredCanceledTurn) {
        if self.turn_id.is_none() {
            self.turn_id = other.turn_id;
        }
        for message_id in other.message_ids {
            self.push_message_id(message_id);
        }
        if self.active_stream_message_id.is_none() {
            self.active_stream_message_id = other.active_stream_message_id;
        }
        self.unowned_stream_guard |= other.unowned_stream_guard;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InterruptionTarget {
    Unspecified,
    Anonymous,
    Explicit(String),
    BoundaryMiss,
}

impl InterruptionTarget {
    fn explicit_turn_id(&self) -> Option<&str> {
        match self {
            Self::Explicit(turn_id) => Some(turn_id.as_str()),
            _ => None,
        }
    }
}

fn interruption_target_matches_turn(target: &InterruptionTarget, turn_id: &str) -> bool {
    match target {
        InterruptionTarget::Unspecified => true,
        InterruptionTarget::Anonymous => false,
        InterruptionTarget::Explicit(target_turn_id) => target_turn_id.as_str() == turn_id,
        InterruptionTarget::BoundaryMiss => false,
    }
}

fn interruption_target_matches_optional_turn(
    target: &InterruptionTarget,
    turn_id: Option<&str>,
) -> bool {
    match target {
        InterruptionTarget::Unspecified => true,
        InterruptionTarget::Anonymous => turn_id.is_none(),
        InterruptionTarget::Explicit(target_turn_id) => {
            turn_id.is_none_or(|turn_id| turn_id == target_turn_id.as_str())
        }
        InterruptionTarget::BoundaryMiss => false,
    }
}

fn interruption_target_matches_turns(target: &InterruptionTarget, turn_ids: &[String]) -> bool {
    if turn_ids.is_empty() {
        return !matches!(target, InterruptionTarget::BoundaryMiss);
    }
    turn_ids
        .iter()
        .any(|turn_id| interruption_target_matches_turn(target, turn_id))
}

#[derive(Clone, Debug)]
struct PendingInterrupt {
    boundary_turn_ids: Option<BTreeSet<String>>,
}

impl PendingInterrupt {
    fn unscoped() -> Self {
        Self {
            boundary_turn_ids: None,
        }
    }

    fn scoped(boundary_turn_ids: BTreeSet<String>) -> Self {
        Self {
            boundary_turn_ids: Some(boundary_turn_ids),
        }
    }

    fn matches_result(&self, turn_ids: &[String], anonymous_result: bool) -> bool {
        let Some(boundary) = &self.boundary_turn_ids else {
            return true;
        };
        if turn_ids.is_empty() {
            return anonymous_result && boundary.is_empty();
        }
        turn_ids.iter().any(|turn_id| boundary.contains(turn_id))
    }

    fn matches_receipt_target(&self, target: &InterruptionTarget) -> bool {
        let Some(boundary) = &self.boundary_turn_ids else {
            return true;
        };
        match target {
            InterruptionTarget::Unspecified => true,
            InterruptionTarget::Anonymous => boundary.is_empty(),
            InterruptionTarget::Explicit(turn_id) => boundary.contains(turn_id),
            InterruptionTarget::BoundaryMiss => false,
        }
    }
}

#[derive(Clone, Debug)]
struct SuccessorOutputEvidence {
    generation: u64,
}

#[derive(Clone, Debug)]
struct DeferredToolOwnership {
    tool_id: String,
    turn_id: Option<String>,
    generation: u64,
    requires_exact_live_boundary: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeferredSettlementDecision {
    Fallback,
    ExplicitPlural,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ReleasedDeferredSettlement {
    None,
    Fallback { turns: Vec<String> },
    FallbackSurvivorFiltered { turns: Vec<String> },
    ExplicitPlural { turns: Vec<String> },
}

impl ReleasedDeferredSettlement {
    pub(crate) fn turns(&self) -> &[String] {
        match self {
            Self::None => &[],
            Self::Fallback { turns }
            | Self::FallbackSurvivorFiltered { turns }
            | Self::ExplicitPlural { turns } => turns,
        }
    }

    #[cfg(test)]
    pub(crate) fn into_turns(self) -> Vec<String> {
        match self {
            Self::None => Vec::new(),
            Self::Fallback { turns }
            | Self::FallbackSurvivorFiltered { turns }
            | Self::ExplicitPlural { turns } => turns,
        }
    }

    pub(crate) fn allows_event_settlement(&self) -> bool {
        match self {
            Self::None => true,
            Self::Fallback { turns } => turns.is_empty(),
            Self::FallbackSurvivorFiltered { .. } | Self::ExplicitPlural { .. } => false,
        }
    }

    fn note(
        &mut self,
        decision: DeferredSettlementDecision,
        additional_turns: Vec<String>,
        additional_survivor_filtered: bool,
    ) {
        let (mut explicit_plural, mut survivor_filtered, mut turns) =
            match std::mem::replace(self, Self::None) {
                Self::None => (false, false, Vec::new()),
                Self::Fallback { turns } => (false, false, turns),
                Self::FallbackSurvivorFiltered { turns } => (false, true, turns),
                Self::ExplicitPlural { turns } => (true, false, turns),
            };
        explicit_plural |= matches!(decision, DeferredSettlementDecision::ExplicitPlural);
        survivor_filtered |= matches!(decision, DeferredSettlementDecision::Fallback)
            && additional_survivor_filtered;
        turns.extend(additional_turns);
        *self = if explicit_plural {
            Self::ExplicitPlural { turns }
        } else if survivor_filtered {
            Self::FallbackSurvivorFiltered { turns }
        } else {
            Self::Fallback { turns }
        };
    }
}

#[derive(Debug)]
struct DeferredResult {
    failure_events: Vec<AgentStreamEvent>,
    identity_turns: Vec<String>,
    owner_turns: Vec<String>,
    settlement_turns: Vec<String>,
    settlement_decision: DeferredSettlementDecision,
    generation_membership_turns: Vec<String>,
    active_owner_turn: Option<String>,
    source_generation: Option<u64>,
    generation_conflict: bool,
    generation_evidence: BTreeSet<u64>,
    eligible_interrupt_request_ids: BTreeSet<String>,
    survivor_turns: BTreeSet<String>,
    tools: Vec<DeferredToolOwnership>,
    generations: BTreeSet<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeferredTerminalDisposition {
    Failure,
    Cancellation,
}

#[derive(Debug)]
struct DeferredTerminalResolution {
    events: Vec<AgentStreamEvent>,
    cleanup_tool_ids: Vec<String>,
    effective_survivor_turns: Vec<String>,
}

#[derive(Debug)]
struct TurnInterruption {
    accepted: bool,
    cancellation_emitted: bool,
    turn_ended: bool,
    deferred_result: Option<DeferredResult>,
    pending_retirement: Option<RetiredCanceledTurn>,
    target_turn_ids: BTreeSet<String>,
    handled_result_turns: BTreeSet<String>,
    canceled_generations: BTreeSet<u64>,
    anonymous_target: bool,
    legacy_unspecified_target: bool,
}

impl TurnInterruption {
    fn new() -> Self {
        Self {
            accepted: false,
            cancellation_emitted: false,
            turn_ended: false,
            deferred_result: None,
            pending_retirement: None,
            target_turn_ids: BTreeSet::new(),
            handled_result_turns: BTreeSet::new(),
            canceled_generations: BTreeSet::new(),
            anonymous_target: false,
            legacy_unspecified_target: false,
        }
    }

    fn identity_turns(&self) -> BTreeSet<String> {
        let mut turns = self.target_turn_ids.clone();
        if let Some(deferred) = &self.deferred_result {
            turns.extend(deferred.owner_turns.iter().cloned());
        }
        if let Some(turn_id) = self
            .pending_retirement
            .as_ref()
            .and_then(|retirement| retirement.turn_id.as_ref())
        {
            turns.insert(turn_id.clone());
        }
        turns
    }

    fn identity_known(&self) -> bool {
        !self.identity_turns().is_empty()
    }

    fn handled_covers_identity(&self) -> bool {
        let identity = self.identity_turns();
        !identity.is_empty()
            && identity
                .iter()
                .all(|turn_id| self.handled_result_turns.contains(turn_id))
    }

    fn fully_handled(&self) -> bool {
        self.deferred_result.is_none()
            && self.pending_retirement.is_none()
            && (self.handled_covers_identity() || (!self.identity_known() && self.turn_ended))
    }
}

#[derive(Debug)]
struct ResultTransition {
    replacement_abort: bool,
    identity_turns: Vec<String>,
    all_consumed_turns: Vec<String>,
    consumed_turns: Vec<String>,
    owner_turns: Vec<String>,
    settlement_turns: Vec<String>,
    settlement_decision: DeferredSettlementDecision,
    cleanup_turns: Vec<String>,
    cleanup_generations: BTreeSet<u64>,
    anonymous_cleanup_generations: BTreeSet<u64>,
    source_generation: Option<u64>,
    generation_conflict: bool,
    generation_evidence: BTreeSet<u64>,
    active_owner_turn: Option<String>,
    eligible_interrupt_request_ids: BTreeSet<String>,
    turn_id: Option<String>,
    anonymous_result: bool,
    closes_open_generation: bool,
    rejects_all_consumed: bool,
    rejects_explicit_turn: bool,
}

impl Default for ClaudeEventTranslator {
    fn default() -> Self {
        Self::new()
    }
}

impl ClaudeEventTranslator {
    pub fn new() -> Self {
        Self {
            image_store: None,
            mcp_server_names: Vec::new(),
            subagents: Default::default(),
            session_id: None,
            configured_model: None,
            current_mode: None,
            context_max: None,
            request_usage: None,
            last_used: None,
            result_meter: ClaudeResultMeter::default(),
            compaction_marker_open: false,
            awaiting_compaction_summary: false,
            compacted_context_tokens: None,
            turn_open: false,
            active_turn_id: None,
            tagged_turn_awaiting_init: None,
            ownership_consumed_turn_ids: HashSet::new(),
            ownership_consumed_turn_order: VecDeque::new(),
            prompt_generation_memberships: BTreeMap::new(),
            pending_interrupts: BTreeMap::new(),
            interruption_records: Vec::new(),
            released_deferred_result_settlement: ReleasedDeferredSettlement::None,
            assembler: TimelineAssembler::default(),
            tools: HashMap::new(),
            settled_tool_ids: HashSet::new(),
            settled_tool_order: VecDeque::new(),
            result_cleanup_tool_ids: Vec::new(),
            stream_tool_indexes: HashMap::new(),
            logged_unknown_frames: HashSet::new(),
            awaiting_previous_result: false,
            seen_stream_event_ids: HashSet::new(),
            emitted_assistant_text: false,
            turn_generation: 0,
            ordered_prompt_turn_ids: None,
            successor_output_evidence: None,
            retired_canceled_turns: Vec::new(),
            canceled_tool_evidence: VecDeque::new(),
            completed_result_turns: 0,
        }
    }

    pub(crate) fn with_image_store(image_store: Option<crate::ProviderImageStore>) -> Self {
        Self {
            image_store,
            ..Self::new()
        }
    }

    /// Configured MCP server names used to split Claude's `mcp__<server>__<tool>` names.
    pub fn set_mcp_server_names(&mut self, names: Vec<String>) {
        self.subagents.set_mcp_server_names(names.clone());
        self.mcp_server_names = names;
    }

    fn tool_mcp(&self, name: &str) -> Option<Box<McpToolIdentity>> {
        read_claude_mcp_tool(name.trim(), &self.mcp_server_names)
    }

    pub fn has_open_turn(&self) -> bool {
        self.turn_open
    }

    pub(crate) fn has_settled_result(&self) -> bool {
        self.completed_result_turns > 0 && !self.has_open_turn()
    }

    pub(crate) fn set_configured_model(&mut self, model: Option<String>) {
        if self.active_model() != model.as_deref() {
            self.context_max = None;
        }
        self.configured_model = model;
        self.result_meter.runtime_model = None;
    }

    fn active_model(&self) -> Option<&str> {
        self.result_meter
            .runtime_model
            .as_deref()
            .or(self.configured_model.as_deref())
    }

    fn observe_runtime_model(&mut self, model: &str) {
        if self.active_model() != Some(model) {
            self.context_max = None;
        }
        self.result_meter.runtime_model = Some(model.to_owned());
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    fn ensure_thread(&mut self, session_id: &str) -> Vec<AgentStreamEvent> {
        let mut events = Vec::new();
        match self.session_id.as_deref() {
            None => {
                self.session_id = Some(session_id.to_string());
                events.push(AgentStreamEvent::ThreadStarted {
                    session_id: session_id.to_string(),
                    provider: PROVIDER.to_string(),
                });
            }
            Some(existing) if existing != session_id => {
                events.extend(self.subagents.retire());
                self.subagents = Default::default();
                self.result_meter = ClaudeResultMeter::default();
                events.push(timeline(
                    AgentTimelineItem::Error {
                        message: format!(
                            "Claude session changed from `{existing}` to `{session_id}`"
                        ),
                    },
                    None,
                ));
                self.session_id = Some(session_id.to_string());
                events.push(AgentStreamEvent::ThreadStarted {
                    session_id: session_id.to_string(),
                    provider: PROVIDER.to_string(),
                });
            }
            _ => {}
        }
        events
    }

    pub(crate) fn set_prompt_turn_ids(&mut self, turn_ids: Vec<String>) {
        let mut ordered = Vec::with_capacity(turn_ids.len());
        for turn_id in turn_ids {
            if !ordered.iter().any(|known| known == &turn_id) {
                ordered.push(turn_id);
            }
        }
        self.ordered_prompt_turn_ids = Some(ordered);
        self.prune_ownership_consumed_turn_ids();
        self.prune_prompt_generation_memberships();
    }

    fn live_prompt_turn_ids(&self) -> HashSet<String> {
        let mut turns = HashSet::new();
        if let Some(ordered) = &self.ordered_prompt_turn_ids {
            turns.extend(ordered.iter().cloned());
        }
        if let Some(turn_id) = &self.active_turn_id {
            turns.insert(turn_id.clone());
        }
        if let Some(turn_id) = &self.tagged_turn_awaiting_init {
            turns.insert(turn_id.clone());
        }
        for interruption in &self.interruption_records {
            turns.extend(interruption.identity_turns());
            if let Some(deferred) = &interruption.deferred_result {
                turns.extend(deferred.identity_turns.iter().cloned());
                turns.extend(deferred.owner_turns.iter().cloned());
                turns.extend(deferred.settlement_turns.iter().cloned());
                if let Some(turn_id) = &deferred.active_owner_turn {
                    turns.insert(turn_id.clone());
                }
            }
        }
        turns
    }

    fn prune_ownership_consumed_turn_ids(&mut self) {
        let live_turns = self.live_prompt_turn_ids();
        let mut retained = if self.ordered_prompt_turn_ids.is_some() {
            live_turns
        } else {
            let mut retained = live_turns;
            let mut replay_count = 0;
            for turn_id in self.ownership_consumed_turn_order.iter().rev() {
                if retained.contains(turn_id) {
                    continue;
                }
                if replay_count >= MAX_OWNERSHIP_CONSUMED_REPLAY_TURNS {
                    continue;
                }
                retained.insert(turn_id.clone());
                replay_count += 1;
            }
            retained
        };
        self.ownership_consumed_turn_order
            .retain(|turn_id| retained.contains(turn_id));
        retained = self.ownership_consumed_turn_order.iter().cloned().collect();
        self.ownership_consumed_turn_ids = retained;
    }

    fn note_ownership_consumed_turn(&mut self, turn_id: String) {
        if self.ownership_consumed_turn_ids.insert(turn_id.clone()) {
            self.ownership_consumed_turn_order.push_back(turn_id);
        }
        self.prune_ownership_consumed_turn_ids();
    }

    fn prune_prompt_generation_memberships(&mut self) {
        let live_turns = self.live_prompt_turn_ids();
        let mut replay_count = 0;
        for turn_id in self.prompt_generation_memberships.keys() {
            if !live_turns.contains(turn_id) {
                replay_count += 1;
            }
        }
        if replay_count <= MAX_GENERATION_MEMBERSHIP_REPLAYS {
            return;
        }
        let mut removable = Vec::new();
        for (turn_id, generation) in &self.prompt_generation_memberships {
            if !live_turns.contains(turn_id) {
                removable.push((*generation, turn_id.clone()));
            }
        }
        removable.sort();
        for (_, turn_id) in removable
            .into_iter()
            .take(replay_count - MAX_GENERATION_MEMBERSHIP_REPLAYS)
        {
            self.prompt_generation_memberships.remove(&turn_id);
        }
    }

    fn note_prompt_generation_membership(&mut self, turn_id: &str, generation: u64) {
        self.prompt_generation_memberships
            .entry(turn_id.to_string())
            .or_insert(generation);
        self.prune_prompt_generation_memberships();
    }

    fn note_active_prompt_generation(&mut self, turn_id: &str) {
        let generation = self.turn_generation;
        let prior_turns = self
            .ordered_prompt_turn_ids
            .as_ref()
            .map(|ordered| {
                ordered
                    .iter()
                    .position(|known| known.as_str() == turn_id)
                    .map(|position| ordered.iter().take(position).cloned().collect::<Vec<_>>())
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        self.note_prompt_generation_membership(turn_id, generation);
        for prior_turn in prior_turns {
            self.note_prompt_generation_membership(&prior_turn, generation);
        }
    }

    fn note_turn_boundary_opened(&mut self) {
        self.turn_generation = self.turn_generation.saturating_add(1);
    }

    fn open_turn(&mut self, turn_id: Option<String>) -> Vec<AgentStreamEvent> {
        let mut events = Vec::new();
        self.note_turn_boundary_opened();
        self.compaction_marker_open = false;
        self.awaiting_compaction_summary = false;
        self.compacted_context_tokens = None;
        self.request_usage = None;
        self.last_used = None;
        let mut index = 0;
        while index < self.interruption_records.len() {
            if self.interruption_records[index].deferred_result.is_none() {
                index += 1;
                continue;
            }
            let interruption = self.interruption_records.remove(index);
            if let Some(deferred) = interruption.deferred_result {
                events.extend(
                    self.resolve_deferred_result_terminal(
                        deferred,
                        DeferredTerminalDisposition::Failure,
                        &[],
                        false,
                    )
                    .events,
                );
            }
        }
        self.awaiting_previous_result = self.interruption_records.iter().any(|record| {
            record.accepted
                && !record.turn_ended
                && record
                    .canceled_generations
                    .contains(&(self.turn_generation - 1))
        });
        self.interruption_records
            .retain(|interruption| !interruption.accepted);
        self.prune_ownership_consumed_turn_ids();
        self.prune_prompt_generation_memberships();
        self.turn_open = true;
        self.active_turn_id = turn_id.clone();
        if let Some(turn_id) = &turn_id {
            self.note_ownership_consumed_turn(turn_id.clone());
            self.note_active_prompt_generation(turn_id);
        }
        events.push(AgentStreamEvent::TurnStarted {
            provider: PROVIDER.to_string(),
            turn_id,
        });
        events
    }

    fn prompt_turn_position(&self, turn_id: &str) -> Option<usize> {
        self.ordered_prompt_turn_ids
            .as_ref()?
            .iter()
            .position(|known| known.as_str() == turn_id)
    }

    fn tagged_turn_prompt_authorized(&self, turn_id: &str) -> bool {
        if self.active_turn_matches_live_generation(turn_id) {
            return true;
        }
        self.ordered_prompt_turn_ids
            .as_ref()
            .is_none_or(|ordered| ordered.iter().any(|known| known.as_str() == turn_id))
    }

    pub(crate) fn active_turn_id(&self) -> Option<&str> {
        self.active_turn_id.as_deref()
    }

    fn unambiguous_prompt_turn_id(&self) -> Option<String> {
        let ordered = self.ordered_prompt_turn_ids.as_ref()?;
        (ordered.len() == 1).then(|| ordered[0].clone())
    }

    fn tagged_turn_can_claim_ownership(&self, turn_id: &str) -> bool {
        if self.retired_canceled_tag_matches(Some(turn_id))
            || self.ownership_consumed_turn_ids.contains(turn_id)
            || !self.tagged_turn_prompt_authorized(turn_id)
        {
            return false;
        }
        let claim_generation = if self.turn_open {
            self.turn_generation
        } else {
            self.turn_generation.saturating_add(1)
        };
        if self
            .prompt_generation_memberships
            .get(turn_id)
            .is_some_and(|generation| *generation != claim_generation)
        {
            return false;
        }
        let Some(active_turn_id) = self.active_turn_id.as_deref() else {
            return true;
        };
        if active_turn_id == turn_id {
            return false;
        }
        if self.ordered_prompt_turn_ids.is_none() {
            return true;
        }
        match (
            self.prompt_turn_position(active_turn_id),
            self.prompt_turn_position(turn_id),
        ) {
            (Some(active_position), Some(turn_position)) => turn_position > active_position,
            (None, Some(_)) => true,
            _ => false,
        }
    }

    fn valid_tagged_output_evidence(&self, turn_id: &str) -> bool {
        if self.retired_canceled_tag_matches(Some(turn_id)) {
            return false;
        }
        if self.active_turn_id.as_deref() == Some(turn_id) {
            return self.tagged_turn_prompt_authorized(turn_id);
        }
        self.tagged_turn_can_claim_ownership(turn_id)
    }

    fn turn_id_or_inherited(&mut self, turn_id: Option<String>) -> Option<String> {
        if let Some(turn_id) = turn_id {
            if self.active_turn_id.as_deref() != Some(turn_id.as_str())
                && self.tagged_turn_can_claim_ownership(&turn_id)
            {
                if let Some(previous) = self.active_turn_id.replace(turn_id.clone()) {
                    self.note_ownership_consumed_turn(previous);
                }
                self.note_ownership_consumed_turn(turn_id.clone());
                self.note_active_prompt_generation(&turn_id);
            }
            return Some(turn_id);
        }
        self.active_turn_id.clone()
    }

    fn tagged_successor_turn_evidence(&self, turn_id: &Option<String>) -> Option<String> {
        if self.turn_open {
            return None;
        }
        let turn_id = turn_id.as_ref()?;
        if !self.valid_tagged_output_evidence(turn_id) {
            return None;
        }
        if self.interruption_records.iter().any(|interruption| {
            interruption
                .deferred_result
                .as_ref()
                .is_some_and(|deferred| {
                    deferred
                        .owner_turns
                        .iter()
                        .any(|deferred_turn| deferred_turn == turn_id)
                })
        }) {
            return None;
        }
        if self.interruption_records.iter().any(|interruption| {
            interruption.deferred_result.is_some()
                || interruption.pending_retirement.is_some()
                || interruption.accepted
                || interruption.cancellation_emitted
        }) {
            return Some(turn_id.clone());
        }
        if !self.retired_canceled_turns.is_empty() {
            return Some(turn_id.clone());
        }
        None
    }

    fn open_tagged_successor_turn(&mut self, turn_id: String) -> Vec<AgentStreamEvent> {
        let events = self.open_turn(Some(turn_id.clone()));
        self.tagged_turn_awaiting_init = Some(turn_id);
        events
    }

    pub(crate) fn set_current_mode(&mut self, mode: Option<String>) {
        self.current_mode = mode;
    }

    fn usage_event(&self, used: Option<f64>, turn_id: Option<String>) -> AgentStreamEvent {
        let request = self.request_usage.as_ref();
        AgentStreamEvent::UsageUpdated {
            provider: PROVIDER.into(),
            turn_id,
            usage: AgentUsage {
                input_tokens: request.and_then(|r| r.input),
                cached_input_tokens: request.and_then(|r| r.read),
                output_tokens: request.and_then(|r| r.output),
                total_cost_usd: None,
                context_window_used_tokens: used,
                context_window_max_tokens: self.context_max,
            },
        }
    }

    fn update_usage(
        &mut self,
        usage: &Value,
        delta: bool,
        turn_id: Option<String>,
    ) -> Option<AgentStreamEvent> {
        if !delta {
            self.request_usage = Some(RequestUsage::default());
        }
        let request = self.request_usage.as_mut()?;
        request.merge(usage);
        let total = request.total()?;
        if self.last_used.replace(total) == Some(total) {
            return None;
        }
        Some(self.usage_event(Some(total), turn_id))
    }

    fn translate_system_init(&mut self, init: &ClaudeSystemInit) -> Vec<AgentStreamEvent> {
        self.current_mode = Some(init.permission_mode.clone());
        let mut events = self.ensure_thread(&init.session_id);
        events.extend(self.subagents.init(&init.claude_code_version));
        if !init.model.is_empty() {
            self.observe_runtime_model(&init.model);
        }
        if self.tagged_turn_awaiting_init.is_some() {
            self.tagged_turn_awaiting_init = None;
            return events;
        }
        events.extend(self.open_turn(None));
        events
    }

    fn pending_retirements(&self) -> impl Iterator<Item = &RetiredCanceledTurn> + '_ {
        self.interruption_records
            .iter()
            .filter_map(|interruption| interruption.pending_retirement.as_ref())
    }

    fn pending_retirement(&self) -> Option<&RetiredCanceledTurn> {
        self.pending_retirements().next()
    }

    fn deferred_owner_turns(interruption: &TurnInterruption) -> &[String] {
        interruption
            .deferred_result
            .as_ref()
            .map_or(&[][..], |deferred| deferred.owner_turns.as_slice())
    }

    fn deferred_active_owner_matches(interruption: &TurnInterruption, turn_id: &str) -> bool {
        interruption
            .deferred_result
            .as_ref()
            .and_then(|deferred| deferred.active_owner_turn.as_deref())
            == Some(turn_id)
    }

    fn interruption_record_matches_turn(interruption: &TurnInterruption, turn_id: &str) -> bool {
        interruption.target_turn_ids.contains(turn_id)
            || Self::deferred_owner_turns(interruption)
                .iter()
                .any(|deferred_turn| deferred_turn == turn_id)
            || Self::deferred_active_owner_matches(interruption, turn_id)
            || interruption
                .pending_retirement
                .as_ref()
                .is_some_and(|retirement| retirement.turn_id.as_deref() == Some(turn_id))
    }

    fn interruption_record_matches_target(
        interruption: &TurnInterruption,
        target: &InterruptionTarget,
    ) -> bool {
        let deferred_turns = Self::deferred_owner_turns(interruption);
        if !deferred_turns.is_empty() && interruption_target_matches_turns(target, deferred_turns) {
            return true;
        }
        if let Some(active_owner) = interruption
            .deferred_result
            .as_ref()
            .and_then(|deferred| deferred.active_owner_turn.as_deref())
            && interruption_target_matches_turn(target, active_owner)
        {
            return true;
        }
        if deferred_turns.is_empty()
            && !interruption.identity_known()
            && interruption_target_matches_turns(target, deferred_turns)
        {
            return true;
        }
        if interruption
            .target_turn_ids
            .iter()
            .any(|turn_id| interruption_target_matches_turn(target, turn_id))
        {
            return true;
        }
        if interruption
            .pending_retirement
            .as_ref()
            .is_some_and(|retirement| {
                interruption_target_matches_optional_turn(target, retirement.turn_id.as_deref())
            })
        {
            return true;
        }
        !interruption.identity_known() && !matches!(target, InterruptionTarget::BoundaryMiss)
    }

    fn deferred_result_eligible_for_request(
        interruption: &TurnInterruption,
        request_id: &str,
    ) -> bool {
        interruption
            .deferred_result
            .as_ref()
            .is_none_or(|deferred| deferred.eligible_interrupt_request_ids.contains(request_id))
    }

    fn interruption_record_matches_target_for_request(
        interruption: &TurnInterruption,
        target: &InterruptionTarget,
        request_id: &str,
    ) -> bool {
        Self::deferred_result_eligible_for_request(interruption, request_id)
            && Self::interruption_record_matches_target(interruption, target)
    }

    fn interruption_record_index_for_target_and_request(
        &self,
        target: &InterruptionTarget,
        request_id: &str,
    ) -> Option<usize> {
        if let Some(turn_id) = target.explicit_turn_id()
            && let Some(index) = self.interruption_records.iter().position(|interruption| {
                Self::deferred_result_eligible_for_request(interruption, request_id)
                    && Self::interruption_record_matches_turn(interruption, turn_id)
            })
        {
            return Some(index);
        }
        self.interruption_records.iter().position(|interruption| {
            Self::interruption_record_matches_target_for_request(interruption, target, request_id)
        })
    }

    fn committed_retired_canceled_tag_matches(&self, explicit_turn_id: Option<&str>) -> bool {
        let Some(turn_id) = explicit_turn_id else {
            return false;
        };
        self.retired_canceled_turns
            .iter()
            .any(|retired| retired.turn_id.as_deref() == Some(turn_id))
    }

    fn retired_canceled_tag_matches(&self, explicit_turn_id: Option<&str>) -> bool {
        let Some(turn_id) = explicit_turn_id else {
            return false;
        };
        self.committed_retired_canceled_tag_matches(explicit_turn_id)
            || self
                .pending_retirements()
                .any(|retired| retired.turn_id.as_deref() == Some(turn_id))
    }

    fn retired_untagged_message_matches(&self, message_id: &str) -> bool {
        self.retired_canceled_turns.iter().any(|retired| {
            retired
                .message_ids
                .iter()
                .any(|retired_id| retired_id == message_id)
        }) || self.pending_retirements().any(|retired| {
            retired
                .message_ids
                .iter()
                .any(|retired_id| retired_id == message_id)
        })
    }

    fn stream_embedded_message_id(stream: &ClaudeStreamEvent) -> Option<&str> {
        stream
            .event
            .get("message")
            .and_then(Value::as_object)
            .and_then(|message| message.get("id"))
            .and_then(Value::as_str)
    }

    fn unowned_stream_guard_active(&self) -> bool {
        self.retired_canceled_turns
            .iter()
            .any(|retired| retired.unowned_stream_guard)
            || self
                .pending_retirements()
                .any(|retired| retired.unowned_stream_guard)
    }

    fn untagged_message_start_is_successor_evidence(&self) -> bool {
        let Some(latest_cancellation) = self
            .retired_canceled_turns
            .iter()
            .chain(self.pending_retirements())
            .filter(|retired| retired.unowned_stream_guard)
            .map(|retired| retired.generation)
            .max()
        else {
            return true;
        };
        if self
            .successor_output_evidence
            .as_ref()
            .is_some_and(|evidence| evidence.generation > latest_cancellation)
        {
            return true;
        }
        self.turn_generation > latest_cancellation
    }

    fn untagged_retired_message_reuse_authorized(&self) -> bool {
        self.turn_open
            && (self.active_turn_id.is_some()
                || self
                    .successor_output_evidence
                    .as_ref()
                    .is_some_and(|evidence| evidence.generation == self.turn_generation))
    }

    fn untagged_message_start_reuses_retired_id_without_owner(
        &self,
        stream: &ClaudeStreamEvent,
    ) -> bool {
        if stream.user_message_uuid.is_some() {
            return false;
        }
        if stream.event.get("type").and_then(Value::as_str) != Some("message_start") {
            return false;
        }
        Self::stream_embedded_message_id(stream).is_some_and(|message_id| {
            self.retired_untagged_message_matches(message_id)
                && !self.untagged_retired_message_reuse_authorized()
        })
    }

    fn stream_successor_evidence(&self, stream: &ClaudeStreamEvent) -> bool {
        let event_type = stream
            .event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if event_type == "message_stop" {
            return false;
        }
        if let Some(turn_id) = stream.user_message_uuid.as_deref() {
            return self.valid_tagged_output_evidence(turn_id);
        }
        event_type == "message_start"
            && !self.untagged_message_start_reuses_retired_id_without_owner(stream)
            && self.untagged_message_start_is_successor_evidence()
    }

    fn tagged_successor_evidence_generation(&self) -> u64 {
        if self.turn_open {
            self.turn_generation
        } else {
            self.turn_generation.saturating_add(1)
        }
    }

    fn note_successor_output_evidence(&mut self, message_id: Option<&str>, generation: u64) {
        self.successor_output_evidence = Some(SuccessorOutputEvidence { generation });
        for retired in &mut self.retired_canceled_turns {
            if generation <= retired.generation {
                continue;
            }
            retired.unowned_stream_guard = false;
            if let Some(message_id) = message_id {
                retired
                    .message_ids
                    .retain(|retired_id| retired_id != message_id);
            }
        }
        for interruption in &mut self.interruption_records {
            let Some(retired) = interruption.pending_retirement.as_mut() else {
                continue;
            };
            if generation <= retired.generation {
                continue;
            }
            retired.unowned_stream_guard = false;
            if let Some(message_id) = message_id {
                retired
                    .message_ids
                    .retain(|retired_id| retired_id != message_id);
            }
        }
    }

    fn invalidate_successor_output_evidence_for_retirement(&mut self, generation: u64) {
        if self
            .successor_output_evidence
            .as_ref()
            .is_some_and(|evidence| evidence.generation <= generation)
        {
            self.successor_output_evidence = None;
        }
    }

    fn unauthorized_tagged_prompt_frame(&self, explicit_turn_id: Option<&str>) -> bool {
        (!self.retired_canceled_turns.is_empty() || self.pending_retirement().is_some())
            && self.ordered_prompt_turn_ids.is_some()
            && explicit_turn_id.is_some_and(|turn_id| !self.tagged_turn_prompt_authorized(turn_id))
    }

    fn tagged_prompt_generation_conflict(&self, turn_id: &str) -> bool {
        if self.active_turn_matches_live_generation(turn_id) {
            return false;
        }
        let claim_generation = self.tagged_successor_evidence_generation();
        self.recorded_generation_for_turn(turn_id)
            .is_some_and(|generation| generation != claim_generation)
    }

    fn is_retired_canceled_stream_event(&self, stream: &ClaudeStreamEvent) -> bool {
        let explicit_turn_id = stream.user_message_uuid.as_deref();
        if self.retired_canceled_tag_matches(explicit_turn_id) {
            return true;
        }
        if explicit_turn_id.is_some_and(|turn_id| self.tagged_prompt_generation_conflict(turn_id)) {
            return true;
        }
        if let Some(message_id) = Self::stream_embedded_message_id(stream)
            && self.retired_untagged_message_matches(message_id)
        {
            let valid_successor_reuse =
                explicit_turn_id.is_some_and(|turn_id| self.valid_tagged_output_evidence(turn_id));
            if !valid_successor_reuse {
                return true;
            }
        }
        if explicit_turn_id.is_some() {
            return self.unauthorized_tagged_prompt_frame(explicit_turn_id);
        }
        self.unowned_stream_guard_active()
    }

    fn is_retired_canceled_assistant(&self, assistant: &ClaudeAssistantMessage) -> bool {
        let explicit_turn_id = assistant.user_message_uuid.as_deref();
        if self.retired_canceled_tag_matches(explicit_turn_id) {
            return true;
        }
        if explicit_turn_id.is_some_and(|turn_id| self.tagged_prompt_generation_conflict(turn_id)) {
            return true;
        }
        let message_id = assistant
            .message
            .get("id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| assistant.uuid.clone());
        if self.retired_untagged_message_matches(&message_id) {
            let valid_successor_reuse =
                explicit_turn_id.is_some_and(|turn_id| self.valid_tagged_output_evidence(turn_id));
            if !valid_successor_reuse {
                return true;
            }
        }
        if explicit_turn_id.is_some() {
            return self.unauthorized_tagged_prompt_frame(explicit_turn_id);
        }
        false
    }

    fn capture_canceled_turn_output(
        &self,
        fallback_turn_id: Option<String>,
    ) -> RetiredCanceledTurn {
        let turn_id = self
            .active_turn_id
            .clone()
            .or(fallback_turn_id)
            .or_else(|| self.unambiguous_prompt_turn_id());
        let mut retired = RetiredCanceledTurn::new(turn_id, self.turn_generation);
        retired.active_stream_message_id = self.assembler.stream_identity_for_retirement();
        let mut message_ids = self.assembler.messages.keys().cloned().collect::<Vec<_>>();
        message_ids.sort();
        for message_id in message_ids {
            retired.push_message_id(message_id);
        }
        if let Some(active_message_id) = &retired.active_stream_message_id {
            retired.push_message_id(active_message_id.clone());
        }
        retired
    }

    fn commit_retired_canceled_turn(&mut self, mut retirement: RetiredCanceledTurn) {
        if self
            .successor_output_evidence
            .as_ref()
            .is_some_and(|evidence| evidence.generation > retirement.generation)
        {
            retirement.unowned_stream_guard = false;
        }
        if let Some(turn_id) = retirement.turn_id.clone() {
            self.note_prompt_generation_membership(&turn_id, retirement.generation);
        }
        self.invalidate_successor_output_evidence_for_retirement(retirement.generation);
        if let Some(index) = self.retired_canceled_turns.iter().position(|retired| {
            retired.generation == retirement.generation && retired.turn_id == retirement.turn_id
        }) {
            self.retired_canceled_turns[index].merge(retirement);
        } else {
            self.retired_canceled_turns.push(retirement);
        }
        while self.retired_canceled_turns.len() > MAX_RETIRED_CANCELED_TURNS {
            let evicted = self.retired_canceled_turns.remove(0);
            self.prune_canceled_tool_evidence_for_evicted_generation(evicted.generation);
        }
    }

    fn note_canceled_tool_evidence(&mut self, tool_id: String, generation: u64) {
        if self
            .canceled_tool_evidence
            .iter()
            .any(|(known_id, _)| known_id == &tool_id)
        {
            return;
        }
        self.canceled_tool_evidence.push_back((tool_id, generation));
        while self.canceled_tool_evidence.len() > MAX_CANCELED_TOOL_EVIDENCE {
            self.canceled_tool_evidence.pop_front();
        }
    }

    fn prune_canceled_tool_evidence_for_evicted_generation(&mut self, generation: u64) {
        let generation_still_retained = self
            .retired_canceled_turns
            .iter()
            .chain(self.pending_retirements())
            .any(|retirement| retirement.generation == generation);
        if generation_still_retained {
            return;
        }
        self.canceled_tool_evidence
            .retain(|(_, evidence_generation)| *evidence_generation != generation);
    }

    pub(crate) fn canceled_tool_evidence_contains(&self, tool_id: &str) -> bool {
        self.canceled_tool_evidence
            .iter()
            .any(|(known_id, _)| known_id == tool_id)
    }

    fn translate_stream_event(&mut self, stream: &ClaudeStreamEvent) -> Vec<AgentStreamEvent> {
        if !stream.uuid.is_empty() && !self.seen_stream_event_ids.insert(stream.uuid.clone()) {
            return Vec::new();
        }
        if self.stream_successor_evidence(stream) {
            let generation = if stream.user_message_uuid.is_some() {
                self.tagged_successor_evidence_generation()
            } else {
                self.turn_generation
            };
            self.note_successor_output_evidence(
                Self::stream_embedded_message_id(stream),
                generation,
            );
        }
        if self.is_retired_canceled_stream_event(stream) {
            return Vec::new();
        }
        let mut events = self.ensure_thread(&stream.session_id);
        let explicit_turn_id = stream.user_message_uuid.clone();
        let event_type = stream
            .event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let message_stop = event_type == "message_stop";
        if event_type == "message_start"
            && let Some(message) = stream.event.get("message")
        {
            self.observe_assistant_model(message);
        }
        if !message_stop
            && let Some(successor_turn_id) = self.tagged_successor_turn_evidence(&explicit_turn_id)
        {
            events.extend(self.open_tagged_successor_turn(successor_turn_id));
        }
        let turn_id = if message_stop {
            self.active_turn_id.clone()
        } else {
            self.turn_id_or_inherited(explicit_turn_id)
        };
        match event_type {
            "message_start" if stream.event["message"]["model"] != "<synthetic>" => events.extend(
                self.update_usage(&stream.event["message"]["usage"], false, turn_id.clone()),
            ),
            "message_delta" => {
                events.extend(self.update_usage(&stream.event["usage"], true, turn_id.clone()))
            }
            _ => {}
        }
        let assembled = self.assembler.consume_stream_event(&stream.event);
        for event in assembled {
            if matches!(
                &event,
                AgentStreamEvent::Timeline { item, .. }
                    if matches!(&**item, AgentTimelineItem::AssistantMessage { .. })
            ) {
                self.emitted_assistant_text = true;
            }
            events.push(event);
        }
        events.extend(self.translate_tool_stream_event(&stream.event, turn_id));
        events
    }

    fn observe_assistant_model(&mut self, message: &Value) {
        if let Some(model) = message.get("model").and_then(Value::as_str)
            && !model.is_empty()
            && model != "<synthetic>"
        {
            self.observe_runtime_model(model);
        }
    }

    fn translate_assistant(&mut self, assistant: &ClaudeAssistantMessage) -> Vec<AgentStreamEvent> {
        let message_id = assistant
            .message
            .get("id")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| assistant.uuid.clone());
        if let Some(turn_id) = assistant.user_message_uuid.as_deref()
            && self.valid_tagged_output_evidence(turn_id)
        {
            let generation = self.tagged_successor_evidence_generation();
            self.note_successor_output_evidence(Some(message_id.as_str()), generation);
        }
        if self.is_retired_canceled_assistant(assistant) {
            return Vec::new();
        }
        let mut events = self.ensure_thread(&assistant.session_id);
        self.observe_assistant_model(&assistant.message);
        let explicit_turn_id = assistant.user_message_uuid.clone();
        if let Some(successor_turn_id) = self.tagged_successor_turn_evidence(&explicit_turn_id) {
            events.extend(self.open_tagged_successor_turn(successor_turn_id));
        }
        let turn_id = self.turn_id_or_inherited(explicit_turn_id);
        if assistant.message["model"] != "<synthetic>"
            && let Some(usage) = assistant.message.get("usage").filter(|v| v.is_object())
        {
            events.extend(self.update_usage(usage, false, turn_id.clone()));
        }
        let content = assistant
            .message
            .get("content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let assembled = self.assembler.consume_snapshot(&message_id, &content);
        for event in assembled {
            if matches!(
                &event,
                AgentStreamEvent::Timeline { item, .. }
                    if matches!(&**item, AgentTimelineItem::AssistantMessage { .. })
            ) {
                self.emitted_assistant_text = true;
            }
            events.push(event);
        }
        let child = assistant
            .parent_tool_use_id
            .as_deref()
            .is_some_and(|id| !id.is_empty());
        for block in content.iter().filter_map(Value::as_object) {
            match block.get("type").and_then(Value::as_str) {
                Some("tool_use" | "server_tool_use" | "mcp_tool_use") => {
                    events.extend(self.start_or_update_tool(block, None, turn_id.clone()));
                }
                Some(kind) if child && kind.ends_with("tool_result") => {
                    events.extend(self.finish_tool(block, None));
                }
                _ => {}
            }
        }
        events
    }

    fn translate_user(&mut self, user: &ClaudeUserOutputMessage) -> Vec<AgentStreamEvent> {
        let mut events = Vec::new();
        if let Some(session_id) = &user.session_id {
            events.extend(self.ensure_thread(session_id));
        }
        // The first user entry after compaction is Claude's generated summary.
        let summary = std::mem::take(&mut self.awaiting_compaction_summary);
        let content = user
            .message
            .get("content")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        for block in content.iter().filter_map(Value::as_object) {
            match block.get("type").and_then(Value::as_str) {
                Some("text") if !summary => {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        events.push(timeline(
                            AgentTimelineItem::UserMessage {
                                text: text.to_string(),
                                message_id: user.uuid.clone(),
                                client_message_id: None,
                                images: None,
                            },
                            None,
                        ));
                    }
                }
                Some(kind)
                    if kind == "tool_result"
                        || (user
                            .parent_tool_use_id
                            .as_deref()
                            .is_some_and(|id| !id.is_empty())
                            && kind.ends_with("tool_result")) =>
                {
                    events.extend(self.finish_tool(block, user.tool_use_result.as_ref()));
                }
                _ => {}
            }
        }
        events
    }

    fn finalize_turn_output(&mut self) -> Vec<AgentStreamEvent> {
        self.emitted_assistant_text = false;
        self.assembler.finish_turn()
    }

    fn close_active_generation(&mut self) -> Vec<AgentStreamEvent> {
        let events = self.finalize_turn_output();
        self.active_turn_id = None;
        self.tagged_turn_awaiting_init = None;
        self.turn_open = false;
        events
    }

    fn result_identity_turns(
        result: &ClaudeResultMessage,
        consumed_turns: &[String],
    ) -> Vec<String> {
        let mut turns = consumed_turns.to_vec();
        if let Some(turn_id) = &result.user_message_uuid
            && !turns.iter().any(|consumed| consumed == turn_id)
        {
            turns.push(turn_id.clone());
        }
        turns.sort();
        turns.dedup();
        turns
    }

    fn unique_eligible_interrupt_boundary_turn(&self) -> Option<String> {
        let ordered = self.ordered_prompt_turn_ids.as_ref()?;
        let mut candidates = BTreeSet::new();
        for pending in self.pending_interrupts.values() {
            let Some(boundary) = &pending.boundary_turn_ids else {
                continue;
            };
            for turn_id in ordered {
                if boundary.contains(turn_id) {
                    candidates.insert(turn_id.clone());
                }
            }
        }
        (candidates.len() == 1).then(|| {
            candidates
                .into_iter()
                .next()
                .expect("a one-entry candidate set must contain a turn")
        })
    }

    fn anonymous_fallback_available_for_interruption(
        &self,
        interruption: &TurnInterruption,
    ) -> bool {
        let anonymous_generation_outstanding = interruption.anonymous_target
            && (!interruption.canceled_generations.is_empty()
                || interruption.pending_retirement.is_some());
        !self.turn_open
            && self.active_turn_id.is_none()
            && interruption.accepted
            && (!interruption.target_turn_ids.is_empty() || anonymous_generation_outstanding)
            && !interruption.handled_covers_identity()
    }

    fn anonymous_interruption_fallback_outstanding(&self) -> bool {
        self.interruption_records
            .iter()
            .any(|interruption| self.anonymous_fallback_available_for_interruption(interruption))
    }

    fn result_owner_turns(
        &self,
        consumed_turns: &[String],
        identity_turns: &[String],
        allow_prompt_inference: bool,
    ) -> Vec<String> {
        if !consumed_turns.is_empty() {
            return consumed_turns.to_vec();
        }
        if self.active_turn_id.is_some() || !identity_turns.is_empty() {
            return Vec::new();
        }
        if self.anonymous_interruption_fallback_outstanding() || !allow_prompt_inference {
            return Vec::new();
        }
        if let Some(turn_id) = self.unique_eligible_interrupt_boundary_turn() {
            return vec![turn_id];
        }
        self.unambiguous_prompt_turn_id().into_iter().collect()
    }

    fn result_turn_authorized_for_boundary(&self, turn_id: &str) -> bool {
        if self.retired_canceled_tag_matches(Some(turn_id)) {
            return false;
        }
        self.ordered_prompt_turn_ids.as_ref().is_none_or(|ordered| {
            ordered.iter().any(|known| known == turn_id)
                || self.active_turn_id.as_deref() == Some(turn_id)
        })
    }

    fn mark_interruption_results_handled(&mut self, result_turns: &[String]) {
        for interruption in &mut self.interruption_records {
            let matched = result_turns
                .iter()
                .filter(|turn_id| Self::interruption_record_matches_turn(interruption, turn_id))
                .cloned()
                .collect::<Vec<_>>();
            if matched.is_empty() {
                continue;
            }
            interruption.turn_ended = true;
            for turn_id in matched {
                interruption.target_turn_ids.insert(turn_id.clone());
                interruption.handled_result_turns.insert(turn_id);
            }
        }
    }

    fn bind_interruption_result(
        &mut self,
        index: usize,
        result_turns: &[String],
        anonymous_result: bool,
    ) {
        let Some(interruption) = self.interruption_records.get_mut(index) else {
            return;
        };
        if !result_turns.is_empty() || anonymous_result {
            interruption.turn_ended = true;
        }
        for turn_id in result_turns {
            interruption.target_turn_ids.insert(turn_id.clone());
            interruption.handled_result_turns.insert(turn_id.clone());
        }
        if anonymous_result && result_turns.is_empty() {
            for turn_id in interruption.identity_turns() {
                interruption.target_turn_ids.insert(turn_id.clone());
                interruption.handled_result_turns.insert(turn_id);
            }
        }
    }

    fn interruption_record_matches_result(
        &self,
        interruption: &TurnInterruption,
        result_turns: &[String],
        anonymous_result: bool,
    ) -> bool {
        if !result_turns.is_empty() {
            if result_turns
                .iter()
                .any(|turn_id| Self::interruption_record_matches_turn(interruption, turn_id))
            {
                return true;
            }
            return interruption.legacy_unspecified_target
                && interruption.handled_result_turns.is_empty();
        }
        if !anonymous_result || interruption.handled_covers_identity() {
            return false;
        }
        if interruption.identity_known() {
            return self.anonymous_fallback_available_for_interruption(interruption);
        }
        interruption.anonymous_target || interruption.legacy_unspecified_target
    }

    fn interruption_record_index_for_result(
        &self,
        result_turns: &[String],
        anonymous_result: bool,
    ) -> Option<usize> {
        self.interruption_records.iter().position(|interruption| {
            self.interruption_record_matches_result(interruption, result_turns, anonymous_result)
        })
    }

    fn matching_pending_interrupt_request_ids(
        &self,
        result_turns: &[String],
        anonymous_result: bool,
    ) -> BTreeSet<String> {
        self.pending_interrupts
            .iter()
            .filter(|(_, pending)| pending.matches_result(result_turns, anonymous_result))
            .map(|(request_id, _)| request_id.clone())
            .collect()
    }

    fn pending_interrupts_may_apply_to_result(
        &self,
        result_turns: &[String],
        anonymous_result: bool,
    ) -> bool {
        !self
            .matching_pending_interrupt_request_ids(result_turns, anonymous_result)
            .is_empty()
    }

    fn interruption_may_apply_to_result(
        &self,
        result_turns: &[String],
        anonymous_result: bool,
    ) -> bool {
        self.interruption_record_index_for_result(result_turns, anonymous_result)
            .is_some()
            || self.pending_interrupts_may_apply_to_result(result_turns, anonymous_result)
    }

    fn drain_handled_interruption_records(&mut self) {
        self.interruption_records
            .retain(|interruption| !interruption.fully_handled());
    }

    fn result_generation_membership_turns(transition: &ResultTransition) -> Vec<String> {
        let mut turns = transition.all_consumed_turns.clone();
        turns.extend(transition.owner_turns.iter().cloned());
        if let Some(active_owner) = &transition.active_owner_turn {
            turns.push(active_owner.clone());
        }
        turns.sort();
        turns.dedup();
        turns
    }

    fn deferred_terminal_generations(deferred: &DeferredResult) -> BTreeSet<u64> {
        let mut generations = deferred.generations.clone();
        generations.extend(deferred.generation_evidence.iter().copied());
        if let Some(source_generation) = deferred.source_generation {
            generations.insert(source_generation);
        }
        generations
    }

    fn deferred_mentions_turn(deferred: &DeferredResult, turn_id: &str) -> bool {
        deferred.active_owner_turn.as_deref() == Some(turn_id)
            || deferred
                .identity_turns
                .iter()
                .any(|known| known.as_str() == turn_id)
            || deferred
                .owner_turns
                .iter()
                .any(|known| known.as_str() == turn_id)
            || deferred
                .settlement_turns
                .iter()
                .any(|known| known.as_str() == turn_id)
            || deferred
                .generation_membership_turns
                .iter()
                .any(|known| known.as_str() == turn_id)
    }

    fn deferred_generations_intersect(
        deferred: &DeferredResult,
        generations: &BTreeSet<u64>,
    ) -> bool {
        deferred
            .source_generation
            .is_some_and(|generation| generations.contains(&generation))
            || deferred
                .generation_evidence
                .iter()
                .any(|generation| generations.contains(generation))
            || deferred
                .generations
                .iter()
                .any(|generation| generations.contains(generation))
    }

    fn survivor_has_independent_terminal_evidence(
        &self,
        survivor_turn: &str,
        terminal_generations: &BTreeSet<u64>,
        terminal_ownership_mentions: &BTreeSet<String>,
    ) -> bool {
        (self.active_turn_id.as_deref() == Some(survivor_turn)
            && terminal_generations.contains(&self.turn_generation)
            && !terminal_ownership_mentions.contains(survivor_turn))
            || self
                .retired_canceled_turns
                .iter()
                .chain(self.pending_retirements())
                .any(|retirement| {
                    retirement.turn_id.as_deref() == Some(survivor_turn)
                        && terminal_generations.contains(&retirement.generation)
                })
            || self.interruption_records.iter().any(|interruption| {
                interruption
                    .deferred_result
                    .as_ref()
                    .is_some_and(|deferred| {
                        Self::deferred_mentions_turn(deferred, survivor_turn)
                            && Self::deferred_generations_intersect(deferred, terminal_generations)
                    })
            })
    }

    fn reconcile_survivor_state(
        &mut self,
        survivor_turns: &[String],
        terminal_generations: &BTreeSet<u64>,
        terminal_ownership_mentions: &BTreeSet<String>,
    ) {
        if terminal_generations.is_empty() {
            return;
        }
        let mut reconciled_turns = Vec::new();
        for survivor_turn in survivor_turns {
            let membership_is_terminal = self
                .prompt_generation_memberships
                .get(survivor_turn.as_str())
                .is_some_and(|generation| terminal_generations.contains(generation));
            let mentioned_by_terminal_result = terminal_ownership_mentions.contains(survivor_turn);
            if (!membership_is_terminal && !mentioned_by_terminal_result)
                || self.survivor_has_independent_terminal_evidence(
                    survivor_turn.as_str(),
                    terminal_generations,
                    terminal_ownership_mentions,
                )
            {
                continue;
            }
            reconciled_turns.push(survivor_turn.clone());
        }
        if reconciled_turns.is_empty() {
            return;
        }
        for turn_id in &reconciled_turns {
            let membership_is_terminal = self
                .prompt_generation_memberships
                .get(turn_id.as_str())
                .is_some_and(|generation| terminal_generations.contains(generation));
            if membership_is_terminal {
                self.prompt_generation_memberships.remove(turn_id);
            }
            self.ownership_consumed_turn_ids.remove(turn_id);
            self.ownership_consumed_turn_order
                .retain(|known| known != turn_id);
        }
        self.prune_ownership_consumed_turn_ids();
        self.prune_prompt_generation_memberships();
    }

    fn reconcile_deferred_survivor_state(
        &mut self,
        deferred: &DeferredResult,
        survivor_turns: &[String],
    ) {
        let terminal_generations = Self::deferred_terminal_generations(deferred);
        let mut terminal_ownership_mentions = BTreeSet::new();
        if let Some(active_owner) = &deferred.active_owner_turn {
            terminal_ownership_mentions.insert(active_owner.clone());
        }
        terminal_ownership_mentions.extend(deferred.owner_turns.iter().cloned());
        terminal_ownership_mentions.extend(deferred.settlement_turns.iter().cloned());
        self.reconcile_survivor_state(
            survivor_turns,
            &terminal_generations,
            &terminal_ownership_mentions,
        );
    }

    fn commit_deferred_terminal_state(
        &mut self,
        deferred: &DeferredResult,
        survivor_turns: &[String],
    ) {
        self.reconcile_deferred_survivor_state(deferred, survivor_turns);
        for turn_id in &deferred.settlement_turns {
            if survivor_turns.iter().any(|survivor| survivor == turn_id) {
                continue;
            }
            self.note_ownership_consumed_turn(turn_id.clone());
        }
        if let Some(source_generation) = deferred.source_generation {
            for turn_id in &deferred.generation_membership_turns {
                if survivor_turns.iter().any(|survivor| survivor == turn_id) {
                    continue;
                }
                self.note_prompt_generation_membership(turn_id, source_generation);
            }
        }
    }

    fn resolve_deferred_result_terminal(
        &mut self,
        deferred: DeferredResult,
        disposition: DeferredTerminalDisposition,
        survivor_turns: &[String],
        exact_live_boundary_authority: bool,
    ) -> DeferredTerminalResolution {
        let mut effective_survivor_turns =
            deferred.survivor_turns.iter().cloned().collect::<Vec<_>>();
        for survivor_turn in survivor_turns {
            if !effective_survivor_turns
                .iter()
                .any(|known| known == survivor_turn)
            {
                effective_survivor_turns.push(survivor_turn.clone());
            }
        }
        effective_survivor_turns.sort();
        effective_survivor_turns.dedup();

        let mut cleanup_tool_ids = deferred
            .tools
            .iter()
            .filter(|tool| !tool.requires_exact_live_boundary || exact_live_boundary_authority)
            .map(|tool| tool.tool_id.clone())
            .collect::<Vec<_>>();
        cleanup_tool_ids.sort();
        cleanup_tool_ids.dedup();
        self.note_result_cleanup_tool_ids(&cleanup_tool_ids);
        self.commit_deferred_terminal_state(&deferred, &effective_survivor_turns);

        let settlement_survivor_filtered = deferred.settlement_turns.iter().any(|turn_id| {
            effective_survivor_turns
                .iter()
                .any(|survivor| survivor == turn_id)
        });
        let events = match disposition {
            DeferredTerminalDisposition::Failure => {
                let released_turns = deferred
                    .settlement_turns
                    .iter()
                    .filter(|turn_id| {
                        !effective_survivor_turns
                            .iter()
                            .any(|survivor| survivor == *turn_id)
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                self.released_deferred_result_settlement.note(
                    deferred.settlement_decision,
                    released_turns,
                    settlement_survivor_filtered,
                );
                deferred.failure_events
            }
            DeferredTerminalDisposition::Cancellation => deferred
                .failure_events
                .into_iter()
                .filter(|event| !matches!(event, AgentStreamEvent::TurnFailed { .. }))
                .collect(),
        };
        DeferredTerminalResolution {
            events,
            cleanup_tool_ids,
            effective_survivor_turns,
        }
    }

    fn note_deferred_survivor_evidence(&mut self, _request_id: &str, survivor_turns: &[String]) {
        if survivor_turns.is_empty() {
            return;
        }
        let generation_membership_turns = self
            .prompt_generation_memberships
            .keys()
            .cloned()
            .collect::<HashSet<_>>();
        let ownership_consumed_turns = self.ownership_consumed_turn_ids.clone();
        for interruption in &mut self.interruption_records {
            let Some(deferred) = interruption.deferred_result.as_mut() else {
                continue;
            };
            for survivor_turn in survivor_turns {
                let relevant_to_deferred_result =
                    Self::deferred_mentions_turn(deferred, survivor_turn)
                        || generation_membership_turns.contains(survivor_turn)
                        || ownership_consumed_turns.contains(survivor_turn);
                if relevant_to_deferred_result {
                    deferred.survivor_turns.insert(survivor_turn.clone());
                }
            }
        }
    }

    fn release_ineligible_deferred_records(
        &mut self,
        current_request_id: Option<&str>,
        preserve_target: Option<&InterruptionTarget>,
        survivor_turns: &[String],
    ) -> Vec<AgentStreamEvent> {
        let mut events = Vec::new();
        let mut index = 0;
        while index < self.interruption_records.len() {
            let interruption = &self.interruption_records[index];
            let Some(deferred) = &interruption.deferred_result else {
                index += 1;
                continue;
            };
            let target_claims_result = preserve_target.is_some_and(|target| {
                Self::interruption_record_matches_target(interruption, target)
            });
            let current_request_claims_result = current_request_id.is_some_and(|request_id| {
                deferred.eligible_interrupt_request_ids.contains(request_id)
            }) && target_claims_result;
            let has_live_eligible_interrupt = deferred
                .eligible_interrupt_request_ids
                .iter()
                .any(|request_id| self.pending_interrupts.contains_key(request_id));
            if has_live_eligible_interrupt || current_request_claims_result {
                index += 1;
                continue;
            }
            let interruption = self.interruption_records.remove(index);
            if let Some(deferred) = interruption.deferred_result {
                events.extend(
                    self.resolve_deferred_result_terminal(
                        deferred,
                        DeferredTerminalDisposition::Failure,
                        survivor_turns,
                        false,
                    )
                    .events,
                );
            }
        }
        events
    }

    fn recorded_generation_for_turn(&self, turn_id: &str) -> Option<u64> {
        if let Some(generation) = self
            .retired_canceled_turns
            .iter()
            .chain(self.pending_retirements())
            .find(|retired| retired.turn_id.as_deref() == Some(turn_id))
            .map(|retired| retired.generation)
        {
            return Some(generation);
        }
        self.prompt_generation_memberships.get(turn_id).copied()
    }

    pub(crate) fn prompt_generation_compatible_with_live(&self, turn_id: &str) -> bool {
        self.recorded_generation_for_turn(turn_id)
            .is_none_or(|generation| generation == self.turn_generation)
    }

    fn active_turn_matches_live_generation(&self, turn_id: &str) -> bool {
        self.active_turn_id.as_deref() == Some(turn_id)
            && self.prompt_generation_compatible_with_live(turn_id)
    }

    fn target_matches_active_generation(&self, target: &InterruptionTarget) -> bool {
        target
            .explicit_turn_id()
            .is_some_and(|turn_id| self.active_turn_matches_live_generation(turn_id))
    }

    fn target_independently_matches_live_boundary(&self, target: &InterruptionTarget) -> bool {
        if !self.turn_open {
            return false;
        }
        match target {
            InterruptionTarget::Explicit(turn_id) => {
                self.active_turn_id.as_deref() == Some(turn_id.as_str())
                    && self.prompt_generation_compatible_with_live(turn_id)
            }
            InterruptionTarget::Anonymous => self.active_turn_id.is_none(),
            InterruptionTarget::Unspecified | InterruptionTarget::BoundaryMiss => false,
        }
    }

    fn result_generation_evidence(
        &self,
        identity_turns: &[String],
        owner_turns: &[String],
    ) -> BTreeSet<u64> {
        let mut generations = BTreeSet::new();
        for turn_id in identity_turns.iter().chain(owner_turns.iter()) {
            if let Some(generation) = self.recorded_generation_for_turn(turn_id) {
                generations.insert(generation);
            }
        }
        if self.turn_open
            && let Some(active_turn_id) = self.active_turn_id.as_deref()
            && owner_turns
                .iter()
                .any(|turn_id| turn_id.as_str() == active_turn_id)
        {
            generations.insert(self.turn_generation);
        }
        generations
    }

    fn generation_evidence_matches_open_generation(
        &self,
        identity_turns: &[String],
        owner_turns: &[String],
    ) -> Option<bool> {
        let mut saw_generation = false;
        let mut matches_open_generation = true;
        for turn_id in identity_turns.iter().chain(owner_turns.iter()) {
            let Some(generation) = self.recorded_generation_for_turn(turn_id) else {
                continue;
            };
            saw_generation = true;
            matches_open_generation &= generation == self.turn_generation;
        }
        saw_generation.then_some(matches_open_generation)
    }

    fn result_touches_retired_generation(&self, identity_turns: &[String]) -> bool {
        identity_turns
            .iter()
            .any(|turn_id| self.retired_canceled_tag_matches(Some(turn_id)))
    }

    fn result_matches_open_generation(
        &self,
        identity_turns: &[String],
        owner_turns: &[String],
    ) -> bool {
        if self
            .generation_evidence_matches_open_generation(identity_turns, owner_turns)
            .is_some_and(|matches_open_generation| !matches_open_generation)
        {
            return false;
        }
        if let Some(active_turn_id) = self.active_turn_id.as_deref() {
            return owner_turns.iter().any(|turn_id| turn_id == active_turn_id);
        }
        if !self.turn_open {
            return false;
        }
        if identity_turns.is_empty() {
            return true;
        }
        if self.result_touches_retired_generation(identity_turns) {
            return false;
        }
        if let Some(matches_open_generation) =
            self.generation_evidence_matches_open_generation(identity_turns, owner_turns)
        {
            return matches_open_generation;
        }
        !owner_turns.is_empty()
    }

    fn result_cleanup_generations(
        &self,
        cleanup_turns: &[String],
        closes_open_generation: bool,
    ) -> BTreeSet<u64> {
        let mut generations = BTreeSet::new();
        if closes_open_generation {
            generations.insert(self.turn_generation);
        }
        if !self.turn_open && self.turn_generation == 0 {
            generations.insert(0);
        }
        for turn_id in cleanup_turns {
            if let Some(generation) = self.recorded_generation_for_turn(turn_id) {
                generations.insert(generation);
            }
        }
        generations
    }

    fn result_anonymous_cleanup_generations(
        &self,
        cleanup_turns: &[String],
        closes_open_generation: bool,
    ) -> BTreeSet<u64> {
        let mut generations = BTreeSet::new();
        if closes_open_generation {
            generations.insert(self.turn_generation);
        }
        if !self.turn_open && self.turn_generation == 0 {
            generations.insert(0);
        }
        let mut turn_generations = BTreeSet::new();
        for turn_id in cleanup_turns {
            if let Some(generation) = self.recorded_generation_for_turn(turn_id) {
                turn_generations.insert(generation);
            }
        }
        if turn_generations.len() == 1 {
            generations.extend(turn_generations);
        }
        generations
    }

    fn result_source_generation(
        &self,
        cleanup_turns: &[String],
        closes_open_generation: bool,
    ) -> Option<u64> {
        if closes_open_generation {
            return Some(self.turn_generation);
        }
        let mut generations = BTreeSet::new();
        for turn_id in cleanup_turns {
            if let Some(generation) = self.recorded_generation_for_turn(turn_id) {
                generations.insert(generation);
            }
        }
        if generations.len() == 1 {
            generations.into_iter().next()
        } else {
            None
        }
    }

    fn result_active_owner_turn(
        &self,
        identity_turns: &[String],
        owner_turns: &[String],
        closes_open_generation: bool,
    ) -> Option<String> {
        let active_turn_id = self.active_turn_id.as_ref()?;
        (owner_turns.iter().any(|turn_id| turn_id == active_turn_id)
            || (identity_turns.is_empty() && closes_open_generation))
            .then(|| active_turn_id.clone())
    }

    fn classify_result(&self, result: &ClaudeResultMessage) -> ResultTransition {
        let plural_result_list_present =
            result.user_message_uuids_present || !result.user_message_uuids.is_empty();
        let settlement_decision = if plural_result_list_present {
            DeferredSettlementDecision::ExplicitPlural
        } else {
            DeferredSettlementDecision::Fallback
        };
        let explicit_empty_plural =
            plural_result_list_present && result.user_message_uuids.is_empty();
        let all_consumed_turns = result.consumed_user_message_uuids();
        let result_turn_id = result.user_message_uuid.clone().filter(|turn_id| {
            all_consumed_turns
                .iter()
                .any(|consumed_turn| consumed_turn == turn_id)
        });
        let identity_turns = Self::result_identity_turns(result, &all_consumed_turns);
        let consumed_turns = all_consumed_turns
            .iter()
            .filter(|turn_id| self.result_turn_authorized_for_boundary(turn_id))
            .cloned()
            .collect::<Vec<_>>();
        let rejects_all_consumed = !all_consumed_turns.is_empty() && consumed_turns.is_empty();
        let rejects_explicit_turn = consumed_turns.is_empty()
            && result_turn_id.as_deref().is_some_and(|explicit_turn_id| {
                !self.result_turn_authorized_for_boundary(explicit_turn_id)
            });

        let mut turn_id = result_turn_id.clone();
        if turn_id.as_deref().is_some_and(|explicit_turn_id| {
            !self.result_turn_authorized_for_boundary(explicit_turn_id)
        }) {
            turn_id = consumed_turns.first().cloned();
        }
        let replacement_abort = !result.subtype.is_success()
            && identity_turns.is_empty()
            && !explicit_empty_plural
            && self.turn_open
            && self.pending_interrupts.is_empty()
            && self
                .retired_canceled_turns
                .iter()
                .any(|turn| turn.generation.saturating_add(1) == self.turn_generation)
            && result.errors.iter().any(|error| {
                error
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                    .any(|word| word.eq_ignore_ascii_case("aborted"))
            });
        // Once the canceled result has arrived, the replacement owns its own
        // untagged abort. Include it in normal terminal and tool cleanup.
        let owner_turns = if replacement_abort
            && !self.awaiting_previous_result
            && let Some(active) = &self.active_turn_id
        {
            vec![active.clone()]
        } else {
            self.result_owner_turns(
                &consumed_turns,
                &identity_turns,
                !plural_result_list_present,
            )
        };
        if turn_id.is_none() && owner_turns.len() == 1 {
            turn_id = owner_turns.first().cloned();
        }
        let anonymous_result = owner_turns.is_empty();
        let mut settlement_turns = if all_consumed_turns.is_empty() {
            owner_turns.clone()
        } else {
            all_consumed_turns.clone()
        };
        settlement_turns.sort();
        settlement_turns.dedup();
        let mut cleanup_turns = all_consumed_turns.clone();
        for owner_turn in &owner_turns {
            if !cleanup_turns.iter().any(|turn_id| turn_id == owner_turn) {
                cleanup_turns.push(owner_turn.clone());
            }
        }
        cleanup_turns.sort();
        cleanup_turns.dedup();
        let mut closes_open_generation =
            self.result_matches_open_generation(&identity_turns, &owner_turns);
        if explicit_empty_plural {
            closes_open_generation = false;
        }
        let generation_evidence = self.result_generation_evidence(&identity_turns, &owner_turns);
        let generation_conflict = generation_evidence.len() > 1;
        let generation_conflicts_open = self
            .generation_evidence_matches_open_generation(&identity_turns, &owner_turns)
            .is_some_and(|matches_open_generation| !matches_open_generation);
        let mut cleanup_generations =
            self.result_cleanup_generations(&cleanup_turns, closes_open_generation);
        let mut anonymous_cleanup_generations =
            self.result_anonymous_cleanup_generations(&cleanup_turns, closes_open_generation);
        if explicit_empty_plural {
            cleanup_generations.clear();
        }
        if generation_conflicts_open || explicit_empty_plural {
            anonymous_cleanup_generations.clear();
        }
        if anonymous_result
            && let Some(interruption_index) =
                self.interruption_record_index_for_result(&owner_turns, anonymous_result)
        {
            let interruption = &self.interruption_records[interruption_index];
            for turn_id in interruption.identity_turns() {
                if let Some(generation) = self.recorded_generation_for_turn(&turn_id) {
                    anonymous_cleanup_generations.insert(generation);
                }
            }
            if let Some(retirement) = &interruption.pending_retirement {
                anonymous_cleanup_generations.insert(retirement.generation);
            }
            anonymous_cleanup_generations.extend(interruption.canceled_generations.iter().copied());
        }
        let source_generation = if generation_conflict {
            None
        } else {
            self.result_source_generation(&cleanup_turns, closes_open_generation)
        };
        let active_owner_turn =
            self.result_active_owner_turn(&identity_turns, &owner_turns, closes_open_generation);
        let eligible_interrupt_request_ids =
            self.matching_pending_interrupt_request_ids(&owner_turns, anonymous_result);

        ResultTransition {
            replacement_abort,
            identity_turns,
            all_consumed_turns,
            consumed_turns,
            owner_turns,
            settlement_turns,
            settlement_decision,
            cleanup_turns,
            cleanup_generations,
            anonymous_cleanup_generations,
            source_generation,
            generation_conflict,
            generation_evidence,
            active_owner_turn,
            eligible_interrupt_request_ids,
            turn_id,
            anonymous_result,
            closes_open_generation,
            rejects_all_consumed,
            rejects_explicit_turn,
        }
    }

    fn translate_result(&mut self, result: &ClaudeResultMessage) -> Vec<AgentStreamEvent> {
        // Upstream counts every result (in a `finally`), failed or suppressed ones too, with or
        // without usage: only the session's first result reports its own totals as the context.
        let first_result = self.completed_result_turns == 0;
        self.completed_result_turns += 1;
        if let Some(max) = result.context_window(self.active_model()) {
            self.context_max = Some(max);
        }
        let compacted_context_tokens = self.compacted_context_tokens.take();
        let transition = self.classify_result(result);
        let mut events = self.ensure_thread(&result.session_id);
        let metrics = self
            .result_meter
            .observe(result, self.configured_model.as_deref());
        // A replacement init retires the accepted interrupt record. Claude can still
        // send the old request's untagged abort after that init. Do not attribute
        // it to the new prompt or close its generation.
        if std::mem::take(&mut self.awaiting_previous_result) && transition.replacement_abort {
            return events;
        }
        let failed = !result.subtype.is_success() || result.is_error;
        let turn_id = transition.turn_id.clone();
        let owner_turns = transition.owner_turns.clone();
        let anonymous_result = transition.anonymous_result;
        let closes_open_generation = transition.closes_open_generation;
        let interruption_result_relevant =
            self.interruption_may_apply_to_result(&owner_turns, anonymous_result);
        let interruption_may_apply = failed && interruption_result_relevant;
        let mut interruption_index = interruption_result_relevant
            .then(|| self.interruption_record_index_for_result(&owner_turns, anonymous_result))
            .flatten();
        let mut result_settlement_turns = transition.all_consumed_turns.clone();
        result_settlement_turns.sort();
        result_settlement_turns.dedup();
        if interruption_may_apply
            && transition.generation_conflict
            && interruption_index.is_some_and(|index| {
                let interruption = &self.interruption_records[index];
                !interruption.accepted
                    && interruption
                        .deferred_result
                        .as_ref()
                        .is_some_and(|deferred| {
                            deferred.identity_turns == transition.identity_turns
                                && deferred.owner_turns == transition.owner_turns
                                && deferred.settlement_turns == result_settlement_turns
                        })
            })
        {
            return events;
        }

        let ownership_consumed_snapshot = (
            self.ownership_consumed_turn_ids.clone(),
            self.ownership_consumed_turn_order.clone(),
        );
        let generation_membership_snapshot = self.prompt_generation_memberships.clone();
        let generation_membership_turns = Self::result_generation_membership_turns(&transition);
        if let Some(source_generation) = transition.source_generation {
            for turn_id in &generation_membership_turns {
                self.note_prompt_generation_membership(turn_id, source_generation);
            }
        }
        self.mark_interruption_results_handled(&transition.identity_turns);
        self.drain_handled_interruption_records();

        for consumed_turn in &transition.all_consumed_turns {
            self.note_ownership_consumed_turn(consumed_turn.clone());
        }
        if transition.rejects_all_consumed || transition.rejects_explicit_turn {
            if closes_open_generation {
                events.extend(self.close_active_generation());
            }
            let cleanup_tool_ids = self.open_tool_ids_for_turns(
                &transition.cleanup_turns,
                &transition.cleanup_generations,
                &transition.anonymous_cleanup_generations,
            );
            self.note_result_cleanup_tool_ids(&cleanup_tool_ids);
            if failed {
                events.extend(self.fail_tools(cleanup_tool_ids, None));
            } else {
                self.settle_tools(cleanup_tool_ids);
            }
            return events;
        }

        let retirement_candidate = if interruption_may_apply && closes_open_generation {
            let fallback_turn_id = turn_id
                .clone()
                .or_else(|| transition.consumed_turns.first().cloned())
                .or_else(|| owner_turns.first().cloned())
                .or_else(|| self.unambiguous_prompt_turn_id());
            Some(self.capture_canceled_turn_output(fallback_turn_id))
        } else {
            None
        };
        let had_assistant_text = self.emitted_assistant_text;
        if closes_open_generation {
            events.extend(self.close_active_generation());
        }
        let usage = result.usage.as_ref().map(|usage| AgentUsage {
            input_tokens: usage.get("input_tokens").and_then(Value::as_f64),
            cached_input_tokens: usage.get("cache_read_input_tokens").and_then(Value::as_f64),
            output_tokens: usage.get("output_tokens").and_then(Value::as_f64),
            total_cost_usd: result.total_cost_usd,
            context_window_max_tokens: self.context_max,
            context_window_used_tokens: self
                .request_usage
                .as_ref()
                .and_then(RequestUsage::total)
                .or_else(|| result_context_window_used_tokens(usage, first_result))
                .or(compacted_context_tokens),
        });
        if failed {
            let error = if result.subtype == ClaudeResultSubtype::Success && result.is_error {
                result
                    .result
                    .clone()
                    .unwrap_or_else(|| "Claude reported a failed result".to_string())
            } else if !result.errors.is_empty() {
                result.errors.join("\n")
            } else {
                format!("Claude turn ended with {}", result.subtype.as_str())
            };
            let cleanup_tool_ids = self.open_tool_ids_for_turns(
                &transition.cleanup_turns,
                &transition.cleanup_generations,
                &transition.anonymous_cleanup_generations,
            );
            let turn_already_ended =
                interruption_index.is_some_and(|index| self.interruption_records[index].turn_ended);
            let interruption_already_accepted =
                interruption_index.is_some_and(|index| self.interruption_records[index].accepted);
            let protect_deferred_live_tools = transition.generation_conflict
                && interruption_may_apply
                && !turn_already_ended
                && !interruption_already_accepted
                && self.turn_open;
            let mut deferred_tools = self.tool_ownerships(&cleanup_tool_ids);
            for tool in &mut deferred_tools {
                tool.requires_exact_live_boundary =
                    protect_deferred_live_tools && tool.generation == self.turn_generation;
            }
            let provisional_cleanup_tool_ids = deferred_tools
                .iter()
                .filter(|tool| !tool.requires_exact_live_boundary)
                .map(|tool| tool.tool_id.clone())
                .collect::<Vec<_>>();
            let mut failure_events =
                self.fail_tools(provisional_cleanup_tool_ids.clone(), turn_id.clone());
            if let Some(usage) = usage {
                failure_events.push(AgentStreamEvent::UsageUpdated {
                    provider: PROVIDER.into(),
                    turn_id: turn_id.clone(),
                    usage,
                });
            }
            failure_events.push(AgentStreamEvent::TurnFailed {
                provider: PROVIDER.to_string(),
                turn_id: turn_id.clone(),
                error,
                code: Some(result.subtype.as_str().to_string()),
                diagnostic: None,
            });

            if interruption_may_apply && turn_already_ended {
                let suppresses_accepted_interruption = interruption_index
                    .is_some_and(|index| self.interruption_records[index].accepted);
                if let Some(index) = interruption_index
                    && self.interruption_records[index].accepted
                {
                    self.bind_interruption_result(index, &owner_turns, anonymous_result);
                    self.interruption_records.remove(index);
                }
                if suppresses_accepted_interruption {
                    self.note_result_cleanup_tool_ids(&provisional_cleanup_tool_ids);
                    events.extend(
                        failure_events
                            .into_iter()
                            .filter(|event| !matches!(event, AgentStreamEvent::TurnFailed { .. })),
                    );
                }
                self.drain_handled_interruption_records();
                return events;
            }

            let mut suppress_failure = false;
            let mut defer_failure = false;
            let mut retirement_generation = None;
            if interruption_may_apply {
                let index = interruption_index.unwrap_or_else(|| {
                    let mut interruption = TurnInterruption::new();
                    interruption
                        .target_turn_ids
                        .extend(owner_turns.iter().cloned());
                    self.interruption_records.push(interruption);
                    self.interruption_records.len() - 1
                });
                interruption_index = Some(index);
                {
                    let interruption = &mut self.interruption_records[index];
                    interruption.turn_ended = true;
                    for owner_turn in &owner_turns {
                        interruption.target_turn_ids.insert(owner_turn.clone());
                    }
                    if let Some(retirement) = retirement_candidate {
                        if let Some(retired_turn_id) = retirement.turn_id.clone() {
                            interruption.target_turn_ids.insert(retired_turn_id);
                        }
                        if !interruption.accepted {
                            retirement_generation = Some(retirement.generation);
                            if let Some(existing) = interruption.pending_retirement.as_mut() {
                                existing.merge(retirement);
                            } else {
                                interruption.pending_retirement = Some(retirement);
                            }
                        }
                    }
                    if interruption.accepted {
                        suppress_failure = true;
                    } else {
                        defer_failure = true;
                    }
                }
            }
            if let Some(generation) = retirement_generation {
                self.invalidate_successor_output_evidence_for_retirement(generation);
            }
            if suppress_failure {
                if let Some(index) = interruption_index {
                    self.bind_interruption_result(index, &owner_turns, anonymous_result);
                    self.interruption_records.remove(index);
                }
                self.note_result_cleanup_tool_ids(&provisional_cleanup_tool_ids);
                events.extend(
                    failure_events
                        .into_iter()
                        .filter(|event| !matches!(event, AgentStreamEvent::TurnFailed { .. })),
                );
                self.drain_handled_interruption_records();
                return events;
            }
            if defer_failure {
                self.ownership_consumed_turn_ids = ownership_consumed_snapshot.0;
                self.ownership_consumed_turn_order = ownership_consumed_snapshot.1;
                self.prompt_generation_memberships = generation_membership_snapshot;
                if let Some(index) = interruption_index {
                    let interruption = &mut self.interruption_records[index];
                    interruption.deferred_result = Some(DeferredResult {
                        failure_events,
                        identity_turns: transition.identity_turns.clone(),
                        owner_turns: owner_turns.clone(),
                        settlement_turns: transition.settlement_turns.clone(),
                        settlement_decision: transition.settlement_decision,
                        generation_membership_turns,
                        active_owner_turn: transition.active_owner_turn.clone(),
                        source_generation: transition.source_generation,
                        generation_conflict: transition.generation_conflict,
                        generation_evidence: transition.generation_evidence.clone(),
                        eligible_interrupt_request_ids: transition
                            .eligible_interrupt_request_ids
                            .clone(),
                        survivor_turns: BTreeSet::new(),
                        tools: deferred_tools,
                        generations: transition.cleanup_generations.clone(),
                    });
                }
                return events;
            }
            self.note_result_cleanup_tool_ids(&provisional_cleanup_tool_ids);
            events.extend(failure_events);
            self.drain_handled_interruption_records();
            return events;
        }

        let cleanup_tool_ids = self.open_tool_ids_for_turns(
            &transition.cleanup_turns,
            &transition.cleanup_generations,
            &transition.anonymous_cleanup_generations,
        );
        self.note_result_cleanup_tool_ids(&cleanup_tool_ids);
        self.settle_tools(cleanup_tool_ids);
        if interruption_result_relevant && let Some(index) = interruption_index {
            self.bind_interruption_result(index, &owner_turns, anonymous_result);
        }
        self.drain_handled_interruption_records();

        if !had_assistant_text {
            let output_tokens = result
                .usage
                .as_ref()
                .and_then(|usage| usage.get("output_tokens"))
                .and_then(Value::as_f64);
            if output_tokens == Some(0.0)
                && let Some(text) = &result.result
            {
                events.push(timeline(
                    AgentTimelineItem::AssistantMessage {
                        text: text.clone(),
                        message_id: Some(result.uuid.clone()),
                    },
                    turn_id.clone(),
                ));
            }
        }
        events.push(AgentStreamEvent::TurnCompleted {
            provider: PROVIDER.to_string(),
            turn_id,
            usage,
            metrics: Some(metrics),
        });
        events
    }

    pub(crate) fn defers_result_completion(&self, result: &ClaudeResultMessage) -> bool {
        let failed = result.is_error || !result.subtype.is_success();
        if !failed {
            return false;
        }
        let transition = self.classify_result(result);
        if transition.rejects_all_consumed || transition.rejects_explicit_turn {
            return false;
        }
        if transition.eligible_interrupt_request_ids.is_empty() {
            return false;
        }
        self.interruption_record_index_for_result(
            &transition.owner_turns,
            transition.anonymous_result,
        )
        .is_none_or(|index| {
            let interruption = &self.interruption_records[index];
            !interruption.accepted
                && (!interruption.turn_ended || interruption.deferred_result.is_some())
        })
    }

    fn deferred_target_turns(deferred: &DeferredResult) -> Vec<String> {
        fn push_unique(turns: &mut Vec<String>, turn_id: &str) {
            if !turns.iter().any(|known| known.as_str() == turn_id) {
                turns.push(turn_id.to_string());
            }
        }

        let mut turns: Vec<String> = Vec::new();
        if let Some(active_owner) = &deferred.active_owner_turn {
            push_unique(&mut turns, active_owner.as_str());
        }
        for turn_id in &deferred.owner_turns {
            push_unique(&mut turns, turn_id.as_str());
        }
        for turn_id in &deferred.settlement_turns {
            push_unique(&mut turns, turn_id.as_str());
        }
        turns
    }

    pub(crate) fn deferred_result_turns(&self) -> Vec<String> {
        let mut turns = Vec::new();
        for deferred in self
            .interruption_records
            .iter()
            .filter_map(|interruption| interruption.deferred_result.as_ref())
        {
            for turn_id in Self::deferred_target_turns(deferred) {
                if !turns.iter().any(|known| known == &turn_id) {
                    turns.push(turn_id);
                }
            }
        }
        turns
    }

    pub(crate) fn ineligible_deferred_result_turns_for_request(
        &self,
        request_id: &str,
    ) -> Vec<String> {
        let mut turns = self
            .interruption_records
            .iter()
            .filter(|interruption| {
                interruption.deferred_result.is_some()
                    && !Self::deferred_result_eligible_for_request(interruption, request_id)
            })
            .filter_map(|interruption| interruption.deferred_result.as_ref())
            .flat_map(Self::deferred_target_turns)
            .collect::<Vec<_>>();
        turns.sort();
        turns.dedup();
        turns
    }

    pub(crate) fn deferred_result_turns_for_target_and_request(
        &self,
        target: &InterruptionTarget,
        request_id: &str,
    ) -> Vec<String> {
        let mut turns = self
            .interruption_records
            .iter()
            .filter(|interruption| {
                interruption.deferred_result.is_some()
                    && Self::deferred_result_eligible_for_request(interruption, request_id)
                    && Self::interruption_record_matches_target(interruption, target)
            })
            .filter_map(|interruption| interruption.deferred_result.as_ref())
            .flat_map(|deferred| {
                deferred
                    .settlement_turns
                    .iter()
                    .filter(|turn_id| !deferred.survivor_turns.contains(turn_id.as_str()))
                    .cloned()
            })
            .collect::<Vec<_>>();
        turns.sort();
        turns.dedup();
        turns
    }

    pub(crate) fn deferred_survivor_turns_for_request(&self, request_id: &str) -> Vec<String> {
        let mut turns = self
            .interruption_records
            .iter()
            .filter(|interruption| {
                Self::deferred_result_eligible_for_request(interruption, request_id)
            })
            .filter_map(|interruption| interruption.deferred_result.as_ref())
            .flat_map(|deferred| deferred.survivor_turns.iter().cloned())
            .collect::<Vec<_>>();
        turns.sort();
        turns.dedup();
        turns
    }

    pub(crate) fn has_deferred_result_for_target_and_request(
        &self,
        target: &InterruptionTarget,
        request_id: &str,
    ) -> bool {
        self.interruption_records.iter().any(|interruption| {
            interruption.deferred_result.is_some()
                && Self::deferred_result_eligible_for_request(interruption, request_id)
                && Self::interruption_record_matches_target(interruption, target)
        })
    }

    fn deferred_unsettled_identity_turns(deferred: &DeferredResult) -> Vec<String> {
        deferred
            .identity_turns
            .iter()
            .filter(|turn_id| {
                !deferred
                    .settlement_turns
                    .iter()
                    .any(|settled| settled.as_str() == turn_id.as_str())
            })
            .cloned()
            .collect()
    }

    pub(crate) fn deferred_unsettled_identity_turns_for_target_and_request(
        &self,
        target: &InterruptionTarget,
        request_id: &str,
    ) -> Vec<String> {
        let mut turns = self
            .interruption_records
            .iter()
            .filter(|interruption| {
                interruption.deferred_result.is_some()
                    && Self::deferred_result_eligible_for_request(interruption, request_id)
                    && Self::interruption_record_matches_target(interruption, target)
            })
            .filter_map(|interruption| interruption.deferred_result.as_ref())
            .flat_map(Self::deferred_unsettled_identity_turns)
            .collect::<Vec<_>>();
        turns.sort();
        turns.dedup();
        turns
    }

    fn matching_deferred_results(
        &self,
        target: &InterruptionTarget,
        request_id: Option<&str>,
    ) -> Vec<&DeferredResult> {
        self.interruption_records
            .iter()
            .filter(|interruption| {
                interruption.deferred_result.is_some()
                    && Self::interruption_record_matches_target(interruption, target)
                    && request_id.is_none_or(|request_id| {
                        Self::deferred_result_eligible_for_request(interruption, request_id)
                    })
            })
            .filter_map(|interruption| interruption.deferred_result.as_ref())
            .collect()
    }

    fn deferred_target_generation_matches_open(
        &self,
        target: &InterruptionTarget,
        request_id: Option<&str>,
    ) -> bool {
        let deferred_results = self.matching_deferred_results(target, request_id);
        let generation_open = self.turn_open || self.target_matches_active_generation(target);
        let independent_live_boundary = self.target_independently_matches_live_boundary(target);
        deferred_results.is_empty()
            || (generation_open
                && deferred_results.iter().all(|deferred| {
                    if deferred.generation_conflict {
                        independent_live_boundary
                    } else {
                        deferred.source_generation == Some(self.turn_generation)
                    }
                }))
    }

    fn deferred_target_generation_scope(
        &self,
        target: &InterruptionTarget,
        request_id: Option<&str>,
    ) -> BTreeSet<u64> {
        let independent_live_boundary = self.target_independently_matches_live_boundary(target);
        let mut generations = BTreeSet::new();
        for deferred in self.matching_deferred_results(target, request_id) {
            if deferred.generation_conflict {
                for generation in &deferred.generation_evidence {
                    if independent_live_boundary || *generation != self.turn_generation {
                        generations.insert(*generation);
                    }
                }
            } else if let Some(source_generation) = deferred.source_generation {
                generations.insert(source_generation);
            }
        }
        generations
    }

    pub(crate) fn has_deferred_result(&self) -> bool {
        self.interruption_records
            .iter()
            .any(|interruption| interruption.deferred_result.is_some())
    }

    pub(crate) fn has_deferred_result_for_request(&self, request_id: &str) -> bool {
        self.interruption_records.iter().any(|interruption| {
            interruption.deferred_result.is_some()
                && Self::deferred_result_eligible_for_request(interruption, request_id)
        })
    }

    pub(crate) fn take_released_deferred_result_settlement(
        &mut self,
    ) -> ReleasedDeferredSettlement {
        std::mem::replace(
            &mut self.released_deferred_result_settlement,
            ReleasedDeferredSettlement::None,
        )
    }

    #[cfg(test)]
    pub(crate) fn take_released_deferred_result_turns(&mut self) -> Vec<String> {
        self.take_released_deferred_result_settlement().into_turns()
    }

    #[cfg(test)]
    pub(crate) fn ownership_consumed_turn_count(&self) -> usize {
        self.ownership_consumed_turn_ids.len()
    }

    #[cfg(test)]
    pub(crate) fn generation_membership_count(&self) -> usize {
        self.prompt_generation_memberships.len()
    }

    #[cfg(test)]
    pub(crate) fn insert_tool_for_test(
        &mut self,
        tool_id: &str,
        turn_id: Option<String>,
        generation: u64,
    ) {
        self.tools.insert(
            tool_id.to_string(),
            ToolEntry {
                name: "Write".to_string(),
                input: BTreeMap::new(),
                partial_json: String::new(),
                turn_id,
                generation,
            },
        );
    }

    #[cfg(test)]
    pub(crate) fn interruption_tool_scope(
        &self,
        target: &InterruptionTarget,
    ) -> Option<Vec<String>> {
        self.interruption_tool_scope_inner(target, None)
    }

    pub(crate) fn interruption_tool_scope_for_request(
        &self,
        target: &InterruptionTarget,
        request_id: &str,
    ) -> Option<Vec<String>> {
        self.interruption_tool_scope_inner(target, Some(request_id))
    }

    pub(crate) fn ineligible_deferred_tool_ids_for_request(&self, request_id: &str) -> Vec<String> {
        let mut ids = self
            .interruption_records
            .iter()
            .filter(|interruption| {
                !Self::deferred_result_eligible_for_request(interruption, request_id)
            })
            .filter_map(|interruption| interruption.deferred_result.as_ref())
            .flat_map(|deferred| {
                deferred
                    .tools
                    .iter()
                    .map(|tool| tool.tool_id.clone())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        ids.sort();
        ids.dedup();
        ids
    }

    fn interruption_tool_scope_inner(
        &self,
        target: &InterruptionTarget,
        request_id: Option<&str>,
    ) -> Option<Vec<String>> {
        if matches!(target, InterruptionTarget::BoundaryMiss) {
            return Some(Vec::new());
        }
        let matching_deferred_results = self.matching_deferred_results(target, request_id);
        if matches!(target, InterruptionTarget::Unspecified) && matching_deferred_results.is_empty()
        {
            return None;
        }
        let mut generation_scope = self.deferred_target_generation_scope(target, request_id);
        let generation_open = self.turn_open || self.target_matches_active_generation(target);
        let deferred_open_matches =
            self.deferred_target_generation_matches_open(target, request_id);
        let exact_live_boundary_authority = matches!(target, InterruptionTarget::Explicit(_))
            && self.target_independently_matches_live_boundary(target);
        match target {
            InterruptionTarget::Explicit(target_turn_id) => {
                if generation_open
                    && deferred_open_matches
                    && self.prompt_generation_compatible_with_live(target_turn_id)
                    && (self
                        .active_turn_id
                        .as_deref()
                        .is_none_or(|active| active == target_turn_id.as_str())
                        || self
                            .prompt_generation_memberships
                            .get(target_turn_id.as_str())
                            .is_some_and(|generation| *generation == self.turn_generation))
                {
                    generation_scope.insert(self.turn_generation);
                }
            }
            InterruptionTarget::Anonymous => {
                if self.turn_open && self.active_turn_id.is_none() && deferred_open_matches {
                    generation_scope.insert(self.turn_generation);
                }
            }
            InterruptionTarget::Unspecified | InterruptionTarget::BoundaryMiss => {}
        }
        let mut ids = self
            .tools
            .iter()
            .filter_map(|(id, tool)| {
                let included = match (target, tool.turn_id.as_deref()) {
                    (InterruptionTarget::Unspecified, _) => {
                        generation_scope.contains(&tool.generation)
                    }
                    (InterruptionTarget::Anonymous, None) => {
                        generation_scope.contains(&tool.generation)
                    }
                    (InterruptionTarget::Explicit(target_turn_id), Some(owner)) => {
                        owner == target_turn_id.as_str()
                            && generation_scope.contains(&tool.generation)
                    }
                    (InterruptionTarget::Explicit(_), None) => {
                        generation_scope.contains(&tool.generation)
                    }
                    _ => false,
                };
                included.then(|| id.clone())
            })
            .collect::<Vec<_>>();

        for interruption in &self.interruption_records {
            let Some(deferred) = &interruption.deferred_result else {
                continue;
            };
            if !Self::interruption_record_matches_target(interruption, target) {
                continue;
            }
            if let Some(request_id) = request_id
                && !Self::deferred_result_eligible_for_request(interruption, request_id)
            {
                continue;
            }
            for tool in &deferred.tools {
                let conflicted_generation_in_scope =
                    !deferred.generation_conflict || generation_scope.contains(&tool.generation);
                let included = match (target, tool.turn_id.as_deref()) {
                    (InterruptionTarget::Unspecified, _) => conflicted_generation_in_scope,
                    (InterruptionTarget::Anonymous, None) => conflicted_generation_in_scope,
                    (InterruptionTarget::Explicit(target_turn_id), Some(owner)) => {
                        let exact_live_merged_owner = exact_live_boundary_authority
                            && tool.requires_exact_live_boundary
                            && tool.generation == self.turn_generation
                            && deferred.active_owner_turn.as_deref()
                                == Some(target_turn_id.as_str());
                        (owner == target_turn_id.as_str() || exact_live_merged_owner)
                            && conflicted_generation_in_scope
                    }
                    (InterruptionTarget::Explicit(target_turn_id), None) => {
                        (if deferred.generation_conflict {
                            generation_scope.contains(&tool.generation)
                        } else {
                            deferred.generations.contains(&tool.generation)
                        }) && (deferred
                            .owner_turns
                            .iter()
                            .any(|owner| owner == target_turn_id)
                            || deferred.active_owner_turn.as_deref()
                                == Some(target_turn_id.as_str()))
                    }
                    _ => false,
                };
                if included && !ids.iter().any(|id| id == &tool.tool_id) {
                    ids.push(tool.tool_id.clone());
                }
            }
        }
        ids.sort();
        Some(ids)
    }

    pub(crate) fn observe_subagent_hook(
        &mut self,
        input: &serde_json::Value,
    ) -> Option<AgentStreamEvent> {
        self.subagents.observe_hook(input)
    }

    pub(crate) fn finish_subagents(&mut self) -> Vec<AgentStreamEvent> {
        self.subagents.retire()
    }

    pub(crate) fn translate_content(
        &mut self,
        frame: &ClaudeInboundFrame,
    ) -> Vec<AgentStreamEvent> {
        match frame {
            ClaudeInboundFrame::StreamEvent(f) => self.translate_stream_event(f),
            ClaudeInboundFrame::Assistant(f) => self.translate_assistant(f),
            ClaudeInboundFrame::User(f) => self.translate_user(f),
            _ => unreachable!(),
        }
    }

    pub(crate) fn workflow_path<'a>(
        &self,
        task: &'a crate::wire::ClaudeTaskEvent,
    ) -> Option<&'a str> {
        self.subagents.workflow_path(task)
    }

    pub(crate) fn translate_task_with_output(
        &mut self,
        task: &crate::wire::ClaudeTaskEvent,
        output: Option<String>,
    ) -> Vec<AgentStreamEvent> {
        self.subagents.task_with_output(task, output)
    }

    pub fn translate_frame(&mut self, frame: &ClaudeInboundFrame) -> Vec<AgentStreamEvent> {
        match frame {
            ClaudeInboundFrame::SystemInit(init) => self.translate_system_init(init),
            ClaudeInboundFrame::SystemStatus {
                compacting,
                permission_mode,
            } => {
                let mut events = Vec::new();
                if let Some(mode) = permission_mode
                    && crate::ClaudePermissionMode::parse(mode).is_ok()
                    && self.current_mode.as_ref() != Some(mode)
                {
                    self.current_mode = Some(mode.clone());
                    events.push(AgentStreamEvent::ModeChanged {
                        provider: PROVIDER.into(),
                        current_mode_id: self.current_mode.clone(),
                        available_modes: claude_modes(),
                    });
                }
                if !compacting || self.compaction_marker_open {
                    return events;
                }
                self.compaction_marker_open = true;
                self.awaiting_compaction_summary = true;
                events.push(timeline(
                    AgentTimelineItem::Compaction {
                        status: CompactionStatus::Loading,
                        trigger: None,
                        pre_tokens: None,
                    },
                    None,
                ));
                events
            }
            ClaudeInboundFrame::CompactBoundary {
                trigger,
                pre_tokens,
                post_tokens,
            } => {
                self.compaction_marker_open = false;
                self.compacted_context_tokens = *post_tokens;
                self.request_usage = None;
                self.last_used = None;
                vec![
                    timeline(
                        AgentTimelineItem::Compaction {
                            status: CompactionStatus::Completed,
                            trigger: Some(if trigger.as_deref() == Some("manual") {
                                CompactionTrigger::Manual
                            } else {
                                CompactionTrigger::Auto
                            }),
                            pre_tokens: *pre_tokens,
                        },
                        None,
                    ),
                    self.usage_event(*post_tokens, None),
                ]
            }
            ClaudeInboundFrame::Notification {
                key,
                priority,
                text,
            } => {
                let level = match priority.as_deref() {
                    Some("high" | "immediate") => NotificationLevel::Warning,
                    _ => NotificationLevel::Info,
                };
                let message = if key.as_deref() == Some("stop-hook-error") {
                    text.strip_suffix(" · ctrl+o to see").unwrap_or(text)
                } else {
                    text
                };
                vec![timeline(
                    AgentTimelineItem::Notification {
                        level,
                        message: message.to_owned(),
                    },
                    None,
                )]
            }

            ClaudeInboundFrame::Task(task) => self.subagents.task(task),
            ClaudeInboundFrame::StreamEvent(_)
            | ClaudeInboundFrame::Assistant(_)
            | ClaudeInboundFrame::User(_) => {
                let parent = match frame {
                    ClaudeInboundFrame::StreamEvent(f) => &f.parent_tool_use_id,
                    ClaudeInboundFrame::Assistant(f) => &f.parent_tool_use_id,
                    ClaudeInboundFrame::User(f) => &f.parent_tool_use_id,
                    _ => unreachable!(),
                };
                if let Some(id) = parent.as_deref().filter(|id| !id.is_empty()) {
                    return self
                        .subagents
                        .sidechain(id, frame, self.image_store.as_ref());
                }
                let filtered = self.subagents.extract_notifications(frame);
                let frame = filtered.as_ref().map_or(frame, |(frame, _)| frame);
                let mut events = self.translate_content(frame);
                events.extend(self.subagents.observe(frame, None, &events, &self.tools));
                if let Some((_, notices)) = filtered {
                    events.extend(notices);
                }
                events
            }
            ClaudeInboundFrame::Result(result) => self.translate_result(result),
            ClaudeInboundFrame::UnknownMessage(message) => {
                if self.logged_unknown_frames.insert((
                    message["type"].as_str().map(str::to_owned),
                    message["subtype"].as_str().map(str::to_owned),
                )) {
                    eprintln!(
                        "DEBUG ignoring Claude output type={:?} subtype={:?}",
                        message["type"].as_str(),
                        message["subtype"].as_str()
                    );
                }
                Vec::new()
            }
            ClaudeInboundFrame::RateLimitEvent(_)
            | ClaudeInboundFrame::ControlRequest(_)
            | ClaudeInboundFrame::ControlResponse(_)
            | ClaudeInboundFrame::ControlCancelRequest { .. } => Vec::new(),
        }
    }

    pub(crate) fn note_interrupt_started(&mut self, request_id: String) {
        self.pending_interrupts
            .insert(request_id, PendingInterrupt::unscoped());
    }

    pub(crate) fn note_interrupt_started_with_boundary(
        &mut self,
        request_id: String,
        boundary_turn_ids: BTreeSet<String>,
    ) {
        self.pending_interrupts
            .insert(request_id, PendingInterrupt::scoped(boundary_turn_ids));
    }

    pub(crate) fn note_interrupt_failed(&mut self, request_id: &str) -> Vec<AgentStreamEvent> {
        if self.pending_interrupts.remove(request_id).is_none() {
            return Vec::new();
        }
        self.release_ineligible_deferred_records(None, None, &[])
    }

    #[cfg(test)]
    pub(crate) fn note_interrupted(
        &mut self,
        request_id: &str,
        target_turn_id: Option<String>,
    ) -> Vec<AgentStreamEvent> {
        let target = target_turn_id
            .map(InterruptionTarget::Explicit)
            .unwrap_or(InterruptionTarget::Unspecified);
        self.note_interrupted_with_target(request_id, target)
    }

    #[cfg(test)]
    pub(crate) fn note_interrupted_with_target(
        &mut self,
        request_id: &str,
        target: InterruptionTarget,
    ) -> Vec<AgentStreamEvent> {
        self.note_interrupted_with_target_and_survivors(request_id, target, &[])
    }

    pub(crate) fn note_interrupted_with_target_and_survivors(
        &mut self,
        request_id: &str,
        target: InterruptionTarget,
        survivor_turns: &[String],
    ) -> Vec<AgentStreamEvent> {
        let Some(pending_interrupt) = self.pending_interrupts.remove(request_id) else {
            return Vec::new();
        };
        self.note_deferred_survivor_evidence(request_id, survivor_turns);
        if matches!(target, InterruptionTarget::BoundaryMiss)
            || !pending_interrupt.matches_receipt_target(&target)
        {
            return self.release_ineligible_deferred_records(None, None, survivor_turns);
        }

        let mut events = self.release_ineligible_deferred_records(
            Some(request_id),
            Some(&target),
            survivor_turns,
        );
        let target_turn_id = target.explicit_turn_id().map(ToOwned::to_owned);
        let active_turn_id_before = self.active_turn_id.clone();
        let deferred_generation_matches_open =
            self.deferred_target_generation_matches_open(&target, Some(request_id));
        let deferred_generation_scope =
            self.deferred_target_generation_scope(&target, Some(request_id));
        let exact_live_boundary_authority = matches!(target, InterruptionTarget::Explicit(_))
            && self.target_independently_matches_live_boundary(&target);
        let receipt_tool_scope = match &target {
            InterruptionTarget::Explicit(_)
            | InterruptionTarget::Anonymous
            | InterruptionTarget::Unspecified => {
                self.interruption_tool_scope_inner(&target, Some(request_id))
            }
            InterruptionTarget::BoundaryMiss => None,
        };
        let target_generation_matches_live = target
            .explicit_turn_id()
            .is_none_or(|turn_id| self.prompt_generation_compatible_with_live(turn_id));
        let generation_open = self.turn_open || self.target_matches_active_generation(&target);
        let open_target_matches = generation_open
            && deferred_generation_matches_open
            && target_generation_matches_live
            && match &target {
                InterruptionTarget::Unspecified => true,
                InterruptionTarget::Anonymous => self.active_turn_id.is_none(),
                InterruptionTarget::Explicit(target_turn_id) => self
                    .active_turn_id
                    .as_deref()
                    .is_none_or(|active| active == target_turn_id.as_str()),
                InterruptionTarget::BoundaryMiss => false,
            };
        let explicit_active_mismatch = self.turn_open
            && target.explicit_turn_id().is_some_and(|target_turn_id| {
                self.active_turn_id
                    .as_deref()
                    .is_some_and(|active| active != target_turn_id)
            });
        let state_matches_target = self.interruption_records.iter().any(|interruption| {
            Self::interruption_record_matches_target_for_request(interruption, &target, request_id)
        });
        let queue_target_matches = target.explicit_turn_id().is_some_and(|target_turn_id| {
            target_generation_matches_live
                && self
                    .ordered_prompt_turn_ids
                    .as_ref()
                    .is_some_and(|ordered| {
                        ordered
                            .iter()
                            .any(|queued_turn| queued_turn.as_str() == target_turn_id)
                    })
        });
        let target_eligible = match &target {
            InterruptionTarget::Explicit(_) => {
                open_target_matches || state_matches_target || queue_target_matches
            }
            InterruptionTarget::Unspecified | InterruptionTarget::Anonymous => {
                open_target_matches || state_matches_target
            }
            InterruptionTarget::BoundaryMiss => false,
        };
        if !target_eligible {
            return events;
        }
        let queue_only_cancellation = matches!(target, InterruptionTarget::Explicit(_))
            && queue_target_matches
            && !open_target_matches
            && !state_matches_target;
        if queue_only_cancellation {
            events.push(AgentStreamEvent::TurnCanceled {
                provider: PROVIDER.to_string(),
                turn_id: None,
                reason: INTERRUPTED_TURN_REASON.to_string(),
            });
            return events;
        }

        let interruption_index = self
            .interruption_record_index_for_target_and_request(&target, request_id)
            .unwrap_or_else(|| {
                self.interruption_records.push(TurnInterruption::new());
                self.interruption_records.len() - 1
            });
        let mut deferred_terminal = None;
        let (pending_retirement, emit_cancellation) = {
            let interruption = &mut self.interruption_records[interruption_index];
            interruption.accepted = true;
            match &target {
                InterruptionTarget::Unspecified => {
                    interruption.legacy_unspecified_target = true;
                }
                InterruptionTarget::Anonymous => {
                    interruption.anonymous_target = true;
                }
                InterruptionTarget::Explicit(target_turn_id) => {
                    interruption.target_turn_ids.insert(target_turn_id.clone());
                }
                InterruptionTarget::BoundaryMiss => {}
            }
            let pending_retirement = interruption.pending_retirement.take();
            if let Some(deferred) = interruption.deferred_result.take() {
                if deferred.owner_turns.is_empty() {
                    for turn_id in interruption.identity_turns() {
                        interruption.handled_result_turns.insert(turn_id);
                    }
                } else {
                    for turn_id in &deferred.owner_turns {
                        interruption.target_turn_ids.insert(turn_id.clone());
                        interruption.handled_result_turns.insert(turn_id.clone());
                    }
                }
                deferred_terminal = Some(deferred);
            }
            let emit_cancellation = !interruption.cancellation_emitted;
            if emit_cancellation {
                interruption.cancellation_emitted = true;
            }
            (pending_retirement, emit_cancellation)
        };
        let mut effective_survivor_turns = survivor_turns.to_vec();
        if let Some(deferred) = &deferred_terminal {
            for survivor_turn in &deferred.survivor_turns {
                if !effective_survivor_turns
                    .iter()
                    .any(|known| known == survivor_turn)
                {
                    effective_survivor_turns.push(survivor_turn.clone());
                }
            }
        }
        effective_survivor_turns.sort();
        effective_survivor_turns.dedup();

        let mut retirement = pending_retirement;
        if open_target_matches {
            let current = self.capture_canceled_turn_output(target_turn_id.clone());
            if let Some(existing) = retirement.as_mut() {
                existing.merge(current);
            } else {
                retirement = Some(current);
            }
        }
        if retirement.is_none()
            && (open_target_matches || target_turn_id.is_some() || state_matches_target)
        {
            let retirement_generation = deferred_generation_scope
                .iter()
                .next()
                .copied()
                .or_else(|| {
                    target_turn_id
                        .as_deref()
                        .and_then(|turn_id| self.recorded_generation_for_turn(turn_id))
                })
                .unwrap_or(self.turn_generation);
            let mut empty_retirement =
                RetiredCanceledTurn::new(target_turn_id.clone(), retirement_generation);
            if explicit_active_mismatch {
                empty_retirement.unowned_stream_guard = false;
            }
            let live_generation_without_boundary_match = !open_target_matches
                && self.turn_open
                && retirement_generation == self.turn_generation;
            if !live_generation_without_boundary_match {
                retirement = Some(empty_retirement);
            }
        }
        if let Some(interruption) = self.interruption_records.get_mut(interruption_index) {
            if open_target_matches {
                interruption
                    .canceled_generations
                    .insert(self.turn_generation);
            }
            if let Some(retirement) = retirement.as_ref() {
                interruption
                    .canceled_generations
                    .insert(retirement.generation);
            }
        }
        let mut receipt_terminal_generations = BTreeSet::new();
        if open_target_matches {
            receipt_terminal_generations.insert(self.turn_generation);
        }
        if let Some(retirement) = retirement.as_ref() {
            receipt_terminal_generations.insert(retirement.generation);
        }
        if let Some(mut retirement) = retirement {
            if retirement.turn_id.is_none()
                && open_target_matches
                && retirement.generation == self.turn_generation
            {
                retirement.turn_id = active_turn_id_before
                    .clone()
                    .or(target_turn_id.clone())
                    .or_else(|| self.unambiguous_prompt_turn_id());
            }
            if retirement.turn_id.as_ref().is_some_and(|turn_id| {
                effective_survivor_turns
                    .iter()
                    .any(|survivor| survivor == turn_id)
            }) {
                retirement.turn_id = target_turn_id.clone().filter(|turn_id| {
                    !effective_survivor_turns
                        .iter()
                        .any(|survivor| survivor == turn_id)
                });
            }
            if explicit_active_mismatch && !open_target_matches {
                retirement.unowned_stream_guard = false;
            }
            self.commit_retired_canceled_turn(retirement);
        }
        let mut deferred_tool_events = Vec::new();
        let mut terminal_tool_scope = receipt_tool_scope.clone().unwrap_or_default();
        if let Some(deferred) = deferred_terminal {
            let DeferredTerminalResolution {
                events: resolved_events,
                cleanup_tool_ids,
                effective_survivor_turns: resolved_survivor_turns,
            } = self.resolve_deferred_result_terminal(
                deferred,
                DeferredTerminalDisposition::Cancellation,
                &effective_survivor_turns,
                exact_live_boundary_authority,
            );
            for tool_id in cleanup_tool_ids {
                if !terminal_tool_scope.iter().any(|known| known == &tool_id) {
                    terminal_tool_scope.push(tool_id);
                }
            }
            terminal_tool_scope.sort();
            terminal_tool_scope.dedup();
            effective_survivor_turns = resolved_survivor_turns;
            deferred_tool_events = resolved_events;
        }
        if !receipt_terminal_generations.is_empty() {
            let terminal_ownership_mentions = BTreeSet::new();
            self.reconcile_survivor_state(
                &effective_survivor_turns,
                &receipt_terminal_generations,
                &terminal_ownership_mentions,
            );
        }
        self.drain_handled_interruption_records();

        if open_target_matches {
            self.turn_open = false;
            self.active_turn_id = None;
            events.extend(self.finalize_turn_output());
        }
        events.extend(deferred_tool_events);
        match &target {
            InterruptionTarget::Explicit(_) | InterruptionTarget::Anonymous => {
                events.extend(self.fail_tools(terminal_tool_scope, None));
            }
            InterruptionTarget::Unspecified => {
                if receipt_tool_scope.is_some() {
                    events.extend(self.fail_tools(terminal_tool_scope, None));
                } else {
                    events.extend(self.fail_open_tools(INTERRUPTED_TURN_REASON, None));
                }
            }
            InterruptionTarget::BoundaryMiss => {}
        }
        if emit_cancellation {
            events.extend(self.subagents.interrupt());
            events.push(AgentStreamEvent::TurnCanceled {
                provider: PROVIDER.to_string(),
                turn_id: None,
                reason: INTERRUPTED_TURN_REASON.to_string(),
            });
        }
        events
    }

    fn note_settled_tool_id(&mut self, tool_id: String) {
        self.settled_tool_order.retain(|known| known != &tool_id);
        self.settled_tool_order.push_back(tool_id.clone());
        self.settled_tool_ids.insert(tool_id);
        while self.settled_tool_order.len() > MAX_SETTLED_TOOL_REPLAYS {
            if let Some(evicted) = self.settled_tool_order.pop_front() {
                self.settled_tool_ids.remove(&evicted);
            }
        }
    }

    fn settle_tool(&mut self, id: &str) -> Option<ToolEntry> {
        let (settled_id, entry) = self.tools.remove_entry(id)?;
        self.stream_tool_indexes
            .retain(|_, streaming_id| streaming_id.as_str() != id);
        self.note_settled_tool_id(settled_id);
        Some(entry)
    }

    fn settle_open_tools(&mut self) {
        let mut ids = self.tools.keys().cloned().collect::<Vec<_>>();
        ids.sort();
        for id in ids {
            let _ = self.settle_tool(&id);
        }
    }

    fn open_tool_ids_for_turns(
        &self,
        turn_ids: &[String],
        generations: &BTreeSet<u64>,
        anonymous_generations: &BTreeSet<u64>,
    ) -> Vec<String> {
        let consumed_turns = turn_ids.iter().map(String::as_str).collect::<HashSet<_>>();
        let mut ids = self
            .tools
            .iter()
            .filter_map(|(id, tool)| {
                let owned_by_result_turn = match tool.turn_id.as_deref() {
                    Some(owner) => {
                        consumed_turns.contains(owner)
                            && (generations.is_empty() || generations.contains(&tool.generation))
                    }
                    None => anonymous_generations.contains(&tool.generation),
                };
                owned_by_result_turn.then(|| id.clone())
            })
            .collect::<Vec<_>>();
        ids.sort();
        ids
    }

    fn tool_ownerships(&self, tool_ids: &[String]) -> Vec<DeferredToolOwnership> {
        tool_ids
            .iter()
            .filter_map(|tool_id| {
                self.tools.get(tool_id).map(|tool| DeferredToolOwnership {
                    tool_id: tool_id.clone(),
                    turn_id: tool.turn_id.clone(),
                    generation: tool.generation,
                    requires_exact_live_boundary: false,
                })
            })
            .collect()
    }

    fn settle_tools(&mut self, tool_ids: Vec<String>) {
        for id in tool_ids {
            let _ = self.settle_tool(&id);
        }
    }

    fn note_result_cleanup_tool_ids(&mut self, tool_ids: &[String]) {
        for tool_id in tool_ids {
            if !self
                .result_cleanup_tool_ids
                .iter()
                .any(|known| known == tool_id)
            {
                self.result_cleanup_tool_ids.push(tool_id.clone());
            }
        }
    }

    pub(crate) fn take_result_cleanup_tool_ids(&mut self) -> Vec<String> {
        std::mem::take(&mut self.result_cleanup_tool_ids)
    }

    pub(crate) fn release_tool_state_for_close(&mut self) {
        self.settle_open_tools();
        self.stream_tool_indexes.clear();
        self.canceled_tool_evidence.clear();
        self.active_turn_id = None;
    }

    fn fail_tools(&mut self, ids: Vec<String>, turn_id: Option<String>) -> Vec<AgentStreamEvent> {
        let mut events = Vec::new();
        for id in ids {
            if let Some(tool) = self.settle_tool(&id) {
                self.note_canceled_tool_evidence(id.clone(), tool.generation);
                let mcp = read_claude_mcp_tool(tool.name.trim(), &self.mcp_server_names);
                events.push(timeline(
                    AgentTimelineItem::ToolCall {
                        agent_message: None,
                        call_id: id,
                        name: tool.name.clone(),
                        mcp,
                        detail: tool_detail(&tool.name, &tool.input, None),
                        metadata: None,
                        status: ToolCallStatus::Canceled,
                        error: Value::Null,
                    },
                    // Every update of a call carries the turn it started in, so a client
                    // folding updates by call and turn folds this one into its row.
                    tool.turn_id.clone().or_else(|| turn_id.clone()),
                ));
            }
        }
        events
    }

    pub(crate) fn fail_open_tools(
        &mut self,
        message: &str,
        turn_id: Option<String>,
    ) -> Vec<AgentStreamEvent> {
        let mut ids = self.tools.keys().cloned().collect::<Vec<_>>();
        ids.sort();
        let events = self.fail_tools(ids, turn_id);
        self.stream_tool_indexes.clear();
        if events.is_empty() && message != INTERRUPTED_TURN_REASON {
            return events;
        }
        events
    }

    fn translate_tool_stream_event(
        &mut self,
        event: &Value,
        turn_id: Option<String>,
    ) -> Vec<AgentStreamEvent> {
        let mut events = Vec::new();
        let Some(event_type) = event.get("type").and_then(Value::as_str) else {
            return events;
        };
        match event_type {
            "content_block_start" => {
                let Some(index) = event.get("index").and_then(Value::as_u64) else {
                    return events;
                };
                let Some(block) = event.get("content_block").and_then(Value::as_object) else {
                    return events;
                };
                if matches!(
                    block.get("type").and_then(Value::as_str),
                    Some("tool_use" | "server_tool_use" | "mcp_tool_use")
                ) && let Some(id) = block.get("id").and_then(Value::as_str)
                    && !id.is_empty()
                {
                    let index_in_use_by_other = self
                        .stream_tool_indexes
                        .get(&index)
                        .is_some_and(|streaming_id| streaming_id != id);
                    if !index_in_use_by_other && !self.settled_tool_ids.contains(id) {
                        self.stream_tool_indexes.insert(index, id.to_string());
                    }
                    if !index_in_use_by_other
                        && let Some(event) = self.start_or_update_tool(block, None, turn_id)
                    {
                        events.push(event);
                    }
                }
            }
            "content_block_delta" => {
                let Some(index) = event.get("index").and_then(Value::as_u64) else {
                    return events;
                };
                let Some(id) = self.stream_tool_indexes.get(&index).cloned() else {
                    return events;
                };
                let partial = event
                    .get("delta")
                    .and_then(Value::as_object)
                    .filter(|delta| {
                        delta.get("type").and_then(Value::as_str) == Some("input_json_delta")
                    })
                    .and_then(|delta| delta.get("partial_json"))
                    .and_then(Value::as_str);
                if let Some(partial) = partial
                    && let Some(tool) = self.tools.get_mut(&id)
                {
                    tool.partial_json.push_str(partial);
                    if let Some(parsed) = parse_partial_json_object(&tool.partial_json)
                        && !parsed.is_empty()
                        && parsed != tool.input
                    {
                        tool.input = parsed;
                        let mcp = read_claude_mcp_tool(tool.name.trim(), &self.mcp_server_names);
                        let event = timeline(
                            AgentTimelineItem::ToolCall {
                                agent_message: None,
                                call_id: id.clone(),
                                name: tool.name.clone(),
                                mcp,
                                detail: tool_detail(&tool.name, &tool.input, None),
                                metadata: None,
                                status: ToolCallStatus::Running,
                                error: Value::Null,
                            },
                            turn_id,
                        );
                        events.push(event);
                    }
                }
            }
            "content_block_stop" => {
                if let Some(index) = event.get("index").and_then(Value::as_u64)
                    && let Some(id) = self.stream_tool_indexes.remove(&index)
                    && let Some(tool) = self.tools.get_mut(&id)
                {
                    tool.partial_json = String::new();
                }
            }
            _ => {}
        }
        events
    }

    fn start_or_update_tool(
        &mut self,
        block: &Map<String, Value>,
        output: Option<Value>,
        turn_id: Option<String>,
    ) -> Option<AgentStreamEvent> {
        let id = block.get("id").and_then(Value::as_str)?.to_string();
        if id.is_empty() {
            return None;
        }
        if self.settled_tool_ids.contains(&id) {
            return None;
        }
        let name = block
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let input = block
            .get("input")
            .and_then(Value::as_object)
            .map(json_map_to_btree)
            .unwrap_or_default();
        let generation = self.turn_generation;
        let entry = self.tools.entry(id.clone()).or_insert_with(|| ToolEntry {
            name: name.clone(),
            input: BTreeMap::new(),
            partial_json: String::new(),
            turn_id: turn_id.clone(),
            generation,
        });
        if entry.turn_id.is_none() {
            entry.turn_id = turn_id.clone();
        }
        if !input.is_empty() {
            entry.input = input;
        }
        let mcp = read_claude_mcp_tool(entry.name.trim(), &self.mcp_server_names);
        Some(timeline(
            AgentTimelineItem::ToolCall {
                agent_message: None,
                call_id: id,
                name: entry.name.clone(),
                mcp,
                detail: tool_detail(&entry.name, &entry.input, output),
                metadata: None,
                status: ToolCallStatus::Running,
                error: Value::Null,
            },
            turn_id,
        ))
    }

    pub(crate) fn approve_plan(
        &mut self,
        id: String,
        input: BTreeMap<String, Value>,
        action: String,
    ) -> Option<AgentStreamEvent> {
        if self.settled_tool_ids.contains(&id) {
            return None;
        }
        let turn_id = if let Some(entry) = self.settle_tool(&id) {
            entry.turn_id
        } else {
            self.note_settled_tool_id(id.clone());
            None
        };
        // Older clients hide ExitPlanMode even after the permission card closes.
        let has_plan = input.get("plan").is_some_and(Value::is_string);
        let output = json!({"approved": true, "actionId": action});
        Some(timeline(
            AgentTimelineItem::ToolCall {
                agent_message: None,
                call_id: id,
                name: if has_plan {
                    "plan_approval".into()
                } else {
                    "ExitPlanMode".into()
                },
                mcp: None,
                detail: tool_detail("ExitPlanMode", &input, Some(output)),
                metadata: has_plan.then(|| BTreeMap::from([("approved".into(), json!(true))])),
                status: ToolCallStatus::Completed,
                error: Value::Null,
            },
            turn_id,
        ))
    }

    fn finish_tool(
        &mut self,
        block: &Map<String, Value>,
        tool_use_result: Option<&Value>,
    ) -> Vec<AgentStreamEvent> {
        let Some(id) = block.get("tool_use_id").and_then(Value::as_str) else {
            return Vec::new();
        };
        if self.settled_tool_ids.contains(id) {
            return Vec::new();
        }
        let Some(entry) = self.settle_tool(id) else {
            return Vec::new();
        };
        let failed = block
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || tool_use_result.is_some_and(|value| {
                value
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            });
        let content = block.get("content");
        // tool_use_result can duplicate the image or contain a structured
        // Read result. Never fall back to that raw payload after splitting.
        let split = content
            .and_then(crate::provider_image::split)
            .or_else(|| tool_use_result.and_then(crate::provider_image::split))
            .or_else(|| {
                tool_use_result?
                    .get("content")
                    .and_then(crate::provider_image::split)
            });
        let (output, images) = match split {
            Some((text, images)) => (Some(Value::String(text)), images),
            None => (
                tool_use_result
                    .filter(|value| !value.is_null())
                    .or(content)
                    .cloned(),
                Vec::new(),
            ),
        };
        let output = normalize_tool_result_output(output);
        let error = if failed {
            // Upstream reads the failure text from the tool_result block itself;
            // structured tool_use_result metadata can omit or shadow the message.
            let message = content
                .and_then(tool_result_error_text)
                .filter(|text| !text.is_empty())
                .or_else(|| output_text(output.as_ref()))
                .unwrap_or_else(|| "tool failed".to_string());
            json!({"message": message})
        } else {
            Value::Null
        };
        // Upstream drops tool output on errors, so failures keep their typed detail from the input.
        let detail_output = if failed { None } else { output };
        let mcp = self.tool_mcp(&entry.name);
        let mut events = vec![timeline(
            AgentTimelineItem::ToolCall {
                agent_message: None,
                call_id: id.to_owned(),
                name: entry.name.clone(),
                mcp,
                detail: tool_detail(&entry.name, &entry.input, detail_output),
                metadata: None,
                status: if failed {
                    ToolCallStatus::Failed
                } else {
                    ToolCallStatus::Completed
                },
                error,
            },
            // The turn the call started in, as its running updates carried it.
            entry.turn_id.clone(),
        )];
        for image in images {
            if let Some(text) = image.markdown(self.image_store.as_ref()) {
                events.push(timeline(
                    AgentTimelineItem::AssistantMessage {
                        text,
                        message_id: None,
                    },
                    entry.turn_id.clone(),
                ));
            }
        }
        events
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ToolEntry {
    name: String,
    pub(crate) input: BTreeMap<String, Value>,
    partial_json: String,
    turn_id: Option<String>,
    generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FragmentKind {
    Assistant,
    Reasoning,
}

#[derive(Clone, Debug)]
struct BlockState {
    kind: FragmentKind,
    text: String,
    snapshot_applied: bool,
    emitted: usize,
    reasoning_released: bool,
}

impl BlockState {
    fn new(kind: FragmentKind, text: String) -> Self {
        Self {
            kind,
            text,
            snapshot_applied: false,
            emitted: 0,
            reasoning_released: false,
        }
    }

    fn emit_until(&mut self, id: &str, end: usize, output: &mut Vec<AgentStreamEvent>) {
        if end > self.emitted {
            output.push(timeline(
                AgentTimelineItem::AssistantMessage {
                    text: self.text[self.emitted..end].to_string(),
                    message_id: Some(id.to_string()),
                },
                None,
            ));
            self.emitted = end;
        }
    }
}

#[derive(Default)]
struct MessageState {
    // A tool or redacted block occupies a stream index but must never match
    // a later text or thinking snapshot.
    blocks: Vec<Option<BlockState>>,
    // The pending suffix spans these text blocks in stream order.
    pending: Vec<usize>,
    in_envelope: bool,
    discarded_envelope_from: Option<usize>,
}

impl MessageState {
    fn emit_assistant(&mut self, index: usize, id: &str, output: &mut Vec<AgentStreamEvent>) {
        use crate::subagents::{NOTIFICATION_CLOSE as CLOSE, NOTIFICATION_OPEN as OPEN};

        if self.pending.last() != Some(&index) {
            self.pending.push(index);
        }
        // Keep block boundaries intact for matching the filtered snapshot.
        let mut suffix = String::new();
        for &i in &self.pending {
            let block = self.blocks[i].as_ref().unwrap();
            suffix.push_str(&block.text[block.emitted..]);
        }
        let mut cursor = 0;
        let mut notices = Vec::new();
        while let Some(offset) = suffix[cursor..].find(OPEN) {
            cursor += offset;
            let Some(end) = suffix[cursor..].find(CLOSE) else {
                break;
            };
            let start = cursor;
            cursor += end + CLOSE.len();
            notices.push(start..cursor);
        }
        let tail = &suffix[cursor..];
        self.in_envelope = tail.starts_with(OPEN);
        let end = if self.in_envelope {
            cursor
        } else {
            tail.rfind('<')
                .filter(|&i| OPEN.starts_with(&tail[i..]))
                .map_or(suffix.len(), |i| cursor + i)
        };
        let mut start = 0;
        self.pending.retain(|&i| {
            let block = self.blocks[i].as_mut().unwrap();
            let stop = start + block.text.len() - block.emitted;
            let mut visible = end.min(stop).saturating_sub(start);
            for range in notices.iter().rev() {
                if range.start < stop && range.end > start {
                    let from = range.start.max(start) - start;
                    let to = range.end.min(stop) - start;
                    block.text.drain(block.emitted + from..block.emitted + to);
                    visible -= to - from;
                    if i != index && block.text.is_empty() {
                        block.snapshot_applied = true;
                    }
                }
            }
            block.emit_until(id, block.emitted + visible, output);
            start = stop;
            block.emitted < block.text.len()
        });
    }

    fn flush_pending(&mut self, id: &str, interrupted: bool, output: &mut Vec<AgentStreamEvent>) {
        if self.in_envelope {
            if interrupted {
                return;
            }
            self.discarded_envelope_from = self.pending.first().copied();
            for i in self.pending.drain(..) {
                let block = self.blocks[i].as_mut().unwrap();
                block.text.truncate(block.emitted);
                block.snapshot_applied = true;
            }
            self.in_envelope = false;
            return;
        }
        for i in self.pending.drain(..) {
            let block = self.blocks[i].as_mut().unwrap();
            block.emit_until(id, block.text.len(), output);
        }
    }

    fn slot(&mut self, index: usize) -> &mut Option<BlockState> {
        if index >= self.blocks.len() {
            self.blocks.resize_with(index + 1, || None);
        }
        &mut self.blocks[index]
    }
}

#[derive(Default)]
struct TimelineAssembler {
    messages: HashMap<String, MessageState>,
    active_message: Option<String>,
    last_stream_message_id: Option<String>,
}

impl TimelineAssembler {
    fn message_for_event(&mut self, event: &Value) -> String {
        let message_id = if let Some(id) = event
            .get("message")
            .and_then(Value::as_object)
            .and_then(|message| message.get("id"))
            .and_then(Value::as_str)
        {
            self.active_message = Some(id.to_string());
            id.to_string()
        } else {
            self.active_message
                .clone()
                .unwrap_or_else(|| DEFAULT_STREAM_MESSAGE_ID.to_string())
        };
        self.last_stream_message_id = Some(message_id.clone());
        message_id
    }

    fn consume_stream_event(&mut self, event: &Value) -> Vec<AgentStreamEvent> {
        let event_type = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut output = Vec::new();
        if event_type == "message_start"
            && let Some(id) = self.stream_identity_for_retirement()
            && let Some(state) = self.messages.get_mut(&id)
        {
            state.flush_pending(&id, false, &mut output);
        }
        let message_id = self.message_for_event(event);
        self.messages.entry(message_id.clone()).or_default();
        match event_type {
            "message_start" => {
                self.active_message = Some(message_id);
            }
            "content_block_start" => {
                let index = event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(block) = event.get("content_block").and_then(Value::as_object) {
                    let kind = match block.get("type").and_then(Value::as_str) {
                        Some("text") => Some(FragmentKind::Assistant),
                        Some("thinking") => Some(FragmentKind::Reasoning),
                        _ => None,
                    };
                    if kind != Some(FragmentKind::Assistant) {
                        self.messages.get_mut(&message_id).unwrap().flush_pending(
                            &message_id,
                            true,
                            &mut output,
                        );
                    }
                    if let Some(kind) = kind {
                        let text = match kind {
                            FragmentKind::Assistant => block.get("text").and_then(Value::as_str),
                            FragmentKind::Reasoning => {
                                block.get("thinking").and_then(Value::as_str)
                            }
                        }
                        .unwrap_or_default();
                        let state = self.messages.entry(message_id.clone()).or_default();
                        *state.slot(index) = Some(BlockState::new(kind, text.to_owned()));
                        if kind == FragmentKind::Assistant {
                            state.emit_assistant(index, &message_id, &mut output);
                        }
                    }
                }
            }
            "content_block_delta" => {
                let index = event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let delta = event.get("delta").and_then(Value::as_object);
                let (kind, text) = match delta
                    .and_then(|delta| delta.get("type"))
                    .and_then(Value::as_str)
                {
                    Some("text_delta") => (
                        FragmentKind::Assistant,
                        delta
                            .and_then(|delta| delta.get("text"))
                            .and_then(Value::as_str),
                    ),
                    Some("thinking_delta") => (
                        FragmentKind::Reasoning,
                        delta
                            .and_then(|delta| delta.get("thinking").or_else(|| delta.get("text")))
                            .and_then(Value::as_str),
                    ),
                    _ => (FragmentKind::Assistant, None),
                };
                if let Some(text) = text {
                    let state = self.messages.entry(message_id.clone()).or_default();
                    let block = state
                        .slot(index)
                        .get_or_insert_with(|| BlockState::new(kind, String::new()));
                    block.kind = kind;
                    block.text.push_str(text);
                    if kind == FragmentKind::Assistant {
                        state.emit_assistant(index, &message_id, &mut output);
                    }
                }
            }
            "content_block_stop" => {
                let index = event.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(block) = self
                    .messages
                    .get_mut(&message_id)
                    .and_then(|state| state.blocks.get_mut(index))
                    .and_then(Option::as_mut)
                    && block.kind == FragmentKind::Assistant
                {
                    // Notification-only blocks are removed from the snapshot.
                    if block.text.is_empty() {
                        block.snapshot_applied = true;
                    }
                }
            }
            "message_stop" => {
                output.extend(self.finish_message(&message_id, false));
                if self.active_message.as_deref() == Some(message_id.as_str()) {
                    self.active_message = None;
                }
            }
            _ => {}
        }
        output
    }

    fn consume_snapshot(&mut self, message_id: &str, content: &[Value]) -> Vec<AgentStreamEvent> {
        let mut fragments = content
            .iter()
            .filter_map(Value::as_object)
            .filter_map(|block| match block.get("type").and_then(Value::as_str)? {
                "text" => block
                    .get("text")
                    .and_then(Value::as_str)
                    .map(|text| (FragmentKind::Assistant, text.to_string())),
                "thinking" | "thinking_delta" => block
                    .get("thinking")
                    .and_then(Value::as_str)
                    .map(|text| (FragmentKind::Reasoning, text.to_string())),
                _ => None,
            })
            .collect::<Vec<_>>();
        let state = self.messages.entry(message_id.to_string()).or_default();
        let mut output = Vec::new();
        let discarded_envelope_from = state.discarded_envelope_from;
        if discarded_envelope_from.is_some() {
            suppress_snapshot_notifications(&mut fragments);
        }
        let assistant_fragment_count = fragments
            .iter()
            .filter(|(kind, _)| *kind == FragmentKind::Assistant)
            .count();
        let snapshot_text = discarded_envelope_from.map(|_| {
            fragments
                .iter()
                .filter(|(kind, _)| *kind == FragmentKind::Assistant)
                .map(|(_, text)| text.as_str())
                .collect::<String>()
        });
        for (kind, text) in fragments {
            // A late snapshot after a discarded envelope can replay already shown
            // text as differently split blocks. Reconcile all assistant fragments
            // as one snapshot text below without rewriting the emitted blocks.
            if kind == FragmentKind::Assistant && discarded_envelope_from.is_some() {
                continue;
            }
            let index = state
                .blocks
                .iter()
                .position(|slot| {
                    slot.as_ref()
                        .is_some_and(|block| block.kind == kind && !block.snapshot_applied)
                })
                .unwrap_or(state.blocks.len());
            let block = state
                .slot(index)
                .get_or_insert_with(|| BlockState::new(kind, String::new()));
            // An empty signed block must not erase buffered thinking deltas.
            if block.text != text && !(kind == FragmentKind::Reasoning && text.is_empty()) {
                // A snapshot can complete a buffered envelope before block_stop.
                if kind != FragmentKind::Assistant
                    || block.emitted == block.text.len()
                    || !text.starts_with(&block.text[..block.emitted])
                {
                    block.emitted = 0;
                }
                block.text = text;
                block.reasoning_released = false;
            }
            block.snapshot_applied = true;
            match kind {
                FragmentKind::Assistant if block.emitted < block.text.len() => {
                    let increment = block.text[block.emitted..].to_string();
                    block.emitted = block.text.len();
                    output.push(timeline(
                        AgentTimelineItem::AssistantMessage {
                            text: increment,
                            message_id: Some(message_id.to_string()),
                        },
                        None,
                    ));
                }
                FragmentKind::Reasoning if !block.reasoning_released && !block.text.is_empty() => {
                    block.reasoning_released = true;
                    output.push(timeline(
                        AgentTimelineItem::Reasoning {
                            text: block.text.clone(),
                        },
                        None,
                    ));
                }
                _ => {}
            }
        }
        if let (Some(start), Some(snapshot_text)) = (discarded_envelope_from, snapshot_text) {
            // The snapshot arrived stripped of the notification. A single assistant
            // fragment is a block-scoped snapshot: map it to its block by receive
            // order and compare against that block's emitted prefix. Two or more
            // fragments are a full (possibly re-split) snapshot: compare the joined
            // snapshot text against the whole emitted text.
            let last_target = state.blocks.iter().enumerate().rev().find_map(|(i, slot)| {
                (i >= start
                    && slot
                        .as_ref()
                        .is_some_and(|block| block.kind == FragmentKind::Assistant))
                .then_some(i)
            });
            match assistant_fragment_count {
                0 => {}
                1 => {
                    let target = state
                        .blocks
                        .iter()
                        .position(|slot| {
                            slot.as_ref().is_some_and(|block| {
                                block.kind == FragmentKind::Assistant && !block.snapshot_applied
                            })
                        })
                        .or(last_target);
                    if let Some(block) = target
                        .and_then(|i| state.blocks.get_mut(i))
                        .and_then(Option::as_mut)
                    {
                        let prefix = block.text.get(..block.emitted).unwrap_or(&block.text);
                        let matched = common_prefix_len(prefix, &snapshot_text);
                        let tail = &snapshot_text[matched..];
                        if !tail.is_empty() {
                            block.text.push_str(tail);
                            block.emitted = block.text.len();
                            output.push(timeline(
                                AgentTimelineItem::AssistantMessage {
                                    text: tail.to_string(),
                                    message_id: Some(message_id.to_string()),
                                },
                                None,
                            ));
                        }
                        block.snapshot_applied = true;
                    }
                }
                _ => {
                    let emitted = state
                        .blocks
                        .iter()
                        .filter_map(|slot| slot.as_ref())
                        .filter(|block| block.kind == FragmentKind::Assistant)
                        .map(|block| block.text.get(..block.emitted).unwrap_or(&block.text))
                        .collect::<String>();
                    let matched = common_prefix_len(&emitted, &snapshot_text);
                    let tail = &snapshot_text[matched..];
                    if !tail.is_empty()
                        && let Some(Some(block)) = last_target.and_then(|i| state.blocks.get_mut(i))
                    {
                        block.text.push_str(tail);
                        block.emitted = block.text.len();
                        output.push(timeline(
                            AgentTimelineItem::AssistantMessage {
                                text: tail.to_string(),
                                message_id: Some(message_id.to_string()),
                            },
                            None,
                        ));
                    }
                    for slot in state.blocks.iter_mut().flatten() {
                        if slot.kind == FragmentKind::Assistant {
                            slot.snapshot_applied = true;
                        }
                    }
                }
            }
        }
        state
            .pending
            .retain(|&i| !state.blocks[i].as_ref().unwrap().snapshot_applied);
        if state.pending.is_empty() {
            state.in_envelope = false;
        }
        output
    }

    fn finish_message(&mut self, message_id: &str, interrupted: bool) -> Vec<AgentStreamEvent> {
        let Some(state) = self.messages.get_mut(message_id) else {
            return Vec::new();
        };
        let mut output = Vec::new();
        state.flush_pending(message_id, interrupted, &mut output);
        for block in state.blocks.iter_mut().flatten() {
            if block.kind == FragmentKind::Reasoning
                && !block.reasoning_released
                && !block.text.is_empty()
            {
                block.reasoning_released = true;
                output.push(timeline(
                    AgentTimelineItem::Reasoning {
                        text: block.text.clone(),
                    },
                    None,
                ));
            }
        }
        output
    }

    fn finish_all(&mut self) -> Vec<AgentStreamEvent> {
        let ids = self.messages.keys().cloned().collect::<Vec<_>>();
        let mut output = Vec::new();
        for id in ids {
            output.extend(self.finish_message(&id, true));
        }
        output
    }

    fn stream_identity_for_retirement(&self) -> Option<String> {
        self.active_message
            .clone()
            .or_else(|| self.last_stream_message_id.clone())
            .or_else(|| {
                self.messages
                    .contains_key(DEFAULT_STREAM_MESSAGE_ID)
                    .then(|| DEFAULT_STREAM_MESSAGE_ID.to_string())
            })
    }

    fn finish_turn(&mut self) -> Vec<AgentStreamEvent> {
        let output = self.finish_all();
        self.messages.clear();
        self.active_message = None;
        self.last_stream_message_id = None;
        output
    }
}

fn suppress_snapshot_notifications(fragments: &mut Vec<(FragmentKind, String)>) {
    use crate::subagents::{NOTIFICATION_CLOSE as CLOSE, NOTIFICATION_OPEN as OPEN};

    let mut joined = String::new();
    let mut spans = Vec::new();
    for (index, (kind, text)) in fragments.iter().enumerate() {
        if *kind != FragmentKind::Assistant {
            continue;
        }
        let start = joined.len();
        joined.push_str(text);
        spans.push((index, start, joined.len()));
    }
    if joined.is_empty() {
        return;
    }
    let mut removals = Vec::new();
    let mut suppress_from = None;
    let mut cursor = 0;
    while let Some(offset) = joined[cursor..].find(OPEN) {
        let start = cursor + offset;
        let Some(end) = joined[start..].find(CLOSE) else {
            suppress_from = Some(start);
            break;
        };
        let stop = start + end + CLOSE.len();
        removals.push((start, stop));
        cursor = stop;
    }
    let limit = suppress_from.unwrap_or(joined.len());
    let mut pieces = vec![None; fragments.len()];
    for (index, start, end) in spans {
        let end = end.min(limit);
        if start >= end {
            pieces[index] = Some(String::new());
            continue;
        }
        let mut kept = String::new();
        let mut position = start;
        for &(removal_start, removal_end) in &removals {
            if removal_end <= position || removal_start >= end {
                continue;
            }
            let cut_start = removal_start.max(position);
            let cut_end = removal_end.min(end);
            if cut_start > position {
                kept.push_str(&joined[position..cut_start]);
            }
            position = cut_end.max(position);
        }
        if position < end {
            kept.push_str(&joined[position..end]);
        }
        pieces[index] = Some(kept);
    }
    let mut filtered = Vec::with_capacity(fragments.len());
    for (fragment, piece) in fragments.drain(..).zip(pieces) {
        match piece {
            Some(text) if text.is_empty() => {}
            Some(text) => filtered.push((fragment.0, text)),
            None => filtered.push(fragment),
        }
    }
    *fragments = filtered;
}

fn common_prefix_len(left: &str, right: &str) -> usize {
    let mut matched = 0;
    for ((offset, left_char), right_char) in left.char_indices().zip(right.chars()) {
        if left_char != right_char {
            break;
        }
        matched = offset + left_char.len_utf8();
    }
    matched
}

fn output_text(output: Option<&Value>) -> Option<String> {
    match output? {
        Value::String(text) => Some(text.clone()),
        Value::Object(object) => object
            .get("stdout")
            .or_else(|| object.get("stderr"))
            .or_else(|| object.get("content"))
            .or_else(|| object.get("output"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        Value::Array(items) => Some(
            items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        _ => None,
    }
}

fn is_tool_result_text_block(value: &Value) -> bool {
    value.get("type").and_then(Value::as_str) == Some("text")
        && value.get("text").is_some_and(Value::is_string)
}

fn tool_result_content_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(items) if items.iter().all(is_tool_result_text_block) => Some(
            items
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect::<String>(),
        ),
        _ => None,
    }
}

/// Reads the failure message from a tool_result block: text blocks are joined
/// in order (no separator, matching upstream) and non-text blocks are skipped.
fn tool_result_error_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(items) => {
            let text = items
                .iter()
                .filter(|item| is_tool_result_text_block(item))
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect::<String>();
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

/// Normalizes Claude tool result content the way upstream `buildToolOutput`
/// does: plain text and text-block arrays become the `{ "output": ... }`
/// envelope detail parsers understand.
fn normalize_tool_result_output(output: Option<Value>) -> Option<Value> {
    let value = output?;
    if value.is_null() {
        return None;
    }
    let Some(text) = tool_result_content_text(&value) else {
        return Some(value);
    };
    if text.is_empty() {
        return None;
    }
    Some(json!({ "output": text }))
}

fn search_detail(
    tool: paseo_protocol::SearchToolName,
    input: &BTreeMap<String, Value>,
    output: Option<&Value>,
) -> Option<ToolCallDetail> {
    use paseo_protocol::{SearchToolCallDetail, SearchToolName, SearchWebResult};

    let query = ["query", "q", "pattern"]
        .iter()
        .find_map(|key| input.get(*key)?.as_str())
        .filter(|query| !query.is_empty())
        .or_else(|| output.is_none().then_some(""))?;
    let mut detail = SearchToolCallDetail {
        query: query.to_owned(),
        tool_name: Some(tool),
        content: None,
        file_paths: None,
        web_results: None,
        annotations: None,
        num_files: None,
        num_matches: None,
        duration_ms: None,
        duration_seconds: None,
        truncated: None,
        mode: None,
    };
    let Some(out) = output else {
        return Some(ToolCallDetail::Search(Box::new(detail)));
    };
    match tool {
        SearchToolName::Grep | SearchToolName::Glob => {
            let files = out["filenames"].as_array().and_then(|paths| {
                paths
                    .iter()
                    .map(|p| p.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
            });
            match (files, out["numFiles"].as_u64()) {
                (Some(paths), Some(count)) => {
                    detail.file_paths = (!paths.is_empty()).then_some(paths);
                    detail.num_files = Some(count as f64);
                }
                _ if tool == SearchToolName::Grep => {
                    // Claude also returns Grep results as a single output string.
                    detail.content =
                        Some(out["output"].as_str()?.to_owned()).filter(|s| !s.is_empty());
                    detail.num_files = Some(0.0);
                    return Some(ToolCallDetail::Search(Box::new(detail)));
                }
                _ => {
                    // Claude's plain-text Glob result lists one path per line.
                    let text = out["output"].as_str()?;
                    let paths = text
                        .lines()
                        .filter(|line| {
                            let trimmed = line.trim();
                            !trimmed.is_empty() && trimmed != "No files found"
                        })
                        .map(str::to_owned)
                        .collect::<Vec<_>>();
                    let count = paths.len();
                    detail.file_paths = (!paths.is_empty()).then_some(paths);
                    detail.num_files = Some(count as f64);
                    return Some(ToolCallDetail::Search(Box::new(detail)));
                }
            }
            if tool == SearchToolName::Glob {
                detail.duration_ms = Some(out["durationMs"].as_f64()?);
                detail.truncated = Some(out["truncated"].as_bool()?);
            } else {
                if let Some(content) = out.get("content") {
                    detail.content = Some(content.as_str()?.to_owned()).filter(|s| !s.is_empty());
                }
                if let Some(mode) = out.get("mode") {
                    detail.mode = Some(serde_json::from_value(mode.clone()).ok()?);
                }
                if let Some(count) = out.get("numMatches") {
                    detail.num_matches = Some(count.as_u64()? as f64);
                }
            }
        }
        SearchToolName::WebSearch => {
            if out.get("results").is_some() {
                out["query"].as_str()?;
                let mut hits = Vec::new();
                let mut annotations = Vec::new();
                for entry in out["results"].as_array()? {
                    if let Some(text) = entry.as_str() {
                        annotations.push(text.to_owned());
                    } else {
                        entry["tool_use_id"].as_str()?;
                        for hit in entry["content"].as_array()? {
                            hits.push(SearchWebResult {
                                title: hit["title"].as_str()?.to_owned(),
                                url: hit["url"].as_str()?.to_owned(),
                            });
                        }
                    }
                }
                detail.web_results = (!hits.is_empty()).then_some(hits);
                detail.annotations = (!annotations.is_empty()).then_some(annotations);
                detail.duration_seconds = Some(out["durationSeconds"].as_f64()?);
            } else {
                // Without the structured Output, Claude's WebSearch text lists its
                // hits on a `Links: [...]` JSON line.
                let text = out["output"].as_str()?;
                let hits = parse_claude_web_search_text(text);
                if hits.is_empty() {
                    return None;
                }
                detail.content = Some(text.to_owned()).filter(|s| !s.is_empty());
                detail.web_results = Some(hits);
            }
        }
        SearchToolName::Search => {}
    }
    Some(ToolCallDetail::Search(Box::new(detail)))
}

fn parse_claude_web_search_text(text: &str) -> Vec<paseo_protocol::SearchWebResult> {
    let mut results = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("Links: ") else {
            continue;
        };
        let Ok(Value::Array(items)) = serde_json::from_str::<Value>(rest.trim_end()) else {
            continue;
        };
        let Some(hits) = items
            .iter()
            .map(|item| {
                Some(paseo_protocol::SearchWebResult {
                    title: item.get("title")?.as_str()?.to_owned(),
                    url: item.get("url")?.as_str()?.to_owned(),
                })
            })
            .collect::<Option<Vec<_>>>()
        else {
            continue;
        };
        results.extend(hits);
    }
    results
}

fn fetch_detail(input: &BTreeMap<String, Value>, output: Option<&Value>) -> Option<ToolCallDetail> {
    let prompt = input.get("prompt");
    let url = input
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty() && prompt.is_none_or(Value::is_string));
    // Claude may emit a tool before its arguments have streamed in.
    let url = match (url, output) {
        (Some(url), _) => url,
        (None, None) => "",
        (None, Some(out)) if input.is_empty() => {
            out["url"].as_str().filter(|url| !url.is_empty())?
        }
        _ => return None,
    };
    let mut detail = paseo_protocol::FetchToolCallDetail {
        url: url.to_owned(),
        prompt: prompt
            .and_then(Value::as_str)
            .filter(|text| !url.is_empty() && !text.is_empty())
            .map(ToOwned::to_owned),
        result: None,
        code: None,
        code_text: None,
        bytes: None,
        duration_ms: None,
    };
    if let Some(out) = output {
        if out.get("url").is_none() && out.get("result").is_none() {
            // Plain-text WebFetch results carry the fetched content as output.
            let text = out["output"].as_str()?;
            detail.result = (!text.is_empty()).then(|| text.to_owned());
            return Some(ToolCallDetail::Fetch(Box::new(detail)));
        }
        out["url"].as_str()?;
        detail.result = Some(out["result"].as_str()?.to_owned()).filter(|s| !s.is_empty());
        detail.code = Some(out["code"].as_i64()? as f64);
        detail.code_text = Some(out["codeText"].as_str()?.to_owned()).filter(|s| !s.is_empty());
        detail.bytes = Some(out["bytes"].as_u64()? as f64);
        detail.duration_ms = Some(out["durationMs"].as_f64()?);
    }
    Some(ToolCallDetail::Fetch(Box::new(detail)))
}

fn tool_detail(
    name: &str,
    input: &BTreeMap<String, Value>,
    output: Option<Value>,
) -> ToolCallDetail {
    use paseo_protocol::SearchToolName;
    let result = output.as_ref().filter(|value| !value.is_null());
    let detail = match name {
        "Grep" | "grep" => search_detail(SearchToolName::Grep, input, result),
        "Glob" | "glob" => search_detail(SearchToolName::Glob, input, result),
        "WebSearch" | "web_search" => search_detail(SearchToolName::WebSearch, input, result),
        "search" => search_detail(SearchToolName::Search, input, result),
        "WebFetch" | "web_fetch" | "WebFetchTool" | "web_fetch_tool" | "webfetch" => {
            fetch_detail(input, result)
        }
        _ => None,
    };
    if let Some(detail) = detail {
        return detail;
    }
    let output_text = output_text(output.as_ref());
    match name {
        "Bash" | "PowerShell" => {
            let command = input
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            ToolCallDetail::Shell {
                command,
                cwd: input
                    .get("cwd")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                output: output_text,
                exit_code: output
                    .as_ref()
                    .and_then(|output| output.get("exit_code"))
                    .and_then(Value::as_f64)
                    .map_or(OptionalNullable::Missing, OptionalNullable::Value),
            }
        }
        "Read" => ToolCallDetail::Read {
            file_path: input
                .get("file_path")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            content: output_text,
            offset: input.get("offset").and_then(Value::as_f64),
            limit: input.get("limit").and_then(Value::as_f64),
        },
        "Write" => ToolCallDetail::Write {
            file_path: input
                .get("file_path")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            content: input
                .get("content")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
                .or(output_text),
        },
        "Edit" | "MultiEdit" => ToolCallDetail::Edit {
            file_path: input
                .get("file_path")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            old_string: input
                .get("old_string")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            new_string: input
                .get("new_string")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            unified_diff: output_text,
        },
        "ExitPlanMode" => ToolCallDetail::Plan {
            text: input
                .get("plan")
                .and_then(Value::as_str)
                .or_else(|| input.get("planText").and_then(Value::as_str))
                .unwrap_or_default()
                .to_string(),
        },
        _ => ToolCallDetail::Unknown {
            input: Value::Object(
                input
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect(),
            ),
            output: output.unwrap_or(Value::Null),
        },
    }
}

pub(crate) fn permission_kind(
    tool_name: &str,
    input: &BTreeMap<String, Value>,
) -> PermissionRequestKind {
    if tool_name == "ExitPlanMode" {
        PermissionRequestKind::Plan
    } else if tool_name == "AskUserQuestion" && input.get("questions").is_some_and(Value::is_array)
    {
        PermissionRequestKind::Question
    } else {
        PermissionRequestKind::Tool
    }
}

/// Text without the terminal's control sequences.
pub fn strip_ansi(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else {
            output.push(character);
        }
    }
    output
}

fn plan_actions(resume: Option<&str>) -> Vec<paseo_protocol::AgentPermissionAction> {
    use paseo_protocol::{
        AgentPermissionAction, PermissionActionBehavior::*, PermissionActionIntent::*,
        PermissionActionVariant::*,
    };
    let action = |id: &str, label: &str, behavior, variant, intent| AgentPermissionAction {
        id: id.into(),
        label: label.into(),
        behavior,
        variant: Some(variant),
        intent: Some(intent),
    };
    let mut actions = vec![
        action("reject", "Reject", Deny, Danger, Dismiss),
        action("implement", "Implement", Allow, Primary, Implement),
    ];
    let label = match resume {
        Some("auto") => "Implement with Auto mode",
        Some("bypassPermissions") => "Implement with Bypass",
        _ => return actions,
    };
    actions.push(action(
        "implement_resume",
        label,
        Allow,
        Secondary,
        ImplementResume,
    ));
    actions
}

pub(crate) fn permission_request_from_wire(
    public_id: String,
    control_request_id: &str,
    tool_name: &str,
    input: BTreeMap<String, Value>,
    extra: &Map<String, Value>,
    resume: Option<&str>,
) -> AgentPermissionRequest {
    let kind = permission_kind(tool_name, &input);
    let mut input = input;
    if kind == PermissionRequestKind::Question
        && let Some(items) = input.get_mut("questions").and_then(Value::as_array_mut)
    {
        for item in items.iter_mut().filter_map(Value::as_object_mut) {
            item.insert("allowOther".into(), Value::Bool(true));
        }
    }
    let mut metadata = BTreeMap::new();
    if let Some(tool_use_id) = extra.get("tool_use_id").and_then(Value::as_str) {
        metadata.insert(
            "toolUseId".to_string(),
            Value::String(tool_use_id.to_string()),
        );
    }
    metadata.insert(
        "controlRequestId".to_string(),
        Value::String(control_request_id.to_string()),
    );
    if kind == PermissionRequestKind::Plan
        && let Some(plan) = input.get("plan").and_then(Value::as_str)
    {
        metadata.insert("planText".to_string(), Value::String(plan.to_string()));
    }
    let description = extra
        .get("decision_reason")
        .and_then(Value::as_object)
        .and_then(|reason| reason.get("reason"))
        .and_then(Value::as_str)
        .map(strip_ansi)
        .filter(|description| !description.is_empty());
    AgentPermissionRequest {
        mcp: None,
        id: public_id,
        provider: PROVIDER.to_string(),
        name: tool_name.to_string(),
        kind,
        title: extra
            .get("title")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        description,
        input: Some(input.clone()),
        detail: Some(tool_detail(tool_name, &input, None)),
        suggestions: extra
            .get("permission_suggestions")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_object)
                    .map(json_map_to_btree)
                    .collect()
            }),
        actions: (kind == PermissionRequestKind::Plan).then(|| plan_actions(resume)),
        metadata: Some(metadata),
    }
}

/// Small partial-object parser for incremental `input_json_delta` fragments. It
/// returns the complete fields parsed so far and never treats a trailing partial
/// key/value as wire corruption.
fn parse_partial_json_object(input: &str) -> Option<BTreeMap<String, Value>> {
    // The recovery parser below tries suffixes and is intentionally quadratic in
    // the worst case. Keep that work small; for very large inputs, only a complete
    // JSON object is worth reparsing on each delta.
    const MAX_INCREMENTAL_PARSE_BYTES: usize = 256 * 1024;
    if input.len() > MAX_INCREMENTAL_PARSE_BYTES {
        return serde_json::from_str::<Value>(input)
            .ok()
            .and_then(|value| value.as_object().map(json_map_to_btree));
    }
    let bytes = input.as_bytes();
    let mut position = skip_ws(bytes, 0);
    if bytes.get(position) != Some(&b'{') {
        return None;
    }
    position += 1;
    let mut output = BTreeMap::new();
    loop {
        position = skip_ws(bytes, position);
        if position >= bytes.len() || bytes[position] == b'}' {
            return Some(output);
        }
        let (key, after_key) = parse_json_string_prefix(bytes, position)?;
        position = skip_ws(bytes, after_key);
        if bytes.get(position) != Some(&b':') {
            return Some(output);
        }
        position = skip_ws(bytes, position + 1);
        let Some((value, after_value)) = parse_complete_json_value(input, position) else {
            return Some(output);
        };
        output.insert(key, value);
        position = skip_ws(bytes, after_value);
        match bytes.get(position) {
            Some(b',') => position += 1,
            Some(b'}') | None => return Some(output),
            _ => return Some(output),
        }
    }
}

fn skip_ws(bytes: &[u8], mut position: usize) -> usize {
    while position < bytes.len() && bytes[position].is_ascii_whitespace() {
        position += 1;
    }
    position
}

fn parse_json_string_prefix(bytes: &[u8], position: usize) -> Option<(String, usize)> {
    if bytes.get(position) != Some(&b'"') {
        return None;
    }
    let mut end = position + 1;
    let mut escaped = false;
    while end < bytes.len() {
        match (bytes[end], escaped) {
            (b'\\', false) => escaped = true,
            (b'"', false) => {
                return serde_json::from_str::<String>(&String::from_utf8_lossy(
                    &bytes[position..=end],
                ))
                .ok()
                .map(|value| (value, end + 1));
            }
            (_, true) => escaped = false,
            _ => {}
        }
        end += 1;
    }
    None
}

fn parse_complete_json_value(input: &str, position: usize) -> Option<(Value, usize)> {
    // Try the longest prefixes first. This is bounded by the JSONL frame-size
    // limit and only used for a single tool input buffer, not every stdout byte.
    for end in (position + 1..=input.len()).rev() {
        if !input.is_char_boundary(end) {
            continue;
        }
        let candidate = &input[position..end];
        if let Ok(value) = serde_json::from_str::<Value>(candidate) {
            return Some((value, end));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rate_limit_frame(info: Value) -> Vec<ObservedUsageWindow> {
        let line = json!({"type":"rate_limit_event","rate_limit_info":info}).to_string();
        let ClaudeInboundFrame::RateLimitEvent(raw) =
            crate::ClaudeWireCodec::decode_line(&line).unwrap()
        else {
            panic!("expected rate limit event")
        };
        rate_limit_usage(&raw)
    }

    #[test]
    fn rate_limit_unified_wins_and_top_level_fills_invalid_windows() {
        let mut info = json!({
            "unifiedWindows":{
                "five_hour":{"utilization":0.123456,"resetsAt":1800000000.125},
                "seven_day":{"utilization":0.5,"resetsAt":"invalid"},
                "unknown":{"utilization":0.5}
            },
            "rateLimitType":"seven_day","utilization":0.75
        });
        let session = ObservedUsageWindow {
            id: "five_hour",
            used_pct: 12.35,
            resets_at_ms: Some(1800000000125),
        };
        assert_eq!(
            rate_limit_frame(info.clone()),
            vec![
                session.clone(),
                ObservedUsageWindow {
                    id: "weekly",
                    used_pct: 75.0,
                    resets_at_ms: None
                }
            ]
        );
        info["rateLimitType"] = json!("five_hour");
        assert_eq!(rate_limit_frame(info), vec![session]);
    }

    #[test]
    fn rate_limit_ignores_malformed_or_empty_info() {
        for info in [
            Value::Null,
            json!({}),
            json!({"unifiedWindows":[], "rateLimitType":"five_hour","utilization":0.2}),
            json!({"utilization":null,"unifiedWindows":{"five_hour":{"utilization":0.5}}}),
            json!({"rateLimitType":"seven_day","resetsAt":1}),
        ] {
            assert!(rate_limit_frame(info).is_empty());
        }
    }

    fn result_message(subtype: ClaudeResultSubtype, is_error: bool) -> ClaudeResultMessage {
        ClaudeResultMessage {
            raw: Value::Null,
            subtype,
            uuid: "result-test".to_string(),
            session_id: "session-test".to_string(),
            is_error,
            result: (subtype == ClaudeResultSubtype::Success).then(|| "done".to_string()),
            errors: if is_error {
                vec!["failure".to_string()]
            } else {
                Vec::new()
            },
            usage: None,
            total_cost_usd: None,
            user_message_uuid: Some("turn-test".to_string()),
            user_message_uuids: vec!["turn-test".to_string()],
            user_message_uuids_present: false,
        }
    }

    fn error_result() -> ClaudeResultMessage {
        result_message(ClaudeResultSubtype::ErrorDuringExecution, true)
    }

    fn completed_context_tokens(events: &[AgentStreamEvent]) -> Option<f64> {
        events.iter().find_map(|event| match event {
            AgentStreamEvent::TurnCompleted { usage, .. } => usage
                .as_ref()
                .and_then(|usage| usage.context_window_used_tokens),
            _ => None,
        })
    }

    #[test]
    fn only_the_sessions_first_result_reports_its_totals_as_context_even_after_a_failure() {
        let usage: BTreeMap<String, Value> = serde_json::from_value(serde_json::json!({
            "input_tokens": 100,
            "output_tokens": 20,
        }))
        .expect("usage");

        // A failed first result still counts as the first.
        let mut translator = ClaudeEventTranslator::new();
        translator.turn_open = true;
        let mut failure = error_result();
        failure.usage = Some(usage.clone());
        let _ = translator.translate_result(&failure);
        let mut success = success_result();
        success.uuid = "result-second".to_string();
        success.user_message_uuid = Some("turn-second".to_string());
        success.user_message_uuids = vec!["turn-second".to_string()];
        success.usage = Some(usage.clone());
        translator.turn_open = true;
        let completed = translator.translate_result(&success);
        assert_eq!(completed_context_tokens(&completed), None, "{completed:?}");

        // A successful first result reports its totals.
        let mut translator = ClaudeEventTranslator::new();
        translator.turn_open = true;
        let mut first = success_result();
        first.usage = Some(usage);
        let completed = translator.translate_result(&first);
        assert_eq!(
            completed_context_tokens(&completed),
            Some(120.0),
            "{completed:?}"
        );
    }

    fn success_result() -> ClaudeResultMessage {
        result_message(ClaudeResultSubtype::Success, false)
    }

    fn translate_json(
        translator: &mut ClaudeEventTranslator,
        frame: Value,
    ) -> Vec<AgentStreamEvent> {
        let frame = crate::ClaudeWireCodec::decode_line(&frame.to_string()).expect("stream-json");
        translator.translate_frame(&frame)
    }

    #[test]
    fn claude_mcp_identity_uses_configured_server_names() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_mcp_server_names(vec![
            "test_mcp".to_string(),
            "my.docs".to_string(),
            "team__wiki".to_string(),
        ]);
        fn tool_call(events: &[AgentStreamEvent]) -> (Option<McpToolIdentity>, &AgentTimelineItem) {
            events
                .iter()
                .find_map(|event| match event {
                    AgentStreamEvent::Timeline { item, .. } => match item.as_ref() {
                        AgentTimelineItem::ToolCall { mcp, .. } => {
                            Some((mcp.as_deref().cloned(), item.as_ref()))
                        }
                        _ => None,
                    },
                    _ => None,
                })
                .expect("tool call")
        }
        for (index, (name, expected)) in [
            ("mcp__team__wiki__read", Some(("team__wiki", "read"))),
            ("mcp__my_docs__read", Some(("my.docs", "read"))),
            ("mcp__test_mcp__echo", Some(("test_mcp", "echo"))),
            ("mcp__other__call", Some(("other", "call"))),
            ("Bash", None),
        ]
        .into_iter()
        .enumerate()
        {
            let call_id = format!("call-{index}");
            let started = translate_json(
                &mut translator,
                json!({
                    "type":"assistant","uuid":"a","session_id":"s","message":{"id":"msg","role":"assistant","content":[
                        {"type":"tool_use","id":call_id,"name":name,"input":{}}
                    ]}
                }),
            );
            let (started_mcp, started_item) = tool_call(&started);
            let started_names = started_mcp
                .as_ref()
                .map(|mcp| (mcp.server.as_str(), mcp.tool.as_str()));
            assert_eq!(started_names, expected, "{name}");
            if let Some((server, tool)) = expected {
                let wire = serde_json::to_value(started_item).expect("serialize");
                assert_eq!(
                    wire["mcp"],
                    json!({"server": server, "tool": tool}),
                    "{name}"
                );
            }
            let finished = translate_json(
                &mut translator,
                json!({
                    "type":"user","uuid":"u","session_id":"s","message":{"role":"user","content":[
                        {"type":"tool_result","tool_use_id":call_id,"content":"ok","is_error":false}
                    ]}
                }),
            );
            let (finished_mcp, _) = tool_call(&finished);
            let finished_names = finished_mcp
                .as_ref()
                .map(|mcp| (mcp.server.as_str(), mcp.tool.as_str()));
            assert_eq!(finished_names, expected, "{name}");
        }
    }

    #[test]
    fn claude_search_and_fetch_details() {
        fn detail(events: Vec<AgentStreamEvent>) -> Value {
            events
                .iter()
                .find_map(|event| match event {
                    AgentStreamEvent::Timeline { item, .. } => match item.as_ref() {
                        AgentTimelineItem::ToolCall { detail, .. } => Some(json!(detail)),
                        _ => None,
                    },
                    _ => None,
                })
                .expect("tool call")
        }
        for (name, input, mut expected, output, extra) in [
            (
                "Grep",
                json!({"pattern":"foo"}),
                json!({"type":"search","toolName":"grep","query":"foo"}),
                json!({"filenames":["a"],"numFiles":1,"mode":"content","numMatches":2,"content":"foo foo"}),
                json!({"filePaths":["a"],"numFiles":1.0,"mode":"content","numMatches":2.0,"content":"foo foo"}),
            ),
            (
                "Grep",
                json!({"q":"foo"}),
                json!({"type":"search","toolName":"grep","query":"foo"}),
                json!({"output":"a:foo"}),
                json!({"content":"a:foo","numFiles":0.0}),
            ),
            (
                "Glob",
                json!({"pattern":"*.rs"}),
                json!({"type":"search","toolName":"glob","query":"*.rs"}),
                json!({"filenames":[],"numFiles":0,"durationMs":5,"truncated":false}),
                json!({"numFiles":0.0,"durationMs":5.0,"truncated":false}),
            ),
            (
                "WebSearch",
                json!({"query":"rust"}),
                json!({"type":"search","toolName":"web_search","query":"rust"}),
                json!({"query":"rust","results":["note",{"tool_use_id":"id","content":[{"title":"Rust","url":"https://rust-lang.org"}]}],"durationSeconds":1.5}),
                json!({"annotations":["note"],"webResults":[{"title":"Rust","url":"https://rust-lang.org"}],"durationSeconds":1.5}),
            ),
            (
                "WebFetch",
                json!({"url":"https://example.org","prompt":"summarize"}),
                json!({"type":"fetch","url":"https://example.org","prompt":"summarize"}),
                json!({"url":"https://example.org/","result":"ok","bytes":2,"code":200,"codeText":"OK","durationMs":4}),
                json!({"result":"ok","bytes":2.0,"code":200.0,"codeText":"OK","durationMs":4.0}),
            ),
        ] {
            let mut translator = ClaudeEventTranslator::new();
            let started = translate_json(
                &mut translator,
                json!({
                    "type":"assistant","uuid":"a","session_id":"s","message":{"id":"msg","role":"assistant","content":[
                        {"type":"tool_use","id":"call","name":name,"input":input}
                    ]}
                }),
            );
            assert_eq!(detail(started), expected, "{name}");
            let finished = translate_json(
                &mut translator,
                json!({
                    "type":"user","uuid":"u","session_id":"s","tool_use_result":output,
                    "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call","content":"done"}]}
                }),
            );
            expected
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            assert_eq!(detail(finished), expected, "{name}");
        }
    }

    #[test]
    fn plain_text_glob_web_search_and_web_fetch_results_map_to_typed_detail() {
        let web_search_text = concat!(
            "Web search results for query: \"rust\"\n\n",
            "Links: [{\"title\":\"Rust\",\"url\":\"https://rust-lang.org\"}]\n\n",
            "Rust summary."
        );
        for (name, input, content, expected) in [
            (
                "Glob",
                json!({"pattern":"*.rs"}),
                json!("src/a.rs\nsrc/b.rs"),
                json!({
                    "type":"search",
                    "toolName":"glob",
                    "query":"*.rs",
                    "filePaths":["src/a.rs","src/b.rs"],
                    "numFiles":2.0
                }),
            ),
            (
                "WebSearch",
                json!({"query":"rust"}),
                json!(web_search_text),
                json!({
                    "type":"search",
                    "toolName":"web_search",
                    "query":"rust",
                    "content":web_search_text,
                    "webResults":[{"title":"Rust","url":"https://rust-lang.org"}]
                }),
            ),
            (
                "WebFetch",
                json!({"url":"https://example.org","prompt":"summarize"}),
                json!("Fetched summary"),
                json!({
                    "type":"fetch",
                    "url":"https://example.org",
                    "prompt":"summarize",
                    "result":"Fetched summary"
                }),
            ),
        ] {
            let mut translator = ClaudeEventTranslator::new();
            translate_json(
                &mut translator,
                json!({
                    "type":"assistant","uuid":"a","session_id":"s","message":{"id":"msg","role":"assistant","content":[
                        {"type":"tool_use","id":"call","name":name,"input":input}
                    ]}
                }),
            );
            let finished = translate_json(
                &mut translator,
                json!({
                    "type":"user","uuid":"u","session_id":"s",
                    "message":{"role":"user","content":[
                        {"type":"tool_result","tool_use_id":"call","content":content,"is_error":false}
                    ]}
                }),
            );
            let detail = finished
                .iter()
                .find_map(|event| match event {
                    AgentStreamEvent::Timeline { item, .. } => match item.as_ref() {
                        AgentTimelineItem::ToolCall { detail, .. } => Some(json!(detail)),
                        _ => None,
                    },
                    _ => None,
                })
                .expect("tool call");
            assert_eq!(detail, expected, "{name}");
        }
    }

    #[test]
    fn grep_plain_text_result_maps_to_search_detail() {
        for (content, tool_use_result) in [
            (json!("Found 2 files\nsrc/foo.tsx\nsrc/bar.tsx"), None),
            (
                json!([
                    {"type":"text","text":"Found 2 files\n"},
                    {"type":"text","text":"src/foo.tsx\nsrc/bar.tsx"}
                ]),
                Some(Value::Null),
            ),
        ] {
            let mut translator = ClaudeEventTranslator::new();
            translate_json(
                &mut translator,
                json!({
                    "type":"assistant","uuid":"a","session_id":"s","message":{"id":"msg","role":"assistant","content":[
                        {"type":"tool_use","id":"call","name":"Grep","input":{"pattern":"MaskedView","output_mode":"files_with_matches"}}
                    ]}
                }),
            );
            let mut user = json!({
                "type":"user","uuid":"u","session_id":"s",
                "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call","content":content}]}
            });
            if let Some(tool_use_result) = tool_use_result {
                user["tool_use_result"] = tool_use_result;
            }
            let finished = translate_json(&mut translator, user);
            let detail = finished
                .iter()
                .find_map(|event| match event {
                    AgentStreamEvent::Timeline { item, .. } => match item.as_ref() {
                        AgentTimelineItem::ToolCall { detail, .. } => Some(json!(detail)),
                        _ => None,
                    },
                    _ => None,
                })
                .expect("tool call");
            assert_eq!(
                detail,
                json!({
                    "type":"search",
                    "toolName":"grep",
                    "query":"MaskedView",
                    "content":"Found 2 files\nsrc/foo.tsx\nsrc/bar.tsx",
                    "numFiles":0.0
                })
            );
        }
    }

    #[test]
    fn claude_search_fetch_aliases_map_to_typed_detail() {
        for (name, input, expected) in [
            (
                "Grep",
                json!({"pattern":"foo"}),
                json!({"type":"search","toolName":"grep","query":"foo"}),
            ),
            (
                "grep",
                json!({"pattern":"foo"}),
                json!({"type":"search","toolName":"grep","query":"foo"}),
            ),
            (
                "Glob",
                json!({"pattern":"*.rs"}),
                json!({"type":"search","toolName":"glob","query":"*.rs"}),
            ),
            (
                "glob",
                json!({"pattern":"*.rs"}),
                json!({"type":"search","toolName":"glob","query":"*.rs"}),
            ),
            (
                "WebSearch",
                json!({"query":"rust"}),
                json!({"type":"search","toolName":"web_search","query":"rust"}),
            ),
            (
                "web_search",
                json!({"query":"rust"}),
                json!({"type":"search","toolName":"web_search","query":"rust"}),
            ),
            (
                "search",
                json!({"query":"rust"}),
                json!({"type":"search","toolName":"search","query":"rust"}),
            ),
            (
                "WebFetch",
                json!({"url":"https://example.org","prompt":"summarize"}),
                json!({"type":"fetch","url":"https://example.org","prompt":"summarize"}),
            ),
            (
                "web_fetch",
                json!({"url":"https://example.org","prompt":"summarize"}),
                json!({"type":"fetch","url":"https://example.org","prompt":"summarize"}),
            ),
            (
                "WebFetchTool",
                json!({"url":"https://example.org","prompt":"summarize"}),
                json!({"type":"fetch","url":"https://example.org","prompt":"summarize"}),
            ),
            (
                "web_fetch_tool",
                json!({"url":"https://example.org","prompt":"summarize"}),
                json!({"type":"fetch","url":"https://example.org","prompt":"summarize"}),
            ),
            (
                "webfetch",
                json!({"url":"https://example.org","prompt":"summarize"}),
                json!({"type":"fetch","url":"https://example.org","prompt":"summarize"}),
            ),
        ] {
            let mut translator = ClaudeEventTranslator::new();
            let started = translate_json(
                &mut translator,
                json!({
                    "type":"assistant","uuid":"a","session_id":"s","message":{"id":"msg","role":"assistant","content":[
                        {"type":"tool_use","id":"call","name":name,"input":input}
                    ]}
                }),
            );
            let detail = started
                .iter()
                .find_map(|event| match event {
                    AgentStreamEvent::Timeline { item, .. } => match item.as_ref() {
                        AgentTimelineItem::ToolCall { detail, .. } => Some(json!(detail)),
                        _ => None,
                    },
                    _ => None,
                })
                .expect("tool call");
            assert_eq!(detail, expected, "{name}");
        }
    }

    #[test]
    fn failed_web_fetch_keeps_fetch_detail_and_error() {
        for (name, input, expected_detail) in [
            (
                "WebFetch",
                json!({"url":"https://example.org","prompt":"summarize"}),
                json!({"type":"fetch","url":"https://example.org","prompt":"summarize"}),
            ),
            (
                "Grep",
                json!({"pattern":"foo"}),
                json!({"type":"search","toolName":"grep","query":"foo"}),
            ),
        ] {
            let mut translator = ClaudeEventTranslator::new();
            translate_json(
                &mut translator,
                json!({
                    "type":"assistant","uuid":"a","session_id":"s","message":{"id":"msg","role":"assistant","content":[
                        {"type":"tool_use","id":"call","name":name,"input":input}
                    ]}
                }),
            );
            let finished = translate_json(
                &mut translator,
                json!({
                    "type":"user","uuid":"u","session_id":"s",
                    "message":{"role":"user","content":[
                        {"type":"tool_result","tool_use_id":"call","content":"Request failed","is_error":true}
                    ]}
                }),
            );
            let (status, detail, error) = finished
                .iter()
                .find_map(|event| match event {
                    AgentStreamEvent::Timeline { item, .. } => match item.as_ref() {
                        AgentTimelineItem::ToolCall {
                            status,
                            detail,
                            error,
                            ..
                        } => Some((status, json!(detail), error.clone())),
                        _ => None,
                    },
                    _ => None,
                })
                .expect("tool call");
            assert_eq!(*status, ToolCallStatus::Failed, "{name}");
            assert_eq!(detail, expected_detail, "{name}");
            assert_eq!(error["message"], json!("Request failed"), "{name}");
        }
    }

    #[test]
    fn failed_tool_result_error_prefers_block_content_over_tool_use_result() {
        let mut translator = ClaudeEventTranslator::new();
        translate_json(
            &mut translator,
            json!({
                "type":"assistant","uuid":"a","session_id":"s","message":{"id":"msg","role":"assistant","content":[
                    {"type":"tool_use","id":"call","name":"Bash","input":{"command":"false"}}
                ]}
            }),
        );
        let finished = translate_json(
            &mut translator,
            json!({
                "type":"user","uuid":"u","session_id":"s",
                "tool_use_result":{"is_error":true},
                "message":{"role":"user","content":[
                    {"type":"tool_result","tool_use_id":"call","content":"Permission denied","is_error":true}
                ]}
            }),
        );
        let (status, error) = finished
            .iter()
            .find_map(|event| match event {
                AgentStreamEvent::Timeline { item, .. } => match item.as_ref() {
                    AgentTimelineItem::ToolCall { status, error, .. } => {
                        Some((*status, error.clone()))
                    }
                    _ => None,
                },
                _ => None,
            })
            .expect("tool call");
        assert_eq!(status, ToolCallStatus::Failed);
        assert_eq!(error["message"], json!("Permission denied"));
    }

    #[test]
    fn failed_tool_result_with_mixed_content_uses_text_blocks() {
        let mut translator = ClaudeEventTranslator::new();
        translate_json(
            &mut translator,
            json!({
                "type":"assistant","uuid":"a","session_id":"s","message":{"id":"msg","role":"assistant","content":[
                    {"type":"tool_use","id":"call","name":"Read","input":{"file_path":"/tmp/a"}}
                ]}
            }),
        );
        let finished = translate_json(
            &mut translator,
            json!({
                "type":"user","uuid":"u","session_id":"s",
                "tool_use_result":{"is_error":true},
                "message":{"role":"user","content":[
                    {"type":"tool_result","tool_use_id":"call","is_error":true,"content":[
                        {"type":"text","text":"boom"},
                        {"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}}
                    ]}
                ]}
            }),
        );
        let (status, error) = finished
            .iter()
            .find_map(|event| match event {
                AgentStreamEvent::Timeline { item, .. } => match item.as_ref() {
                    AgentTimelineItem::ToolCall { status, error, .. } => {
                        Some((*status, error.clone()))
                    }
                    _ => None,
                },
                _ => None,
            })
            .expect("tool call");
        assert_eq!(status, ToolCallStatus::Failed);
        assert_eq!(error["message"], json!("boom"));
    }

    #[test]
    fn glob_text_result_keeps_path_whitespace() {
        let mut translator = ClaudeEventTranslator::new();
        translate_json(
            &mut translator,
            json!({
                "type":"assistant","uuid":"a","session_id":"s","message":{"id":"msg","role":"assistant","content":[
                    {"type":"tool_use","id":"call","name":"Glob","input":{"pattern":"*"}}
                ]}
            }),
        );
        let finished = translate_json(
            &mut translator,
            json!({
                "type":"user","uuid":"u","session_id":"s",
                "message":{"role":"user","content":[
                    {"type":"tool_result","tool_use_id":"call","is_error":false,
                     "content":"src/a.rs\nname with trailing space \n"}
                ]}
            }),
        );
        let detail = finished
            .iter()
            .find_map(|event| match event {
                AgentStreamEvent::Timeline { item, .. } => match item.as_ref() {
                    AgentTimelineItem::ToolCall { detail, .. } => Some(json!(detail)),
                    _ => None,
                },
                _ => None,
            })
            .expect("tool call");
        assert_eq!(
            detail["filePaths"],
            json!(["src/a.rs", "name with trailing space "])
        );
        assert_eq!(detail["numFiles"], json!(2.0));
    }

    #[test]
    fn failed_bash_detail_has_no_output_and_keeps_error_message() {
        let mut translator = ClaudeEventTranslator::new();
        translate_json(
            &mut translator,
            json!({
                "type":"assistant","uuid":"a","session_id":"s","message":{"id":"msg","role":"assistant","content":[
                    {"type":"tool_use","id":"call","name":"Bash","input":{"command":"false"}}
                ]}
            }),
        );
        let finished = translate_json(
            &mut translator,
            json!({
                "type":"user","uuid":"u","session_id":"s",
                "message":{"role":"user","content":[
                    {"type":"tool_result","tool_use_id":"call","content":"command failed","is_error":true}
                ]}
            }),
        );
        let (status, detail, error) = finished
            .iter()
            .find_map(|event| match event {
                AgentStreamEvent::Timeline { item, .. } => match item.as_ref() {
                    AgentTimelineItem::ToolCall {
                        status,
                        detail,
                        error,
                        ..
                    } => Some((status, json!(detail), error.clone())),
                    _ => None,
                },
                _ => None,
            })
            .expect("tool call");
        assert_eq!(*status, ToolCallStatus::Failed);
        assert_eq!(detail, json!({"type":"shell","command":"false"}));
        assert_eq!(error["message"], json!("command failed"));
    }

    #[test]
    fn interrupt_cancels_foreground_legacy_and_declared_children() {
        use paseo_protocol::ProviderSubagentStatus;
        let mut t = ClaudeEventTranslator::new();
        t.turn_open = true;
        translate_json(
            &mut t,
            json!({"type":"assistant","uuid":"a","session_id":"s","message":{"content":[
                {"type":"tool_use","id":"background","name":"Task","input":{"run_in_background":true}}
            ]}}),
        );
        for id in ["foreground", "background"] {
            translate_json(
                &mut t,
                json!({"type":"stream_event","uuid":"stream","parent_tool_use_id":id,"session_id":"s","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"child"}}}),
            );
        }
        translate_json(
            &mut t,
            json!({"type":"system","subtype":"task_started","task_id":"a","task_type":"local_agent","tool_use_id":"declared"}),
        );
        t.note_interrupt_started("req".into());
        let events = t.note_interrupted("req", None);
        assert!(events.iter().any(|e|matches!(e,AgentStreamEvent::ProviderSubagentUpserted{subagent,..} if subagent.id=="foreground" && subagent.status==ProviderSubagentStatus::Canceled)));
        let failed = t.finish_subagents();
        assert!(events.iter().any(|e|matches!(e,AgentStreamEvent::ProviderSubagentUpserted{subagent,..} if subagent.id=="declared" && subagent.status==ProviderSubagentStatus::Canceled)));
        assert_eq!(failed.len(), 1);
        assert!(failed.iter().all(|e|matches!(e,AgentStreamEvent::ProviderSubagentUpserted{subagent,..} if subagent.status==ProviderSubagentStatus::Failed)));
    }

    #[test]
    fn request_usage_merges_deltas_and_deduplicates_snapshots() {
        let mut t = ClaudeEventTranslator::new();
        t.translate_frame(&system_init_frame("init"));
        let stream = |id: &str, event: Value| json!({"type":"stream_event","session_id":"session-test","uuid":id,"event":event});
        let start = json!({"type":"message_start","message":{"usage":{"input_tokens":5,"cache_creation_input_tokens":2,"cache_read_input_tokens":3}}});
        let delta = |n: u64| json!({"type":"message_delta","usage":{"output_tokens":n}});
        let used = |events: Vec<AgentStreamEvent>| {
            events.into_iter().find_map(|e| match e {
                AgentStreamEvent::UsageUpdated { usage, .. } => usage.context_window_used_tokens,
                _ => None,
            })
        };
        assert_eq!(
            used(translate_json(&mut t, stream("a", start.clone()))),
            Some(10.)
        );
        assert_eq!(
            used(translate_json(&mut t, stream("b", delta(2)))),
            Some(12.)
        );
        let mut child = stream("child", delta(50));
        child["parent_tool_use_id"] = json!("tool");
        assert_eq!(used(translate_json(&mut t, child)), None);
        assert_eq!(
            used(translate_json(&mut t, stream("c", delta(4)))),
            Some(14.)
        );
        let mut snapshot = json!({"type":"assistant","uuid":"snapshot","session_id":"session-test","message":{"content":[],"usage":{"input_tokens":5,"cache_creation_input_tokens":2,"cache_read_input_tokens":3,"output_tokens":4}}});
        assert_eq!(used(translate_json(&mut t, snapshot.clone())), None);
        snapshot["message"]["usage"]["output_tokens"] = json!(6);
        snapshot["parent_tool_use_id"] = json!("child");
        assert_eq!(used(translate_json(&mut t, snapshot.clone())), None);
        snapshot["parent_tool_use_id"] = Value::Null;
        assert_eq!(used(translate_json(&mut t, snapshot)), Some(16.));
        assert_eq!(used(translate_json(&mut t, stream("d", start))), Some(10.));
        let mut result = success_result();
        result.usage = Some(BTreeMap::from([("input_tokens".into(), json!(999))]));
        assert_eq!(
            completed_context_tokens(&t.translate_result(&result)),
            Some(10.)
        );
    }

    #[test]
    fn synthetic_error_preserves_real_request_usage_and_model() {
        let mut t = ClaudeEventTranslator::new();
        t.translate_frame(&system_init_frame("init"));
        translate_json(
            &mut t,
            json!({"type":"assistant","session_id":"session-test","uuid":"a","message":{"id":"a","model":"active","content":[],"usage":{"input_tokens":42}}}),
        );
        let events = translate_json(
            &mut t,
            json!({"type":"assistant","session_id":"session-test","uuid":"b","message":{"id":"b","model":"<synthetic>","content":[{"type":"text","text":"Rate limited"}],"usage":{"input_tokens":0,"output_tokens":0}}}),
        );
        assert!(events.iter().any(|e|matches!(e,AgentStreamEvent::Timeline{item,..} if matches!(&**item,AgentTimelineItem::AssistantMessage{text,..} if text=="Rate limited"))));
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, AgentStreamEvent::UsageUpdated { .. }))
        );
        let mut result = error_result();
        result.usage = Some(BTreeMap::new());
        result.raw = json!({"modelUsage":{"active":{"contextWindow":200000},"child":{"contextWindow":1000}}});
        let events = t.translate_result(&result);
        assert!(
            matches!(events.as_slice(),[..,AgentStreamEvent::UsageUpdated{usage,..},AgentStreamEvent::TurnFailed{..}] if usage.context_window_used_tokens==Some(42.) && usage.context_window_max_tokens==Some(200000.)),
            "{events:?}"
        );
    }

    #[test]
    fn failed_results_publish_active_model_usage_before_failure() {
        for mut result in [
            error_result(),
            result_message(ClaudeResultSubtype::Success, true),
        ] {
            let mut t = ClaudeEventTranslator::new();
            t.turn_open = true;
            t.observe_assistant_model(&json!({"model":"active"}));
            result.usage = Some(BTreeMap::from([("input_tokens".into(), json!(42))]));
            result.raw = json!({"modelUsage":{"child":{"contextWindow":20},"active":{"contextWindow":1000000}}});
            let events = t.translate_result(&result);
            assert!(
                matches!(events.as_slice(), [.., AgentStreamEvent::UsageUpdated { usage, turn_id, .. },
                AgentStreamEvent::TurnFailed { turn_id: failed_turn, .. }]
                if turn_id == failed_turn && usage.context_window_used_tokens == Some(42.)
                    && usage.context_window_max_tokens == Some(1000000.)),
                "{events:?}"
            );
        }
    }

    #[test]
    fn provider_window_tracks_active_model_and_survives_compaction() {
        let mut t = ClaudeEventTranslator::new();
        t.translate_frame(&system_init_frame("init"));
        translate_json(
            &mut t,
            json!({"type":"assistant","uuid":"a","session_id":"session-test","message":{"model":"active","content":[],"usage":{"input_tokens":9}}}),
        );
        let mut result = success_result();
        result.usage = Some(BTreeMap::new());
        result.raw =
            json!({"modelUsage":{"child":{"contextWindow":20},"active":{"contextWindow":1000000}}});
        assert!(
            matches!(t.translate_result(&result).last(),Some(AgentStreamEvent::TurnCompleted{usage:Some(u),..}) if u.context_window_max_tokens==Some(1000000.))
        );
        assert_eq!(result.context_window(Some("missing")), None);
        result.raw = json!({"modelUsage":{"other":{"contextWindow":200000}}});
        assert_eq!(result.context_window(Some("active")), None);
        assert_eq!(result.context_window(None), None);
        assert_eq!(result.context_window(Some("other")), Some(200000.));
        result.raw = json!({"modelUsage":{"active":{"contextWindow":0}}});
        assert_eq!(result.context_window(Some("active")), None);
        let events = translate_json(
            &mut t,
            json!({"type":"system","subtype":"compact_boundary"}),
        );
        assert!(
            matches!(events.as_slice(),[AgentStreamEvent::Timeline{..},AgentStreamEvent::UsageUpdated{usage,turn_id:None,..}] if usage.context_window_max_tokens==Some(1000000.) && usage.context_window_used_tokens.is_none() && usage.input_tokens.is_none())
        );
        assert!(
            t.update_usage(&json!({"output_tokens":4}), true, None)
                .is_none()
        );
        assert!(
            matches!(t.update_usage(&json!({"input_tokens":9}),false,None),Some(AgentStreamEvent::UsageUpdated{usage,..}) if usage.context_window_max_tokens==Some(1000000.))
        );
    }

    #[test]
    fn model_switch_drops_provider_window_until_matching_result() {
        let mut t = ClaudeEventTranslator::new();
        t.observe_assistant_model(&json!({"model":"old"}));
        let mut result = success_result();
        result.raw = json!({"modelUsage":{"old":{"contextWindow":1000000}}});
        t.translate_result(&result);
        assert_eq!(t.context_max, Some(1000000.));

        t.set_configured_model(Some("new".into()));
        assert!(matches!(
            t.usage_event(Some(42.), None),
            AgentStreamEvent::UsageUpdated { usage, .. } if usage.context_window_max_tokens.is_none()
        ));
        t.translate_result(&result);
        assert_eq!(t.context_max, None);
        result.raw = json!({"modelUsage":{"new":{"contextWindow":200000}}});
        t.translate_result(&result);
        assert_eq!(t.context_max, Some(200000.));
        t.observe_assistant_model(&json!({"model":"new"}));
        assert_eq!(t.context_max, Some(200000.));
        t.observe_assistant_model(&json!({"model":"next"}));
        assert_eq!(t.context_max, None);
    }

    #[test]
    fn status_only_emits_valid_mode_transitions() {
        let mut t = ClaudeEventTranslator::new();
        t.translate_frame(&system_init_frame("init"));
        let status = |mode: &str| json!({"type":"system","subtype":"status","permissionMode":mode});
        for mode in ["default", "invalid"] {
            assert!(translate_json(&mut t, status(mode)).is_empty());
        }
        assert!(
            matches!(translate_json(&mut t,status("plan")).as_slice(),[AgentStreamEvent::ModeChanged{current_mode_id:Some(id),available_modes,..}] if id=="plan" && available_modes.iter().any(|m| m.id=="default"))
        );
        assert!(translate_json(&mut t, status("plan")).is_empty());
        assert_eq!(translate_json(&mut t, status("default")).len(), 1);
    }

    #[test]
    fn system_compaction_deduplicates_markers_and_carries_usage_to_completion() {
        let mut translator = ClaudeEventTranslator::new();
        translator.translate_frame(&system_init_frame("init"));
        let status = json!({"type":"system","subtype":"status","status":"compacting"});
        let loading = translate_json(&mut translator, status.clone());
        assert_eq!(
            loading,
            vec![timeline(
                AgentTimelineItem::Compaction {
                    status: CompactionStatus::Loading,
                    trigger: None,
                    pre_tokens: None,
                },
                None
            )]
        );
        assert!(translate_json(&mut translator, status.clone()).is_empty());
        let boundary = translate_json(
            &mut translator,
            json!({
                "type":"system", "subtype":"compact_boundary",
                "compact_metadata":{"trigger":"manual","pre_tokens":128,"post_tokens":32}
            }),
        );
        assert_eq!(
            boundary,
            vec![
                timeline(
                    AgentTimelineItem::Compaction {
                        status: CompactionStatus::Completed,
                        trigger: Some(CompactionTrigger::Manual),
                        pre_tokens: Some(128.0),
                    },
                    None
                ),
                translator.usage_event(Some(32.0), None)
            ]
        );
        let user = json!({"type":"user","message":{"content":[{"type":"text","text":"summary"}]}});
        assert!(translate_json(&mut translator, user.clone()).is_empty());
        assert_eq!(translate_json(&mut translator, user).len(), 1);
        let mut result = success_result();
        result.usage = Some(BTreeMap::new());
        assert_eq!(
            completed_context_tokens(&translator.translate_result(&result)),
            Some(32.0)
        );
        assert_eq!(translate_json(&mut translator, status), loading);
        let auto = translate_json(
            &mut translator,
            json!({
                "type":"system", "subtype":"compact_boundary", "compactionMetadata":{"preTokens":40}
            }),
        );
        assert_eq!(
            auto,
            vec![
                timeline(
                    AgentTimelineItem::Compaction {
                        status: CompactionStatus::Completed,
                        trigger: Some(CompactionTrigger::Auto),
                        pre_tokens: Some(40.0),
                    },
                    None
                ),
                translator.usage_event(None, None)
            ]
        );
    }

    #[test]
    fn notifications_match_claude_priority_and_remove_only_stop_hook_transcript_hints() {
        let mut translator = ClaudeEventTranslator::new();
        for (key, priority, level, message) in [
            (
                "stop-hook-error",
                "immediate",
                NotificationLevel::Warning,
                "failed",
            ),
            (
                "other",
                "high",
                NotificationLevel::Warning,
                "failed · ctrl+o to see",
            ),
            (
                "other",
                "low",
                NotificationLevel::Info,
                "failed · ctrl+o to see",
            ),
        ] {
            let events = translate_json(
                &mut translator,
                json!({
                    "type":"system","subtype":"notification","key":key,"priority":priority,"text":"failed · ctrl+o to see"
                }),
            );
            assert_eq!(
                events,
                vec![timeline(
                    AgentTimelineItem::Notification {
                        level,
                        message: message.into()
                    },
                    None
                )]
            );
        }
    }

    #[test]
    fn unknown_and_sidechain_output_does_not_change_parent_timeline() {
        let mut translator = ClaudeEventTranslator::new();
        for frame in [
            json!({"type":"future","subtype":"future"}),
            json!({"type":"system","subtype":"future"}),
            json!({"type":"system","subtype":"notification","text":"child","parent_tool_use_id":"task"}),
            json!({"type":"system","subtype":"status","status":"compacting","parent_tool_use_id":"task"}),
            json!({"type":"result","subtype":"success","uuid":"child","session_id":"child","parent_tool_use_id":"task"}),
        ] {
            assert!(translate_json(&mut translator, frame).is_empty());
        }
        assert!(translator.session_id().is_none());
        assert!(!translator.compaction_marker_open);
    }

    #[test]
    fn completed_metrics_follow_the_main_model_and_reset_on_session_change() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_configured_model(Some("configured".into()));
        translator.translate_frame(&system_init_frame("init"));
        let complete = |translator: &mut ClaudeEventTranslator, session: &str, total: f64| {
            let events = translate_json(
                translator,
                json!({
                    "type": "result", "subtype": "success", "session_id": session,
                    "uuid": format!("result-{total}"), "total_cost_usd": total
                }),
            );
            let Some(AgentStreamEvent::TurnCompleted {
                metrics: Some(rows),
                ..
            }) = events.last()
            else {
                panic!("missing completion: {events:?}");
            };
            serde_json::to_value(rows).expect("serialized metrics")
        };
        assert_eq!(
            complete(&mut translator, "session-test", 0.05),
            json!([{"label":"Model","value":"model"}])
        );
        translator.translate_frame(&system_init_frame("init-2"));
        for (model, parent) in [("runtime", None), ("subagent", Some("tool-1"))] {
            translate_json(
                &mut translator,
                json!({
                    "type":"assistant", "session_id":"session-test", "uuid":model,
                    "parent_tool_use_id": parent,
                    "message":{"id":model,"role":"assistant","model":model,"content":[]}
                }),
            );
        }
        assert_eq!(
            complete(&mut translator, "session-test", 0.09),
            json!([
                {"label":"Model","value":"runtime"}, {"label":"Cost","value":"$0.040"}
            ])
        );
        assert_eq!(
            complete(&mut translator, "new-session", 0.12),
            json!([{"label":"Model","value":"configured"}])
        );
    }

    #[test]
    fn signed_thinking_snapshots_and_streamed_summaries_emit_once_before_tools() {
        for snapshot in ["Checking the file.", ""] {
            let mut translator = ClaudeEventTranslator::new();
            translator.translate_frame(&system_init_frame("init"));
            let mut events = Vec::new();
            for (i, event) in [
                json!({"type":"message_start","message":{
                    "id":"msg-1","role":"assistant","model":"claude-sonnet-4-6","content":[]
                }}),
                json!({"type":"content_block_start","index":0,
                    "content_block":{"type":"redacted_thinking","data":"opaque"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"content_block_start","index":1,
                    "content_block":{"type":"thinking","thinking":"","signature":""}}),
                json!({"type":"content_block_delta","index":1,
                    "delta":{"type":"thinking_delta","thinking":"Checking "}}),
                json!({"type":"content_block_delta","index":1,
                    "delta":{"type":"thinking_delta","thinking":"the file."}}),
                json!({"type":"content_block_delta","index":1,
                    "delta":{"type":"signature_delta","signature":"opaque-signature"}}),
                json!({"type":"content_block_stop","index":1}),
            ]
            .into_iter()
            .enumerate()
            {
                events.extend(translate_json(
                    &mut translator,
                    json!({
                        "type":"stream_event","event":event,"uuid":format!("chunk-{i}"),
                        "session_id":"session-test","parent_tool_use_id":null
                    }),
                ));
            }
            assert!(reasoning_texts(&events).is_empty());
            events.extend(translate_json(
                &mut translator,
                json!({
                    "type":"assistant","uuid":"summary","session_id":"session-test",
                    "parent_tool_use_id":null,"message":{"id":"msg-1","role":"assistant","content":[
                        {"type":"thinking","thinking":snapshot,"signature":"opaque-signature"}
                    ]}
                }),
            ));
            events.extend(translate_json(&mut translator, json!({
                "type":"assistant","uuid":"tool","session_id":"session-test",
                "parent_tool_use_id":null,"message":{"id":"msg-1","role":"assistant","content":[
                    {"type":"tool_use","id":"tool-1","name":"Read","input":{"file_path":"README.md"}}
                ],"stop_reason":"tool_use"}
            })));
            events.extend(translate_json(
                &mut translator,
                json!({
                    "type":"stream_event","uuid":"stop","session_id":"session-test",
                    "parent_tool_use_id":null,"event":{"type":"message_stop"}
                }),
            ));
            events.extend(translator.translate_result(&success_result()));
            assert_eq!(
                reasoning_texts(&events),
                ["Checking the file."],
                "{events:?}"
            );
            let items = events
                .iter()
                .filter_map(|event| match event {
                    AgentStreamEvent::Timeline { item, .. } => Some(item.as_ref()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert!(
                matches!(
                    items.as_slice(),
                    [
                        AgentTimelineItem::Reasoning { .. },
                        AgentTimelineItem::ToolCall { .. }
                    ]
                ),
                "{items:?}"
            );
        }
    }

    #[test]
    fn thinking_only_assistant_emits_the_summary_without_signatures_or_redactions() {
        let mut translator = ClaudeEventTranslator::new();
        translator.translate_frame(&system_init_frame("init"));
        let mut events = translate_json(
            &mut translator,
            json!({
                "type":"assistant","uuid":"summary","session_id":"session-test",
                "parent_tool_use_id":null,"message":{"id":"msg-1","role":"assistant","content":[
                    {"type":"thinking","thinking":"Summary.","signature":"opaque-signature"}
                ]}
            }),
        );
        assert_eq!(reasoning_texts(&events), ["Summary."]);
        events.extend(translate_json(
            &mut translator,
            json!({
                "type":"assistant","uuid":"hidden","session_id":"session-test",
                "parent_tool_use_id":null,"message":{"id":"msg-1","role":"assistant","content":[
                    {"type":"redacted_thinking","data":"opaque"},
                    {"type":"thinking","thinking":"","signature":"opaque-signature"}
                ]}
            }),
        ));
        events.extend(translator.translate_result(&success_result()));
        assert_eq!(reasoning_texts(&events), ["Summary."]);
        assert!(assistant_texts(&events).is_empty());
    }

    fn assistant_tool_frame_for_optional_turn(
        id: &str,
        payload: &str,
        turn_id: Option<&str>,
    ) -> ClaudeInboundFrame {
        ClaudeInboundFrame::Assistant(ClaudeAssistantMessage {
            raw: Value::Null,
            message: serde_json::json!({
                "id": format!("msg-{id}"),
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": id,
                    "name": "Write",
                    "input": {
                        "file_path": "/tmp/tool-payload",
                        "content": payload,
                    },
                }],
            }),
            parent_tool_use_id: None,
            uuid: format!("assistant-{id}"),
            session_id: "session-test".to_string(),
            user_message_uuid: turn_id.map(ToOwned::to_owned),
        })
    }

    fn assistant_tool_frame_for_turn(id: &str, payload: &str, turn_id: &str) -> ClaudeInboundFrame {
        assistant_tool_frame_for_optional_turn(id, payload, Some(turn_id))
    }

    fn assistant_tool_frame(id: &str, payload: &str) -> ClaudeInboundFrame {
        assistant_tool_frame_for_turn(id, payload, "turn-test")
    }

    fn assistant_snapshot_frame_for_optional_turn(
        frame_id: &str,
        message_id: &str,
        content: Value,
        turn_id: Option<&str>,
    ) -> ClaudeInboundFrame {
        ClaudeInboundFrame::Assistant(ClaudeAssistantMessage {
            raw: Value::Null,
            message: serde_json::json!({
                "id": message_id,
                "role": "assistant",
                "content": content,
            }),
            parent_tool_use_id: None,
            uuid: frame_id.to_string(),
            session_id: "session-test".to_string(),
            user_message_uuid: turn_id.map(ToOwned::to_owned),
        })
    }

    fn assistant_text_frame_for_optional_turn(
        frame_id: &str,
        message_id: &str,
        text: &str,
        turn_id: Option<&str>,
    ) -> ClaudeInboundFrame {
        assistant_snapshot_frame_for_optional_turn(
            frame_id,
            message_id,
            serde_json::json!([{
                "type": "text",
                "text": text,
            }]),
            turn_id,
        )
    }

    fn assistant_text_frame_for_turn(
        frame_id: &str,
        message_id: &str,
        text: &str,
        turn_id: &str,
    ) -> ClaudeInboundFrame {
        assistant_text_frame_for_optional_turn(frame_id, message_id, text, Some(turn_id))
    }

    fn system_init_frame(frame_id: &str) -> ClaudeInboundFrame {
        ClaudeInboundFrame::SystemInit(ClaudeSystemInit {
            raw: Value::Null,
            uuid: frame_id.to_string(),
            session_id: "session-test".to_string(),
            claude_code_version: "2.1.326".to_string(),
            model: "model".to_string(),
            cwd: "/tmp".to_string(),
            permission_mode: "default".to_string(),
            capabilities: Vec::new(),
        })
    }

    fn tool_result_frame(id: &str, is_error: bool) -> ClaudeInboundFrame {
        let output = if is_error { "failure" } else { "ok" };
        ClaudeInboundFrame::User(ClaudeUserOutputMessage {
            raw: Value::Null,
            message: serde_json::json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": id,
                    "content": output,
                    "is_error": is_error,
                }],
            }),
            parent_tool_use_id: None,
            uuid: Some(format!("user-tool-result-{id}")),
            session_id: Some("session-test".to_string()),
            tool_use_result: Some(serde_json::json!({
                "stdout": output,
                "exit_code": if is_error { 1 } else { 0 },
                "is_error": is_error,
            })),
        })
    }

    fn stream_tool_frame_for_optional_turn(
        event: Value,
        turn_id: Option<&str>,
    ) -> ClaudeInboundFrame {
        static NEXT_STREAM_FRAME_ID: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);

        let sequence = NEXT_STREAM_FRAME_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let uuid = format!("stream-tool-test-{sequence}");
        ClaudeInboundFrame::StreamEvent(ClaudeStreamEvent {
            raw: Value::Null,
            event,
            parent_tool_use_id: None,
            uuid,
            session_id: "session-test".to_string(),
            user_message_uuid: turn_id.map(ToOwned::to_owned),
        })
    }

    fn stream_tool_frame_for_turn(event: Value, turn_id: &str) -> ClaudeInboundFrame {
        stream_tool_frame_for_optional_turn(event, Some(turn_id))
    }

    fn untagged_stream_tool_frame(event: Value) -> ClaudeInboundFrame {
        stream_tool_frame_for_optional_turn(event, None)
    }

    fn stream_tool_frame(event: Value) -> ClaudeInboundFrame {
        stream_tool_frame_for_turn(event, "turn-test")
    }

    fn stream_frame_with_uuid_for_optional_turn(
        frame_uuid: &str,
        event: Value,
        turn_id: Option<&str>,
    ) -> ClaudeInboundFrame {
        ClaudeInboundFrame::StreamEvent(ClaudeStreamEvent {
            raw: Value::Null,
            event,
            parent_tool_use_id: None,
            uuid: frame_uuid.to_string(),
            session_id: "session-test".to_string(),
            user_message_uuid: turn_id.map(ToOwned::to_owned),
        })
    }

    fn partial_text_and_reasoning_frames(
        message_id: &str,
        turn_id: &str,
        text: &str,
        reasoning: &str,
    ) -> Vec<ClaudeInboundFrame> {
        vec![
            stream_tool_frame_for_turn(
                serde_json::json!({
                    "type": "message_start",
                    "message": {"id": message_id, "role": "assistant", "content": []},
                }),
                turn_id,
            ),
            stream_tool_frame_for_turn(
                serde_json::json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {"type": "text", "text": ""},
                }),
                turn_id,
            ),
            stream_tool_frame_for_turn(
                serde_json::json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "text_delta", "text": text},
                }),
                turn_id,
            ),
            stream_tool_frame_for_turn(
                serde_json::json!({
                    "type": "content_block_start",
                    "index": 1,
                    "content_block": {"type": "thinking", "thinking": ""},
                }),
                turn_id,
            ),
            stream_tool_frame_for_turn(
                serde_json::json!({
                    "type": "content_block_delta",
                    "index": 1,
                    "delta": {"type": "thinking_delta", "thinking": reasoning},
                }),
                turn_id,
            ),
        ]
    }

    fn result_only_success_for_turn(turn_id: &str, text: &str) -> ClaudeResultMessage {
        let mut result = success_result();
        result.user_message_uuid = Some(turn_id.to_string());
        result.user_message_uuids = vec![turn_id.to_string()];
        result.result = Some(text.to_string());
        result.usage = Some(BTreeMap::from([(
            "output_tokens".to_string(),
            Value::from(0),
        )]));
        result
    }

    fn assistant_texts(events: &[AgentStreamEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                AgentStreamEvent::Timeline { item, .. } => match &**item {
                    AgentTimelineItem::AssistantMessage { text, .. } => Some(text.clone()),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    fn text_delta(index: usize, text: &str) -> Value {
        json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":text}})
    }

    #[test]
    fn trailing_angle_bracket_precedes_tool_start() {
        let mut translator = ClaudeEventTranslator::new();
        translator.translate_frame(&system_init_frame("init"));
        let mut events = Vec::new();
        for event in [
            json!({"type":"message_start","message":{"id":"m","role":"assistant","content":[]}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            text_delta(0, "a <"),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,
                "content_block":{"type":"tool_use","id":"call","name":"Bash","input":{}}}),
        ] {
            events.extend(translator.translate_frame(&untagged_stream_tool_frame(event)));
        }
        let start = events
            .iter()
            .position(|event| tool_events(std::slice::from_ref(event)) == [ToolCallStatus::Running])
            .unwrap();
        assert_eq!(assistant_texts(&events[..start]).concat(), "a <");
    }

    #[test]
    fn message_stop_discards_unclosed_notification() {
        let mut assembler = TimelineAssembler::default();
        let text = "前文<task-notification>本体";
        let mut events = Vec::new();
        for event in [
            json!({"type":"message_start","message":{"id":"m"}}),
            text_delta(0, text),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_stop"}),
        ] {
            events.extend(assembler.consume_stream_event(&event));
        }
        assert_eq!(assistant_texts(&events).concat(), "前文");
        assert!(
            assembler
                .consume_snapshot("m", &[json!({"type":"text","text":text})])
                .is_empty()
        );
    }

    #[test]
    fn late_snapshot_of_discarded_notification_does_not_overwrite_earlier_block() {
        let mut assembler = TimelineAssembler::default();
        let mut events = Vec::new();
        for event in [
            json!({"type":"message_start","message":{"id":"m"}}),
            text_delta(0, "前文"),
            json!({"type":"content_block_stop","index":0}),
            text_delta(1, "<task-notification>本体"),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_stop"}),
        ] {
            events.extend(assembler.consume_stream_event(&event));
        }
        assert_eq!(assistant_texts(&events).concat(), "前文");
        assert!(
            assembler
                .consume_snapshot(
                    "m",
                    &[json!({"type":"text","text":"<task-notification>本体"})]
                )
                .is_empty()
        );
        assert!(
            assembler
                .consume_snapshot("m", &[json!({"type":"text","text":"前文"})])
                .is_empty()
        );
    }

    #[test]
    fn snapshot_completing_discarded_envelope_keeps_trailing_text() {
        let mut assembler = TimelineAssembler::default();
        let mut events = Vec::new();
        for event in [
            json!({"type":"message_start","message":{"id":"m"}}),
            text_delta(0, "前文<task-notification>本体"),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_stop"}),
        ] {
            events.extend(assembler.consume_stream_event(&event));
        }
        assert_eq!(assistant_texts(&events).concat(), "前文");
        // extract_notifications strips the closed envelope before the snapshot is applied.
        let snapshot = assembler.consume_snapshot("m", &[json!({"type":"text","text":"前文後文"})]);
        assert_eq!(assistant_texts(&snapshot).concat(), "後文");
    }

    #[test]
    fn late_snapshot_split_blocks_suppress_unclosed_discarded_envelope() {
        let mut assembler = TimelineAssembler::default();
        let mut events = Vec::new();
        for event in [
            json!({"type":"message_start","message":{"id":"m"}}),
            text_delta(0, "<task-notification>本体"),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_stop"}),
        ] {
            events.extend(assembler.consume_stream_event(&event));
        }
        assert!(assistant_texts(&events).is_empty());
        assert!(
            assembler
                .consume_snapshot(
                    "m",
                    &[
                        json!({"type":"text","text":"<task-notification>"}),
                        json!({"type":"text","text":"本体"}),
                    ]
                )
                .is_empty()
        );
    }

    #[test]
    fn late_snapshot_closing_discarded_envelope_in_later_block_keeps_trailing_text() {
        let mut assembler = TimelineAssembler::default();
        let mut events = Vec::new();
        for event in [
            json!({"type":"message_start","message":{"id":"m"}}),
            text_delta(0, "Before<task-notification>本体"),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_stop"}),
        ] {
            events.extend(assembler.consume_stream_event(&event));
        }
        assert_eq!(assistant_texts(&events).concat(), "Before");
        // extract_notifications strips the closed envelope before the snapshot is applied.
        let snapshot = assembler.consume_snapshot(
            "m",
            &[
                json!({"type":"text","text":"Before"}),
                json!({"type":"text","text":"After"}),
            ],
        );
        assert_eq!(assistant_texts(&snapshot).concat(), "After");
    }

    #[test]
    fn late_block_snapshot_after_discarded_envelope_does_not_repeat_emitted_text() {
        let mut assembler = TimelineAssembler::default();
        let mut events = Vec::new();
        for event in [
            json!({"type":"message_start","message":{"id":"m"}}),
            text_delta(0, "前文"),
        ] {
            events.extend(assembler.consume_stream_event(&event));
        }
        // The SDK sends one snapshot per completed block, carrying only that block.
        assert!(
            assembler
                .consume_snapshot("m", &[json!({"type":"text","text":"前文"})])
                .is_empty()
        );
        for event in [
            json!({"type":"content_block_stop","index":0}),
            text_delta(1, "補足<task-notification>本体"),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_stop"}),
        ] {
            events.extend(assembler.consume_stream_event(&event));
        }
        // extract_notifications strips the closed envelope from the late snapshot.
        let snapshot = assembler.consume_snapshot("m", &[json!({"type":"text","text":"補足後文"})]);
        let mut texts = assistant_texts(&events);
        texts.extend(assistant_texts(&snapshot));
        assert_eq!(texts.concat(), "前文補足後文");
    }

    #[test]
    fn resplit_full_snapshot_after_discarded_envelope_emits_only_new_tail() {
        let mut assembler = TimelineAssembler::default();
        let mut events = Vec::new();
        for event in [
            json!({"type":"message_start","message":{"id":"m"}}),
            text_delta(0, "AB"),
            json!({"type":"content_block_stop","index":0}),
            text_delta(1, "CD<task-notification>本体"),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_stop"}),
        ] {
            events.extend(assembler.consume_stream_event(&event));
        }
        // extract_notifications strips the closed envelope, re-splitting the blocks.
        let snapshot = assembler.consume_snapshot(
            "m",
            &[
                json!({"type":"text","text":"A"}),
                json!({"type":"text","text":"BCDEF"}),
            ],
        );
        let mut texts = assistant_texts(&events);
        texts.extend(assistant_texts(&snapshot));
        assert_eq!(texts.concat(), "ABCDEF");
    }

    #[test]
    fn late_block_snapshot_maps_to_block_by_receive_order() {
        let mut assembler = TimelineAssembler::default();
        let mut events = Vec::new();
        for event in [
            json!({"type":"message_start","message":{"id":"m"}}),
            text_delta(0, "AB"),
            json!({"type":"content_block_stop","index":0}),
            text_delta(1, "A<task-notification>本体"),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_stop"}),
        ] {
            events.extend(assembler.consume_stream_event(&event));
        }
        let first = assembler.consume_snapshot("m", &[json!({"type":"text","text":"AB"})]);
        assert!(assistant_texts(&first).is_empty());
        let second = assembler.consume_snapshot("m", &[json!({"type":"text","text":"ABA!"})]);
        assert_eq!(assistant_texts(&second).concat(), "BA!");
        events.extend(first);
        events.extend(second);
        assert_eq!(assistant_texts(&events).concat(), "ABABA!");
    }

    #[test]
    fn late_partial_multi_block_snapshot_does_not_repeat_emitted_blocks() {
        let mut assembler = TimelineAssembler::default();
        let mut events = Vec::new();
        for event in [
            json!({"type":"message_start","message":{"id":"m"}}),
            text_delta(0, "AB"),
            json!({"type":"content_block_stop","index":0}),
            text_delta(1, "CD"),
            json!({"type":"content_block_stop","index":1}),
            text_delta(2, "EF<task-notification>本体"),
            json!({"type":"content_block_stop","index":2}),
            json!({"type":"message_stop"}),
        ] {
            events.extend(assembler.consume_stream_event(&event));
        }
        let snapshot = assembler.consume_snapshot(
            "m",
            &[
                json!({"type":"text","text":"AB"}),
                json!({"type":"text","text":"CD"}),
            ],
        );
        assert!(assistant_texts(&snapshot).is_empty());
    }

    #[test]
    fn message_stop_flushes_opening_tag_candidate() {
        let mut assembler = TimelineAssembler::default();
        let mut events = assembler.consume_stream_event(&text_delta(0, "abc <task-no"));
        events.extend(assembler.consume_stream_event(&json!({"type":"message_stop"})));
        assert_eq!(assistant_texts(&events).concat(), "abc <task-no");
    }

    #[test]
    fn notification_spans_text_blocks() {
        let mut assembler = TimelineAssembler::default();
        let mut events = Vec::new();
        for event in [
            json!({"type":"message_start","message":{"id":"m"}}),
            text_delta(0, "前文<task-notification><task-id>x</task-id>"),
            json!({"type":"content_block_stop","index":0}),
            text_delta(1, "<status>completed</status></task-notification>後文"),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_stop"}),
        ] {
            events.extend(assembler.consume_stream_event(&event));
        }
        assert_eq!(assistant_texts(&events).concat(), "前文後文");
        assert!(
            assembler
                .consume_snapshot(
                    "m",
                    &[
                        json!({"type":"text","text":"前文"}),
                        json!({"type":"text","text":"後文"}),
                    ]
                )
                .is_empty()
        );
    }

    #[test]
    fn opening_tag_candidate_spans_text_blocks() {
        for (tail, expected) in [
            ("fication>hidden</task-notification>b", "ab"),
            ("ce>b", "a<task-notice>b"),
        ] {
            let mut assembler = TimelineAssembler::default();
            let mut events = assembler.consume_stream_event(&text_delta(0, "a<task-noti"));
            events.extend(
                assembler.consume_stream_event(&json!({"type":"content_block_stop","index":0})),
            );
            assert_eq!(assistant_texts(&events).concat(), "a");
            events.extend(assembler.consume_stream_event(&text_delta(1, tail)));
            assert_eq!(assistant_texts(&events).concat(), expected);
        }
    }

    #[test]
    fn interrupted_turn_flushes_only_unconfirmed_opening_tag() {
        for (text, expected) in [("a <", "a <"), ("a <task-notification>本体", "a ")] {
            let mut assembler = TimelineAssembler::default();
            let mut events = assembler.consume_stream_event(&text_delta(0, text));
            events.extend(assembler.finish_turn());
            assert_eq!(assistant_texts(&events).concat(), expected);
        }
    }

    fn reasoning_texts(events: &[AgentStreamEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                AgentStreamEvent::Timeline { item, .. } => match &**item {
                    AgentTimelineItem::Reasoning { text } => Some(text.clone()),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    fn tool_events(events: &[AgentStreamEvent]) -> Vec<ToolCallStatus> {
        events
            .iter()
            .filter_map(|event| match event {
                AgentStreamEvent::Timeline { item, .. } => match &**item {
                    AgentTimelineItem::ToolCall { status, .. } => Some(*status),
                    _ => None,
                },
                _ => None,
            })
            .collect()
    }

    fn tool_event_has_turn(
        events: &[AgentStreamEvent],
        id: &str,
        status: ToolCallStatus,
        turn_id: &str,
    ) -> bool {
        events.iter().any(|event| match event {
            AgentStreamEvent::Timeline {
                item,
                turn_id: event_turn_id,
                ..
            } => {
                event_turn_id.as_deref() == Some(turn_id)
                    && matches!(
                        &**item,
                        AgentTimelineItem::ToolCall {
                            call_id,
                            status: actual_status,
                            ..
                        } if call_id.as_str() == id && *actual_status == status
                    )
            }
            _ => false,
        })
    }

    #[test]
    fn untagged_stream_tool_inherits_first_tagged_turn_and_fails_with_it() {
        let mut translator = ClaudeEventTranslator::new();
        let boundary = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg-inherited", "role": "assistant", "content": []},
            }),
            "turn-inherited",
        );
        let _ = translator.translate_frame(&boundary);
        let id = "toolu-inherited-failure";
        let started = translator.translate_frame(&untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_start",
            "index": 1,
            "content_block": {
                "type": "tool_use",
                "id": id,
                "name": "Bash",
                "input": {},
            },
        })));
        assert_eq!(tool_events(&started), vec![ToolCallStatus::Running]);
        assert_eq!(
            translator
                .tools
                .get(id)
                .expect("inherited streaming tool")
                .turn_id
                .as_deref(),
            Some("turn-inherited")
        );

        let updated = translator.translate_frame(&untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_delta",
            "index": 1,
            "delta": {
                "type": "input_json_delta",
                "partial_json": "{\"command\":\"echo hi\"}",
            },
        })));
        assert_eq!(tool_events(&updated), vec![ToolCallStatus::Running]);
        assert!(tool_event_has_turn(
            &updated,
            id,
            ToolCallStatus::Running,
            "turn-inherited"
        ));

        translator.turn_open = true;
        let mut failure = error_result();
        failure.user_message_uuid = Some("turn-inherited".to_string());
        failure.user_message_uuids = vec!["turn-inherited".to_string()];
        let failed = translator.translate_result(&failure);
        assert!(
            failed.iter().any(|event| matches!(
                event,
                AgentStreamEvent::Timeline { item, .. }
                    if matches!(
                        &**item,
                        AgentTimelineItem::ToolCall {
                            call_id,
                            status: ToolCallStatus::Canceled,
                            ..
                        } if call_id.as_str() == id
                    )
            )),
            "the inherited tool must be canceled by its own tagged failure: {failed:?}"
        );
        assert!(
            failed
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the tagged failure must still be emitted: {failed:?}"
        );
        assert!(!translator.tools.contains_key(id));
        assert!(translator.settled_tool_ids.contains(id));
    }

    #[test]
    fn untagged_stream_tool_is_settled_by_its_own_tagged_success_result() {
        let mut translator = ClaudeEventTranslator::new();
        let boundary = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg-inherited-success", "role": "assistant", "content": []},
            }),
            "turn-inherited-success",
        );
        let _ = translator.translate_frame(&boundary);
        let id = "toolu-inherited-success";
        let started = translator.translate_frame(&untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_start",
            "index": 1,
            "content_block": {
                "type": "tool_use",
                "id": id,
                "name": "Bash",
                "input": {},
            },
        })));
        assert_eq!(tool_events(&started), vec![ToolCallStatus::Running]);

        let mut success = success_result();
        success.user_message_uuid = Some("turn-inherited-success".to_string());
        success.user_message_uuids = vec!["turn-inherited-success".to_string()];
        let completed = translator.translate_result(&success);
        assert!(
            completed
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCompleted { .. })),
            "the tagged result must still complete its turn: {completed:?}"
        );
        assert!(
            tool_events(&completed).is_empty(),
            "successful result cleanup must not inject reordered tool events: {completed:?}"
        );
        assert!(!translator.tools.contains_key(id));
        assert!(translator.settled_tool_ids.contains(id));
    }

    #[test]
    fn untagged_assistant_tool_inherits_tagged_stream_turn() {
        let mut translator = ClaudeEventTranslator::new();
        let boundary = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg-assistant-inherited", "role": "assistant", "content": []},
            }),
            "turn-assistant-inherited",
        );
        let _ = translator.translate_frame(&boundary);
        let id = "toolu-assistant-inherited";
        let started = translator
            .translate_frame(&assistant_tool_frame_for_optional_turn(id, "payload", None));
        assert_eq!(tool_events(&started), vec![ToolCallStatus::Running]);
        assert_eq!(
            translator
                .tools
                .get(id)
                .expect("inherited assistant tool")
                .turn_id
                .as_deref(),
            Some("turn-assistant-inherited")
        );
    }

    #[test]
    fn unrelated_untagged_result_does_not_tombstone_inherited_tool() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-current".to_string()]);
        let boundary = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg-unrelated", "role": "assistant", "content": []},
            }),
            "turn-current",
        );
        let _ = translator.translate_frame(&boundary);
        let id = "toolu-unrelated-result";
        let started = translator.translate_frame(&untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_start",
            "index": 2,
            "content_block": {
                "type": "tool_use",
                "id": id,
                "name": "Bash",
                "input": {},
            },
        })));
        assert_eq!(tool_events(&started), vec![ToolCallStatus::Running]);

        let mut unrelated = success_result();
        unrelated.user_message_uuid = None;
        unrelated.user_message_uuids = Vec::new();
        let _ = translator.translate_result(&unrelated);
        assert!(
            translator.tools.contains_key(id),
            "an unrelated untagged result must not tombstone the inherited tool"
        );
        assert!(!translator.settled_tool_ids.contains(id));
        assert_eq!(
            translator.active_turn_id.as_deref(),
            Some("turn-current"),
            "an unrelated untagged result must not consume the active owner"
        );

        let updated = translator.translate_frame(&untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_delta",
            "index": 2,
            "delta": {
                "type": "input_json_delta",
                "partial_json": "{\"command\":\"echo still-alive\"}",
            },
        })));
        assert_eq!(tool_events(&updated), vec![ToolCallStatus::Running]);
        assert!(tool_event_has_turn(
            &updated,
            id,
            ToolCallStatus::Running,
            "turn-current"
        ));
        let mut own = success_result();
        own.user_message_uuid = Some("turn-current".to_string());
        own.user_message_uuids = vec!["turn-current".to_string()];
        let completed = translator.translate_result(&own);
        assert!(
            completed.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnCompleted {
                    turn_id: Some(turn_id),
                    ..
                } if turn_id.as_str() == "turn-current"
            )),
            "the later exact result must still complete the inherited tool's turn: {completed:?}"
        );
        assert!(!translator.tools.contains_key(id));
        assert!(translator.settled_tool_ids.contains(id));
        assert_eq!(
            translator.active_turn_id.as_deref(),
            None,
            "the exact own-turn result must consume the active owner"
        );
    }

    #[test]
    fn stale_tagged_result_does_not_clear_newer_inherited_tool_owner() {
        let mut translator = ClaudeEventTranslator::new();
        let old_id = "toolu-stale-inherited-old";
        let new_id = "toolu-stale-inherited-new";
        let old_started =
            translator.translate_frame(&assistant_tool_frame_for_turn(old_id, "old", "turn-old"));
        assert_eq!(tool_events(&old_started), vec![ToolCallStatus::Running]);
        let boundary = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg-stale-new", "role": "assistant", "content": []},
            }),
            "turn-new",
        );
        let _ = translator.translate_frame(&boundary);
        let new_started =
            translator.translate_frame(&untagged_stream_tool_frame(serde_json::json!({
                "type": "content_block_start",
                "index": 4,
                "content_block": {
                    "type": "tool_use",
                    "id": new_id,
                    "name": "Bash",
                    "input": {},
                },
            })));
        assert_eq!(tool_events(&new_started), vec![ToolCallStatus::Running]);

        let mut stale = success_result();
        stale.user_message_uuid = Some("turn-old".to_string());
        stale.user_message_uuids = vec!["turn-old".to_string()];
        let _ = translator.translate_result(&stale);
        assert!(!translator.tools.contains_key(old_id));
        assert!(translator.settled_tool_ids.contains(old_id));
        assert!(translator.tools.contains_key(new_id));
        assert!(!translator.settled_tool_ids.contains(new_id));

        let updated = translator.translate_frame(&untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_delta",
            "index": 4,
            "delta": {
                "type": "input_json_delta",
                "partial_json": "{\"command\":\"echo new\"}",
            },
        })));
        assert_eq!(tool_events(&updated), vec![ToolCallStatus::Running]);
        assert!(tool_event_has_turn(
            &updated,
            new_id,
            ToolCallStatus::Running,
            "turn-new"
        ));
        let finished = translator.translate_frame(&tool_result_frame(new_id, false));
        assert_eq!(tool_events(&finished), vec![ToolCallStatus::Completed]);
    }

    /// A client folds a call's updates by call id and turn (upstream `agentToolCallIdentity`),
    /// so its completion and its cancellation carry the turn the call started in.
    #[test]
    fn a_tool_calls_settling_updates_carry_the_turn_it_started_in() {
        let mut translator = ClaudeEventTranslator::new();
        let done = "toolu-settles-in-turn";
        let started =
            translator.translate_frame(&assistant_tool_frame_for_turn(done, "a", "turn-tools"));
        assert!(tool_event_has_turn(
            &started,
            done,
            ToolCallStatus::Running,
            "turn-tools"
        ));
        let finished = translator.translate_frame(&tool_result_frame(done, false));
        assert!(
            tool_event_has_turn(&finished, done, ToolCallStatus::Completed, "turn-tools"),
            "{finished:?}"
        );

        let open = "toolu-canceled-in-turn";
        let _ = translator.translate_frame(&assistant_tool_frame_for_turn(open, "b", "turn-tools"));
        let canceled = translator.fail_open_tools(INTERRUPTED_TURN_REASON, None);
        assert!(
            tool_event_has_turn(&canceled, open, ToolCallStatus::Canceled, "turn-tools"),
            "{canceled:?}"
        );
    }

    #[test]
    fn replayed_assistant_snapshot_does_not_reclaim_newer_turn_ownership() {
        let mut translator = ClaudeEventTranslator::new();
        let assistant_old = assistant_text_frame_for_turn(
            "assistant-replayed-old",
            "msg-replayed-old",
            "old output",
            "turn-old",
        );
        let _ = translator.translate_frame(&assistant_old);
        assert_eq!(translator.active_turn_id.as_deref(), Some("turn-old"));

        let boundary = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg-replayed-new", "role": "assistant", "content": []},
            }),
            "turn-new",
        );
        let _ = translator.translate_frame(&boundary);
        assert_eq!(translator.active_turn_id.as_deref(), Some("turn-new"));

        let _ = translator.translate_frame(&assistant_old);
        assert_eq!(
            translator.active_turn_id.as_deref(),
            Some("turn-new"),
            "the replayed snapshot must not restore the older ownership boundary"
        );

        let id = "toolu-replayed-owner";
        let started = translator.translate_frame(&untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_start",
            "index": 7,
            "content_block": {
                "type": "tool_use",
                "id": id,
                "name": "Bash",
                "input": {},
            },
        })));
        assert_eq!(tool_events(&started), vec![ToolCallStatus::Running]);
        assert_eq!(
            translator
                .tools
                .get(id)
                .expect("newer inherited tool")
                .turn_id
                .as_deref(),
            Some("turn-new")
        );

        let mut stale = success_result();
        stale.user_message_uuid = Some("turn-old".to_string());
        stale.user_message_uuids = vec!["turn-old".to_string()];
        let _ = translator.translate_result(&stale);
        assert!(translator.tools.contains_key(id));
        assert!(!translator.settled_tool_ids.contains(id));

        let finished = translator.translate_frame(&tool_result_frame(id, false));
        assert_eq!(tool_events(&finished), vec![ToolCallStatus::Completed]);
    }

    #[test]
    fn assistant_snapshot_for_consumed_turn_does_not_reclaim_newer_turn_ownership() {
        let mut translator = ClaudeEventTranslator::new();
        let mut consumed = success_result();
        consumed.user_message_uuid = Some("turn-consumed".to_string());
        consumed.user_message_uuids = vec!["turn-consumed".to_string()];
        let _ = translator.translate_result(&consumed);

        let boundary = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg-after-consumed", "role": "assistant", "content": []},
            }),
            "turn-new-after-consumed",
        );
        let _ = translator.translate_frame(&boundary);
        let _ = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-late-consumed",
            "msg-late-consumed",
            "late old output",
            "turn-consumed",
        ));
        assert_eq!(
            translator.active_turn_id.as_deref(),
            Some("turn-new-after-consumed"),
            "an already-consumed turn must not become the active ownership boundary again"
        );

        let id = "toolu-after-consumed-snapshot";
        let started = translator.translate_frame(&untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_start",
            "index": 8,
            "content_block": {
                "type": "tool_use",
                "id": id,
                "name": "Bash",
                "input": {},
            },
        })));
        assert_eq!(tool_events(&started), vec![ToolCallStatus::Running]);
        assert_eq!(
            translator
                .tools
                .get(id)
                .expect("newer inherited tool")
                .turn_id
                .as_deref(),
            Some("turn-new-after-consumed")
        );
    }

    #[test]
    fn unrelated_result_preserves_successor_init_lifecycle_and_tool_ownership() {
        let mut translator = ClaudeEventTranslator::new();
        translator.turn_open = true;
        translator.note_interrupt_started("req-int-test".to_string());
        let mut first = error_result();
        first.user_message_uuid = Some("turn-first".to_string());
        first.user_message_uuids = vec!["turn-first".to_string()];
        let _ = translator.translate_result(&first);

        let preinit = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "queued"},
            }),
            "turn-second",
        );
        let started = translator.translate_frame(&preinit);
        assert!(
            started.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnStarted {
                    turn_id: Some(turn_id),
                    ..
                } if turn_id.as_str() == "turn-second"
            )),
            "the tagged pre-init frame must open the successor: {started:?}"
        );
        assert_eq!(
            started
                .iter()
                .filter(|event| matches!(
                    event,
                    AgentStreamEvent::Timeline { item, .. }
                        if matches!(
                            &**item,
                            AgentTimelineItem::AssistantMessage { text, .. } if text.as_str() == "queued"
                        )
                ))
                .count(),
            1,
            "the successor's partial output must be preserved exactly once: {started:?}"
        );
        assert_eq!(
            translator.tagged_turn_awaiting_init.as_deref(),
            Some("turn-second")
        );

        let mut unrelated = success_result();
        unrelated.user_message_uuid = Some("turn-unrelated".to_string());
        unrelated.user_message_uuids = vec!["turn-unrelated".to_string()];
        let unrelated_events = translator.translate_result(&unrelated);
        assert!(
            unrelated_events.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnCompleted {
                    turn_id: Some(turn_id),
                    ..
                } if turn_id.as_str() == "turn-unrelated"
            )),
            "the unrelated result must still complete its own turn: {unrelated_events:?}"
        );
        assert!(translator.turn_open);
        assert_eq!(translator.active_turn_id.as_deref(), Some("turn-second"));
        assert_eq!(
            translator.tagged_turn_awaiting_init.as_deref(),
            Some("turn-second"),
            "the unrelated result must not consume the successor's delayed-init lifecycle"
        );
        assert!(
            translator.emitted_assistant_text,
            "the unrelated result must not reset the successor's partial-output lifecycle"
        );

        let init_events = translator.translate_frame(&system_init_frame("system-init-successor"));
        assert!(
            !init_events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. })),
            "the delayed init must still be consumed by the successor: {init_events:?}"
        );
        assert_eq!(translator.active_turn_id.as_deref(), Some("turn-second"));

        let id = "toolu-successor-after-unrelated-result";
        let tool_started =
            translator.translate_frame(&untagged_stream_tool_frame(serde_json::json!({
                "type": "content_block_start",
                "index": 9,
                "content_block": {
                    "type": "tool_use",
                    "id": id,
                    "name": "Bash",
                    "input": {},
                },
            })));
        assert_eq!(tool_events(&tool_started), vec![ToolCallStatus::Running]);
        assert_eq!(
            translator
                .tools
                .get(id)
                .expect("successor-owned tool")
                .turn_id
                .as_deref(),
            Some("turn-second")
        );

        let mut second = success_result();
        second.user_message_uuid = Some("turn-second".to_string());
        second.user_message_uuids = vec!["turn-second".to_string()];
        let completed = translator.translate_result(&second);
        assert!(
            completed.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnCompleted {
                    turn_id: Some(turn_id),
                    ..
                } if turn_id.as_str() == "turn-second"
            )),
            "the successor result must still complete its own turn: {completed:?}"
        );
        assert!(!translator.tools.contains_key(id));
        assert!(translator.settled_tool_ids.contains(id));

        let new_init =
            translator.translate_frame(&system_init_frame("system-init-after-successor"));
        assert!(
            new_init
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { turn_id: None, .. })),
            "once the successor result closes it, a later init must remain a new boundary: {new_init:?}"
        );
    }

    #[test]
    fn genuinely_untagged_tool_frames_remain_anonymous_for_untagged_results() {
        let mut translator = ClaudeEventTranslator::new();
        let id = "toolu-genuinely-untagged";
        let started = translator.translate_frame(&untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_start",
            "index": 5,
            "content_block": {
                "type": "tool_use",
                "id": id,
                "name": "Bash",
                "input": {},
            },
        })));
        assert_eq!(tool_events(&started), vec![ToolCallStatus::Running]);
        assert_eq!(
            translator
                .tools
                .get(id)
                .expect("anonymous streaming tool")
                .turn_id
                .as_deref(),
            None
        );

        let mut untagged_result = success_result();
        untagged_result.user_message_uuid = None;
        untagged_result.user_message_uuids = Vec::new();
        let _ = translator.translate_result(&untagged_result);
        assert!(!translator.tools.contains_key(id));
        assert!(translator.settled_tool_ids.contains(id));
        assert!(
            translator
                .translate_frame(&tool_result_frame(id, false))
                .is_empty(),
            "the anonymous tool must remain tombstoned after the untagged result"
        );
    }

    #[test]
    fn consumed_turn_ownership_does_not_attach_to_later_untagged_frames() {
        let mut translator = ClaudeEventTranslator::new();
        let boundary = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg-completed-owner", "role": "assistant", "content": []},
            }),
            "turn-completed-owner",
        );
        let _ = translator.translate_frame(&boundary);
        let mut completed = success_result();
        completed.user_message_uuid = Some("turn-completed-owner".to_string());
        completed.user_message_uuids = vec!["turn-completed-owner".to_string()];
        let _ = translator.translate_result(&completed);
        assert_eq!(
            translator.active_turn_id.as_deref(),
            None,
            "the exact result must clear the consumed active owner"
        );
        assert!(
            translator.assembler.messages.is_empty(),
            "the exact result must clear the consumed generation's output lifecycle"
        );

        let id = "toolu-after-completed-owner";
        let started = translator.translate_frame(&untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_start",
            "index": 6,
            "content_block": {
                "type": "tool_use",
                "id": id,
                "name": "Bash",
                "input": {},
            },
        })));
        assert_eq!(tool_events(&started), vec![ToolCallStatus::Running]);
        assert_eq!(
            translator
                .tools
                .get(id)
                .expect("post-completion anonymous tool")
                .turn_id
                .as_deref(),
            None,
            "an untagged frame after the prior turn was consumed must not inherit its owner"
        );
    }

    #[test]
    fn retired_exact_trailing_result_clears_consumed_active_owner() {
        let mut translator = ClaudeEventTranslator::new();
        let boundary = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg-retired-active-owner", "role": "assistant", "content": []},
            }),
            "turn-retired-active-owner",
        );
        let _ = translator.translate_frame(&boundary);
        translator.note_interrupt_started("req-int-retired-active-owner".to_string());
        let canceled = translator.note_interrupted(
            "req-int-retired-active-owner",
            Some("turn-retired-active-owner".to_string()),
        );
        assert!(
            canceled
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. }))
        );

        let mut trailing = error_result();
        trailing.user_message_uuid = Some("turn-retired-active-owner".to_string());
        trailing.user_message_uuids = vec!["turn-retired-active-owner".to_string()];
        let trailing_events = translator.translate_result(&trailing);
        assert!(
            trailing_events.is_empty(),
            "the exact trailing interrupted result must remain suppressed: {trailing_events:?}"
        );
        assert_eq!(
            translator.active_turn_id.as_deref(),
            None,
            "the suppressed exact result must still clear the consumed active owner"
        );
        assert!(
            translator.assembler.messages.is_empty(),
            "the suppressed exact result must still clear the consumed generation's output lifecycle"
        );
        assert!(
            translator.interruption_records.is_empty(),
            "the exact trailing interrupted result must still drain its interruption record"
        );
    }

    #[test]
    fn settled_tool_success_and_failure_release_payload_state_and_ignore_late_duplicates() {
        let mut translator = ClaudeEventTranslator::new();
        let payload = "x".repeat(4 * 1024);
        let success_id = "toolu-stream-success";
        let failure_id = "toolu-snapshot-failure";
        let complete_input = serde_json::json!({
            "content": payload.clone(),
        })
        .to_string();

        let started = translator.translate_frame(&stream_tool_frame(serde_json::json!({
            "type": "content_block_start",
            "index": 3,
            "content_block": {
                "type": "tool_use",
                "id": success_id,
                "name": "Write",
                "input": {},
            },
        })));
        assert_eq!(tool_events(&started), vec![ToolCallStatus::Running]);
        let split = "{\"content\":".len();
        let first_delta = translator.translate_frame(&stream_tool_frame(serde_json::json!({
            "type": "content_block_delta",
            "index": 3,
            "delta": {
                "type": "input_json_delta",
                "partial_json": &complete_input[..split],
            },
        })));
        assert!(tool_events(&first_delta).is_empty());
        let second_delta = translator.translate_frame(&stream_tool_frame(serde_json::json!({
            "type": "content_block_delta",
            "index": 3,
            "delta": {
                "type": "input_json_delta",
                "partial_json": &complete_input[split..],
            },
        })));
        assert_eq!(tool_events(&second_delta), vec![ToolCallStatus::Running]);
        assert_eq!(
            translator
                .tools
                .get(success_id)
                .expect("streaming tool before settlement")
                .partial_json,
            complete_input
        );

        let snapshot_started =
            translator.translate_frame(&assistant_tool_frame(failure_id, &payload));
        assert_eq!(
            tool_events(&snapshot_started),
            vec![ToolCallStatus::Running]
        );
        assert!(
            translator
                .tools
                .get(failure_id)
                .expect("snapshot tool before settlement")
                .input
                .get("content")
                .and_then(Value::as_str)
                .is_some_and(|content| content.len() == payload.len())
        );

        let success_finished = translator.translate_frame(&tool_result_frame(success_id, false));
        assert_eq!(
            tool_events(&success_finished),
            vec![ToolCallStatus::Completed]
        );
        let failure_finished = translator.translate_frame(&tool_result_frame(failure_id, true));
        assert_eq!(tool_events(&failure_finished), vec![ToolCallStatus::Failed]);

        for id in [success_id, failure_id] {
            assert!(
                !translator.tools.contains_key(id),
                "settled tool payload state must be removed for {id}"
            );
            assert!(
                translator.settled_tool_ids.contains(id),
                "settled tool id must remain available for duplicate suppression: {id}"
            );
        }
        assert!(
            translator.stream_tool_indexes.is_empty(),
            "settlement must release stream-index state for incomplete streams"
        );

        let duplicate_frames = [
            stream_tool_frame(serde_json::json!({
                "type": "content_block_start",
                "index": 3,
                "content_block": {
                    "type": "tool_use",
                    "id": success_id,
                    "name": "Write",
                    "input": {"content": payload.clone()},
                },
            })),
            assistant_tool_frame(failure_id, &payload),
            tool_result_frame(success_id, false),
            tool_result_frame(failure_id, true),
        ];
        for frame in &duplicate_frames {
            let events = translator.translate_frame(frame);
            assert!(
                events.is_empty(),
                "late duplicate frame must not recreate a tool event: {events:?}"
            );
        }
        assert!(
            translator.stream_tool_indexes.is_empty(),
            "late duplicate streaming frames must not recreate tool stream state"
        );
    }

    #[test]
    fn failed_turn_releases_open_tool_payload_and_preserves_failure_order() {
        let mut translator = ClaudeEventTranslator::new();
        let id = "toolu-turn-failure";
        let payload = "x".repeat(4 * 1024);
        let started = translator.translate_frame(&assistant_tool_frame(id, &payload));
        assert_eq!(tool_events(&started), vec![ToolCallStatus::Running]);
        translator.turn_open = true;

        let failed = translator.translate_result(&error_result());
        let tool_position = failed
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AgentStreamEvent::Timeline { item, .. }
                        if matches!(
                            &**item,
                            AgentTimelineItem::ToolCall {
                                status: ToolCallStatus::Canceled,
                                ..
                            }
                        )
                )
            })
            .expect("open tool cancellation");
        let turn_position = failed
            .iter()
            .position(|event| matches!(event, AgentStreamEvent::TurnFailed { .. }))
            .expect("turn failure");
        assert!(
            tool_position < turn_position,
            "tool cancellation must remain before turn failure: {failed:?}"
        );
        assert!(!translator.tools.contains_key(id));
        assert!(translator.settled_tool_ids.contains(id));
        assert!(
            translator
                .translate_frame(&assistant_tool_frame(id, &payload))
                .is_empty(),
            "a late duplicate must not recreate the failed turn's tool"
        );
    }

    #[test]
    fn turn_completion_releases_open_tool_payload_without_extra_tool_events() {
        let mut translator = ClaudeEventTranslator::new();
        let id = "toolu-turn-completion";
        let payload = "x".repeat(4 * 1024);
        let started = translator.translate_frame(&assistant_tool_frame(id, &payload));
        assert_eq!(tool_events(&started), vec![ToolCallStatus::Running]);
        assert!(translator.tools.contains_key(id));

        let completed = translator.translate_result(&success_result());
        assert!(
            completed
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCompleted { .. })),
            "turn completion event ordering must remain unchanged: {completed:?}"
        );
        assert!(
            tool_events(&completed).is_empty(),
            "turn-completion cleanup must not inject reordered tool events: {completed:?}"
        );
        assert!(!translator.tools.contains_key(id));
        assert!(translator.settled_tool_ids.contains(id));
        assert!(
            translator
                .translate_frame(&assistant_tool_frame(id, &payload))
                .is_empty(),
            "a late duplicate must not recreate the turn-completed tool"
        );
    }

    #[test]
    fn stale_result_cleanup_is_scoped_to_named_turns_and_newer_tool_completes() {
        let mut translator = ClaudeEventTranslator::new();
        let old_id = "toolu-stale-old";
        let new_id = "toolu-stale-new";
        let old_started =
            translator.translate_frame(&assistant_tool_frame_for_turn(old_id, "old", "turn-old"));
        assert_eq!(tool_events(&old_started), vec![ToolCallStatus::Running]);
        let new_started = translator.translate_frame(&stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "content_block_start",
                "index": 2,
                "content_block": {
                    "type": "tool_use",
                    "id": new_id,
                    "name": "Write",
                    "input": {},
                },
            }),
            "turn-new",
        ));
        assert_eq!(tool_events(&new_started), vec![ToolCallStatus::Running]);

        let mut stale = success_result();
        stale.user_message_uuid = Some("turn-old".to_string());
        stale.user_message_uuids = vec!["turn-old".to_string()];
        let completed = translator.translate_result(&stale);
        assert!(
            completed
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCompleted { .. })),
            "the stale result must still complete its own turn: {completed:?}"
        );
        assert!(
            tool_events(&completed).is_empty(),
            "result-time cleanup must not inject tool events: {completed:?}"
        );
        assert!(!translator.tools.contains_key(old_id));
        assert!(translator.settled_tool_ids.contains(old_id));
        assert!(translator.tools.contains_key(new_id));
        assert!(!translator.settled_tool_ids.contains(new_id));
        assert_eq!(
            translator.stream_tool_indexes.get(&2).map(String::as_str),
            Some(new_id),
            "the stale result must not clear the newer tool's stream index"
        );

        let new_delta = translator.translate_frame(&stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "content_block_delta",
                "index": 2,
                "delta": {
                    "type": "input_json_delta",
                    "partial_json": "{\"content\":\"new\"}",
                },
            }),
            "turn-new",
        ));
        assert_eq!(
            tool_events(&new_delta),
            vec![ToolCallStatus::Running],
            "the newer streaming tool must keep receiving input after the stale result"
        );
        assert_eq!(
            translator
                .tools
                .get(new_id)
                .and_then(|tool| tool.input.get("content"))
                .and_then(Value::as_str),
            Some("new")
        );

        let new_finished = translator.translate_frame(&tool_result_frame(new_id, false));
        assert_eq!(
            tool_events(&new_finished),
            vec![ToolCallStatus::Completed],
            "the newer turn's tool must complete normally after the stale result"
        );
        assert!(!translator.tools.contains_key(new_id));
        assert!(translator.settled_tool_ids.contains(new_id));
    }

    #[test]
    fn replayed_settled_stream_frames_do_not_append_to_reused_block_index() {
        let mut translator = ClaudeEventTranslator::new();
        let old_id = "toolu-replayed-old";
        let new_id = "toolu-replayed-new";
        let old_start = stream_tool_frame(serde_json::json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": {
                "type": "tool_use",
                "id": old_id,
                "name": "Bash",
                "input": {},
            },
        }));
        let old_delta = stream_tool_frame(serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {
                "type": "input_json_delta",
                "partial_json": "{\"command\":\"old",
            },
        }));
        let old_stop = stream_tool_frame(serde_json::json!({
            "type": "content_block_stop",
            "index": 0,
        }));

        let old_started = translator.translate_frame(&old_start);
        assert_eq!(tool_events(&old_started), vec![ToolCallStatus::Running]);
        assert!(tool_events(&translator.translate_frame(&old_delta)).is_empty());
        assert!(tool_events(&translator.translate_frame(&old_stop)).is_empty());
        let old_finished = translator.translate_frame(&tool_result_frame(old_id, false));
        assert_eq!(tool_events(&old_finished), vec![ToolCallStatus::Completed]);

        let new_start = stream_tool_frame(serde_json::json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": {
                "type": "tool_use",
                "id": new_id,
                "name": "Bash",
                "input": {},
            },
        }));
        let new_started = translator.translate_frame(&new_start);
        assert_eq!(tool_events(&new_started), vec![ToolCallStatus::Running]);
        for replayed in [&old_start, &old_delta] {
            assert!(
                translator.translate_frame(replayed).is_empty(),
                "a replayed settled stream frame must be discarded before index mapping"
            );
        }

        let new_delta = stream_tool_frame(serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {
                "type": "input_json_delta",
                "partial_json": "{\"command\":\"new\"}",
            },
        }));
        let new_updated = translator.translate_frame(&new_delta);
        assert_eq!(tool_events(&new_updated), vec![ToolCallStatus::Running]);
        let new_tool = translator
            .tools
            .get(new_id)
            .expect("newer tool must remain active");
        assert_eq!(new_tool.partial_json, "{\"command\":\"new\"}");
        assert_eq!(
            new_tool.input.get("command").and_then(Value::as_str),
            Some("new"),
            "the replayed settled delta must not append old input to the reused block index"
        );

        let new_finished = translator.translate_frame(&tool_result_frame(new_id, false));
        assert_eq!(tool_events(&new_finished), vec![ToolCallStatus::Completed]);
    }

    #[test]
    fn interruption_releases_open_tool_payload_and_preserves_cancellation_order() {
        let mut translator = ClaudeEventTranslator::new();
        let id = "toolu-interrupted";
        let payload = "x".repeat(4 * 1024);
        let started = translator.translate_frame(&assistant_tool_frame(id, &payload));
        assert_eq!(tool_events(&started), vec![ToolCallStatus::Running]);
        translator.turn_open = true;
        translator.note_interrupt_started("req-int-test".to_string());

        let interrupted =
            translator.note_interrupted("req-int-test", Some("turn-test".to_string()));
        let tool_position = interrupted
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AgentStreamEvent::Timeline { item, .. }
                        if matches!(
                            &**item,
                            AgentTimelineItem::ToolCall {
                                status: ToolCallStatus::Canceled,
                                ..
                            }
                        )
                )
            })
            .expect("open tool cancellation");
        let turn_position = interrupted
            .iter()
            .position(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. }))
            .expect("turn cancellation");
        assert!(
            tool_position < turn_position,
            "tool cancellation must remain before turn cancellation: {interrupted:?}"
        );
        assert!(!translator.tools.contains_key(id));
        assert!(translator.settled_tool_ids.contains(id));
        assert!(
            translator
                .translate_frame(&assistant_tool_frame(id, &payload))
                .is_empty(),
            "a late duplicate must not recreate the interrupted tool"
        );
    }

    #[test]
    fn interrupt_receipt_finalizes_partial_output_before_trailing_result_and_result_only_successor()
    {
        let mut translator = ClaudeEventTranslator::new();
        let _ = translator.open_turn(Some("turn-canceled".to_string()));
        let mut partial_events = Vec::new();
        for frame in partial_text_and_reasoning_frames(
            "msg-canceled",
            "turn-canceled",
            "canceled partial",
            "canceled reasoning",
        ) {
            partial_events.extend(translator.translate_frame(&frame));
        }
        assert_eq!(
            assistant_texts(&partial_events),
            vec!["canceled partial".to_string()]
        );
        assert!(
            reasoning_texts(&partial_events).is_empty(),
            "reasoning must remain buffered until the turn is finalized: {partial_events:?}"
        );
        assert!(translator.emitted_assistant_text);

        translator.note_interrupt_started("req-int-test".to_string());
        let canceled =
            translator.note_interrupted("req-int-test", Some("turn-canceled".to_string()));
        let reasoning_position = canceled
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AgentStreamEvent::Timeline { item, .. }
                        if matches!(
                            &**item,
                            AgentTimelineItem::Reasoning { text }
                                if text.as_str() == "canceled reasoning"
                        )
                )
            })
            .expect("interrupt acknowledgment must flush the canceled turn's buffered reasoning");
        let canceled_position = canceled
            .iter()
            .position(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. }))
            .expect("interrupt acknowledgment must cancel the active turn");
        assert!(
            reasoning_position < canceled_position,
            "the canceled turn's final reasoning flush must precede its cancellation: {canceled:?}"
        );
        assert_eq!(
            reasoning_texts(&canceled),
            vec!["canceled reasoning".to_string()]
        );
        assert!(
            assistant_texts(&canceled).is_empty(),
            "finalization must not replay assistant text that was already emitted: {canceled:?}"
        );
        assert!(!translator.emitted_assistant_text);
        assert!(translator.assembler.messages.is_empty());

        let mut trailing = error_result();
        trailing.user_message_uuid = Some("turn-canceled".to_string());
        trailing.user_message_uuids = vec!["turn-canceled".to_string()];
        let trailing_events = translator.translate_result(&trailing);
        assert!(
            !trailing_events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the trailing interrupted-turn error must remain suppressed: {trailing_events:?}"
        );
        assert!(
            reasoning_texts(&trailing_events).is_empty(),
            "the trailing result must not finish the assembler a second time: {trailing_events:?}"
        );
        assert!(
            assistant_texts(&trailing_events).is_empty(),
            "the trailing result must not replay canceled partial text: {trailing_events:?}"
        );

        let init_events = translator.translate_frame(&system_init_frame("system-init-result-only"));
        assert!(
            init_events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. })),
            "the successor prompt must still open normally: {init_events:?}"
        );
        let successor_events = translator.translate_result(&result_only_success_for_turn(
            "turn-result-only",
            "result-only answer",
        ));
        assert_eq!(
            assistant_texts(&successor_events),
            vec!["result-only answer".to_string()],
            "the canceled turn's text flag must not suppress result-only successor output"
        );
        assert!(
            reasoning_texts(&successor_events).is_empty(),
            "canceled-turn reasoning must not leak into the result-only successor: {successor_events:?}"
        );
        assert!(
            successor_events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCompleted { .. })),
            "the result-only successor must still complete: {successor_events:?}"
        );
    }

    #[test]
    fn retired_canceled_output_rejects_late_frames_but_allows_successor_reuse() {
        let mut translator = ClaudeEventTranslator::new();
        let _ = translator.open_turn(Some("turn-canceled".to_string()));
        let mut partial_events = Vec::new();
        for frame in partial_text_and_reasoning_frames(
            "msg-stream",
            "turn-canceled",
            "canceled partial",
            "canceled reasoning",
        ) {
            partial_events.extend(translator.translate_frame(&frame));
        }
        assert_eq!(
            assistant_texts(&partial_events),
            vec!["canceled partial".to_string()]
        );
        assert!(reasoning_texts(&partial_events).is_empty());

        translator.note_interrupt_started("req-int-retire".to_string());
        let canceled =
            translator.note_interrupted("req-int-retire", Some("turn-canceled".to_string()));
        assert_eq!(
            reasoning_texts(&canceled),
            vec!["canceled reasoning".to_string()],
            "the interrupt receipt must retain the existing exactly-once reasoning flush"
        );
        assert!(!translator.emitted_assistant_text);
        assert!(translator.assembler.messages.is_empty());

        let identical_snapshot_content = serde_json::json!([
            {"type": "text", "text": "canceled partial"},
            {"type": "thinking", "thinking": "canceled reasoning"},
        ]);
        let late_tagged_snapshot = assistant_snapshot_frame_for_optional_turn(
            "assistant-late-tagged-snapshot",
            "msg-stream",
            identical_snapshot_content.clone(),
            Some("turn-canceled"),
        );
        let late_tagged_events = translator.translate_frame(&late_tagged_snapshot);
        assert!(
            late_tagged_events.is_empty(),
            "a tagged late snapshot from the canceled turn must be retired: {late_tagged_events:?}"
        );

        let late_untagged_snapshot = assistant_snapshot_frame_for_optional_turn(
            "assistant-late-untagged-snapshot",
            "msg-stream",
            identical_snapshot_content,
            None,
        );
        let late_untagged_events = translator.translate_frame(&late_untagged_snapshot);
        assert!(
            late_untagged_events.is_empty(),
            "an untagged late snapshot reusing the canceled message must be retired: {late_untagged_events:?}"
        );
        assert!(!translator.emitted_assistant_text);
        assert_eq!(translator.active_turn_id.as_deref(), None);
        assert!(translator.assembler.messages.is_empty());

        let late_tagged_delta = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "late canceled tagged delta"},
            }),
            "turn-canceled",
        );
        assert!(
            translator.translate_frame(&late_tagged_delta).is_empty(),
            "a tagged late stream delta from the canceled turn must be retired"
        );
        let late_untagged_delta = untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "late canceled untagged delta"},
        }));
        assert!(
            translator.translate_frame(&late_untagged_delta).is_empty(),
            "an untagged late stream delta continuing the canceled stream must be retired"
        );
        let late_tool_start = untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_start",
            "index": 3,
            "content_block": {
                "type": "tool_use",
                "id": "toolu-late-canceled",
                "name": "Bash",
                "input": {},
            },
        }));
        assert!(
            translator.translate_frame(&late_tool_start).is_empty(),
            "a late stream frame must be rejected before recreating tool state"
        );
        assert!(!translator.tools.contains_key("toolu-late-canceled"));
        assert!(!translator.stream_tool_indexes.contains_key(&3));
        assert!(!translator.emitted_assistant_text);

        let mut trailing = error_result();
        trailing.user_message_uuid = Some("turn-canceled".to_string());
        trailing.user_message_uuids = vec!["turn-canceled".to_string()];
        let trailing_events = translator.translate_result(&trailing);
        assert!(
            trailing_events.is_empty(),
            "the trailing interrupted-turn error must remain suppressed without replay: {trailing_events:?}"
        );
        assert!(!translator.emitted_assistant_text);
        assert!(translator.assembler.messages.is_empty());

        let result_only_init =
            translator.translate_frame(&system_init_frame("system-init-result-only-retire"));
        assert!(
            result_only_init
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. })),
            "the result-only successor must open a valid turn boundary: {result_only_init:?}"
        );
        let result_only_events = translator.translate_result(&result_only_success_for_turn(
            "turn-result-only-retire",
            "result-only answer",
        ));
        assert_eq!(
            assistant_texts(&result_only_events),
            vec!["result-only answer".to_string()],
            "the retired canceled snapshot must not leave a flag that suppresses result-only output"
        );
        assert!(reasoning_texts(&result_only_events).is_empty());
        assert!(
            result_only_events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCompleted { .. })),
            "the result-only successor must still complete: {result_only_events:?}"
        );

        let normal_init =
            translator.translate_frame(&system_init_frame("system-init-normal-successor-retire"));
        assert!(
            normal_init
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. })),
            "the normal successor must open another valid turn boundary: {normal_init:?}"
        );
        let successor_frames = vec![
            stream_tool_frame_for_turn(
                serde_json::json!({
                    "type": "message_start",
                    "message": {"id": "msg-stream", "role": "assistant", "content": []},
                }),
                "turn-normal-successor",
            ),
            untagged_stream_tool_frame(serde_json::json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "text", "text": ""},
            })),
            untagged_stream_tool_frame(serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "successor partial"},
            })),
            stream_tool_frame_for_turn(
                serde_json::json!({
                    "type": "content_block_start",
                    "index": 1,
                    "content_block": {"type": "thinking", "thinking": ""},
                }),
                "turn-normal-successor",
            ),
            untagged_stream_tool_frame(serde_json::json!({
                "type": "content_block_delta",
                "index": 1,
                "delta": {"type": "thinking_delta", "thinking": "successor reasoning"},
            })),
        ];
        let mut successor_partial_events = Vec::new();
        for frame in &successor_frames {
            successor_partial_events.extend(translator.translate_frame(frame));
        }
        assert_eq!(
            assistant_texts(&successor_partial_events),
            vec!["successor partial".to_string()],
            "a legitimate successor may reuse the fake static assistant message id"
        );
        assert!(
            reasoning_texts(&successor_partial_events).is_empty(),
            "the successor reasoning must remain buffered until its own result"
        );

        let post_boundary_snapshot = assistant_text_frame_for_turn(
            "assistant-post-boundary-canceled",
            "msg-stream",
            "canceled partial",
            "turn-canceled",
        );
        assert!(
            translator
                .translate_frame(&post_boundary_snapshot)
                .is_empty(),
            "a canceled-turn tag must remain retired after the successor boundary"
        );
        let post_boundary_delta = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "post-boundary canceled delta"},
            }),
            "turn-canceled",
        );
        assert!(
            translator.translate_frame(&post_boundary_delta).is_empty(),
            "a canceled-turn stream tag must remain retired after the successor boundary"
        );
        assert_eq!(
            translator.active_turn_id.as_deref(),
            Some("turn-normal-successor"),
            "rejected canceled frames must not change successor ownership"
        );

        let mut normal_success = success_result();
        normal_success.user_message_uuid = Some("turn-normal-successor".to_string());
        normal_success.user_message_uuids = vec!["turn-normal-successor".to_string()];
        let normal_completed = translator.translate_result(&normal_success);
        assert_eq!(
            reasoning_texts(&normal_completed),
            vec!["successor reasoning".to_string()],
            "only the legitimate successor reasoning may flush, exactly once"
        );
        assert!(
            !assistant_texts(&normal_completed)
                .iter()
                .any(|text| text.contains("canceled")),
            "canceled assistant text must not replay into the normal successor: {normal_completed:?}"
        );
        assert!(
            !reasoning_texts(&normal_completed)
                .iter()
                .any(|text| text.contains("canceled")),
            "canceled reasoning must not flush a second time: {normal_completed:?}"
        );
        assert!(
            translator.retired_canceled_turns.len() <= MAX_RETIRED_CANCELED_TURNS,
            "retired cancellation evidence must remain bounded"
        );
        assert!(
            translator
                .retired_canceled_turns
                .iter()
                .all(|retired| !retired.message_ids.iter().any(|id| id == "msg-stream")),
            "the successor's tagged stream claim must release the reused static message id"
        );
    }

    #[test]
    fn interrupted_result_before_receipt_commits_retirement_without_duplicate_finalization() {
        let mut translator = ClaudeEventTranslator::new();
        let _ = translator.open_turn(Some("turn-canceled".to_string()));
        let mut partial_events = Vec::new();
        for frame in partial_text_and_reasoning_frames(
            "msg-canceled-early-result",
            "turn-canceled",
            "canceled partial",
            "canceled reasoning",
        ) {
            partial_events.extend(translator.translate_frame(&frame));
        }
        assert_eq!(
            assistant_texts(&partial_events),
            vec!["canceled partial".to_string()]
        );
        assert!(reasoning_texts(&partial_events).is_empty());

        translator.note_interrupt_started("req-int-early-result".to_string());
        let mut early_result = error_result();
        early_result.user_message_uuid = Some("turn-canceled".to_string());
        early_result.user_message_uuids = vec!["turn-canceled".to_string()];
        let early = translator.translate_result(&early_result);
        assert_eq!(
            reasoning_texts(&early),
            vec!["canceled reasoning".to_string()],
            "the early result owns the single final reasoning flush: {early:?}"
        );
        assert!(
            !early
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the early interrupted result must remain deferred: {early:?}"
        );
        assert!(
            translator.retired_canceled_turns.is_empty(),
            "retirement must remain pending until the interrupt receipt succeeds"
        );
        assert!(translator.assembler.messages.is_empty());

        let canceled =
            translator.note_interrupted("req-int-early-result", Some("turn-canceled".to_string()));
        assert!(
            reasoning_texts(&canceled).is_empty(),
            "the receipt must not flush the already-finalized reasoning a second time: {canceled:?}"
        );
        assert_eq!(
            canceled
                .iter()
                .filter(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. }))
                .count(),
            1,
            "the successful receipt must emit exactly one cancellation: {canceled:?}"
        );
        assert!(
            !canceled
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the deferred interrupted failure must be suppressed: {canceled:?}"
        );
        assert!(
            translator.retired_canceled_turns.iter().any(|retired| {
                retired.turn_id.as_deref() == Some("turn-canceled")
                    && retired
                        .message_ids
                        .iter()
                        .any(|message_id| message_id == "msg-canceled-early-result")
            }),
            "the receipt must commit the retirement captured before result cleanup"
        );

        let late_tagged_snapshot = assistant_text_frame_for_turn(
            "assistant-late-early-tagged",
            "msg-canceled-early-result",
            "canceled partial",
            "turn-canceled",
        );
        assert!(
            translator.translate_frame(&late_tagged_snapshot).is_empty(),
            "a late tagged snapshot must remain retired in the result-first ordering"
        );
        let late_untagged_snapshot = assistant_text_frame_for_optional_turn(
            "assistant-late-early-untagged",
            "msg-canceled-early-result",
            "canceled partial",
            None,
        );
        assert!(
            translator
                .translate_frame(&late_untagged_snapshot)
                .is_empty(),
            "a late untagged snapshot must remain retired in the result-first ordering"
        );
        let late_delta = untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "late canceled delta"},
        }));
        assert!(
            translator.translate_frame(&late_delta).is_empty(),
            "a late untagged stream continuation must not recreate assembler state"
        );
        let late_tool = untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_start",
            "index": 2,
            "content_block": {
                "type": "tool_use",
                "id": "toolu-early-result-late",
                "name": "Bash",
                "input": {},
            },
        }));
        assert!(
            translator.translate_frame(&late_tool).is_empty(),
            "a late tool start must not recreate tool or index state"
        );
        assert!(!translator.tools.contains_key("toolu-early-result-late"));
        assert!(!translator.stream_tool_indexes.contains_key(&2));
        assert!(!translator.emitted_assistant_text);
    }

    #[test]
    fn receipt_after_init_before_tagged_output_retires_resolved_prompt_uuid() {
        let mut translator = ClaudeEventTranslator::new();
        let init_events = translator.translate_frame(&system_init_frame("system-init-no-output"));
        assert!(
            init_events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. })),
            "the init must open the anonymous first turn: {init_events:?}"
        );
        translator.note_interrupt_started("req-int-no-output".to_string());
        let canceled = translator.note_interrupted(
            "req-int-no-output",
            Some("prompt-no-tagged-output".to_string()),
        );
        assert!(
            canceled
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "the receipt must still cancel the open anonymous turn: {canceled:?}"
        );
        assert!(
            translator
                .retired_canceled_turns
                .iter()
                .any(|retired| { retired.turn_id.as_deref() == Some("prompt-no-tagged-output") }),
            "the resolved prompt UUID must be retired even without tagged output"
        );

        let late_tagged_start = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg-no-output", "role": "assistant", "content": []},
            }),
            "prompt-no-tagged-output",
        );
        assert!(
            translator.translate_frame(&late_tagged_start).is_empty(),
            "a first tagged output frame arriving after the receipt must be rejected"
        );
        let late_tagged_snapshot = assistant_text_frame_for_turn(
            "assistant-no-output-late",
            "msg-no-output",
            "late canceled output",
            "prompt-no-tagged-output",
        );
        assert!(
            translator.translate_frame(&late_tagged_snapshot).is_empty(),
            "a first tagged snapshot arriving after the receipt must be rejected"
        );
        assert_eq!(translator.active_turn_id.as_deref(), None);
        let late_untagged_tool = untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": {
                "type": "tool_use",
                "id": "toolu-no-output-late",
                "name": "Bash",
                "input": {},
            },
        }));
        assert!(
            translator.translate_frame(&late_untagged_tool).is_empty(),
            "unowned untagged continuations must remain closed before successor evidence"
        );
        assert!(!translator.tools.contains_key("toolu-no-output-late"));
    }

    #[test]
    fn interrupted_result_before_receipt_retires_prompt_identity_without_tagged_output() {
        let mut translator = ClaudeEventTranslator::new();
        let _ = translator.translate_frame(&system_init_frame("system-init-early-no-output"));
        translator.note_interrupt_started("req-int-early-no-output".to_string());
        let mut early_result = error_result();
        early_result.user_message_uuid = Some("prompt-early-no-output".to_string());
        early_result.user_message_uuids = vec!["prompt-early-no-output".to_string()];
        let early = translator.translate_result(&early_result);
        assert!(
            !early
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the interrupted result must remain deferred: {early:?}"
        );

        let canceled = translator.note_interrupted(
            "req-int-early-no-output",
            Some("prompt-early-no-output".to_string()),
        );
        assert!(
            canceled
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "the receipt must commit the pending retirement and cancel exactly once: {canceled:?}"
        );
        assert!(
            translator
                .retired_canceled_turns
                .iter()
                .any(|retired| { retired.turn_id.as_deref() == Some("prompt-early-no-output") }),
            "the result's prompt identity must be retired even though no tagged output arrived"
        );
        let late_tagged_delta = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "late output"},
            }),
            "prompt-early-no-output",
        );
        assert!(
            translator.translate_frame(&late_tagged_delta).is_empty(),
            "the first tagged output after the result-first cancellation must remain retired"
        );
    }

    #[test]
    fn message_stop_preserves_canceled_stream_guard_until_successor_stream_evidence() {
        let mut translator = ClaudeEventTranslator::new();
        let _ = translator.open_turn(Some("turn-canceled".to_string()));
        for frame in partial_text_and_reasoning_frames(
            "msg-stopped",
            "turn-canceled",
            "stopped partial",
            "stopped reasoning",
        ) {
            let _ = translator.translate_frame(&frame);
        }
        let message_stop = untagged_stream_tool_frame(serde_json::json!({
            "type": "message_stop",
        }));
        let stopped = translator.translate_frame(&message_stop);
        assert_eq!(
            reasoning_texts(&stopped),
            vec!["stopped reasoning".to_string()],
            "message_stop owns its normal reasoning flush before cancellation"
        );
        assert!(translator.assembler.active_message.is_none());

        translator.note_interrupt_started("req-int-stopped".to_string());
        let canceled =
            translator.note_interrupted("req-int-stopped", Some("turn-canceled".to_string()));
        assert!(
            reasoning_texts(&canceled).is_empty(),
            "the receipt must not duplicate reasoning already flushed by message_stop"
        );
        assert!(
            translator.retired_canceled_turns.iter().any(|retired| {
                retired.active_stream_message_id.as_deref() == Some("msg-stopped")
                    && retired.unowned_stream_guard
            }),
            "retirement must retain the stopped stream identity and its continuation guard"
        );

        let late_stop = untagged_stream_tool_frame(serde_json::json!({
            "type": "message_stop",
        }));
        let _ = translator.translate_frame(&late_stop);
        assert!(
            translator.unowned_stream_guard_active(),
            "message_stop itself must not count as successor evidence"
        );
        let late_delta = untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "late stopped delta"},
        }));
        assert!(
            translator.translate_frame(&late_delta).is_empty(),
            "a fresh-UUID untagged delta after message_stop must remain retired"
        );
        let late_tool = untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_start",
            "index": 3,
            "content_block": {
                "type": "tool_use",
                "id": "toolu-stopped-late",
                "name": "Bash",
                "input": {},
            },
        }));
        assert!(
            translator.translate_frame(&late_tool).is_empty(),
            "a fresh-UUID untagged tool start after message_stop must remain retired"
        );
        assert!(!translator.stream_tool_indexes.contains_key(&3));

        let successor_init = translator.translate_frame(&system_init_frame("system-init-stopped"));
        assert!(
            successor_init
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. })),
            "init alone must still open the successor turn"
        );
        assert!(
            translator.translate_frame(&late_delta).is_empty(),
            "init alone must not clear the stopped stream continuation guard"
        );

        let successor_start = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg-stopped", "role": "assistant", "content": []},
            }),
            "turn-stopped-successor",
        );
        let successor_events = translator.translate_frame(&successor_start);
        assert!(
            !successor_events.is_empty()
                || translator.active_turn_id.as_deref() == Some("turn-stopped-successor"),
            "tagged successor stream evidence must be accepted"
        );
        assert_eq!(
            translator.active_turn_id.as_deref(),
            Some("turn-stopped-successor")
        );
        let successor_delta = untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "successor output"},
        }));
        let successor_delta_events = translator.translate_frame(&successor_delta);
        assert_eq!(
            assistant_texts(&successor_delta_events),
            vec!["successor output".to_string()],
            "valid successor stream evidence must allow later untagged continuations"
        );
    }

    #[test]
    fn init_preserves_retired_message_ids_for_result_only_successor_until_static_id_is_claimed() {
        let mut translator = ClaudeEventTranslator::new();
        let _ = translator.open_turn(Some("turn-canceled".to_string()));
        for frame in partial_text_and_reasoning_frames(
            "msg-static",
            "turn-canceled",
            "canceled static partial",
            "canceled static reasoning",
        ) {
            let _ = translator.translate_frame(&frame);
        }
        translator.note_interrupt_started("req-int-static".to_string());
        let _ = translator.note_interrupted("req-int-static", Some("turn-canceled".to_string()));
        assert!(
            translator.retired_canceled_turns.iter().any(|retired| {
                retired
                    .message_ids
                    .iter()
                    .any(|message_id| message_id == "msg-static")
            }),
            "the canceled static message id must be captured"
        );

        let successor_init =
            translator.translate_frame(&system_init_frame("system-init-result-only"));
        assert!(
            successor_init
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. })),
            "the result-only successor init must still open its turn"
        );
        assert!(
            translator.retired_canceled_turns.iter().any(|retired| {
                retired
                    .message_ids
                    .iter()
                    .any(|message_id| message_id == "msg-static")
            }),
            "system init alone must not clear canceled message-id retirement"
        );
        let late_snapshot = assistant_text_frame_for_optional_turn(
            "assistant-result-only-late-static",
            "msg-static",
            "canceled static partial",
            None,
        );
        assert!(
            translator.translate_frame(&late_snapshot).is_empty(),
            "the late canceled static snapshot must remain rejected after successor init"
        );
        assert!(
            !translator.emitted_assistant_text,
            "the rejected snapshot must not poison result-only successor output"
        );

        let result_only = translator.translate_result(&result_only_success_for_turn(
            "turn-result-only",
            "result-only answer",
        ));
        assert_eq!(
            assistant_texts(&result_only),
            vec!["result-only answer".to_string()],
            "the result-only successor answer must not be suppressed by the rejected snapshot"
        );
        assert!(
            result_only
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCompleted { .. })),
            "the result-only successor must still complete"
        );
        assert!(
            translator.retired_canceled_turns.iter().any(|retired| {
                retired
                    .message_ids
                    .iter()
                    .any(|message_id| message_id == "msg-static")
            }),
            "a result-only successor must not implicitly claim the retired static id"
        );

        let _ = translator.translate_frame(&system_init_frame("system-init-static-claimer"));
        let claim = assistant_text_frame_for_turn(
            "assistant-static-claimer",
            "msg-static",
            "successor static reuse",
            "turn-static-claimer",
        );
        let claim_events = translator.translate_frame(&claim);
        assert_eq!(
            assistant_texts(&claim_events),
            vec!["successor static reuse".to_string()],
            "tagged successor assistant output may explicitly claim the static message id"
        );
        assert!(
            translator
                .retired_canceled_turns
                .iter()
                .all(|retired| !retired.message_ids.iter().any(|id| id == "msg-static")),
            "the static id tombstone must be released only after the successor claims it"
        );
    }

    #[test]
    fn evicted_canceled_tag_cannot_reclaim_successor_ownership_without_live_prompt_identity() {
        let mut translator = ClaudeEventTranslator::new();
        for generation in 0..5 {
            let turn_id = format!("turn-canceled-{generation}");
            let request_id = format!("req-int-evict-{generation}");
            let _ = translator.open_turn(Some(turn_id.clone()));
            translator.note_interrupt_started(request_id.clone());
            let _ = translator.note_interrupted(&request_id, Some(turn_id));
        }
        assert_eq!(
            translator.retired_canceled_turns.len(),
            MAX_RETIRED_CANCELED_TURNS,
            "canceled-turn retirement must remain bounded"
        );
        assert!(
            translator
                .retired_canceled_turns
                .iter()
                .all(|retired| retired.turn_id.as_deref() != Some("turn-canceled-0")),
            "the oldest canceled generation must be evicted for this regression"
        );

        translator.set_prompt_turn_ids(vec!["turn-live-successor".to_string()]);
        let _ = translator.open_turn(None);
        let successor_start = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg-live-successor", "role": "assistant", "content": []},
            }),
            "turn-live-successor",
        );
        let _ = translator.translate_frame(&successor_start);
        assert_eq!(
            translator.active_turn_id.as_deref(),
            Some("turn-live-successor"),
            "the live successor must own the current turn before the evicted tag arrives"
        );

        let evicted_tag_delta = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "evicted canceled output"},
            }),
            "turn-canceled-0",
        );
        let evicted_events = translator.translate_frame(&evicted_tag_delta);
        assert!(
            evicted_events.is_empty(),
            "an unauthorized evicted tag must not replay stale output: {evicted_events:?}"
        );
        assert_eq!(
            translator.active_turn_id.as_deref(),
            Some("turn-live-successor"),
            "an evicted canceled tag must not reclaim ownership when it is not a live or queued prompt"
        );

        let successor_tool = untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_start",
            "index": 4,
            "content_block": {
                "type": "tool_use",
                "id": "toolu-live-successor",
                "name": "Bash",
                "input": {},
            },
        }));
        let tool_events = translator.translate_frame(&successor_tool);
        assert!(
            tool_event_has_turn(
                &tool_events,
                "toolu-live-successor",
                ToolCallStatus::Running,
                "turn-live-successor"
            ),
            "later untagged tool output must remain attributed to the live successor: {tool_events:?}"
        );
        assert_eq!(
            translator
                .tools
                .get("toolu-live-successor")
                .expect("successor tool")
                .turn_id
                .as_deref(),
            Some("turn-live-successor")
        );
        assert!(
            translator.retired_canceled_turns.len() <= MAX_RETIRED_CANCELED_TURNS,
            "the eviction regression must keep cancellation state bounded"
        );
    }

    #[test]
    fn interrupt_finalizes_preinit_successor_output_while_preserving_delayed_init() {
        let mut translator = ClaudeEventTranslator::new();
        let _ = translator.open_turn(Some("turn-first".to_string()));
        translator.note_interrupt_started("req-int-test".to_string());
        let mut first = error_result();
        first.user_message_uuid = Some("turn-first".to_string());
        first.user_message_uuids = vec!["turn-first".to_string()];
        let early = translator.translate_result(&first);
        assert!(
            !early
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the first error must initially wait for interrupt correlation: {early:?}"
        );

        let mut successor_partials = Vec::new();
        for frame in partial_text_and_reasoning_frames(
            "msg-preinit-successor",
            "turn-second",
            "successor canceled partial",
            "successor canceled reasoning",
        ) {
            successor_partials.extend(translator.translate_frame(&frame));
        }
        assert_eq!(
            assistant_texts(&successor_partials),
            vec!["successor canceled partial".to_string()]
        );
        assert!(
            reasoning_texts(&successor_partials).is_empty(),
            "successor reasoning must remain buffered before finalization: {successor_partials:?}"
        );
        assert_eq!(
            translator.tagged_turn_awaiting_init.as_deref(),
            Some("turn-second")
        );
        assert!(translator.emitted_assistant_text);

        let canceled = translator.note_interrupted("req-int-test", Some("turn-second".to_string()));
        let reasoning_position = canceled
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AgentStreamEvent::Timeline { item, .. }
                        if matches!(
                            &**item,
                            AgentTimelineItem::Reasoning { text }
                                if text.as_str() == "successor canceled reasoning"
                        )
                )
            })
            .expect("the receipt must flush the pre-init successor's buffered reasoning");
        let canceled_position = canceled
            .iter()
            .position(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. }))
            .expect("the receipt must cancel the pre-init successor");
        assert!(
            reasoning_position < canceled_position,
            "the pre-init successor's final reasoning flush must precede cancellation: {canceled:?}"
        );
        assert_eq!(
            reasoning_texts(&canceled),
            vec!["successor canceled reasoning".to_string()]
        );
        assert!(
            assistant_texts(&canceled).is_empty(),
            "finalization must not replay successor partial text: {canceled:?}"
        );
        assert!(!translator.emitted_assistant_text);
        assert!(translator.assembler.messages.is_empty());
        assert_eq!(
            translator.tagged_turn_awaiting_init.as_deref(),
            Some("turn-second"),
            "finalizing output must not consume the successor's delayed-init lifecycle"
        );

        let mut trailing = error_result();
        trailing.user_message_uuid = Some("turn-second".to_string());
        trailing.user_message_uuids = vec!["turn-second".to_string()];
        let trailing_events = translator.translate_result(&trailing);
        assert!(
            !trailing_events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the trailing interrupted successor error must be suppressed: {trailing_events:?}"
        );
        assert!(
            reasoning_texts(&trailing_events).is_empty(),
            "the trailing result must not duplicate the successor reasoning flush: {trailing_events:?}"
        );

        let delayed_init_events =
            translator.translate_frame(&system_init_frame("system-init-second"));
        assert!(
            !delayed_init_events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. })),
            "the delayed init must still be consumed without a duplicate turn start: {delayed_init_events:?}"
        );
        assert!(translator.tagged_turn_awaiting_init.is_none());

        let third_init_events = translator.translate_frame(&system_init_frame("system-init-third"));
        assert!(
            third_init_events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. })),
            "the next prompt must open after the canceled successor's delayed init: {third_init_events:?}"
        );
        let mut third_partials = Vec::new();
        for frame in partial_text_and_reasoning_frames(
            "msg-preinit-successor",
            "turn-third",
            "successor partial",
            "successor reasoning",
        ) {
            third_partials.extend(translator.translate_frame(&frame));
        }
        assert_eq!(
            assistant_texts(&third_partials),
            vec!["successor partial".to_string()]
        );
        assert!(reasoning_texts(&third_partials).is_empty());

        let mut third = success_result();
        third.user_message_uuid = Some("turn-third".to_string());
        third.user_message_uuids = vec!["turn-third".to_string()];
        let third_completed = translator.translate_result(&third);
        assert_eq!(
            reasoning_texts(&third_completed),
            vec!["successor reasoning".to_string()],
            "only the normal successor's reasoning may flush at its result"
        );
        assert!(
            !reasoning_texts(&third_completed)
                .iter()
                .any(|text| text == "successor canceled reasoning"),
            "canceled pre-init reasoning must not leak into the normal successor"
        );
        assert!(
            !assistant_texts(&third_completed)
                .iter()
                .any(|text| text == "successor canceled partial"),
            "canceled pre-init partial text must not leak into the normal successor"
        );
    }

    #[test]
    fn close_releases_open_tool_payload_and_late_frames_do_not_recreate_tools() {
        let mut translator = ClaudeEventTranslator::new();
        let id = "toolu-close";
        let payload = "x".repeat(4 * 1024);
        let started = translator.translate_frame(&assistant_tool_frame(id, &payload));
        assert_eq!(tool_events(&started), vec![ToolCallStatus::Running]);
        assert!(translator.tools.contains_key(id));

        translator.release_tool_state_for_close();
        assert!(!translator.tools.contains_key(id));
        assert!(translator.settled_tool_ids.contains(id));
        assert!(translator.stream_tool_indexes.is_empty());
        assert!(
            translator
                .translate_frame(&assistant_tool_frame(id, &payload))
                .is_empty(),
            "a late duplicate must not recreate the closed tool"
        );
    }

    #[test]
    fn interrupt_suppresses_error_result_after_receipt() {
        let mut translator = ClaudeEventTranslator::new();
        translator.turn_open = true;
        translator.note_interrupt_started("req-int-test".to_string());
        let cancelled = translator.note_interrupted("req-int-test", None);
        assert!(
            cancelled
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. }))
        );

        let events = translator.translate_result(&error_result());
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "interrupted turn error must be suppressed: {events:?}"
        );
    }

    #[test]
    fn interrupt_suppresses_error_result_arriving_before_receipt() {
        let mut translator = ClaudeEventTranslator::new();
        translator.turn_open = true;
        translator.note_interrupt_started("req-int-test".to_string());

        let early = translator.translate_result(&error_result());
        assert!(
            !early
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "early interrupted-turn error must be deferred: {early:?}"
        );
        let cancelled = translator.note_interrupted("req-int-test", None);
        assert!(
            cancelled
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "receipt must still close the interrupted turn: {cancelled:?}"
        );
        assert!(
            !cancelled
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "deferred interrupted-turn error must not be released: {cancelled:?}"
        );
    }

    #[test]
    fn interrupt_started_before_turn_open_still_suppresses_turn_error() {
        let mut translator = ClaudeEventTranslator::new();
        translator.note_interrupt_started("req-int-test".to_string());
        let started = translator.open_turn(Some("turn-test".to_string()));
        assert!(
            started
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. }))
        );

        let early = translator.translate_result(&error_result());
        assert!(
            !early
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "error must be deferred even when interrupt notification raced turn startup: {early:?}"
        );
        let cancelled = translator.note_interrupted("req-int-test", None);
        assert!(
            cancelled
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "receipt must close the interrupted turn: {cancelled:?}"
        );
        assert!(
            !cancelled
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "racing interrupt must not leak the interrupted turn error: {cancelled:?}"
        );
    }

    #[test]
    fn successful_first_result_does_not_clear_pending_interrupt_before_next_turn_error() {
        let mut translator = ClaudeEventTranslator::new();
        translator.turn_open = true;
        translator.note_interrupt_started("req-int-test".to_string());
        let mut first = success_result();
        first.user_message_uuid = Some("turn-first".to_string());
        first.user_message_uuids = vec!["turn-first".to_string()];
        let completed = translator.translate_result(&first);
        assert!(
            completed
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCompleted { .. })),
            "the first successful turn must still complete: {completed:?}"
        );

        translator.turn_open = true;
        let mut second = error_result();
        second.user_message_uuid = Some("turn-second".to_string());
        second.user_message_uuids = vec!["turn-second".to_string()];
        let early = translator.translate_result(&second);
        assert!(
            !early
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the next turn's interrupted error must remain deferred after the first success: {early:?}"
        );
        let cancelled =
            translator.note_interrupted("req-int-test", Some("turn-second".to_string()));
        assert!(
            cancelled
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "the receipt must cancel the next active turn: {cancelled:?}"
        );
        assert!(
            !cancelled
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the next turn's interrupted error must not be released: {cancelled:?}"
        );
    }

    #[test]
    fn interrupt_does_not_drop_successful_result() {
        let mut translator = ClaudeEventTranslator::new();
        translator.turn_open = true;
        translator.note_interrupt_started("req-int-test".to_string());

        let events = translator.translate_result(&success_result());
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCompleted { .. })),
            "successful result must pass through: {events:?}"
        );
        assert!(translator.note_interrupted("req-int-test", None).is_empty());
    }

    #[test]
    fn replacement_abort_fails_after_interrupted_result_settles() {
        for late in [false, true] {
            let mut translator = ClaudeEventTranslator::new();
            translator.open_turn(Some("turn-test".into()));
            translator.note_interrupt_started("req".into());
            translator.note_interrupted("req", Some("turn-test".into()));
            let mut abort = error_result();
            abort.errors = vec!["Request aborted".into()];
            abort.user_message_uuid = None;
            abort.user_message_uuids.clear();
            if !late {
                translator.translate_result(&error_result());
            }
            translator.open_turn(Some("replacement".into()));
            if late {
                translator.translate_result(&abort);
                assert!(translator.turn_open);
            }
            let events = translator.translate_result(&abort);
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
                "{events:?}"
            );
            assert!(!translator.turn_open);
        }
    }

    #[test]
    fn unknown_frames_are_logged_once_per_pair() {
        let mut translator = ClaudeEventTranslator::new();
        for subtype in ["a", "a", "b"] {
            let frame = ClaudeInboundFrame::UnknownMessage(
                serde_json::json!({"type":"future","subtype":subtype}),
            );
            assert!(translator.translate_frame(&frame).is_empty());
        }
        assert_eq!(translator.logged_unknown_frames.len(), 2);
    }

    #[test]
    fn interrupt_suppression_resets_so_later_failure_is_emitted() {
        let mut translator = ClaudeEventTranslator::new();
        translator.turn_open = true;
        translator.note_interrupt_started("req-int-test".to_string());
        let _ = translator.translate_result(&error_result());
        let _ = translator.note_interrupted("req-int-test", None);

        translator.turn_open = true;
        let mut later = error_result();
        later.user_message_uuid = Some("turn-later".to_string());
        later.user_message_uuids = vec!["turn-later".to_string()];
        let events = translator.translate_result(&later);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "a later real failure must pass through: {events:?}"
        );
    }

    #[test]
    fn rejected_second_interrupt_does_not_release_accepted_cancellation() {
        let mut translator = ClaudeEventTranslator::new();
        translator.turn_open = true;
        translator.note_interrupt_started("req-int-first".to_string());
        let cancelled = translator.note_interrupted("req-int-first", None);
        assert!(
            cancelled
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. }))
        );

        translator.note_interrupt_started("req-int-second".to_string());
        assert!(
            translator
                .note_interrupt_failed("req-int-second")
                .is_empty(),
            "the rejected repeated interrupt must not clear the accepted cancellation"
        );
        let events = translator.translate_result(&error_result());
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the first accepted cancellation must still suppress the interrupted turn error: {events:?}"
        );
    }

    #[test]
    fn interrupt_receipts_and_rejections_are_correlated_by_request_id() {
        let mut translator = ClaudeEventTranslator::new();
        translator.turn_open = true;
        translator.note_interrupt_started("req-int-first".to_string());
        assert!(
            translator
                .note_interrupted("req-int-other", None)
                .is_empty()
        );

        let early = translator.translate_result(&error_result());
        assert!(
            !early
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "an unrelated receipt must not resolve the pending interrupt: {early:?}"
        );
        assert!(
            translator.note_interrupt_failed("req-int-other").is_empty(),
            "an unrelated rejection must not release the deferred failure"
        );
        let released = translator.note_interrupt_failed("req-int-first");
        assert!(
            released
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the correlated rejection must release the deferred failure: {released:?}"
        );
    }

    #[test]
    fn failed_interrupt_releases_deferred_error_result() {
        let mut translator = ClaudeEventTranslator::new();
        translator.turn_open = true;
        translator.note_interrupt_started("req-int-test".to_string());
        let early = translator.translate_result(&error_result());
        assert!(
            !early
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. }))
        );

        let released = translator.note_interrupt_failed("req-int-test");
        assert!(
            released
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "failed interrupt must not suppress a genuine error: {released:?}"
        );
    }

    #[test]
    fn next_turn_start_releases_deferred_failure_before_later_interrupt_cancellation() {
        let mut translator = ClaudeEventTranslator::new();
        translator.turn_open = true;
        translator.note_interrupt_started("req-int-test".to_string());
        let mut first = error_result();
        first.user_message_uuid = Some("turn-first".to_string());
        first.user_message_uuids = vec!["turn-first".to_string()];
        let early = translator.translate_result(&first);
        assert!(
            !early
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the first error must initially wait for interrupt correlation: {early:?}"
        );

        let started = translator.open_turn(Some("turn-second".to_string()));
        assert!(
            started.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnFailed {
                    turn_id: Some(turn_id),
                    ..
                } if turn_id.as_str() == "turn-first"
            )),
            "starting the next turn must release the earlier genuine failure: {started:?}"
        );
        assert!(
            started
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. })),
            "the next turn must still open: {started:?}"
        );
        assert_eq!(
            translator.take_released_deferred_result_turns(),
            vec!["turn-first".to_string()]
        );

        let cancelled =
            translator.note_interrupted("req-int-test", Some("turn-second".to_string()));
        assert!(
            cancelled
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "the receipt must correlate with the newly active turn: {cancelled:?}"
        );
    }

    #[test]
    fn tagged_successor_assistant_releases_deferred_failure_before_interrupt_receipt() {
        let mut translator = ClaudeEventTranslator::new();
        translator.turn_open = true;
        translator.note_interrupt_started("req-int-test".to_string());
        let mut first = error_result();
        first.user_message_uuid = Some("turn-first".to_string());
        first.user_message_uuids = vec!["turn-first".to_string()];
        let early = translator.translate_result(&first);
        assert!(
            !early
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the first error must initially wait for interrupt correlation: {early:?}"
        );

        let frame = ClaudeInboundFrame::Assistant(ClaudeAssistantMessage {
            raw: Value::Null,
            message: serde_json::json!({
                "id":"msg-successor",
                "role":"assistant",
                "content":[{"type":"text","text":"queued"}]
            }),
            parent_tool_use_id: None,
            uuid: "assistant-successor".to_string(),
            session_id: "session-test".to_string(),
            user_message_uuid: Some("turn-second".to_string()),
        });
        let started = translator.translate_frame(&frame);
        let failure_position = started
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AgentStreamEvent::TurnFailed {
                        turn_id: Some(turn_id),
                        ..
                    } if turn_id.as_str() == "turn-first"
                )
            })
            .expect("the tagged successor frame must release the preceding failure");
        let started_position = started
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AgentStreamEvent::TurnStarted {
                        turn_id: Some(turn_id),
                        ..
                    } if turn_id.as_str() == "turn-second"
                )
            })
            .expect("the tagged successor frame must open the queued turn");
        assert!(
            failure_position < started_position,
            "the preceding failure must be released before the successor turn starts: {started:?}"
        );
        assert_eq!(
            translator.take_released_deferred_result_turns(),
            vec!["turn-first".to_string()]
        );

        let cancelled =
            translator.note_interrupted("req-int-test", Some("turn-second".to_string()));
        assert!(
            cancelled
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "the receipt must apply to the newly active successor turn: {cancelled:?}"
        );
        let mut second = error_result();
        second.user_message_uuid = Some("turn-second".to_string());
        second.user_message_uuids = vec!["turn-second".to_string()];
        let trailing = translator.translate_result(&second);
        assert!(
            !trailing
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the successor's interrupted result must not become a misattributed failure: {trailing:?}"
        );
    }

    #[test]
    fn tagged_successor_init_after_preinit_frame_and_receipt_does_not_duplicate_turn_start() {
        let mut translator = ClaudeEventTranslator::new();
        translator.turn_open = true;
        translator.note_interrupt_started("req-int-test".to_string());
        let mut first = error_result();
        first.user_message_uuid = Some("turn-first".to_string());
        first.user_message_uuids = vec!["turn-first".to_string()];
        let _ = translator.translate_result(&first);
        let frame = ClaudeInboundFrame::StreamEvent(ClaudeStreamEvent {
            raw: Value::Null,
            event: serde_json::json!({"type":"message_start","message":{"id":"msg-successor","role":"assistant","content":[]}}),
            parent_tool_use_id: None,
            uuid: "stream-successor".to_string(),
            session_id: "session-test".to_string(),
            user_message_uuid: Some("turn-second".to_string()),
        });
        let started = translator.translate_frame(&frame);
        assert_eq!(
            started
                .iter()
                .filter(|event| matches!(event, AgentStreamEvent::TurnStarted { .. }))
                .count(),
            1,
            "the tagged frame must open the successor exactly once: {started:?}"
        );
        let cancelled =
            translator.note_interrupted("req-int-test", Some("turn-second".to_string()));
        assert!(
            cancelled
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "the receipt must be applied before the delayed init: {cancelled:?}"
        );

        let init = ClaudeInboundFrame::SystemInit(ClaudeSystemInit {
            raw: Value::Null,
            uuid: "system-init-successor".to_string(),
            session_id: "session-test".to_string(),
            claude_code_version: "2.1.326".to_string(),
            model: "model".to_string(),
            cwd: "/tmp".to_string(),
            permission_mode: "default".to_string(),
            capabilities: Vec::new(),
        });
        let init_events = translator.translate_frame(&init);
        assert!(
            !init_events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. })),
            "the delayed system init must not duplicate the tagged successor turn start: {init_events:?}"
        );
    }

    #[test]
    fn successive_interrupt_requests_remain_independent_when_first_cancellation_settles() {
        let mut translator = ClaudeEventTranslator::new();
        translator.turn_open = true;
        translator.note_interrupt_started("req-int-first".to_string());
        let first_cancelled =
            translator.note_interrupted("req-int-first", Some("turn-first".to_string()));
        assert_eq!(
            first_cancelled
                .iter()
                .filter(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. }))
                .count(),
            1,
            "the first accepted interrupt must cancel its turn exactly once: {first_cancelled:?}"
        );

        translator.note_interrupt_started("req-int-second".to_string());
        let mut first_error = error_result();
        first_error.user_message_uuid = Some("turn-first".to_string());
        first_error.user_message_uuids = vec!["turn-first".to_string()];
        let first_result = translator.translate_result(&first_error);
        assert!(
            !first_result
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the first interrupted turn error must be suppressed: {first_result:?}"
        );

        let started = translator.open_turn(Some("turn-second".to_string()));
        assert!(
            started
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. })),
            "the second turn must open independently: {started:?}"
        );
        let second_cancelled =
            translator.note_interrupted("req-int-second", Some("turn-second".to_string()));
        assert_eq!(
            second_cancelled
                .iter()
                .filter(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. }))
                .count(),
            1,
            "the second accepted interrupt must cancel its turn exactly once: {second_cancelled:?}"
        );

        let mut second_error = error_result();
        second_error.user_message_uuid = Some("turn-second".to_string());
        second_error.user_message_uuids = vec!["turn-second".to_string()];
        let second_result = translator.translate_result(&second_error);
        assert!(
            !second_result
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the second interrupted turn error must also be suppressed: {second_result:?}"
        );
        assert_eq!(
            first_cancelled
                .iter()
                .chain(second_cancelled.iter())
                .filter(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. }))
                .count(),
            2,
            "each accepted interrupt must produce exactly one cancellation"
        );
    }

    #[test]
    fn pending_interrupted_result_guards_late_output_tools_and_ownership_before_receipt() {
        let mut translator = ClaudeEventTranslator::new();
        let _ = translator.open_turn(Some("turn-canceled".to_string()));
        for frame in partial_text_and_reasoning_frames(
            "msg-pending-guard",
            "turn-canceled",
            "canceled partial",
            "canceled reasoning",
        ) {
            let _ = translator.translate_frame(&frame);
        }
        translator.note_interrupt_started("req-int-pending-guard".to_string());
        let mut early_result = error_result();
        early_result.user_message_uuid = Some("turn-canceled".to_string());
        early_result.user_message_uuids = vec!["turn-canceled".to_string()];
        let early = translator.translate_result(&early_result);
        assert_eq!(
            reasoning_texts(&early),
            vec!["canceled reasoning".to_string()]
        );
        assert!(translator.pending_retirement().is_some());
        assert!(translator.retired_canceled_turns.is_empty());

        let late_snapshot = assistant_snapshot_frame_for_optional_turn(
            "assistant-pending-guard-late",
            "msg-pending-guard",
            serde_json::json!([
                {"type": "text", "text": "canceled partial"},
                {"type": "thinking", "thinking": "canceled reasoning"},
            ]),
            None,
        );
        assert!(
            translator.translate_frame(&late_snapshot).is_empty(),
            "the pending retirement must reject a late canceled snapshot before the receipt"
        );
        let late_delta = untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "late canceled delta"},
        }));
        assert!(
            translator.translate_frame(&late_delta).is_empty(),
            "the pending guard must reject an untagged canceled stream continuation"
        );
        let late_tool = untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_start",
            "index": 2,
            "content_block": {
                "type": "tool_use",
                "id": "toolu-pending-guard-late",
                "name": "Bash",
                "input": {},
            },
        }));
        assert!(
            translator.translate_frame(&late_tool).is_empty(),
            "the pending guard must reject a late tool start before index ownership is recreated"
        );
        assert!(!translator.tools.contains_key("toolu-pending-guard-late"));
        assert!(!translator.stream_tool_indexes.contains_key(&2));

        let late_tagged_start = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg-pending-guard", "role": "assistant", "content": []},
            }),
            "turn-canceled",
        );
        assert!(
            translator.translate_frame(&late_tagged_start).is_empty(),
            "the pending guard must also prevent the canceled UUID from reclaiming ownership"
        );
        assert_eq!(translator.active_turn_id.as_deref(), None);
        assert!(translator.retired_canceled_turns.is_empty());

        let canceled =
            translator.note_interrupted("req-int-pending-guard", Some("turn-canceled".to_string()));
        assert!(
            canceled
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "the receipt must still accept and commit the pending cancellation: {canceled:?}"
        );
        assert!(
            translator
                .retired_canceled_turns
                .iter()
                .any(|retired| retired.turn_id.as_deref() == Some("turn-canceled")),
            "acceptance must commit the pending retirement"
        );
    }

    #[test]
    fn retired_tagged_failure_after_successor_init_does_not_close_or_fail_successor() {
        let mut translator = ClaudeEventTranslator::new();
        let _ = translator.open_turn(Some("turn-a".to_string()));
        translator.note_interrupt_started("req-int-a".to_string());
        let canceled = translator.note_interrupted("req-int-a", Some("turn-a".to_string()));
        assert!(
            canceled
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. }))
        );

        let init = translator.translate_frame(&system_init_frame("system-init-b"));
        assert!(
            init.iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. })),
            "the successor init must open its own anonymous turn: {init:?}"
        );
        assert!(translator.turn_open);
        assert_eq!(translator.active_turn_id.as_deref(), None);

        let mut trailing_a = error_result();
        trailing_a.user_message_uuid = Some("turn-a".to_string());
        trailing_a.user_message_uuids = vec!["turn-a".to_string()];
        let trailing = translator.translate_result(&trailing_a);
        assert!(
            !trailing
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the retired A failure must not fail the successor boundary: {trailing:?}"
        );
        assert!(translator.turn_open);
        assert_eq!(translator.active_turn_id.as_deref(), None);
    }

    #[test]
    fn accepted_interrupt_does_not_consume_tagged_successor_failure_without_init() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-b".to_string()]);
        let _ = translator.open_turn(Some("turn-a".to_string()));
        translator.note_interrupt_started("req-int-a".to_string());
        let _ = translator.note_interrupted("req-int-a", Some("turn-a".to_string()));

        let mut successor_failure = error_result();
        successor_failure.user_message_uuid = Some("turn-b".to_string());
        successor_failure.user_message_uuids = vec!["turn-b".to_string()];
        let events = translator.translate_result(&successor_failure);
        assert!(
            events.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnFailed {
                    turn_id: Some(turn_id),
                    ..
                } if turn_id.as_str() == "turn-b"
            )),
            "the tagged B failure must be emitted instead of consumed by A's interruption: {events:?}"
        );
        assert!(
            translator
                .retired_canceled_turns
                .iter()
                .any(|retired| retired.turn_id.as_deref() == Some("turn-a")),
            "the emitted B failure must not disturb A's retirement"
        );
    }

    #[test]
    fn receipt_first_tagged_successor_output_preserves_owner_through_delayed_init_and_tool_result()
    {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-b".to_string()]);
        let _ = translator.open_turn(Some("turn-a".to_string()));
        translator.note_interrupt_started("req-int-receipt-first".to_string());
        let _ = translator.note_interrupted("req-int-receipt-first", Some("turn-a".to_string()));

        let successor_start = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg-receipt-first-b", "role": "assistant", "content": []},
            }),
            "turn-b",
        );
        let started = translator.translate_frame(&successor_start);
        assert!(
            started.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnStarted {
                    turn_id: Some(turn_id),
                    ..
                } if turn_id.as_str() == "turn-b"
            )),
            "receipt-first tagged successor output must open B before its init: {started:?}"
        );
        assert_eq!(
            translator.tagged_turn_awaiting_init.as_deref(),
            Some("turn-b")
        );

        let tool_id = "toolu-receipt-first-successor";
        let tool_started =
            translator.translate_frame(&untagged_stream_tool_frame(serde_json::json!({
                "type": "content_block_start",
                "index": 3,
                "content_block": {
                    "type": "tool_use",
                    "id": tool_id,
                    "name": "Bash",
                    "input": {},
                },
            })));
        assert!(tool_event_has_turn(
            &tool_started,
            tool_id,
            ToolCallStatus::Running,
            "turn-b"
        ));
        assert_eq!(
            translator
                .tools
                .get(tool_id)
                .expect("successor tool")
                .turn_id
                .as_deref(),
            Some("turn-b")
        );

        let mut unrelated = success_result();
        unrelated.user_message_uuid = None;
        unrelated.user_message_uuids = Vec::new();
        let _ = translator.translate_result(&unrelated);
        assert!(
            translator.tools.contains_key(tool_id),
            "an unrelated untagged result must not settle the tagged successor's tool"
        );
        assert!(!translator.settled_tool_ids.contains(tool_id));
        assert_eq!(translator.active_turn_id.as_deref(), Some("turn-b"));

        let delayed_init =
            translator.translate_frame(&system_init_frame("system-init-receipt-first-b"));
        assert!(
            !delayed_init
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. })),
            "the delayed init must not erase or duplicate B: {delayed_init:?}"
        );
        assert_eq!(translator.active_turn_id.as_deref(), Some("turn-b"));

        let mut success = success_result();
        success.user_message_uuid = Some("turn-b".to_string());
        success.user_message_uuids = vec!["turn-b".to_string()];
        let completed = translator.translate_result(&success);
        assert!(
            completed.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnCompleted {
                    turn_id: Some(turn_id),
                    ..
                } if turn_id.as_str() == "turn-b"
            )),
            "B's tagged result must complete its own turn: {completed:?}"
        );
        assert!(!translator.tools.contains_key(tool_id));
        assert!(translator.settled_tool_ids.contains(tool_id));
    }

    #[test]
    fn replayed_canceled_message_start_cannot_clear_tombstone_before_result_only_successor() {
        let mut translator = ClaudeEventTranslator::new();
        let _ = translator.open_turn(Some("turn-a".to_string()));
        let canceled_start = stream_frame_with_uuid_for_optional_turn(
            "stream-replayed-canceled-start",
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg-static-replay", "role": "assistant", "content": []},
            }),
            None,
        );
        let _ = translator.translate_frame(&canceled_start);
        translator.note_interrupt_started("req-int-static-replay".to_string());
        let _ = translator.note_interrupted("req-int-static-replay", Some("turn-a".to_string()));
        assert!(
            translator.retired_canceled_turns.iter().any(|retired| {
                retired
                    .message_ids
                    .iter()
                    .any(|message_id| message_id == "msg-static-replay")
            }),
            "the canceled static message id must be retired"
        );

        let init = translator.translate_frame(&system_init_frame("system-init-result-only-b"));
        assert!(
            init.iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. }))
        );
        let replayed = translator.translate_frame(&canceled_start);
        assert!(
            replayed.is_empty(),
            "the exact replay must be deduplicated before successor evidence mutation"
        );
        assert!(
            translator.retired_canceled_turns.iter().any(|retired| {
                retired.unowned_stream_guard
                    && retired
                        .message_ids
                        .iter()
                        .any(|message_id| message_id == "msg-static-replay")
            }),
            "the replay must not clear the static-id tombstone or continuation guard"
        );

        let late_snapshot = assistant_text_frame_for_optional_turn(
            "assistant-static-replay-late",
            "msg-static-replay",
            "canceled replay text",
            None,
        );
        assert!(
            translator.translate_frame(&late_snapshot).is_empty(),
            "the preserved tombstone must still reject the canceled snapshot"
        );
        assert!(!translator.emitted_assistant_text);

        let result_only = translator.translate_result(&result_only_success_for_turn(
            "turn-b",
            "result-only successor answer",
        ));
        assert_eq!(
            assistant_texts(&result_only),
            vec!["result-only successor answer".to_string()],
            "the deduplicated replay must not suppress result-only successor output"
        );
    }

    #[test]
    fn tagged_message_stop_does_not_open_successor_or_release_deferred_failure() {
        let mut translator = ClaudeEventTranslator::new();
        let _ = translator.open_turn(Some("turn-a".to_string()));
        translator.note_interrupt_started("req-int-stop".to_string());
        let mut first = error_result();
        first.user_message_uuid = Some("turn-a".to_string());
        first.user_message_uuids = vec!["turn-a".to_string()];
        let _ = translator.translate_result(&first);
        assert!(translator.has_deferred_result());

        let stop =
            stream_tool_frame_for_turn(serde_json::json!({"type": "message_stop"}), "turn-b");
        let stopped = translator.translate_frame(&stop);
        assert!(
            !stopped
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. })),
            "message_stop must not open the tagged successor: {stopped:?}"
        );
        assert!(
            !stopped
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "message_stop must not release the deferred failure: {stopped:?}"
        );
        assert!(translator.has_deferred_result());
        assert_eq!(translator.active_turn_id.as_deref(), None);
        assert_eq!(translator.tagged_turn_awaiting_init.as_deref(), None);

        let successor_output = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "successor output"},
            }),
            "turn-b",
        );
        let started = translator.translate_frame(&successor_output);
        assert!(
            started
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "actual successor output must still release the deferred failure: {started:?}"
        );
        assert!(
            started.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnStarted {
                    turn_id: Some(turn_id),
                    ..
                } if turn_id.as_str() == "turn-b"
            )),
            "actual successor output must still open B: {started:?}"
        );
    }

    #[test]
    fn boundary_miss_receipt_preserves_started_successor_tools_and_result_settlement() {
        let mut translator = ClaudeEventTranslator::new();
        let _ = translator.open_turn(Some("turn-b".to_string()));
        let tool_id = "toolu-boundary-miss-successor";
        let started = translator.translate_frame(&untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_start",
            "index": 4,
            "content_block": {
                "type": "tool_use",
                "id": tool_id,
                "name": "Bash",
                "input": {},
            },
        })));
        assert!(tool_event_has_turn(
            &started,
            tool_id,
            ToolCallStatus::Running,
            "turn-b"
        ));
        translator.note_interrupt_started("req-int-late-a".to_string());

        let receipt = translator
            .note_interrupted_with_target("req-int-late-a", InterruptionTarget::BoundaryMiss);
        assert!(
            receipt.is_empty(),
            "a known boundary miss must be a no-op rather than canceling B: {receipt:?}"
        );
        assert!(translator.turn_open);
        assert_eq!(translator.active_turn_id.as_deref(), Some("turn-b"));
        assert!(translator.tools.contains_key(tool_id));
        assert!(translator.stream_tool_indexes.contains_key(&4));
        assert!(translator.retired_canceled_turns.is_empty());

        let mut success = success_result();
        success.user_message_uuid = Some("turn-b".to_string());
        success.user_message_uuids = vec!["turn-b".to_string()];
        let completed = translator.translate_result(&success);
        assert!(
            completed.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnCompleted {
                    turn_id: Some(turn_id),
                    ..
                } if turn_id.as_str() == "turn-b"
            )),
            "the preserved successor must still complete normally: {completed:?}"
        );
        assert!(!translator.tools.contains_key(tool_id));
        assert!(translator.settled_tool_ids.contains(tool_id));
    }

    #[test]
    fn successor_evidence_is_reset_for_b_and_reestablished_by_c() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec![
            "turn-a".to_string(),
            "turn-b".to_string(),
            "turn-c".to_string(),
        ]);
        let _ = translator.open_turn(Some("turn-a".to_string()));
        translator.note_interrupt_started("req-int-a".to_string());
        let _ = translator.note_interrupted("req-int-a", Some("turn-a".to_string()));

        let b_start = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg-b", "role": "assistant", "content": []},
            }),
            "turn-b",
        );
        let _ = translator.translate_frame(&b_start);
        assert_eq!(translator.active_turn_id.as_deref(), Some("turn-b"));

        translator.note_interrupt_started("req-int-b".to_string());
        let mut b_result = error_result();
        b_result.user_message_uuid = Some("turn-b".to_string());
        b_result.user_message_uuids = vec!["turn-b".to_string()];
        let _ = translator.translate_result(&b_result);
        assert!(translator.pending_retirement().is_some_and(|retired| {
            retired.turn_id.as_deref() == Some("turn-b") && retired.unowned_stream_guard
        }));

        let late_b_start = stream_frame_with_uuid_for_optional_turn(
            "stream-fresh-late-b-start",
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg-b", "role": "assistant", "content": []},
            }),
            None,
        );
        assert!(
            translator.translate_frame(&late_b_start).is_empty(),
            "a fresh stream-frame UUID from B must not count as successor evidence"
        );
        assert!(translator.pending_retirement().is_some_and(|retired| {
            retired.turn_id.as_deref() == Some("turn-b") && retired.unowned_stream_guard
        }));

        let canceled_b = translator.note_interrupted("req-int-b", Some("turn-b".to_string()));
        assert!(
            canceled_b
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. }))
        );
        let c_init = translator.translate_frame(&system_init_frame("system-init-c"));
        assert!(
            c_init
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. }))
        );
        let c_start = untagged_stream_tool_frame(serde_json::json!({
            "type": "message_start",
            "message": {"id": "msg-c", "role": "assistant", "content": []},
        }));
        let _ = translator.translate_frame(&c_start);
        let c_delta = untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "c output"},
        }));
        let c_events = translator.translate_frame(&c_delta);
        assert_eq!(
            assistant_texts(&c_events),
            vec!["c output".to_string()],
            "C must establish successor evidence independently at its newer generation"
        );
    }

    #[test]
    fn untagged_error_binds_sole_prompt_to_pending_retirement_before_receipt() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("system-init-a"));
        let mut boundary = BTreeSet::new();
        boundary.insert("turn-a".to_string());
        translator.note_interrupt_started_with_boundary("req-int-a".to_string(), boundary);

        let mut early = error_result();
        early.user_message_uuid = None;
        early.user_message_uuids = Vec::new();
        let early_events = translator.translate_result(&early);
        assert!(
            !early_events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the untagged interrupted error must remain deferred: {early_events:?}"
        );
        assert!(
            translator
                .pending_retirement()
                .is_some_and(|retired| { retired.turn_id.as_deref() == Some("turn-a") })
        );

        let late_a = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "late a"},
            }),
            "turn-a",
        );
        assert!(
            translator.translate_frame(&late_a).is_empty(),
            "the still-queued unsettled UUID must not reauthorize A as a successor"
        );
        assert_eq!(translator.active_turn_id.as_deref(), None);
    }

    #[test]
    fn matching_trailing_result_clears_only_that_prompts_anonymous_fallback() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("system-init-a"));
        translator.note_interrupt_started("req-int-a".to_string());
        let _ = translator.note_interrupted("req-int-a", Some("turn-a".to_string()));

        let mut trailing_a = error_result();
        trailing_a.user_message_uuid = Some("turn-a".to_string());
        trailing_a.user_message_uuids = vec!["turn-a".to_string()];
        let trailing = translator.translate_result(&trailing_a);
        assert!(
            trailing.is_empty(),
            "the exact retired A result must stay suppressed: {trailing:?}"
        );
        assert!(
            translator.interruption_records.is_empty(),
            "the fully handled exact trailing result must drain A's interruption record"
        );

        translator.set_prompt_turn_ids(vec!["turn-b".to_string()]);
        let mut anonymous_b = error_result();
        anonymous_b.user_message_uuid = None;
        anonymous_b.user_message_uuids = Vec::new();
        let b_events = translator.translate_result(&anonymous_b);
        assert!(
            b_events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "A's handled interruption must not consume an anonymous B failure: {b_events:?}"
        );
    }

    #[test]
    fn boundary_miss_for_finished_a_preserves_b_deferred_failure_until_b_receipt() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("system-init-a"));
        let mut boundary_a = BTreeSet::new();
        boundary_a.insert("turn-a".to_string());
        translator.note_interrupt_started_with_boundary("req-int-a".to_string(), boundary_a);
        let mut success_a = success_result();
        success_a.user_message_uuid = Some("turn-a".to_string());
        success_a.user_message_uuids = vec!["turn-a".to_string()];
        let _ = translator.translate_result(&success_a);

        translator.set_prompt_turn_ids(vec!["turn-b".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("system-init-b"));
        let mut boundary_b = BTreeSet::new();
        boundary_b.insert("turn-b".to_string());
        translator.note_interrupt_started_with_boundary("req-int-b".to_string(), boundary_b);
        let mut error_b = error_result();
        error_b.user_message_uuid = Some("turn-b".to_string());
        error_b.user_message_uuids = vec!["turn-b".to_string()];
        let _ = translator.translate_result(&error_b);
        assert!(translator.has_deferred_result());

        let missed_a =
            translator.note_interrupted_with_target("req-int-a", InterruptionTarget::BoundaryMiss);
        assert!(
            missed_a.is_empty(),
            "A's boundary-miss receipt must not release B's deferred failure: {missed_a:?}"
        );
        assert!(translator.has_deferred_result());
        assert!(translator.take_released_deferred_result_turns().is_empty());

        let accepted_b = translator.note_interrupted_with_target(
            "req-int-b",
            InterruptionTarget::Explicit("turn-b".to_string()),
        );
        assert!(
            accepted_b
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "B's own receipt must convert the deferred result into cancellation: {accepted_b:?}"
        );
        assert!(
            !accepted_b
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. }))
        );
    }

    #[test]
    fn merged_result_with_retired_active_owner_still_cleans_surviving_prompts() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-b".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("system-init-merged"));
        let tool_id = "toolu-merged-b";
        let tool = translator
            .translate_frame(&assistant_tool_frame_for_turn(tool_id, "payload", "turn-b"));
        assert_eq!(tool_events(&tool), vec![ToolCallStatus::Running]);
        assert_eq!(translator.active_turn_id.as_deref(), Some("turn-b"));
        translator.note_interrupt_started("req-int-merged".to_string());
        let canceled = translator.note_interrupted("req-int-merged", Some("turn-b".to_string()));
        assert!(
            canceled
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. }))
        );
        assert!(!translator.tools.contains_key(tool_id));

        let mut merged = success_result();
        merged.user_message_uuid = Some("turn-b".to_string());
        merged.user_message_uuids = vec!["turn-a".to_string(), "turn-b".to_string()];
        let merged_events = translator.translate_result(&merged);
        assert!(
            merged_events.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnCompleted {
                    turn_id: Some(turn_id),
                    ..
                } if turn_id.as_str() == "turn-a"
            )),
            "the surviving A portion must not be discarded with retired B: {merged_events:?}"
        );
    }

    #[test]
    fn evicted_tombstone_does_not_authorize_stale_failure_into_unowned_successor() {
        let mut translator = ClaudeEventTranslator::new();
        for generation in 0..5 {
            let turn_id = format!("turn-stale-{generation}");
            let request_id = format!("req-int-stale-{generation}");
            let _ = translator.open_turn(Some(turn_id.clone()));
            translator.note_interrupt_started(request_id.clone());
            let _ = translator.note_interrupted(&request_id, Some(turn_id));
        }
        assert_eq!(
            translator.retired_canceled_turns.len(),
            MAX_RETIRED_CANCELED_TURNS
        );
        translator.set_prompt_turn_ids(vec!["turn-b".to_string()]);
        let init = translator.translate_frame(&system_init_frame("system-init-unowned-b"));
        assert!(
            init.iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. }))
        );
        assert!(translator.turn_open);
        assert_eq!(translator.active_turn_id.as_deref(), None);

        let mut stale_a = error_result();
        stale_a.user_message_uuid = Some("turn-stale-0".to_string());
        stale_a.user_message_uuids = vec!["turn-stale-0".to_string()];
        let stale_events = translator.translate_result(&stale_a);
        assert!(
            !stale_events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the evicted stale UUID must not fail B's unowned boundary: {stale_events:?}"
        );
        assert!(translator.turn_open);
        assert_eq!(translator.active_turn_id.as_deref(), None);

        let b_output = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "b output"},
            }),
            "turn-b",
        );
        let b_events = translator.translate_frame(&b_output);
        assert_eq!(
            assistant_texts(&b_events),
            vec!["b output".to_string()],
            "the live successor must remain usable after the stale result is rejected"
        );
        assert_eq!(translator.active_turn_id.as_deref(), Some("turn-b"));

        let tool_id = "toolu-evicted-stale-b";
        let b_tool = translator
            .translate_frame(&assistant_tool_frame_for_turn(tool_id, "payload", "turn-b"));
        assert_eq!(tool_events(&b_tool), vec![ToolCallStatus::Running]);
        assert!(tool_event_has_turn(
            &b_tool,
            tool_id,
            ToolCallStatus::Running,
            "turn-b"
        ));

        let mut b_result = success_result();
        b_result.user_message_uuid = Some("turn-b".to_string());
        b_result.user_message_uuids = vec!["turn-b".to_string()];
        let b_result_events = translator.translate_result(&b_result);
        assert!(
            b_result_events.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnCompleted {
                    turn_id: Some(turn_id),
                    ..
                } if turn_id.as_str() == "turn-b"
            )),
            "B's own result must still complete after the rejected stale failure: {b_result_events:?}"
        );
        assert!(!translator.tools.contains_key(tool_id));
        assert!(translator.settled_tool_ids.contains(tool_id));
    }

    #[test]
    fn fresh_frame_uuid_replaying_retired_message_start_cannot_clear_tombstone() {
        let mut translator = ClaudeEventTranslator::new();
        let _ = translator.open_turn(Some("turn-a".to_string()));
        let first_start = stream_frame_with_uuid_for_optional_turn(
            "stream-retired-message-first",
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg-retired-replay", "role": "assistant", "content": []},
            }),
            None,
        );
        let _ = translator.translate_frame(&first_start);
        translator.note_interrupt_started("req-int-retired-replay".to_string());
        let _ = translator.note_interrupted("req-int-retired-replay", Some("turn-a".to_string()));

        let init = translator.translate_frame(&system_init_frame("system-init-replay-b"));
        assert!(
            init.iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. }))
        );
        let replayed_start = stream_frame_with_uuid_for_optional_turn(
            "stream-retired-message-fresh-frame",
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg-retired-replay", "role": "assistant", "content": []},
            }),
            None,
        );
        let replayed = translator.translate_frame(&replayed_start);
        assert!(
            replayed.is_empty(),
            "a fresh frame UUID must not authorize reuse of the retired message id: {replayed:?}"
        );
        assert!(
            translator.retired_canceled_turns.iter().any(|retired| {
                retired.unowned_stream_guard
                    && retired
                        .message_ids
                        .iter()
                        .any(|message_id| message_id == "msg-retired-replay")
            }),
            "the retired message id tombstone and successor guard must survive the replay"
        );

        let late_snapshot = assistant_text_frame_for_optional_turn(
            "assistant-retired-replay-late",
            "msg-retired-replay",
            "retired replay text",
            None,
        );
        assert!(
            translator.translate_frame(&late_snapshot).is_empty(),
            "the preserved tombstone must continue rejecting the retired assistant snapshot"
        );
    }

    #[test]
    fn untagged_error_infers_sole_interrupt_boundary_prompt_despite_queue_successor() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-b".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("system-init-boundary-owner"));
        let mut boundary = BTreeSet::new();
        boundary.insert("turn-a".to_string());
        translator.note_interrupt_started_with_boundary("req-int-owner".to_string(), boundary);

        let mut early = error_result();
        early.user_message_uuid = None;
        early.user_message_uuids = Vec::new();
        let events = translator.translate_result(&early);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the untagged error must defer instead of failing before receipt correlation: {events:?}"
        );
        let deferred = translator
            .interruption_records
            .iter()
            .find_map(|interruption| interruption.deferred_result.as_ref())
            .expect("the boundary error must be deferred");
        assert_eq!(deferred.owner_turns, vec!["turn-a".to_string()]);
        assert_eq!(deferred.settlement_turns, vec!["turn-a".to_string()]);
        assert!(
            deferred
                .eligible_interrupt_request_ids
                .contains("req-int-owner")
        );
    }

    #[test]
    fn untagged_trailing_error_is_consumed_by_canceled_prompt_fallback() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("system-init-anonymous-fallback"));
        translator.note_interrupt_started("req-int-anonymous-fallback".to_string());
        let canceled =
            translator.note_interrupted("req-int-anonymous-fallback", Some("turn-a".to_string()));
        assert!(
            canceled
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. }))
        );

        let mut trailing = error_result();
        trailing.user_message_uuid = None;
        trailing.user_message_uuids = Vec::new();
        let events = translator.translate_result(&trailing);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the anonymous trailing error belongs to canceled A until a successor exists: {events:?}"
        );
        assert!(
            translator.interruption_records.is_empty(),
            "consuming the anonymous trailing result must drain the interruption record"
        );
    }

    #[test]
    fn later_interrupt_request_cannot_claim_deferred_failure_after_first_rejection() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-b".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("system-init-multi-request"));
        let mut first_boundary = BTreeSet::new();
        first_boundary.insert("turn-a".to_string());
        translator.note_interrupt_started_with_boundary(
            "req-int-first-deferral".to_string(),
            first_boundary,
        );
        let mut first = error_result();
        first.user_message_uuid = Some("turn-a".to_string());
        first.user_message_uuids = vec!["turn-a".to_string()];
        let deferred = translator.translate_result(&first);
        assert!(
            !deferred
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the first error must initially wait for its own interrupt receipt: {deferred:?}"
        );

        let mut second_boundary = BTreeSet::new();
        second_boundary.insert("turn-a".to_string());
        second_boundary.insert("turn-b".to_string());
        translator.note_interrupt_started_with_boundary(
            "req-int-second-deferral".to_string(),
            second_boundary,
        );
        let released = translator.note_interrupt_failed("req-int-first-deferral");
        assert!(
            released
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the later request must not keep the first request's failure deferred: {released:?}"
        );
        assert!(!translator.has_deferred_result());
        assert_eq!(
            translator.take_released_deferred_result_turns(),
            vec!["turn-a".to_string()]
        );
    }

    #[test]
    fn merged_result_touching_retired_owner_does_not_close_unowned_successor() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec![
            "turn-a".to_string(),
            "turn-b".to_string(),
            "turn-c".to_string(),
        ]);
        let _ = translator.translate_frame(&system_init_frame("system-init-merged-open"));
        let owned_b = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg-merged-owner-b", "role": "assistant", "content": []},
            }),
            "turn-b",
        );
        let _ = translator.translate_frame(&owned_b);
        assert_eq!(translator.active_turn_id.as_deref(), Some("turn-b"));
        translator.note_interrupt_started("req-int-merged-open".to_string());
        let _ = translator.note_interrupted("req-int-merged-open", Some("turn-b".to_string()));

        let successor_init = translator.translate_frame(&system_init_frame("system-init-open-c"));
        assert!(
            successor_init
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. }))
        );
        assert!(translator.turn_open);
        assert_eq!(translator.active_turn_id.as_deref(), None);

        let mut merged = success_result();
        merged.user_message_uuid = Some("turn-b".to_string());
        merged.user_message_uuids = vec!["turn-a".to_string(), "turn-b".to_string()];
        let events = translator.translate_result(&merged);
        assert!(
            events.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnCompleted {
                    turn_id: Some(turn_id),
                    ..
                } if turn_id.as_str() == "turn-a"
            )),
            "the surviving merged A portion must still complete: {events:?}"
        );
        assert!(
            translator.turn_open,
            "the merged retired result must not close C's open generation"
        );
        assert_eq!(translator.active_turn_id.as_deref(), None);

        let c_output = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "c output"},
            }),
            "turn-c",
        );
        let c_events = translator.translate_frame(&c_output);
        assert_eq!(
            assistant_texts(&c_events),
            vec!["c output".to_string()],
            "C must remain the live generation after the merged result is cleaned up"
        );
    }

    #[test]
    fn untagged_result_settles_anonymous_tools_from_closing_generation() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("system-init-anonymous-tools"));
        let tool_id = "toolu-anonymous-closing-generation";
        let started = translator.translate_frame(&assistant_tool_frame_for_optional_turn(
            tool_id, "payload", None,
        ));
        assert_eq!(tool_events(&started), vec![ToolCallStatus::Running]);
        assert!(translator.tools.contains_key(tool_id));

        let mut result = success_result();
        result.user_message_uuid = None;
        result.user_message_uuids = Vec::new();
        let events = translator.translate_result(&result);
        assert!(
            events.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnCompleted {
                    turn_id: Some(turn_id),
                    ..
                } if turn_id.as_str() == "turn-a"
            )),
            "the untagged result must still correlate to the sole prompt: {events:?}"
        );
        assert!(
            !translator.tools.contains_key(tool_id),
            "the closing generation's anonymous tool must be settled"
        );
        assert!(translator.settled_tool_ids.contains(tool_id));
    }

    #[test]
    fn result_first_deferred_failure_retains_permission_tool_ownership() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-b".to_string()]);
        let _ =
            translator.translate_frame(&system_init_frame("system-init-result-first-permission"));
        let tool_id = "toolu-result-first-permission-a";
        let started = translator
            .translate_frame(&assistant_tool_frame_for_turn(tool_id, "payload", "turn-a"));
        assert_eq!(tool_events(&started), vec![ToolCallStatus::Running]);
        let mut boundary = BTreeSet::new();
        boundary.insert("turn-a".to_string());
        translator.note_interrupt_started_with_boundary(
            "req-int-result-first-permission".to_string(),
            boundary,
        );
        let mut result = error_result();
        result.user_message_uuid = Some("turn-a".to_string());
        result.user_message_uuids = vec!["turn-a".to_string()];
        let events = translator.translate_result(&result);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the result-first failure must be deferred: {events:?}"
        );
        assert!(!translator.tools.contains_key(tool_id));

        let scope_a = translator
            .interruption_tool_scope(&InterruptionTarget::Explicit("turn-a".to_string()))
            .expect("explicit permission scope");
        assert!(
            scope_a.iter().any(|id| id == tool_id),
            "the deferred result must carry A's tool ownership for permission cleanup: {scope_a:?}"
        );
        let scope_b = translator
            .interruption_tool_scope(&InterruptionTarget::Explicit("turn-b".to_string()))
            .expect("other explicit permission scope");
        assert!(
            !scope_b.iter().any(|id| id == tool_id),
            "B's interruption must not claim A's deferred permission tool: {scope_b:?}"
        );
    }

    #[test]
    fn repeated_receipt_and_exact_result_cycles_without_init_do_not_grow_records() {
        let mut translator = ClaudeEventTranslator::new();
        for cycle in 0..8 {
            let turn_id = format!("turn-cycle-{cycle}");
            let request_id = format!("req-int-cycle-{cycle}");
            translator.note_turn_boundary_opened();
            translator.turn_open = true;
            translator.active_turn_id = Some(turn_id.clone());
            translator.note_interrupt_started(request_id.clone());
            let canceled = translator.note_interrupted(&request_id, Some(turn_id.clone()));
            assert!(
                canceled
                    .iter()
                    .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
                "cycle {cycle} must accept its cancellation"
            );

            let mut trailing = error_result();
            trailing.user_message_uuid = Some(turn_id.clone());
            trailing.user_message_uuids = vec![turn_id.clone()];
            let events = translator.translate_result(&trailing);
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
                "cycle {cycle} trailing result must remain cancellation evidence: {events:?}"
            );
            assert!(
                translator.interruption_records.is_empty(),
                "cycle {cycle} must drain its fully handled interruption record without init"
            );
        }
        assert!(
            translator.retired_canceled_turns.len() <= MAX_RETIRED_CANCELED_TURNS,
            "retirement evidence must remain independently bounded"
        );
    }

    #[test]
    fn anonymous_tools_settle_by_canceled_generation_after_tagged_ownership_and_suppressed_result()
    {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("system-init-anonymous-generation"));
        let first_tool_id = "toolu-anonymous-before-tag-a";
        let started = translator.translate_frame(&assistant_tool_frame_for_optional_turn(
            first_tool_id,
            "payload",
            None,
        ));
        assert_eq!(tool_events(&started), vec![ToolCallStatus::Running]);
        let generation = translator.turn_generation;
        let _ = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-establish-a",
            "msg-establish-a",
            "A owns this generation",
            "turn-a",
        ));
        assert_eq!(translator.active_turn_id.as_deref(), Some("turn-a"));

        translator.note_interrupt_started("req-int-anonymous-generation".to_string());
        let canceled =
            translator.note_interrupted("req-int-anonymous-generation", Some("turn-a".to_string()));
        assert!(
            canceled.iter().any(|event| matches!(
                event,
                AgentStreamEvent::Timeline { item, .. }
                    if matches!(
                        &**item,
                        AgentTimelineItem::ToolCall {
                            call_id,
                            status: ToolCallStatus::Canceled,
                            ..
                        } if call_id.as_str() == first_tool_id
                    )
            )),
            "the explicit A receipt must settle the anonymous tool from A's generation: {canceled:?}"
        );
        assert!(!translator.tools.contains_key(first_tool_id));

        let late_tool_id = "toolu-late-discovered-anonymous-a";
        translator.tools.insert(
            late_tool_id.to_string(),
            ToolEntry {
                name: "Write".to_string(),
                input: BTreeMap::new(),
                partial_json: String::new(),
                turn_id: None,
                generation,
            },
        );
        translator.set_prompt_turn_ids(Vec::new());
        let mut trailing = error_result();
        trailing.user_message_uuid = Some("turn-a".to_string());
        trailing.user_message_uuids = vec!["turn-a".to_string()];
        let trailing_events = translator.translate_result(&trailing);
        assert!(
            trailing_events.iter().any(|event| matches!(
                event,
                AgentStreamEvent::Timeline { item, .. }
                    if matches!(
                        &**item,
                        AgentTimelineItem::ToolCall {
                            call_id,
                            status: ToolCallStatus::Canceled,
                            ..
                        } if call_id.as_str() == late_tool_id
                    )
            )),
            "the suppressed exact trailing result must still clean up A-generation anonymous tools: {trailing_events:?}"
        );
        assert!(
            !trailing_events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the exact trailing result must remain suppressed as cancellation evidence: {trailing_events:?}"
        );
        assert!(!translator.tools.contains_key(late_tool_id));
        assert!(translator.settled_tool_ids.contains(late_tool_id));
        assert!(translator.interruption_records.is_empty());
        assert_eq!(
            translator.take_result_cleanup_tool_ids(),
            vec![late_tool_id.to_string()],
            "the suppressed trailing result must expose its generation-scoped cleanup IDs to the session"
        );
        assert!(
            translator.take_result_cleanup_tool_ids().is_empty(),
            "cleanup IDs must drain exactly once"
        );
    }

    #[test]
    fn retired_message_ids_reject_stale_tagged_stream_and_snapshot_but_allow_successor_reuse() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec![
            "turn-a".to_string(),
            "turn-b".to_string(),
            "turn-c".to_string(),
        ]);
        let _ = translator.translate_frame(&system_init_frame("system-init-retired-tagged-id"));
        let retired_message_id = "msg-retired-merged-generation";
        let initial = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-retired-source",
            retired_message_id,
            "retired merged output",
            "turn-b",
        ));
        assert_eq!(
            assistant_texts(&initial),
            vec!["retired merged output".to_string()]
        );
        translator.note_interrupt_started("req-int-retire-tagged-id".to_string());
        let _ = translator.note_interrupted("req-int-retire-tagged-id", Some("turn-b".to_string()));

        let successor_start = translator.translate_frame(&stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg-successor-c", "role": "assistant", "content": []},
            }),
            "turn-c",
        ));
        assert!(
            successor_start
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. })),
            "tagged C output must establish the successor generation: {successor_start:?}"
        );
        assert_eq!(translator.active_turn_id.as_deref(), Some("turn-c"));

        let stale_stream = translator.translate_frame(&stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "message_start",
                "message": {"id": retired_message_id, "role": "assistant", "content": []},
            }),
            "turn-a",
        ));
        assert!(
            stale_stream.is_empty(),
            "queue membership for A must not authorize reuse of B's retired message ID: {stale_stream:?}"
        );
        assert!(
            !translator
                .assembler
                .messages
                .contains_key(retired_message_id),
            "the rejected stale tagged stream must not reach the assembler"
        );
        assert_eq!(translator.active_turn_id.as_deref(), Some("turn-c"));
        let stale_snapshot = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-stale-tagged-a",
            retired_message_id,
            "stale tagged snapshot",
            "turn-a",
        ));
        assert!(
            stale_snapshot.is_empty(),
            "the assistant snapshot path must apply the same retired-ID check: {stale_snapshot:?}"
        );

        let successor_reuse = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-successor-reuses-id",
            retired_message_id,
            "valid successor reuse",
            "turn-c",
        ));
        assert_eq!(
            assistant_texts(&successor_reuse),
            vec!["valid successor reuse".to_string()],
            "only valid successor ownership may reuse the retired message ID"
        );
    }

    #[test]
    fn evicted_merged_tombstone_does_not_make_old_result_member_of_successor_generation() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-b".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("system-init-eviction-source"));
        let _ = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-evidence-b",
            "msg-evidence-b",
            "B owns the merged generation",
            "turn-b",
        ));
        translator.note_interrupt_started("req-int-evict-source".to_string());
        let _ = translator.note_interrupted("req-int-evict-source", Some("turn-b".to_string()));
        let retired_generation = translator
            .retired_canceled_turns
            .iter()
            .find(|retired| retired.turn_id.as_deref() == Some("turn-b"))
            .map(|retired| retired.generation)
            .expect("B retirement");

        for cycle in 0..MAX_RETIRED_CANCELED_TURNS {
            let turn_id = format!("turn-evict-{cycle}");
            let request_id = format!("req-int-evict-{cycle}");
            translator.set_prompt_turn_ids(vec!["turn-a".to_string(), turn_id.clone()]);
            let _ = translator.open_turn(Some(turn_id.clone()));
            translator.note_interrupt_started(request_id.clone());
            let _ = translator.note_interrupted(&request_id, Some(turn_id));
        }
        assert!(
            !translator.retired_canceled_turns.iter().any(|retired| {
                retired.turn_id.as_deref() == Some("turn-b")
                    && retired.generation == retired_generation
            }),
            "the setup must evict B's bounded tombstone"
        );

        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-c".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("system-init-evicted-successor-c"));
        let c_tool_id = "toolu-evicted-successor-c";
        let c_tool = translator.translate_frame(&assistant_tool_frame_for_optional_turn(
            c_tool_id, "payload", None,
        ));
        assert_eq!(tool_events(&c_tool), vec![ToolCallStatus::Running]);
        let mut merged_result = success_result();
        merged_result.user_message_uuid = Some("turn-b".to_string());
        merged_result.user_message_uuids = vec!["turn-a".to_string(), "turn-b".to_string()];
        let events = translator.translate_result(&merged_result);
        assert!(
            events.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnCompleted {
                    turn_id: Some(turn_id),
                    ..
                } if turn_id.as_str() == "turn-a"
            )),
            "the old merged result may complete surviving A only: {events:?}"
        );
        assert!(
            !events.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnCompleted {
                    turn_id: Some(turn_id),
                    ..
                } if turn_id.as_str() == "turn-c"
            )),
            "the evicted merged result must not complete successor C: {events:?}"
        );
        assert!(translator.turn_open);
        assert!(translator.tools.contains_key(c_tool_id));
        assert!(!translator.settled_tool_ids.contains(c_tool_id));
    }

    #[test]
    fn settled_prompt_cycles_prune_consumed_ownership_and_generation_replay_state() {
        let mut translator = ClaudeEventTranslator::new();
        for cycle in 0..(MAX_OWNERSHIP_CONSUMED_REPLAY_TURNS + 8) {
            let turn_id = format!("turn-settled-{cycle}");
            translator.set_prompt_turn_ids(vec![turn_id.clone()]);
            let _ = translator
                .translate_frame(&system_init_frame(&format!("system-init-settled-{cycle}")));
            let mut result = success_result();
            result.user_message_uuid = Some(turn_id.clone());
            result.user_message_uuids = vec![turn_id.clone()];
            let events = translator.translate_result(&result);
            assert!(
                events.iter().any(|event| matches!(
                    event,
                    AgentStreamEvent::TurnCompleted {
                        turn_id: Some(completed_turn),
                        ..
                    } if completed_turn.as_str() == turn_id.as_str()
                )),
                "cycle {cycle} must complete its prompt: {events:?}"
            );
            translator.set_prompt_turn_ids(Vec::new());
            assert!(
                !translator.ownership_consumed_turn_ids.contains(&turn_id),
                "settled prompt {turn_id} must not remain in consumed ownership state"
            );
            assert!(
                translator.ownership_consumed_turn_ids.len() <= MAX_OWNERSHIP_CONSUMED_REPLAY_TURNS,
                "consumed ownership IDs must stay bounded"
            );
        }
        assert!(translator.ownership_consumed_turn_ids.is_empty());
        assert!(translator.ownership_consumed_turn_order.is_empty());
        assert!(
            translator.prompt_generation_memberships.len() <= MAX_GENERATION_MEMBERSHIP_REPLAYS,
            "generation replay membership must stay bounded"
        );
    }

    #[test]
    fn old_deferred_receipt_does_not_rearm_guard_against_established_successor_stream() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec![
            "turn-a".to_string(),
            "turn-b".to_string(),
            "turn-c".to_string(),
        ]);
        let _ = translator.translate_frame(&system_init_frame("system-init-old-ab"));
        let _ = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-old-b",
            "msg-old-b",
            "B owns the old merged generation",
            "turn-b",
        ));
        translator.note_interrupt_started("req-int-old-ab".to_string());

        let successor_init = translator.translate_frame(&system_init_frame("system-init-c-stream"));
        assert!(
            successor_init
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. }))
        );
        let c_start = untagged_stream_tool_frame(serde_json::json!({
            "type": "message_start",
            "message": {"id": "msg-c-established", "role": "assistant", "content": []},
        }));
        let _ = translator.translate_frame(&c_start);

        let mut merged_failure = error_result();
        merged_failure.user_message_uuid = Some("turn-b".to_string());
        merged_failure.user_message_uuids = vec!["turn-a".to_string(), "turn-b".to_string()];
        let deferred = translator.translate_result(&merged_failure);
        assert!(
            !deferred
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the old merged failure must be deferred for its receipt: {deferred:?}"
        );
        assert!(translator.has_deferred_result());

        let receipt = translator.note_interrupted_with_target(
            "req-int-old-ab",
            InterruptionTarget::Explicit("turn-a".to_string()),
        );
        assert!(
            receipt
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "the eligible old deferred receipt must still be accepted: {receipt:?}"
        );
        assert!(
            translator.retired_canceled_turns.iter().any(|retired| {
                retired.turn_id.as_deref() == Some("turn-a") && !retired.unowned_stream_guard
            }),
            "the old receipt tombstone must not rearm a guard against C's established stream"
        );

        let c_delta = untagged_stream_tool_frame(serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "c continues"},
        }));
        let c_events = translator.translate_frame(&c_delta);
        assert_eq!(
            assistant_texts(&c_events),
            vec!["c continues".to_string()],
            "C's untagged continuation must survive the old receipt tombstone"
        );
    }

    #[test]
    fn mixed_old_and_current_result_does_not_close_or_sweep_successor_generation() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec![
            "turn-a".to_string(),
            "turn-b".to_string(),
            "turn-c".to_string(),
        ]);
        let _ = translator.translate_frame(&system_init_frame("system-init-mixed-old"));
        let _ = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-mixed-b",
            "msg-mixed-b",
            "B owns the old generation",
            "turn-b",
        ));
        translator.note_interrupt_started("req-int-mixed-b".to_string());
        let _ = translator.note_interrupted("req-int-mixed-b", Some("turn-b".to_string()));

        let _ = translator.translate_frame(&system_init_frame("system-init-mixed-c"));
        let c_tool_id = "toolu-mixed-anonymous-c";
        let c_tool = translator.translate_frame(&assistant_tool_frame_for_optional_turn(
            c_tool_id, "payload", None,
        ));
        assert_eq!(tool_events(&c_tool), vec![ToolCallStatus::Running]);
        let _ = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-mixed-c",
            "msg-mixed-c",
            "C owns the current generation",
            "turn-c",
        ));
        assert_eq!(translator.active_turn_id.as_deref(), Some("turn-c"));

        let mut mixed = success_result();
        mixed.user_message_uuid = Some("turn-c".to_string());
        mixed.user_message_uuids = vec!["turn-a".to_string(), "turn-c".to_string()];
        let transition = translator.classify_result(&mixed);
        assert_eq!(
            transition.settlement_turns,
            vec!["turn-a".to_string(), "turn-c".to_string()],
            "the authoritative plural list must settle both explicitly consumed prompts"
        );
        assert!(
            !transition.closes_open_generation,
            "conflicting old-A/current-C generation evidence must reject the active-tag close shortcut"
        );
        let events = translator.translate_result(&mixed);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCompleted { .. })),
            "the consumed portions may still settle independently: {events:?}"
        );
        assert!(translator.turn_open);
        assert_eq!(translator.active_turn_id.as_deref(), Some("turn-c"));
        assert!(
            translator.tools.contains_key(c_tool_id),
            "the conflicting result must not sweep C's anonymous tool as a side effect"
        );
        assert!(!translator.settled_tool_ids.contains(c_tool_id));
    }

    #[test]
    fn stale_tagged_stream_delta_without_message_id_is_rejected_before_assembly() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec![
            "turn-a".to_string(),
            "turn-b".to_string(),
            "turn-c".to_string(),
        ]);
        let _ = translator.translate_frame(&system_init_frame("system-init-stale-a"));
        let _ = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-stale-generation-b",
            "msg-stale-generation-b",
            "B owns the old generation",
            "turn-b",
        ));
        translator.note_interrupt_started("req-int-stale-b".to_string());
        let _ = translator.note_interrupted("req-int-stale-b", Some("turn-b".to_string()));

        let c_start = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "msg-live-c", "role": "assistant", "content": []},
            }),
            "turn-c",
        );
        let started = translator.translate_frame(&c_start);
        assert!(
            started
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. })),
            "tagged C output must establish the live generation: {started:?}"
        );
        assert_eq!(translator.active_turn_id.as_deref(), Some("turn-c"));

        let stale_delta = stream_tool_frame_for_turn(
            serde_json::json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "text_delta", "text": "stale a delta"},
            }),
            "turn-a",
        );
        let rejected = translator.translate_frame(&stale_delta);
        assert!(
            rejected.is_empty(),
            "A is recorded in the old generation even without an embedded message ID: {rejected:?}"
        );
        assert!(
            translator
                .assembler
                .messages
                .get("msg-live-c")
                .is_some_and(|message| message.blocks.is_empty()),
            "the stale continuation must not mutate C's assembler state"
        );
        assert!(!translator.stream_tool_indexes.contains_key(&0));
        assert_eq!(translator.active_turn_id.as_deref(), Some("turn-c"));
    }

    #[test]
    fn large_merged_result_refresh_prunes_idle_consumed_and_generation_state() {
        let mut translator = ClaudeEventTranslator::new();
        let turn_ids = (0..(MAX_OWNERSHIP_CONSUMED_REPLAY_TURNS + 8))
            .map(|index| format!("turn-large-{index}"))
            .collect::<Vec<_>>();
        translator.set_prompt_turn_ids(turn_ids.clone());
        let _ = translator.translate_frame(&system_init_frame("system-init-large-merged"));
        let owner = turn_ids.last().expect("large merged owner").clone();
        let _ = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-large-merged-owner",
            "msg-large-merged-owner",
            "the last prompt owns the merged generation",
            &owner,
        ));
        assert!(
            translator.prompt_generation_memberships.len() > MAX_GENERATION_MEMBERSHIP_REPLAYS,
            "the setup must exceed the generation replay bound"
        );

        let mut merged = success_result();
        merged.user_message_uuid = Some(owner.clone());
        merged.user_message_uuids = turn_ids.clone();
        let events = translator.translate_result(&merged);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCompleted { .. })),
            "the large merged result must settle normally: {events:?}"
        );
        assert!(
            translator.ownership_consumed_turn_ids.len() > MAX_OWNERSHIP_CONSUMED_REPLAY_TURNS,
            "the pre-refresh snapshot must still cover the consumed merged prompts"
        );

        translator.set_prompt_turn_ids(Vec::new());
        assert!(
            translator.ownership_consumed_turn_ids.is_empty(),
            "refreshing the settled queue must prune consumed ownership immediately"
        );
        assert!(
            translator.prompt_generation_memberships.len() <= MAX_GENERATION_MEMBERSHIP_REPLAYS,
            "generation membership must remain bounded while the session is idle"
        );
    }

    #[test]
    fn deferred_rejection_and_successor_release_expose_permission_cleanup_ids() {
        fn fixture() -> ClaudeEventTranslator {
            let mut translator = ClaudeEventTranslator::new();
            translator.set_prompt_turn_ids(vec!["turn-test".to_string()]);
            let _ = translator.translate_frame(&system_init_frame("system-init-release"));
            let tool = translator
                .translate_frame(&assistant_tool_frame("toolu-deferred-release", "payload"));
            assert_eq!(tool_events(&tool), vec![ToolCallStatus::Running]);
            translator.note_interrupt_started("req-int-release".to_string());
            let mut failure = error_result();
            failure.user_message_uuid = Some("turn-test".to_string());
            failure.user_message_uuids = vec!["turn-test".to_string()];
            let deferred = translator.translate_result(&failure);
            assert!(translator.has_deferred_result());
            assert!(
                !deferred
                    .iter()
                    .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
                "the interrupted result must remain deferred: {deferred:?}"
            );
            translator
        }

        let mut rejected = fixture();
        let failure = rejected.note_interrupt_failed("req-int-release");
        assert!(
            failure
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "rejection must release the deferred failure: {failure:?}"
        );
        assert_eq!(
            rejected.take_result_cleanup_tool_ids(),
            vec!["toolu-deferred-release".to_string()],
            "rejection must expose the deferred tool IDs for permission resolution"
        );

        let mut successor = fixture();
        let released = successor.open_turn(Some("turn-successor".to_string()));
        let failure_index = released
            .iter()
            .position(|event| matches!(event, AgentStreamEvent::TurnFailed { .. }))
            .expect("successor release must include the deferred failure");
        let started_index = released
            .iter()
            .position(|event| matches!(event, AgentStreamEvent::TurnStarted { .. }))
            .expect("successor release must include the successor start");
        assert!(
            failure_index < started_index,
            "the deferred failure must be visible before successor output opens: {released:?}"
        );
        assert_eq!(
            successor.take_result_cleanup_tool_ids(),
            vec!["toolu-deferred-release".to_string()],
            "successor release must expose the deferred tool IDs for permission resolution"
        );
    }

    #[test]
    fn untagged_trailing_failure_uses_canceled_generation_for_late_anonymous_cleanup() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("system-init-trailing"));
        let _ = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-trailing-a",
            "msg-trailing-a",
            "A output",
            "turn-a",
        ));
        translator.note_interrupt_started("req-int-trailing".to_string());
        let _ = translator.note_interrupted("req-int-trailing", Some("turn-a".to_string()));
        let canceled_generation = translator
            .retired_canceled_turns
            .last()
            .expect("A receipt must leave canceled generation evidence")
            .generation;
        translator.tools.insert(
            "toolu-late-anonymous".to_string(),
            ToolEntry {
                name: "Write".to_string(),
                input: BTreeMap::new(),
                partial_json: String::new(),
                turn_id: None,
                generation: canceled_generation,
            },
        );

        let mut trailing = error_result();
        trailing.user_message_uuid = None;
        trailing.user_message_uuids = Vec::new();
        let events = translator.translate_result(&trailing);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the accepted interruption must suppress the trailing failure: {events:?}"
        );
        assert!(
            translator.settled_tool_ids.contains("toolu-late-anonymous"),
            "the matched cancellation generation must settle the late anonymous tool"
        );
        assert_eq!(
            translator.take_result_cleanup_tool_ids(),
            vec!["toolu-late-anonymous".to_string()],
            "the late anonymous tool must be returned for permission resolution"
        );
    }

    #[test]
    fn singular_hint_does_not_create_generation_membership_for_unconsumed_prompt() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec![
            "turn-a".to_string(),
            "turn-b".to_string(),
            "turn-c".to_string(),
        ]);
        let _ = translator.translate_frame(&system_init_frame("system-init-hint"));
        let _ = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-hint-b",
            "msg-hint-b",
            "B output",
            "turn-b",
        ));
        let mut merged = success_result();
        merged.user_message_uuid = Some("turn-c".to_string());
        merged.user_message_uuids = vec!["turn-a".to_string(), "turn-b".to_string()];
        let transition = translator.classify_result(&merged);
        assert_eq!(
            transition.settlement_turns,
            vec!["turn-a".to_string(), "turn-b".to_string()]
        );
        let events = translator.translate_result(&merged);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCompleted { .. })),
            "the consumed old-generation prompts may settle: {events:?}"
        );
        assert!(
            translator.recorded_generation_for_turn("turn-c").is_none(),
            "the singular C hint must not become membership in the closed generation"
        );

        translator.set_prompt_turn_ids(vec!["turn-c".to_string()]);
        assert!(
            translator.tagged_turn_can_claim_ownership("turn-c"),
            "C must not inherit the closed generation from its singular result hint"
        );
        let successor = translator.open_tagged_successor_turn("turn-c".to_string());
        assert!(
            successor.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnStarted {
                    turn_id: Some(turn_id),
                    ..
                } if turn_id.as_str() == "turn-c"
            )),
            "C's first real tagged output must be able to open a successor generation: {successor:?}"
        );
    }

    #[test]
    fn explicit_empty_plural_list_is_authoritative_over_singular_hint() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-c".to_string()]);
        let mut result = success_result();
        result.user_message_uuid = Some("turn-c".to_string());
        result.user_message_uuids = Vec::new();
        result.user_message_uuids_present = true;
        let transition = translator.classify_result(&result);
        assert!(transition.all_consumed_turns.is_empty());
        assert!(transition.settlement_turns.is_empty());
        assert_eq!(transition.identity_turns, vec!["turn-c".to_string()]);
    }

    #[test]
    fn active_tagged_output_remains_authorized_after_queue_settlement() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-c".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("system-init-active-c"));
        let _ = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-active-c",
            "msg-active-c",
            "C output",
            "turn-c",
        ));
        assert_eq!(translator.active_turn_id.as_deref(), Some("turn-c"));
        translator.set_prompt_turn_ids(Vec::new());
        assert!(
            translator.tagged_turn_prompt_authorized("turn-c"),
            "the verified live owner must remain authorized independently of queue membership"
        );
        let delta = translator.translate_frame(&assistant_tool_frame_for_turn(
            "toolu-active-c-after-settlement",
            "payload",
            "turn-c",
        ));
        assert_eq!(
            tool_events(&delta),
            vec![ToolCallStatus::Running],
            "tagged C output must not be rejected merely because queue settlement removed C"
        );
    }

    #[test]
    fn queue_only_cancellations_do_not_create_unbounded_interruption_records() {
        let mut translator = ClaudeEventTranslator::new();
        for cycle in 0..24 {
            let turn_id = format!("turn-queue-{cycle}");
            let request_id = format!("req-int-queue-{cycle}");
            translator.set_prompt_turn_ids(vec![turn_id.clone()]);
            translator.note_interrupt_started(request_id.clone());
            let events = translator
                .note_interrupted_with_target(&request_id, InterruptionTarget::Explicit(turn_id));
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
                "the queue-only cancellation receipt must still be acknowledged: {events:?}"
            );
        }
        assert!(
            translator.interruption_records.is_empty(),
            "queue-only receipts without trailing results must not retain interruption records"
        );
    }

    #[test]
    fn conflicted_deferred_result_requires_exact_live_boundary_for_current_generation() {
        fn fixture() -> (ClaudeEventTranslator, String) {
            let mut translator = ClaudeEventTranslator::new();
            translator.set_prompt_turn_ids(vec![
                "turn-a".to_string(),
                "turn-b".to_string(),
                "turn-c".to_string(),
            ]);
            let _ = translator.translate_frame(&system_init_frame("system-init-conflict-old"));
            let _ = translator.translate_frame(&assistant_text_frame_for_turn(
                "assistant-conflict-b",
                "msg-conflict-b",
                "B owns the old generation",
                "turn-b",
            ));
            translator.note_interrupt_started("req-int-conflict-old-b".to_string());
            let _ =
                translator.note_interrupted("req-int-conflict-old-b", Some("turn-b".to_string()));

            let _ = translator.translate_frame(&system_init_frame("system-init-conflict-c"));
            let c_tool_id = "toolu-conflicted-live-c".to_string();
            let c_tool = translator.translate_frame(&assistant_tool_frame_for_optional_turn(
                &c_tool_id, "payload", None,
            ));
            assert_eq!(tool_events(&c_tool), vec![ToolCallStatus::Running]);
            let _ = translator.translate_frame(&assistant_text_frame_for_turn(
                "assistant-conflict-c",
                "msg-conflict-c",
                "C owns the live generation",
                "turn-c",
            ));
            assert_eq!(translator.active_turn_id.as_deref(), Some("turn-c"));

            translator.note_interrupt_started("req-int-conflicted".to_string());
            let mut conflicted = error_result();
            conflicted.user_message_uuid = Some("turn-a".to_string());
            conflicted.user_message_uuids = vec!["turn-c".to_string()];
            conflicted.user_message_uuids_present = true;
            let transition = translator.classify_result(&conflicted);
            assert!(
                transition.generation_conflict,
                "consumed live C plus old-generation A evidence must be preserved as a conflict"
            );
            assert_eq!(transition.source_generation, None);
            assert!(!transition.closes_open_generation);
            let deferred = translator.translate_result(&conflicted);
            assert!(
                !deferred
                    .iter()
                    .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
                "the conflicted failure must wait for receipt correlation: {deferred:?}"
            );
            assert!(translator.has_deferred_result());
            assert!(translator.turn_open);
            assert_eq!(translator.active_turn_id.as_deref(), Some("turn-c"));
            (translator, c_tool_id)
        }

        let (mut broad, broad_tool_id) = fixture();
        let broad_scope = broad
            .interruption_tool_scope_for_request(
                &InterruptionTarget::Unspecified,
                "req-int-conflicted",
            )
            .expect("a conflicted deferred result must produce a bounded broad tool scope");
        assert!(
            !broad_scope.iter().any(|tool_id| tool_id == &broad_tool_id),
            "a broad receipt must not resolve C's live anonymous permission scope: {broad_scope:?}"
        );
        let broad_receipt = broad
            .note_interrupted_with_target("req-int-conflicted", InterruptionTarget::Unspecified);
        assert!(
            broad_receipt
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "the eligible receipt may still suppress the deferred failure as cancellation: {broad_receipt:?}"
        );
        assert!(
            !broad_receipt
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the correlated deferred failure must remain suppressed: {broad_receipt:?}"
        );
        assert!(broad.turn_open);
        assert_eq!(broad.active_turn_id.as_deref(), Some("turn-c"));
        assert!(broad.tools.contains_key(&broad_tool_id));
        assert!(!broad.settled_tool_ids.contains(&broad_tool_id));
        assert!(
            !broad
                .retired_canceled_turns
                .iter()
                .any(|retired| { retired.turn_id.as_deref() == Some("turn-c") }),
            "the conflicted receipt must not retire C without an exact live-boundary match"
        );
        assert!(broad.retired_canceled_turns.len() <= MAX_RETIRED_CANCELED_TURNS);
        assert!(broad.canceled_tool_evidence.len() <= MAX_CANCELED_TOOL_EVIDENCE);

        let (mut exact, exact_tool_id) = fixture();
        let exact_target = InterruptionTarget::Explicit("turn-c".to_string());
        let exact_scope = exact
            .interruption_tool_scope_for_request(&exact_target, "req-int-conflicted")
            .expect("a conflicted deferred result must produce a bounded exact tool scope");
        assert!(
            exact_scope.iter().any(|tool_id| tool_id == &exact_tool_id),
            "an exact live-boundary receipt may resolve C's permission scope: {exact_scope:?}"
        );
        let exact_receipt = exact.note_interrupted_with_target("req-int-conflicted", exact_target);
        assert!(
            exact_receipt.iter().any(|event| matches!(
                event,
                AgentStreamEvent::Timeline { item, .. }
                    if matches!(
                        &**item,
                        AgentTimelineItem::ToolCall {
                            call_id,
                            status: ToolCallStatus::Canceled,
                            ..
                        } if call_id.as_str() == exact_tool_id.as_str()
                    )
            )),
            "the exact live-boundary receipt must clean C's scoped tool exactly once: {exact_receipt:?}"
        );
        assert!(
            !exact_receipt
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the exact receipt must still suppress the deferred failure: {exact_receipt:?}"
        );
        assert!(!exact.turn_open);
        assert_eq!(exact.active_turn_id.as_deref(), None);
        assert!(!exact.tools.contains_key(&exact_tool_id));
        assert!(exact.canceled_tool_evidence_contains(&exact_tool_id));
        assert!(
            exact.retired_canceled_turns.iter().any(|retired| {
                retired.turn_id.as_deref() == Some("turn-c")
                    && retired.generation == exact.turn_generation
            }),
            "the exact live-boundary receipt may retire C's current generation"
        );
        assert!(exact.retired_canceled_turns.len() <= MAX_RETIRED_CANCELED_TURNS);
    }

    #[test]
    fn still_queued_survivor_reconciles_preexisting_generation_membership() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-b".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("system-init-survivor-ab"));
        let tool_id = "toolu-survivor-b";
        let tool = translator
            .translate_frame(&assistant_tool_frame_for_turn(tool_id, "payload", "turn-b"));
        assert_eq!(tool_events(&tool), vec![ToolCallStatus::Running]);
        assert_eq!(
            translator.recorded_generation_for_turn("turn-a"),
            translator.recorded_generation_for_turn("turn-b"),
            "B's tagged ownership must initially place queued A in the same merged generation"
        );
        translator.note_interrupt_started("req-int-survivor-ab".to_string());
        let mut failure = error_result();
        failure.user_message_uuid = Some("turn-b".to_string());
        failure.user_message_uuids = vec!["turn-a".to_string(), "turn-b".to_string()];
        failure.user_message_uuids_present = true;
        let deferred = translator.translate_result(&failure);
        assert!(
            !deferred
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the merged failure must be deferred for the interrupt receipt: {deferred:?}"
        );
        assert!(translator.has_deferred_result());

        let survivors = vec!["turn-a".to_string()];
        let receipt = translator.note_interrupted_with_target_and_survivors(
            "req-int-survivor-ab",
            InterruptionTarget::Explicit("turn-b".to_string()),
            &survivors,
        );
        assert!(
            receipt
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "B's receipt must still be acknowledged: {receipt:?}"
        );
        assert!(
            !receipt
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the deferred failure must be converted into cancellation evidence: {receipt:?}"
        );
        assert_eq!(
            translator.take_result_cleanup_tool_ids(),
            vec![tool_id.to_string()],
            "the deferred terminal tool must remain available for permission resolution"
        );
        assert!(
            !translator
                .prompt_generation_memberships
                .contains_key("turn-a"),
            "A's inherited old-generation membership must be reconciled because it survived in still_queued"
        );
        assert!(
            !translator.ownership_consumed_turn_ids.contains("turn-a"),
            "A must not be consumed by the canceled merged generation"
        );
        assert!(
            translator
                .prompt_generation_memberships
                .contains_key("turn-b"),
            "B's canceled generation evidence must remain intact"
        );

        translator.set_prompt_turn_ids(vec!["turn-a".to_string()]);
        assert!(
            translator.tagged_turn_can_claim_ownership("turn-a"),
            "the surviving queued prompt must be eligible for a clean successor generation"
        );
        let successor = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-survivor-a-successor",
            "msg-survivor-a-successor",
            "A successor output",
            "turn-a",
        ));
        assert!(
            successor.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnStarted {
                    turn_id: Some(turn_id),
                    ..
                } if turn_id.as_str() == "turn-a"
            )),
            "A's tagged output must open the successor instead of being rejected as old-generation output: {successor:?}"
        );
        assert_eq!(
            assistant_texts(&successor),
            vec!["A successor output".to_string()]
        );
        assert!(translator.interruption_records.is_empty());
        assert!(
            translator.ownership_consumed_turn_ids.len() <= MAX_OWNERSHIP_CONSUMED_REPLAY_TURNS
        );
        assert!(
            translator.prompt_generation_memberships.len() <= MAX_GENERATION_MEMBERSHIP_REPLAYS
        );
    }

    #[test]
    fn boundary_miss_failure_release_preserves_still_queued_owner_survivors() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-b".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("system-init-boundary-survivors"));
        let tool_id = "toolu-boundary-survivor-b";
        let tool = translator
            .translate_frame(&assistant_tool_frame_for_turn(tool_id, "payload", "turn-b"));
        assert_eq!(tool_events(&tool), vec![ToolCallStatus::Running]);
        translator.note_interrupt_started("req-int-boundary-survivors".to_string());
        let mut failure = error_result();
        failure.user_message_uuid = Some("turn-b".to_string());
        failure.user_message_uuids = vec!["turn-a".to_string(), "turn-b".to_string()];
        failure.user_message_uuids_present = true;
        let deferred = translator.translate_result(&failure);
        assert!(
            !deferred
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the failure must be deferred while its interrupt is pending: {deferred:?}"
        );
        assert!(translator.has_deferred_result());

        let survivors = vec!["turn-a".to_string(), "turn-b".to_string()];
        let released = translator.note_interrupted_with_target_and_survivors(
            "req-int-boundary-survivors",
            InterruptionTarget::BoundaryMiss,
            &survivors,
        );
        assert!(
            released
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "a boundary miss must release the deferred failure as a failure: {released:?}"
        );
        assert!(
            !released
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "the boundary miss itself must not become a cancellation receipt: {released:?}"
        );
        assert!(
            translator.take_released_deferred_result_turns().is_empty(),
            "still_queued survivors must not be released for queue settlement"
        );
        assert_eq!(
            translator.take_result_cleanup_tool_ids(),
            vec![tool_id.to_string()],
            "failure release must still expose the deferred tool for permission resolution"
        );
        for survivor in &survivors {
            assert!(
                !translator.ownership_consumed_turn_ids.contains(survivor),
                "survivor {survivor} must not keep consumed ownership from the released generation"
            );
            assert!(
                !translator
                    .prompt_generation_memberships
                    .contains_key(survivor),
                "survivor {survivor} must not keep the released generation membership"
            );
            assert!(
                translator.tagged_turn_can_claim_ownership(survivor),
                "survivor {survivor} must remain eligible to claim successor ownership"
            );
        }
        assert!(
            translator.ownership_consumed_turn_ids.len() <= MAX_OWNERSHIP_CONSUMED_REPLAY_TURNS
        );
        assert!(
            translator.prompt_generation_memberships.len() <= MAX_GENERATION_MEMBERSHIP_REPLAYS
        );
        assert!(translator.canceled_tool_evidence.len() <= MAX_CANCELED_TOOL_EVIDENCE);
    }

    #[test]
    fn explicit_empty_plural_disables_prompt_inference_through_deferred_release() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("system-init-empty-plural"));
        let tool_id = "toolu-empty-plural-anonymous";
        let tool = translator.translate_frame(&assistant_tool_frame_for_optional_turn(
            tool_id, "payload", None,
        ));
        assert_eq!(tool_events(&tool), vec![ToolCallStatus::Running]);
        translator.note_interrupt_started("req-int-empty-plural".to_string());

        let mut failure = error_result();
        failure.user_message_uuid = None;
        failure.user_message_uuids = Vec::new();
        failure.user_message_uuids_present = true;
        let transition = translator.classify_result(&failure);
        assert!(transition.owner_turns.is_empty());
        assert!(transition.settlement_turns.is_empty());
        assert!(transition.cleanup_generations.is_empty());
        assert!(!transition.closes_open_generation);
        let deferred = translator.translate_result(&failure);
        assert!(
            !deferred
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the explicit empty failure must still defer for interrupt correlation: {deferred:?}"
        );
        assert!(translator.has_deferred_result());
        assert!(translator.tools.contains_key(tool_id));

        let released = translator
            .note_interrupted_with_target("req-int-empty-plural", InterruptionTarget::BoundaryMiss);
        assert!(
            released
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { turn_id: None, .. })),
            "the boundary miss must release the anonymous failure without inventing an owner: {released:?}"
        );
        assert!(
            translator.take_released_deferred_result_turns().is_empty(),
            "the explicit empty plural list must not pop or settle the sole queued prompt"
        );
        assert!(
            translator.take_result_cleanup_tool_ids().is_empty(),
            "the explicit empty plural list must not invent cleanup or permission scope"
        );
        assert!(translator.tools.contains_key(tool_id));
        assert!(!translator.settled_tool_ids.contains(tool_id));
        assert!(!translator.ownership_consumed_turn_ids.contains("turn-a"));
        assert!(
            !translator
                .prompt_generation_memberships
                .contains_key("turn-a")
        );
        assert!(
            translator.tagged_turn_can_claim_ownership("turn-a"),
            "the sole queued prompt must remain eligible after deferred release"
        );
        let tagged = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-empty-plural-a",
            "msg-empty-plural-a",
            "A can still own the open generation",
            "turn-a",
        ));
        assert_eq!(
            assistant_texts(&tagged),
            vec!["A can still own the open generation".to_string()]
        );
        assert_eq!(translator.active_turn_id.as_deref(), Some("turn-a"));
        assert!(
            translator.ownership_consumed_turn_ids.len() <= MAX_OWNERSHIP_CONSUMED_REPLAY_TURNS
        );
        assert!(
            translator.prompt_generation_memberships.len() <= MAX_GENERATION_MEMBERSHIP_REPLAYS
        );
    }

    #[test]
    fn anonymous_interrupt_trailing_error_uses_stored_canceled_generation_exactly_once() {
        let mut translator = ClaudeEventTranslator::new();
        let _ = translator.translate_frame(&system_init_frame("system-init-anonymous-cancel"));
        translator.note_interrupt_started("req-int-anonymous-cancel".to_string());
        let receipt = translator.note_interrupted_with_target(
            "req-int-anonymous-cancel",
            InterruptionTarget::Anonymous,
        );
        assert!(
            receipt
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "the anonymous open generation must accept cancellation: {receipt:?}"
        );
        let canceled_generation = translator
            .retired_canceled_turns
            .last()
            .expect("anonymous cancellation must retain generation evidence")
            .generation;
        assert!(
            translator.interruption_records.iter().any(|interruption| {
                interruption
                    .canceled_generations
                    .contains(&canceled_generation)
            }),
            "the accepted record must retain the canceled generation even without a prompt UUID"
        );

        let late_tool_id = "toolu-anonymous-cancel-late";
        let late_tool = translator.translate_frame(&assistant_tool_frame_for_optional_turn(
            late_tool_id,
            "payload",
            None,
        ));
        assert_eq!(tool_events(&late_tool), vec![ToolCallStatus::Running]);
        assert_eq!(
            translator
                .tools
                .get(late_tool_id)
                .map(|tool| tool.generation),
            Some(canceled_generation)
        );
        let successor_tool_id = "toolu-anonymous-cancel-successor";
        translator.insert_tool_for_test(
            successor_tool_id,
            None,
            canceled_generation.saturating_add(1),
        );

        let mut trailing = error_result();
        trailing.user_message_uuid = None;
        trailing.user_message_uuids = Vec::new();
        trailing.user_message_uuids_present = false;
        let trailing_events = translator.translate_result(&trailing);
        let late_tool_cancellations = trailing_events
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    AgentStreamEvent::Timeline { item, .. }
                        if matches!(
                            &**item,
                            AgentTimelineItem::ToolCall {
                                call_id,
                                status: ToolCallStatus::Canceled,
                                ..
                            } if call_id.as_str() == late_tool_id
                        )
                )
            })
            .count();
        assert_eq!(
            late_tool_cancellations, 1,
            "the trailing error must settle the stored-generation tool exactly once: {trailing_events:?}"
        );
        assert!(
            !trailing_events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the accepted cancellation must suppress its trailing turn failure: {trailing_events:?}"
        );
        assert!(!translator.tools.contains_key(late_tool_id));
        assert!(translator.settled_tool_ids.contains(late_tool_id));
        assert!(translator.tools.contains_key(successor_tool_id));
        assert!(!translator.settled_tool_ids.contains(successor_tool_id));
        assert_eq!(
            translator.take_result_cleanup_tool_ids(),
            vec![late_tool_id.to_string()],
            "only the canceled-generation tool may be exposed for permission resolution"
        );
        assert!(
            translator.interruption_records.is_empty(),
            "the matching trailing error must consume the anonymous cancellation exactly once"
        );

        let mut repeated = error_result();
        repeated.user_message_uuid = None;
        repeated.user_message_uuids = Vec::new();
        repeated.user_message_uuids_present = false;
        let repeated_events = translator.translate_result(&repeated);
        assert!(
            repeated_events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "a repeated anonymous failure must not be suppressed twice: {repeated_events:?}"
        );
        assert!(translator.tools.contains_key(successor_tool_id));
        assert!(
            translator.take_result_cleanup_tool_ids().is_empty(),
            "a repeated anonymous failure must not expose the canceled-generation permission scope twice"
        );
        assert!(translator.retired_canceled_turns.len() <= MAX_RETIRED_CANCELED_TURNS);
        assert!(translator.canceled_tool_evidence.len() <= MAX_CANCELED_TOOL_EVIDENCE);
    }

    #[test]
    fn conflicted_deferred_live_c_tools_survive_boundary_miss_still_queued() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec![
            "turn-a".to_string(),
            "turn-b".to_string(),
            "turn-c".to_string(),
        ]);
        let _ = translator.translate_frame(&system_init_frame("system-init-f82-conflict-old"));
        let _ = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-f82-conflict-b",
            "msg-f82-conflict-b",
            "B owns the old merged generation",
            "turn-b",
        ));
        translator.note_interrupt_started("req-int-f82-old-b".to_string());
        let _ = translator.note_interrupted("req-int-f82-old-b", Some("turn-b".to_string()));

        let _ = translator.translate_frame(&system_init_frame("system-init-f82-conflict-c"));
        let c_tool_id = "toolu-f82-conflicted-live-c";
        let c_tool = translator.translate_frame(&assistant_tool_frame_for_turn(
            c_tool_id, "payload", "turn-c",
        ));
        assert_eq!(tool_events(&c_tool), vec![ToolCallStatus::Running]);
        assert_eq!(translator.active_turn_id.as_deref(), Some("turn-c"));

        translator.note_interrupt_started("req-int-f82-conflicted".to_string());
        let mut conflicted = error_result();
        conflicted.user_message_uuid = Some("turn-a".to_string());
        conflicted.user_message_uuids = vec!["turn-c".to_string()];
        conflicted.user_message_uuids_present = true;
        let transition = translator.classify_result(&conflicted);
        assert!(transition.generation_conflict);
        let deferred = translator.translate_result(&conflicted);
        assert!(
            !deferred
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the conflicted failure must remain deferred: {deferred:?}"
        );
        assert!(translator.tools.contains_key(c_tool_id));
        assert!(!translator.settled_tool_ids.contains(c_tool_id));
        let deferred = translator
            .interruption_records
            .iter()
            .find_map(|interruption| interruption.deferred_result.as_ref())
            .expect("conflicted deferred result");
        assert!(
            deferred
                .tools
                .iter()
                .any(|tool| { tool.tool_id == c_tool_id && tool.requires_exact_live_boundary }),
            "live C tool ownership must be retained as exact-boundary-only deferred evidence"
        );

        let survivors = vec!["turn-c".to_string()];
        let released = translator.note_interrupted_with_target_and_survivors(
            "req-int-f82-conflicted",
            InterruptionTarget::BoundaryMiss,
            &survivors,
        );
        assert!(
            released
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the boundary miss must release the old failure itself: {released:?}"
        );
        assert!(
            !released.iter().any(|event| matches!(
                event,
                AgentStreamEvent::Timeline { item, .. }
                    if matches!(
                        &**item,
                        AgentTimelineItem::ToolCall {
                            call_id,
                            status: ToolCallStatus::Canceled,
                            ..
                        } if call_id.as_str() == c_tool_id
                    )
            )),
            "BoundaryMiss must not provisionally cancel live C's tool: {released:?}"
        );
        assert!(
            translator.take_result_cleanup_tool_ids().is_empty(),
            "BoundaryMiss must not expose live C's permission cleanup ID"
        );
        assert!(matches!(
            translator.take_released_deferred_result_settlement(),
            ReleasedDeferredSettlement::ExplicitPlural { turns } if turns.is_empty()
        ));
        assert!(translator.tools.contains_key(c_tool_id));
        assert!(!translator.settled_tool_ids.contains(c_tool_id));
        assert_eq!(translator.active_turn_id.as_deref(), Some("turn-c"));

        let c_output = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-f82-c-continues",
            "msg-f82-c-continues",
            "C remains live",
            "turn-c",
        ));
        assert_eq!(
            assistant_texts(&c_output),
            vec!["C remains live".to_string()]
        );

        translator.note_interrupt_started("req-int-f82-exact-c".to_string());
        let exact = translator.note_interrupted_with_target(
            "req-int-f82-exact-c",
            InterruptionTarget::Explicit("turn-c".to_string()),
        );
        let tool_index = exact
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AgentStreamEvent::Timeline { item, .. }
                        if matches!(
                            &**item,
                            AgentTimelineItem::ToolCall {
                                call_id,
                                status: ToolCallStatus::Canceled,
                                ..
                            } if call_id.as_str() == c_tool_id
                        )
                )
            })
            .expect("the exact live-boundary receipt must cancel C's tool");
        let cancel_index = exact
            .iter()
            .position(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. }))
            .expect("the exact receipt must emit cancellation");
        assert!(
            tool_index < cancel_index,
            "tool cancellation must precede the cancellation terminal event: {exact:?}"
        );
        assert!(!translator.tools.contains_key(c_tool_id));
        assert!(translator.canceled_tool_evidence_contains(c_tool_id));
        assert!(translator.retired_canceled_turns.len() <= MAX_RETIRED_CANCELED_TURNS);
        assert!(translator.canceled_tool_evidence.len() <= MAX_CANCELED_TOOL_EVIDENCE);
    }

    #[test]
    fn receipt_first_merged_survivor_reconciles_canceled_generation() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-b".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("system-init-f82-receipt-first"));
        let _ = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-f82-receipt-b",
            "msg-f82-receipt-b",
            "B claims the merged generation",
            "turn-b",
        ));
        assert_eq!(
            translator.recorded_generation_for_turn("turn-a"),
            translator.recorded_generation_for_turn("turn-b"),
            "the setup must place queued A in B's merged generation"
        );
        translator.note_interrupt_started("req-int-f82-receipt-first".to_string());
        let survivors = vec!["turn-a".to_string()];
        let receipt = translator.note_interrupted_with_target_and_survivors(
            "req-int-f82-receipt-first",
            InterruptionTarget::Explicit("turn-b".to_string()),
            &survivors,
        );
        assert!(
            receipt
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "B's cancellation receipt must be accepted: {receipt:?}"
        );
        assert!(
            !translator
                .prompt_generation_memberships
                .contains_key("turn-a"),
            "receipt-first still_queued evidence must clear A's inherited terminal membership"
        );
        assert!(!translator.ownership_consumed_turn_ids.contains("turn-a"));
        assert!(
            translator
                .retired_canceled_turns
                .iter()
                .any(|retired| { retired.turn_id.as_deref() == Some("turn-b") }),
            "B's independent retired cancellation evidence must remain intact"
        );
        assert!(translator.recorded_generation_for_turn("turn-b").is_some());

        translator.set_prompt_turn_ids(vec!["turn-a".to_string()]);
        assert!(translator.tagged_turn_can_claim_ownership("turn-a"));
        let successor = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-f82-survivor-a",
            "msg-f82-survivor-a",
            "A successor output",
            "turn-a",
        ));
        let started_index = successor
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AgentStreamEvent::TurnStarted {
                        turn_id: Some(turn_id),
                        ..
                    } if turn_id.as_str() == "turn-a"
                )
            })
            .expect("A's first tagged successor frame must open a clean generation");
        let text_index = successor
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AgentStreamEvent::Timeline { item, .. }
                        if matches!(&**item, AgentTimelineItem::AssistantMessage { .. })
                )
            })
            .expect("A's successor text must be emitted");
        assert!(
            started_index < text_index,
            "successor turn startup must precede survivor output: {successor:?}"
        );
        assert_eq!(
            assistant_texts(&successor),
            vec!["A successor output".to_string()]
        );
        assert!(
            translator.ownership_consumed_turn_ids.len() <= MAX_OWNERSHIP_CONSUMED_REPLAY_TURNS
        );
        assert!(
            translator.prompt_generation_memberships.len() <= MAX_GENERATION_MEMBERSHIP_REPLAYS
        );
    }

    #[test]
    fn survivor_evidence_is_cumulative_until_second_interrupt_failure() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-b".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("system-init-f82-two-interrupts"));
        let tool_id = "toolu-f82-two-interrupts-b";
        let tool = translator
            .translate_frame(&assistant_tool_frame_for_turn(tool_id, "payload", "turn-b"));
        assert_eq!(tool_events(&tool), vec![ToolCallStatus::Running]);
        translator.note_interrupt_started("req-int-f82-first".to_string());
        translator.note_interrupt_started("req-int-f82-second".to_string());
        let mut failure = error_result();
        failure.user_message_uuid = Some("turn-b".to_string());
        failure.user_message_uuids = vec!["turn-a".to_string(), "turn-b".to_string()];
        failure.user_message_uuids_present = true;
        let deferred = translator.translate_result(&failure);
        assert!(
            !deferred
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the merged failure must wait for interrupt correlation: {deferred:?}"
        );
        assert!(translator.has_deferred_result());

        let survivors = vec!["turn-a".to_string(), "turn-b".to_string()];
        let first = translator.note_interrupted_with_target_and_survivors(
            "req-int-f82-first",
            InterruptionTarget::BoundaryMiss,
            &survivors,
        );
        assert!(
            first.is_empty(),
            "the first boundary miss must not release while the second request is eligible: {first:?}"
        );
        let deferred = translator
            .interruption_records
            .iter()
            .find_map(|interruption| interruption.deferred_result.as_ref())
            .expect("the second eligible request must preserve the deferred record");
        assert!(
            survivors
                .iter()
                .all(|turn_id| deferred.survivor_turns.contains(turn_id)),
            "authoritative still_queued evidence must be carried with the deferred record"
        );

        let released = translator.note_interrupt_failed("req-int-f82-second");
        let failure_index = released
            .iter()
            .position(|event| matches!(event, AgentStreamEvent::TurnFailed { .. }))
            .expect("the second request failure must release the deferred failure");
        assert!(
            released
                .iter()
                .enumerate()
                .all(|(index, event)| index == failure_index
                    || !matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the deferred failure must be released exactly once: {released:?}"
        );
        assert!(matches!(
            translator.take_released_deferred_result_settlement(),
            ReleasedDeferredSettlement::ExplicitPlural { turns } if turns.is_empty()
        ));
        assert_eq!(
            translator.take_result_cleanup_tool_ids(),
            vec![tool_id.to_string()],
            "terminal failure release may still expose the old consumed tool exactly once"
        );
        for survivor in &survivors {
            assert!(!translator.ownership_consumed_turn_ids.contains(survivor));
            assert!(
                !translator
                    .prompt_generation_memberships
                    .contains_key(survivor),
                "confirmed survivor {survivor} must not retain the terminal generation"
            );
            assert!(translator.tagged_turn_can_claim_ownership(survivor));
        }
        let successor_start =
            translator.translate_frame(&system_init_frame("system-init-f82-survivor-successor"));
        assert!(
            successor_start
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. })),
            "the survivor successor boundary must open cleanly: {successor_start:?}"
        );
        let successor = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-f82-two-interrupts-a",
            "msg-f82-two-interrupts-a",
            "survivor A remains emittable",
            "turn-a",
        ));
        assert_eq!(
            assistant_texts(&successor),
            vec!["survivor A remains emittable".to_string()]
        );
        assert!(
            translator.ownership_consumed_turn_ids.len() <= MAX_OWNERSHIP_CONSUMED_REPLAY_TURNS
        );
        assert!(
            translator.prompt_generation_memberships.len() <= MAX_GENERATION_MEMBERSHIP_REPLAYS
        );
    }

    #[test]
    fn anonymous_cancellation_matches_trailing_error_before_queued_prompt_inference() {
        let mut translator = ClaudeEventTranslator::new();
        let _ = translator.translate_frame(&system_init_frame("system-init-f82-anonymous"));
        translator.note_interrupt_started("req-int-f82-anonymous".to_string());
        let receipt = translator
            .note_interrupted_with_target("req-int-f82-anonymous", InterruptionTarget::Anonymous);
        assert!(
            receipt
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "the anonymous cancellation must be accepted: {receipt:?}"
        );
        let canceled_generation = translator
            .retired_canceled_turns
            .last()
            .expect("anonymous cancellation generation")
            .generation;

        let late_tool_id = "toolu-f82-anonymous-late";
        let late_tool = translator.translate_frame(&assistant_tool_frame_for_optional_turn(
            late_tool_id,
            "payload",
            None,
        ));
        assert_eq!(tool_events(&late_tool), vec![ToolCallStatus::Running]);
        assert_eq!(
            translator
                .tools
                .get(late_tool_id)
                .map(|tool| tool.generation),
            Some(canceled_generation)
        );
        translator.set_prompt_turn_ids(vec!["turn-c".to_string()]);

        let mut trailing = error_result();
        trailing.user_message_uuid = None;
        trailing.user_message_uuids = Vec::new();
        trailing.user_message_uuids_present = false;
        let trailing_events = translator.translate_result(&trailing);
        assert!(
            !trailing_events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the outstanding anonymous cancellation must consume its trailing error instead of failing queued C: {trailing_events:?}"
        );
        let tool_index = trailing_events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    AgentStreamEvent::Timeline { item, .. }
                        if matches!(
                            &**item,
                            AgentTimelineItem::ToolCall {
                                call_id,
                                status: ToolCallStatus::Canceled,
                                ..
                            } if call_id.as_str() == late_tool_id
                        )
                )
            })
            .expect("the stored canceled generation must clean the late anonymous tool");
        assert_eq!(tool_index, 0, "tool cleanup ordering must remain stable");
        assert_eq!(
            translator.take_result_cleanup_tool_ids(),
            vec![late_tool_id.to_string()]
        );
        assert!(!translator.tools.contains_key(late_tool_id));
        assert!(!translator.ownership_consumed_turn_ids.contains("turn-c"));
        assert!(
            !translator
                .prompt_generation_memberships
                .contains_key("turn-c")
        );
        assert!(translator.tagged_turn_can_claim_ownership("turn-c"));

        let successor = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-f82-anonymous-c",
            "msg-f82-anonymous-c",
            "C starts only after the trailing error",
            "turn-c",
        ));
        assert!(
            successor.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnStarted {
                    turn_id: Some(turn_id),
                    ..
                } if turn_id.as_str() == "turn-c"
            )),
            "queued C must retain clean successor eligibility: {successor:?}"
        );
        assert!(translator.interruption_records.is_empty());
        assert!(translator.retired_canceled_turns.len() <= MAX_RETIRED_CANCELED_TURNS);
        assert!(translator.canceled_tool_evidence.len() <= MAX_CANCELED_TOOL_EVIDENCE);
    }

    #[test]
    fn out_of_order_retirement_eviction_preserves_retained_generation_tool_evidence() {
        let mut translator = ClaudeEventTranslator::new();
        translator.note_canceled_tool_evidence("toolu-retired-gen-2".to_string(), 2);
        translator.note_canceled_tool_evidence("toolu-retired-gen-1".to_string(), 1);
        translator.commit_retired_canceled_turn(RetiredCanceledTurn::new(
            Some("turn-retired-gen-2".to_string()),
            2,
        ));
        translator.commit_retired_canceled_turn(RetiredCanceledTurn::new(
            Some("turn-retired-gen-1".to_string()),
            1,
        ));
        for generation in 3..=(MAX_RETIRED_CANCELED_TURNS as u64 + 1) {
            translator.commit_retired_canceled_turn(RetiredCanceledTurn::new(
                Some(format!("turn-retired-gen-{generation}")),
                generation,
            ));
        }
        assert_eq!(
            translator.retired_canceled_turns.len(),
            MAX_RETIRED_CANCELED_TURNS
        );
        assert!(
            !translator
                .retired_canceled_turns
                .iter()
                .any(|retired| { retired.turn_id.as_deref() == Some("turn-retired-gen-2") }),
            "the setup must evict generation 2 first in receipt-insertion order"
        );
        assert!(
            translator.retired_canceled_turns.iter().any(|retired| {
                retired.turn_id.as_deref() == Some("turn-retired-gen-1") && retired.generation == 1
            }),
            "generation 1's retirement must still be retained"
        );
        assert!(
            translator.canceled_tool_evidence_contains("toolu-retired-gen-1"),
            "evicting newer generation 2 must not expose late permissions for still-retired generation 1"
        );
        assert!(
            !translator.canceled_tool_evidence_contains("toolu-retired-gen-2"),
            "the actually evicted generation 2 evidence may be pruned"
        );

        for index in 0..=MAX_CANCELED_TOOL_EVIDENCE {
            translator.note_canceled_tool_evidence(format!("toolu-cap-{index}"), 1);
        }
        assert!(
            translator.canceled_tool_evidence.len() <= MAX_CANCELED_TOOL_EVIDENCE,
            "the independent tool-ID evidence cap must remain effective"
        );
        assert!(translator.retired_canceled_turns.len() <= MAX_RETIRED_CANCELED_TURNS);
        assert!(
            translator.prompt_generation_memberships.len() <= MAX_GENERATION_MEMBERSHIP_REPLAYS
        );
    }

    #[test]
    fn repeated_conflicted_failure_preserves_live_tool_until_exact_c_boundary() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec![
            "turn-a".to_string(),
            "turn-b".to_string(),
            "turn-c".to_string(),
        ]);
        let _ = translator.translate_frame(&system_init_frame("system-init-f84-repeat-old"));
        let _ = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-f84-repeat-b",
            "msg-f84-repeat-b",
            "B owns the old generation",
            "turn-b",
        ));
        translator.note_interrupt_started("req-int-f84-old-b".to_string());
        let _ = translator.note_interrupted("req-int-f84-old-b", Some("turn-b".to_string()));

        let _ = translator.translate_frame(&system_init_frame("system-init-f84-repeat-c"));
        let c_tool_id = "toolu-f84-repeated-conflict-c";
        let started = translator.translate_frame(&assistant_tool_frame_for_turn(
            c_tool_id, "payload", "turn-c",
        ));
        assert_eq!(tool_events(&started), vec![ToolCallStatus::Running]);
        translator.note_interrupt_started("req-int-f84-conflicted".to_string());
        let mut conflicted = error_result();
        conflicted.user_message_uuid = Some("turn-a".to_string());
        conflicted.user_message_uuids = vec!["turn-c".to_string()];
        conflicted.user_message_uuids_present = true;
        let deferred = translator.translate_result(&conflicted);
        assert!(
            !deferred
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the first conflicted failure must defer: {deferred:?}"
        );
        assert!(translator.tools.contains_key(c_tool_id));

        let repeated_events = translator.translate_result(&conflicted);
        assert!(
            repeated_events.is_empty(),
            "the repeated pending-conflict result must be classified as duplicate terminal evidence before mutation: {repeated_events:?}"
        );
        assert!(translator.tools.contains_key(c_tool_id));
        assert!(!translator.settled_tool_ids.contains(c_tool_id));
        assert!(
            translator.take_result_cleanup_tool_ids().is_empty(),
            "the duplicate must not expose permission cleanup before terminal resolution"
        );
        assert_eq!(
            translator
                .interruption_records
                .iter()
                .filter(|interruption| interruption.deferred_result.is_some())
                .count(),
            1,
            "the duplicate must not create a second terminal record"
        );

        let exact = translator.note_interrupted_with_target(
            "req-int-f84-conflicted",
            InterruptionTarget::Explicit("turn-c".to_string()),
        );
        let cancellations = exact
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    AgentStreamEvent::Timeline { item, .. }
                        if matches!(
                            &**item,
                            AgentTimelineItem::ToolCall {
                                call_id,
                                status: ToolCallStatus::Canceled,
                                ..
                            } if call_id.as_str() == c_tool_id
                        )
                )
            })
            .count();
        assert_eq!(
            cancellations, 1,
            "the exact C boundary must retain exactly-once terminal cleanup: {exact:?}"
        );
        assert!(
            exact
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. }))
        );
        assert!(!translator.tools.contains_key(c_tool_id));
        assert!(translator.canceled_tool_evidence_contains(c_tool_id));
        assert_eq!(
            translator.take_result_cleanup_tool_ids(),
            vec![c_tool_id.to_string()]
        );
        assert!(translator.retired_canceled_turns.len() <= MAX_RETIRED_CANCELED_TURNS);
        assert!(translator.canceled_tool_evidence.len() <= MAX_CANCELED_TOOL_EVIDENCE);
        assert!(translator.settled_tool_ids.len() <= MAX_SETTLED_TOOL_REPLAYS);
    }

    #[test]
    fn active_b_survivor_is_not_retired_when_receipt_cancels_a() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string(), "turn-b".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("system-init-f84-survivor-ab"));
        let original_message_id = "msg-f84-active-b-original";
        let output = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-f84-active-b",
            original_message_id,
            "active B output",
            "turn-b",
        ));
        assert_eq!(
            assistant_texts(&output),
            vec!["active B output".to_string()]
        );
        translator.note_interrupt_started("req-int-f84-ab".to_string());
        let mut failure = error_result();
        failure.user_message_uuid = Some("turn-b".to_string());
        failure.user_message_uuids = vec!["turn-a".to_string(), "turn-b".to_string()];
        failure.user_message_uuids_present = true;
        let deferred = translator.translate_result(&failure);
        assert!(
            !deferred
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the merged active-B failure must defer: {deferred:?}"
        );
        assert!(translator.interruption_records.iter().any(|interruption| {
            interruption
                .pending_retirement
                .as_ref()
                .is_some_and(|retirement| retirement.turn_id.as_deref() == Some("turn-b"))
        }));

        let survivors = vec!["turn-b".to_string()];
        let receipt = translator.note_interrupted_with_target_and_survivors(
            "req-int-f84-ab",
            InterruptionTarget::Explicit("turn-a".to_string()),
            &survivors,
        );
        assert!(
            receipt
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. })),
            "A's cancellation receipt must still be acknowledged: {receipt:?}"
        );
        assert!(
            !receipt
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the deferred failure must remain cancellation evidence: {receipt:?}"
        );
        assert!(
            !translator
                .retired_canceled_turns
                .iter()
                .any(|retired| retired.turn_id.as_deref() == Some("turn-b")),
            "the survivor confirmed by still_queued must not be retired by the deferred record"
        );
        let retirement = translator
            .retired_canceled_turns
            .iter()
            .find(|retired| retired.turn_id.as_deref() == Some("turn-a"))
            .expect("the canceled A identity should carry the old-generation replay guard");
        assert!(
            retirement
                .message_ids
                .iter()
                .any(|message_id| message_id == original_message_id),
            "clearing B's prompt identity must not discard old-message replay evidence"
        );
        assert!(!translator.ownership_consumed_turn_ids.contains("turn-b"));
        assert!(
            !translator
                .prompt_generation_memberships
                .contains_key("turn-b"),
            "B's prompt membership must be reconciled rather than treated as independent terminal evidence"
        );

        translator.set_prompt_turn_ids(vec!["turn-b".to_string()]);
        assert!(translator.tagged_turn_can_claim_ownership("turn-b"));
        let successor = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-f84-survivor-b-successor",
            "msg-f84-survivor-b-successor",
            "surviving B successor output",
            "turn-b",
        ));
        assert!(
            successor.iter().any(|event| matches!(
                event,
                AgentStreamEvent::TurnStarted {
                    turn_id: Some(turn_id),
                    ..
                } if turn_id.as_str() == "turn-b"
            )),
            "B's successor output must not be blocked by its own deferred retirement: {successor:?}"
        );
        assert_eq!(
            assistant_texts(&successor),
            vec!["surviving B successor output".to_string()]
        );
        assert!(
            translator.ownership_consumed_turn_ids.len() <= MAX_OWNERSHIP_CONSUMED_REPLAY_TURNS
        );
        assert!(
            translator.prompt_generation_memberships.len() <= MAX_GENERATION_MEMBERSHIP_REPLAYS
        );
    }

    #[test]
    fn singular_fallback_survivor_filtering_preserves_no_settlement_on_rejection() {
        let mut translator = ClaudeEventTranslator::new();
        translator.set_prompt_turn_ids(vec!["turn-a".to_string()]);
        let _ = translator.translate_frame(&system_init_frame("system-init-f84-fallback-survivor"));
        let _ = translator.translate_frame(&assistant_text_frame_for_turn(
            "assistant-f84-fallback-a",
            "msg-f84-fallback-a",
            "A output",
            "turn-a",
        ));
        translator.note_interrupt_started("req-int-f84-fallback-first".to_string());
        translator.note_interrupt_started("req-int-f84-fallback-second".to_string());
        let mut failure = error_result();
        failure.user_message_uuid = Some("turn-a".to_string());
        failure.user_message_uuids = Vec::new();
        failure.user_message_uuids_present = false;
        let deferred = translator.translate_result(&failure);
        assert!(
            !deferred
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
            "the singular fallback failure must defer: {deferred:?}"
        );
        let survivors = vec!["turn-a".to_string()];
        assert!(
            translator
                .note_interrupted_with_target_and_survivors(
                    "req-int-f84-fallback-first",
                    InterruptionTarget::BoundaryMiss,
                    &survivors,
                )
                .is_empty()
        );
        let released = translator.note_interrupt_failed("req-int-f84-fallback-second");
        assert!(
            released
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { turn_id, .. } if turn_id.as_deref() == Some("turn-a"))),
            "rejection must still release the original terminal failure exactly once: {released:?}"
        );
        assert!(matches!(
            translator.take_released_deferred_result_settlement(),
            ReleasedDeferredSettlement::FallbackSurvivorFiltered { ref turns } if turns.is_empty()
        ));
        assert!(!translator.ownership_consumed_turn_ids.contains("turn-a"));
        assert!(
            !translator
                .prompt_generation_memberships
                .contains_key("turn-a")
        );
        assert!(translator.retired_canceled_turns.len() <= MAX_RETIRED_CANCELED_TURNS);
    }

    #[test]
    fn explicit_empty_plural_trailing_error_uses_matched_canceled_generation_for_tool_cleanup() {
        let mut translator = ClaudeEventTranslator::new();
        let _ =
            translator.translate_frame(&system_init_frame("system-init-f84-empty-plural-cleanup"));
        translator.note_interrupt_started("req-int-f84-empty-plural".to_string());
        let receipt = translator.note_interrupted_with_target(
            "req-int-f84-empty-plural",
            InterruptionTarget::Anonymous,
        );
        assert!(
            receipt
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. }))
        );
        let canceled_generation = translator
            .retired_canceled_turns
            .last()
            .expect("anonymous cancellation generation")
            .generation;
        let late_tool_id = "toolu-f84-empty-plural-late";
        let started = translator.translate_frame(&assistant_tool_frame_for_optional_turn(
            late_tool_id,
            "payload",
            None,
        ));
        assert_eq!(tool_events(&started), vec![ToolCallStatus::Running]);
        assert_eq!(
            translator
                .tools
                .get(late_tool_id)
                .map(|tool| tool.generation),
            Some(canceled_generation)
        );
        let mut trailing = error_result();
        trailing.user_message_uuid = None;
        trailing.user_message_uuids = Vec::new();
        trailing.user_message_uuids_present = true;
        let trailing_events = translator.translate_result(&trailing);
        assert!(
            trailing_events.iter().any(|event| matches!(
                event,
                AgentStreamEvent::Timeline { item, .. }
                    if matches!(
                        &**item,
                        AgentTimelineItem::ToolCall {
                            call_id,
                            status: ToolCallStatus::Canceled,
                            ..
                        } if call_id.as_str() == late_tool_id
                    )
            )),
            "explicit empty plural must not suppress matched canceled-generation cleanup: {trailing_events:?}"
        );
        assert!(
            !trailing_events
                .iter()
                .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. }))
        );
        assert!(!translator.tools.contains_key(late_tool_id));
        assert_eq!(
            translator.take_result_cleanup_tool_ids(),
            vec![late_tool_id.to_string()],
            "permission cleanup must come from the matched canceled generation"
        );
        assert!(translator.canceled_tool_evidence_contains(late_tool_id));
    }

    #[test]
    fn settled_tool_replay_window_is_bounded_and_reused_index_rejects_conflicting_start() {
        let mut translator = ClaudeEventTranslator::new();
        let _ = translator.translate_frame(&system_init_frame("system-init-f84-tool-window"));
        let evicted_id = "toolu-f84-window-evicted";
        let old_start = stream_tool_frame(serde_json::json!({
            "type": "content_block_start",
            "index": 7,
            "content_block": {
                "type": "tool_use",
                "id": evicted_id,
                "name": "Bash",
                "input": {},
            },
        }));
        let old_delta = stream_tool_frame(serde_json::json!({
            "type": "content_block_delta",
            "index": 7,
            "delta": {"type": "input_json_delta", "partial_json": "{\"command\":\"old"},
        }));
        assert_eq!(
            tool_events(&translator.translate_frame(&old_start)),
            vec![ToolCallStatus::Running]
        );
        assert!(translator.translate_frame(&old_delta).is_empty());
        let _ = translator.translate_frame(&stream_tool_frame(serde_json::json!({
            "type": "content_block_stop",
            "index": 7,
        })));
        assert_eq!(
            tool_events(&translator.translate_frame(&tool_result_frame(evicted_id, false))),
            vec![ToolCallStatus::Completed]
        );

        let settlement_generation = translator.turn_generation;
        for cycle in 0..MAX_SETTLED_TOOL_REPLAYS {
            let tool_id = format!("toolu-f84-window-{cycle}");
            translator.insert_tool_for_test(&tool_id, None, settlement_generation);
            assert!(translator.settle_tool(&tool_id).is_some());
        }
        assert_eq!(translator.settled_tool_ids.len(), MAX_SETTLED_TOOL_REPLAYS);
        assert_eq!(
            translator.settled_tool_order.len(),
            MAX_SETTLED_TOOL_REPLAYS
        );
        assert!(
            !translator.settled_tool_ids.contains(evicted_id),
            "the deterministic replay window must evict the oldest distinct settled ID"
        );
        let recent_id = format!("toolu-f84-window-{}", MAX_SETTLED_TOOL_REPLAYS - 1);
        assert!(translator.settled_tool_ids.contains(&recent_id));
        assert!(
            translator
                .translate_frame(&assistant_tool_frame_for_optional_turn(
                    &recent_id, "payload", None
                ))
                .is_empty(),
            "a recent settled duplicate must still be rejected after older entries are evicted"
        );

        let new_id = "toolu-f84-window-live-reuse";
        let new_started = translator.translate_frame(&stream_tool_frame(serde_json::json!({
            "type": "content_block_start",
            "index": 7,
            "content_block": {
                "type": "tool_use",
                "id": new_id,
                "name": "Bash",
                "input": {},
            },
        })));
        assert_eq!(tool_events(&new_started), vec![ToolCallStatus::Running]);
        for replayed in [&old_start, &old_delta] {
            assert!(
                translator.translate_frame(replayed).is_empty(),
                "exact stream-frame replay must remain suppressed even after ID-window eviction"
            );
        }
        let fresh_replayed_start = stream_tool_frame(serde_json::json!({
            "type": "content_block_start",
            "index": 7,
            "content_block": {
                "type": "tool_use",
                "id": evicted_id,
                "name": "Bash",
                "input": {},
            },
        }));
        assert!(
            translator.translate_frame(&fresh_replayed_start).is_empty(),
            "an evicted stale start must not displace the live reused stream index"
        );
        assert_eq!(
            translator.stream_tool_indexes.get(&7).map(String::as_str),
            Some(new_id)
        );
        assert!(!translator.tools.contains_key(evicted_id));
        assert!(translator.tools.contains_key(new_id));
        assert!(translator.settled_tool_ids.len() <= MAX_SETTLED_TOOL_REPLAYS);
    }
}
