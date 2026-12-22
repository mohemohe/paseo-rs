use crate::error::{ClaudeControlError, ClaudeError};
use crate::launch::{ClaudeFlagSettings, ClaudePermissionMode};
use crate::wire::{
    ClaudeApplyFlagSettingsRequest, ClaudeCancelAsyncMessageRequest, ClaudeControlRequest,
    ClaudeControlRequestInner, ClaudeControlResponsePayload, ClaudeControlResponseSuccess,
    ClaudeInitializeRequest, ClaudeInterruptRequest, ClaudeOutboundFrame, ClaudeSetModelRequest,
    ClaudeSetPermissionModeRequest, ClaudeWireCodec, json_map_to_btree,
};
use paseo_protocol::{AgentPermissionResponse, PermissionRequestKind};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

pub(crate) const OBSERVATION_HOOKS: [(&str, &str); 4] = [
    ("PreToolUse", "hook_0"),
    ("PostToolUse", "hook_1"),
    ("SubagentStop", "hook_2"),
    ("Stop", "hook_3"),
];

pub(crate) type SharedStdin = Arc<StdinState>;

type StdinWriter = Box<dyn AsyncWrite + Send + Unpin>;

struct QueuedStdinFrame {
    encoded: String,
    completion: oneshot::Sender<Result<(), ClaudeError>>,
}

pub(crate) struct StdinState {
    closing: Arc<AtomicBool>,
    close_sender: watch::Sender<bool>,
    submission: Arc<std::sync::Mutex<()>>,
    queue: mpsc::UnboundedSender<QueuedStdinFrame>,
    writer_task: std::sync::Mutex<Option<JoinHandle<()>>>,
}

impl StdinState {
    pub(crate) fn new(writer: StdinWriter) -> Self {
        let closing = Arc::new(AtomicBool::new(false));
        let (close_sender, close_receiver) = watch::channel(false);
        let (queue, queue_receiver) = mpsc::unbounded_channel();
        let submission = Arc::new(std::sync::Mutex::new(()));
        let writer_task = tokio::spawn(run_stdin_writer(
            queue_receiver,
            writer,
            closing.clone(),
            close_sender.clone(),
            close_receiver,
            submission.clone(),
        ));
        Self {
            closing,
            close_sender,
            submission,
            queue,
            writer_task: std::sync::Mutex::new(Some(writer_task)),
        }
    }

    pub(crate) fn begin_close(&self) {
        mark_stdin_closed(&self.closing, &self.close_sender, &self.submission);
    }

    pub(crate) fn is_closing(&self) -> bool {
        self.closing.load(Ordering::SeqCst)
    }

    fn enqueue_frame(
        &self,
        encoded: String,
        before_enqueue: impl FnOnce(),
    ) -> Result<oneshot::Receiver<Result<(), ClaudeError>>, ClaudeError> {
        let (completion_sender, completion) = oneshot::channel();
        {
            let _submission = self
                .submission
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self.is_closing() {
                return Err(ClaudeError::Closed);
            }
            before_enqueue();
            self.queue
                .send(QueuedStdinFrame {
                    encoded,
                    completion: completion_sender,
                })
                .map_err(|_| ClaudeError::Closed)?;
        }
        Ok(completion)
    }
}

impl Drop for StdinState {
    fn drop(&mut self) {
        self.begin_close();
        if let Some(task) = self
            .writer_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            task.abort();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PendingControlKind {
    Initialize,
    Interrupt,
    CancelAsyncMessage,
    StopTask,
    RewindFiles,
    SetPermissionMode,
    SetModel,
    ApplyFlagSettings,
}

impl PendingControlKind {
    fn id_prefix(self) -> &'static str {
        match self {
            Self::Initialize => "req-init",
            Self::Interrupt => "req-int",
            Self::CancelAsyncMessage => "req-cancel",
            Self::StopTask => "req-stop-task",
            Self::RewindFiles => "req-rewind-files",
            Self::SetPermissionMode => "req-mode",
            Self::SetModel => "req-model",
            Self::ApplyFlagSettings => "req-flags",
        }
    }
}

/// Default deadline for the session-configuration control requests
/// (`set_permission_mode`, `set_model`, `apply_flag_settings`). The SDK itself
/// waits without a deadline; paseo-rs bounds the wait like upstream bounds its
/// interrupt (`INTERRUPT_SESSION_TIMEOUT_MS`).
pub const DEFAULT_CONTROL_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

struct PendingHostControl {
    kind: PendingControlKind,
    message_uuid: Option<String>,
    sender: oneshot::Sender<Result<ClaudeControlResponseSuccess, ClaudeControlError>>,
}

pub(crate) struct CompletedHostControl {
    pub(crate) request_id: String,
    pub(crate) kind: PendingControlKind,
    pub(crate) message_uuid: Option<String>,
    pub(crate) sender: oneshot::Sender<Result<ClaudeControlResponseSuccess, ClaudeControlError>>,
    pub(crate) result: Result<ClaudeControlResponseSuccess, ClaudeControlError>,
}

#[derive(Clone, Debug)]
pub(crate) struct PendingPermission {
    pub kind: PermissionRequestKind,
    pub control_request_id: String,
    pub public_id: String,
    pub tool_use_id: String,
    pub input: BTreeMap<String, Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PermissionReservationState {
    Pending,
    Responding,
    CanceledWhileResponding,
}

pub(crate) type PermissionResponseCompletion = watch::Receiver<Option<Result<(), ClaudeError>>>;
pub(crate) type PermissionResponseCompletionSender = watch::Sender<Option<Result<(), ClaudeError>>>;

#[derive(Clone, Debug)]
struct PermissionResponseOperation {
    response: AgentPermissionResponse,
    completion: PermissionResponseCompletion,
}

#[derive(Clone, Debug)]
struct PermissionReservation {
    permission: PendingPermission,
    state: PermissionReservationState,
    operation: Option<PermissionResponseOperation>,
}

fn non_blank(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.trim().is_empty())
}

fn question_input(
    original: &BTreeMap<String, Value>,
    updated: Option<&BTreeMap<String, Value>>,
) -> Option<BTreeMap<String, Value>> {
    let updated = updated?;
    let answers = updated.get("answers")?.as_object()?;
    let questions = updated
        .get("questions")
        .and_then(Value::as_array)
        .or_else(|| original.get("questions")?.as_array())?;
    let mut normalized = Map::new();
    for item in questions {
        let Some(text) = non_blank(&item["question"]) else {
            continue;
        };
        let lookup = |key: &str| answers.get(key).and_then(non_blank);
        if let Some(answer) = lookup(text).or_else(|| non_blank(&item["header"]).and_then(lookup)) {
            normalized.insert(text.into(), Value::String(answer.into()));
        }
    }
    if normalized.is_empty() {
        return None;
    }
    let mut merged = original.clone();
    merged.extend(updated.clone());
    if let Some(items) = merged.get_mut("questions").and_then(Value::as_array_mut) {
        for item in items.iter_mut().filter_map(Value::as_object_mut) {
            item.remove("allowOther");
        }
    }
    merged.insert("answers".into(), Value::Object(normalized));
    Some(merged)
}

pub(crate) enum PermissionResponseStart {
    Invalid(ClaudeError),
    Unknown,
    Write {
        pending: PendingPermission,
        target_mode: Option<&'static str>,
        completion: PermissionResponseCompletion,
        completion_sender: PermissionResponseCompletionSender,
    },
    InFlight {
        control_request_id: String,
        response_matches: bool,
        completion: PermissionResponseCompletion,
    },
}

#[derive(Default)]
pub(crate) struct ControlState {
    pub(crate) session_crons: usize,
    pub(crate) current_mode: Option<String>,
    pub(crate) plan_resume_mode: Option<&'static str>,
    next_ids: HashMap<&'static str, u64>,
    pending_stops: HashMap<String, Option<oneshot::Sender<String>>>,
    pending_host: HashMap<String, PendingHostControl>,
    permissions_by_control_id: HashMap<String, PermissionReservation>,
    control_id_by_public_id: HashMap<String, String>,
    failure: Option<String>,
    pub(crate) ignored_unknown_responses: usize,
}

impl ControlState {
    pub(crate) fn has_pending_work(&self) -> bool {
        self.session_crons > 0
            || !self.pending_stops.is_empty()
            || !self.pending_host.is_empty()
            || !self.permissions_by_control_id.is_empty()
    }

    pub(crate) fn observe_mode(&mut self, mode: &str) {
        self.current_mode = Some(mode.to_owned());
        self.plan_resume_mode = match mode {
            "plan" => return,
            "auto" => Some("auto"),
            "bypassPermissions" => Some("bypassPermissions"),
            _ => None,
        };
    }

    pub(crate) fn is_responding(&self, id: &str) -> bool {
        self.permissions_by_control_id
            .get(id)
            .is_some_and(|entry| entry.state == PermissionReservationState::Responding)
    }

    fn next_request_id(&mut self, kind: PendingControlKind) -> String {
        let prefix = kind.id_prefix();
        let next = self.next_ids.entry(prefix).or_insert(0);
        *next += 1;
        format!("{prefix}-{next:04}")
    }

    fn register_host(
        &mut self,
        kind: PendingControlKind,
        message_uuid: Option<String>,
    ) -> Result<
        (
            String,
            oneshot::Receiver<Result<ClaudeControlResponseSuccess, ClaudeControlError>>,
        ),
        ClaudeError,
    > {
        if let Some(reason) = &self.failure {
            return Err(ClaudeError::Control(ClaudeControlError::ChannelClosed {
                request_id: "unassigned".to_string(),
                reason: reason.clone(),
            }));
        }
        let request_id = self.next_request_id(kind);
        let (sender, receiver) = oneshot::channel();
        self.pending_host.insert(
            request_id.clone(),
            PendingHostControl {
                kind,
                message_uuid,
                sender,
            },
        );
        Ok((request_id, receiver))
    }

    pub(crate) fn complete_host(
        &mut self,
        response: &ClaudeControlResponsePayload,
    ) -> Option<CompletedHostControl> {
        let request_id = response.request_id();
        let pending = self.pending_host.remove(request_id)?;
        let result = match response {
            ClaudeControlResponsePayload::Success(success) => Ok(success.clone()),
            ClaudeControlResponsePayload::Error(error) => Err(ClaudeControlError::Remote {
                request_id: request_id.to_string(),
                error: error.error.clone(),
                error_code: error.error_code.clone(),
            }),
        };
        Some(CompletedHostControl {
            request_id: request_id.to_string(),
            kind: pending.kind,
            message_uuid: pending.message_uuid,
            sender: pending.sender,
            result,
        })
    }

    pub(crate) fn ignore_unknown_response(&mut self) {
        self.ignored_unknown_responses += 1;
    }

    pub(crate) fn cancel_host(&mut self, request_id: &str) -> Option<PendingControlKind> {
        if let Some(pending) = self.pending_host.remove(request_id) {
            let _ = pending.sender.send(Err(ClaudeControlError::Cancelled {
                request_id: request_id.to_string(),
            }));
            Some(pending.kind)
        } else {
            None
        }
    }

    pub(crate) fn register_permission(&mut self, permission: PendingPermission) -> bool {
        if self
            .permissions_by_control_id
            .contains_key(&permission.control_request_id)
        {
            return false;
        }
        self.control_id_by_public_id.insert(
            permission.public_id.clone(),
            permission.control_request_id.clone(),
        );
        self.permissions_by_control_id.insert(
            permission.control_request_id.clone(),
            PermissionReservation {
                permission,
                state: PermissionReservationState::Pending,
                operation: None,
            },
        );
        true
    }

    pub(crate) fn begin_permission_response(
        &mut self,
        public_id: &str,
        response: &AgentPermissionResponse,
    ) -> PermissionResponseStart {
        let Some(control_id) = self.control_id_by_public_id.get(public_id).cloned() else {
            return PermissionResponseStart::Unknown;
        };
        let Some(reservation) = self.permissions_by_control_id.get_mut(&control_id) else {
            return PermissionResponseStart::Unknown;
        };
        match reservation.state {
            PermissionReservationState::Pending => {
                let mut pending = reservation.permission.clone();
                let mut target_mode = None;
                if let AgentPermissionResponse::Allow {
                    updated_input,
                    selected_action_id,
                    ..
                } = response
                {
                    match pending.kind {
                        PermissionRequestKind::Question => {
                            let Some(input) =
                                question_input(&pending.input, updated_input.as_ref())
                            else {
                                return PermissionResponseStart::Invalid(ClaudeError::Control(
                                    ClaudeControlError::Remote {
                                        request_id: public_id.to_owned(),
                                        error_code: Some("question_answer_required".into()),
                                        error: format!(
                                            "Permission request '{public_id}' requires updatedInput.answers keyed by a question's full text or header, with a non-empty string value. The request is still pending; retry with that shape."
                                        ),
                                    },
                                ));
                            };
                            pending.input = input;
                        }
                        PermissionRequestKind::Plan => {
                            target_mode = Some(
                                match (selected_action_id.as_deref(), self.plan_resume_mode) {
                                    (Some("implement_resume"), Some(mode)) => mode,
                                    _ => "acceptEdits",
                                },
                            );
                        }
                        _ => {}
                    }
                }
                reservation.state = PermissionReservationState::Responding;
                let (completion_sender, completion) = watch::channel(None);
                reservation.operation = Some(PermissionResponseOperation {
                    response: response.clone(),
                    completion: completion.clone(),
                });
                PermissionResponseStart::Write {
                    pending,
                    target_mode,
                    completion,
                    completion_sender,
                }
            }
            PermissionReservationState::Responding => {
                let Some(operation) = reservation.operation.as_ref() else {
                    return PermissionResponseStart::Unknown;
                };
                PermissionResponseStart::InFlight {
                    control_request_id: control_id,
                    response_matches: operation.response.eq(response),
                    completion: operation.completion.clone(),
                }
            }
            PermissionReservationState::CanceledWhileResponding => PermissionResponseStart::Unknown,
        }
    }

    pub(crate) fn finish_permission_response_success(
        &mut self,
        control_id: &str,
    ) -> Option<PendingPermission> {
        match self.permissions_by_control_id.get(control_id)?.state {
            PermissionReservationState::Responding => {
                let reservation = self.permissions_by_control_id.remove(control_id)?;
                self.control_id_by_public_id
                    .remove(&reservation.permission.public_id);
                Some(reservation.permission)
            }
            PermissionReservationState::CanceledWhileResponding => {
                let reservation = self.permissions_by_control_id.remove(control_id)?;
                self.control_id_by_public_id
                    .remove(&reservation.permission.public_id);
                None
            }
            PermissionReservationState::Pending => None,
        }
    }

    pub(crate) fn restore_permission_response(&mut self, control_id: &str) -> bool {
        match self
            .permissions_by_control_id
            .get(control_id)
            .map(|entry| entry.state)
        {
            Some(PermissionReservationState::Responding) => {
                if let Some(reservation) = self.permissions_by_control_id.get_mut(control_id) {
                    reservation.state = PermissionReservationState::Pending;
                    reservation.operation = None;
                }
                true
            }
            Some(PermissionReservationState::CanceledWhileResponding) => {
                if let Some(reservation) = self.permissions_by_control_id.remove(control_id) {
                    self.control_id_by_public_id
                        .remove(&reservation.permission.public_id);
                }
                false
            }
            _ => false,
        }
    }

    pub(crate) fn take_permission_by_control_id(
        &mut self,
        control_id: &str,
    ) -> Option<PendingPermission> {
        match self.permissions_by_control_id.get(control_id)?.state {
            PermissionReservationState::Pending => {
                let reservation = self.permissions_by_control_id.remove(control_id)?;
                self.control_id_by_public_id
                    .remove(&reservation.permission.public_id);
                Some(reservation.permission)
            }
            PermissionReservationState::Responding => {
                let reservation = self.permissions_by_control_id.get_mut(control_id)?;
                reservation.state = PermissionReservationState::CanceledWhileResponding;
                let permission = reservation.permission.clone();
                self.control_id_by_public_id.remove(&permission.public_id);
                Some(permission)
            }
            PermissionReservationState::CanceledWhileResponding => None,
        }
    }

    pub(crate) fn take_all_permissions(&mut self) -> Vec<PendingPermission> {
        let control_ids = self
            .permissions_by_control_id
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        let mut permissions = Vec::new();
        for control_id in control_ids {
            if let Some(permission) = self.take_permission_by_control_id(&control_id) {
                permissions.push(permission);
            }
        }
        permissions
    }

    pub(crate) fn take_permissions_excluding_tool_use_ids(
        &mut self,
        excluded_tool_use_ids: &[String],
    ) -> Vec<PendingPermission> {
        let control_ids = self
            .permissions_by_control_id
            .iter()
            .filter(|(_, reservation)| {
                !excluded_tool_use_ids
                    .iter()
                    .any(|tool_use_id| tool_use_id == &reservation.permission.tool_use_id)
            })
            .map(|(control_id, _)| control_id.clone())
            .collect::<Vec<_>>();
        let mut permissions = Vec::new();
        for control_id in control_ids {
            if let Some(permission) = self.take_permission_by_control_id(&control_id) {
                permissions.push(permission);
            }
        }
        permissions
    }

    pub(crate) fn take_permissions_by_tool_use_ids(
        &mut self,
        tool_use_ids: &[String],
    ) -> Vec<PendingPermission> {
        let control_ids = self
            .permissions_by_control_id
            .iter()
            .filter(|(_, reservation)| {
                tool_use_ids
                    .iter()
                    .any(|tool_use_id| tool_use_id == &reservation.permission.tool_use_id)
            })
            .map(|(control_id, _)| control_id.clone())
            .collect::<Vec<_>>();
        let mut permissions = Vec::new();
        for control_id in control_ids {
            if let Some(permission) = self.take_permission_by_control_id(&control_id) {
                permissions.push(permission);
            }
        }
        permissions
    }

    pub(crate) fn notify_stop(&mut self, task_id: &str, status: &str) {
        // Keep the reservation until the acknowledgement also arrives.
        if let Some(sender) = self.pending_stops.get_mut(task_id).and_then(Option::take) {
            let _ = sender.send(status.to_owned());
        }
    }

    pub(crate) fn fail_all(&mut self, reason: &str) -> Vec<PendingPermission> {
        self.failure = Some(reason.to_string());
        self.pending_stops.clear();
        let pending = std::mem::take(&mut self.pending_host);
        for (request_id, control) in pending {
            let _ = control.sender.send(Err(ClaudeControlError::ChannelClosed {
                request_id,
                reason: reason.to_string(),
            }));
        }
        self.take_all_permissions()
    }
}

pub(crate) fn lock_control(state: &Arc<Mutex<ControlState>>) -> MutexGuard<'_, ControlState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) enum ControlLifecycleEvent {
    UserSubmitted(String),
    ModelConfigured(Option<String>),
    InterruptStarted(String),
    InterruptFailed(String),
}

type ControlLifecycleListener = Arc<dyn Fn(ControlLifecycleEvent) + Send + Sync>;

/// Correlated client for host-originated control operations. It never exposes
/// child-process handles; callers use the typed operations only.
#[derive(Clone)]
pub struct ClaudeControlClient {
    state: Arc<Mutex<ControlState>>,
    stdin: SharedStdin,
    lifecycle_listener: Option<ControlLifecycleListener>,
}

const CONNECTION_LOST: &str = "Background work stop: connection lost";

struct StopReservation {
    client: ClaudeControlClient,
    task_id: String,
    request_id: String,
}

impl Drop for StopReservation {
    fn drop(&mut self) {
        let mut state = lock_control(&self.client.state);
        state.pending_stops.remove(&self.task_id);
        let pending = state.cancel_host(&self.request_id).is_some();
        drop(state);
        if pending {
            let _ = self
                .client
                .enqueue_frame(&ClaudeOutboundFrame::ControlCancelRequest {
                    request_id: self.request_id.clone(),
                });
        }
    }
}

impl ClaudeControlClient {
    /// Keep the prior mode across a Claude query restart without carrying over pending requests.
    pub fn inherit_plan_resume_mode(&self, previous: &Self) {
        let resume_mode = lock_control(&previous.state).plan_resume_mode;
        let mut state = lock_control(&self.state);
        if state.current_mode.as_deref() == Some("plan") {
            state.plan_resume_mode = resume_mode;
        }
    }

    pub(crate) fn new(state: Arc<Mutex<ControlState>>, stdin: SharedStdin) -> Self {
        Self {
            state,
            stdin,
            lifecycle_listener: None,
        }
    }

    pub(crate) fn with_lifecycle_listener(
        mut self,
        listener: impl Fn(ControlLifecycleEvent) + Send + Sync + 'static,
    ) -> Self {
        self.lifecycle_listener = Some(Arc::new(listener));
        self
    }

    fn notify_lifecycle(&self, event: ControlLifecycleEvent) {
        if let Some(listener) = &self.lifecycle_listener {
            listener(event);
        }
    }

    /// Give up on interrupt requests that never received a `control_response`,
    /// mirroring upstream, which stops waiting on `query.interrupt()` after its
    /// timeout and writes nothing else on the wire. Each cancelled request is
    /// reported through the same failure path as a rejected interrupt so the
    /// translator releases any deferred result and the runtime stops counting it
    /// as pending work.
    pub(crate) fn expire_pending_interrupts(&self) {
        let expired = {
            let mut state = lock_control(&self.state);
            let request_ids = state
                .pending_host
                .iter()
                .filter(|(_, pending)| pending.kind == PendingControlKind::Interrupt)
                .map(|(request_id, _)| request_id.clone())
                .collect::<Vec<_>>();
            for request_id in &request_ids {
                let _ = state.cancel_host(request_id);
            }
            request_ids
        };
        for request_id in expired {
            self.notify_lifecycle(ControlLifecycleEvent::InterruptFailed(request_id));
        }
    }

    pub(crate) fn enqueue_frame(
        &self,
        frame: &ClaudeOutboundFrame,
    ) -> Result<oneshot::Receiver<Result<(), ClaudeError>>, ClaudeError> {
        let encoded = ClaudeWireCodec::encode_outbound(frame)?;
        if self.stdin.is_closing() {
            return Err(ClaudeError::Closed);
        }
        let mut lifecycle_event = match frame {
            ClaudeOutboundFrame::User(message) => {
                Some(ControlLifecycleEvent::UserSubmitted(message.uuid.clone()))
            }
            ClaudeOutboundFrame::ControlRequest(request)
                if matches!(&request.request, ClaudeControlRequestInner::Interrupt(_)) =>
            {
                Some(ControlLifecycleEvent::InterruptStarted(
                    request.request_id.clone(),
                ))
            }
            _ => None,
        };
        self.stdin.enqueue_frame(encoded, || {
            if let Some(event) = lifecycle_event.take() {
                self.notify_lifecycle(event);
            }
        })
    }

    pub(crate) async fn write_frame(&self, frame: &ClaudeOutboundFrame) -> Result<(), ClaudeError> {
        let completion = self.enqueue_frame(frame)?;
        completion.await.map_err(|_| ClaudeError::Closed)?
    }

    async fn send_request(
        &self,
        kind: PendingControlKind,
        inner: ClaudeControlRequestInner,
    ) -> Result<ClaudeControlResponseSuccess, ClaudeError> {
        let message_uuid = match &inner {
            ClaudeControlRequestInner::CancelAsyncMessage(request) => {
                Some(request.message_uuid.clone())
            }
            _ => None,
        };
        let (request_id, receiver) = {
            let mut state = lock_control(&self.state);
            state.register_host(kind, message_uuid)?
        };
        let request = ClaudeControlRequest {
            request_id: request_id.clone(),
            request: inner,
        };
        if let Err(error) = self
            .write_frame(&ClaudeOutboundFrame::ControlRequest(request))
            .await
        {
            {
                let mut state = lock_control(&self.state);
                let _ = state.cancel_host(&request_id);
            }
            if kind == PendingControlKind::Interrupt {
                self.notify_lifecycle(ControlLifecycleEvent::InterruptFailed(request_id.clone()));
            }
            return Err(error);
        }
        let result = receiver.await.map_err(|_| {
            ClaudeError::Control(ClaudeControlError::ChannelClosed {
                request_id: request_id.clone(),
                reason: "response waiter was dropped".to_string(),
            })
        })?;
        if kind == PendingControlKind::Interrupt
            && matches!(&result, Err(ClaudeControlError::Cancelled { .. }))
        {
            self.notify_lifecycle(ControlLifecycleEvent::InterruptFailed(request_id.clone()));
        }
        result.map_err(ClaudeError::Control)
    }

    /// Send a host control request and wait at most `deadline` for its
    /// response. On expiry the pending request is dropped and a
    /// `control_cancel_request` is written, as the SDK does when a request's
    /// abort signal fires; a late response is then ignored as unknown.
    async fn send_request_with_timeout(
        &self,
        kind: PendingControlKind,
        inner: ClaudeControlRequestInner,
        deadline: Duration,
    ) -> Result<ClaudeControlResponseSuccess, ClaudeError> {
        let subtype = inner.subtype().to_string();
        let (request_id, receiver) = {
            let mut state = lock_control(&self.state);
            state.register_host(kind, None)?
        };
        let request = ClaudeControlRequest {
            request_id: request_id.clone(),
            request: inner,
        };
        if let Err(error) = self
            .write_frame(&ClaudeOutboundFrame::ControlRequest(request))
            .await
        {
            let _ = lock_control(&self.state).cancel_host(&request_id);
            return Err(error);
        }
        match tokio::time::timeout(deadline, receiver).await {
            Ok(result) => result
                .map_err(|_| {
                    ClaudeError::Control(ClaudeControlError::ChannelClosed {
                        request_id: request_id.clone(),
                        reason: "response waiter was dropped".to_string(),
                    })
                })?
                .map_err(ClaudeError::Control),
            Err(_) => {
                let still_pending = lock_control(&self.state).cancel_host(&request_id).is_some();
                if still_pending {
                    // Best effort: the CLI may already be gone.
                    let _ = self.enqueue_frame(&ClaudeOutboundFrame::ControlCancelRequest {
                        request_id: request_id.clone(),
                    });
                }
                Err(ClaudeError::Control(ClaudeControlError::Timeout {
                    request_id,
                    subtype,
                    timeout_ms: u64::try_from(deadline.as_millis()).unwrap_or(u64::MAX),
                }))
            }
        }
    }

    /// SDK Query.rewindFiles(messageId, { dryRun: false }).
    pub(crate) async fn rewind_files(
        &self,
        message_id: &str,
        deadline: Duration,
    ) -> Result<ClaudeControlResponseSuccess, ClaudeError> {
        self.send_request_with_timeout(
            PendingControlKind::RewindFiles,
            ClaudeControlRequestInner::Unknown {
                subtype: "rewind_files".into(),
                raw: Map::from_iter([
                    ("user_message_id".into(), Value::String(message_id.into())),
                    ("dry_run".into(), Value::Bool(false)),
                ]),
            },
            deadline,
        )
        .await
    }

    /// Reserve and enqueue in actor order, then wait independently of the actor.
    pub fn stop_task(&self, task_id: &str) -> impl Future<Output = Result<(), String>> + use<> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        let started = (|| {
            let (sender, outcome) = oneshot::channel();
            let (request_id, ack) = {
                let mut state = lock_control(&self.state);
                if state.pending_stops.contains_key(task_id) {
                    return Err("Stop is already pending");
                }
                let request = state
                    .register_host(PendingControlKind::StopTask, None)
                    .map_err(|_| "Background work is no longer available")?;
                state.pending_stops.insert(task_id.to_owned(), Some(sender));
                request
            };
            let reservation = StopReservation {
                client: self.clone(),
                task_id: task_id.to_owned(),
                request_id: request_id.clone(),
            };
            let write = self
                .enqueue_frame(&ClaudeOutboundFrame::ControlRequest(ClaudeControlRequest {
                    request_id,
                    request: ClaudeControlRequestInner::Unknown {
                        subtype: "stop_task".into(),
                        raw: Map::from_iter([("task_id".into(), Value::String(task_id.into()))]),
                    },
                }))
                .map_err(|_| CONNECTION_LOST)?;
            Ok((reservation, write, ack, outcome))
        })();
        async move {
            let (reservation, write, ack, outcome) = started?;
            let acknowledged = async {
                write
                    .await
                    .map_err(|_| CONNECTION_LOST)?
                    .map_err(|_| CONNECTION_LOST)?;
                ack.await
                    .map_err(|_| CONNECTION_LOST)?
                    .map_err(|error| match error {
                        ClaudeControlError::ChannelClosed { .. } => CONNECTION_LOST.to_owned(),
                        ClaudeControlError::Remote { error, .. } => error,
                        other => other.to_string(),
                    })
            };
            let stopped = async {
                let status = outcome.await.map_err(|_| CONNECTION_LOST)?;
                if status != "stopped" {
                    return Err(format!("Background work stop: {status}"));
                }
                Ok(())
            };
            tokio::time::timeout_at(deadline, async { tokio::try_join!(acknowledged, stopped) })
                .await
                .map_err(|_| "Background work stop: timeout")??;
            if lock_control(&reservation.client.state).failure.is_some() {
                return Err("Background work connection changed".into());
            }
            Ok(())
        }
    }

    /// `Query.setPermissionMode(mode)`. Live: no restart.
    pub async fn set_permission_mode(
        &self,
        mode: ClaudePermissionMode,
        deadline: Duration,
    ) -> Result<(), ClaudeError> {
        self.set_live_mode(mode.as_str(), deadline).await
    }

    pub(crate) async fn set_live_mode(
        &self,
        mode: &str,
        deadline: Duration,
    ) -> Result<(), ClaudeError> {
        self.send_request_with_timeout(
            PendingControlKind::SetPermissionMode,
            ClaudeControlRequestInner::SetPermissionMode(ClaudeSetPermissionModeRequest {
                mode: mode.to_string(),
                extra: Map::new(),
            }),
            deadline,
        )
        .await?;
        lock_control(&self.state).observe_mode(mode);
        Ok(())
    }

    /// `Query.setModel(model)`. `None` (or a blank id, which upstream
    /// normalizes to `undefined`) selects Claude Code's default model.
    pub async fn set_model(
        &self,
        model: Option<&str>,
        deadline: Duration,
    ) -> Result<(), ClaudeError> {
        let model = model
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(ToOwned::to_owned);
        self.send_request_with_timeout(
            PendingControlKind::SetModel,
            ClaudeControlRequestInner::SetModel(ClaudeSetModelRequest {
                model: model.clone(),
                extra: Map::new(),
            }),
            deadline,
        )
        .await?;
        self.notify_lifecycle(ControlLifecycleEvent::ModelConfigured(model));
        Ok(())
    }

    /// `Query.applyFlagSettings(settings)`: merge `effortLevel`, `fastMode`
    /// and/or `ultracode` into the live session's flag settings layer.
    pub async fn apply_flag_settings(
        &self,
        settings: &ClaudeFlagSettings,
        deadline: Duration,
    ) -> Result<(), ClaudeError> {
        if settings.is_empty() {
            return Err(ClaudeError::InvalidState {
                expected: "at least one flag setting to apply",
                actual: "an empty settings object".to_string(),
            });
        }
        self.send_request_with_timeout(
            PendingControlKind::ApplyFlagSettings,
            ClaudeControlRequestInner::ApplyFlagSettings(ClaudeApplyFlagSettingsRequest {
                settings: settings.to_json_map(),
                extra: Map::new(),
            }),
            deadline,
        )
        .await
        .map(|_| ())
    }

    pub async fn initialize(&self) -> Result<ClaudeInitializeResponse, ClaudeError> {
        self.initialize_with_mcp(None, None).await
    }

    pub(crate) async fn initialize_with_mcp(
        &self,
        server: Option<&str>,
        http_servers: Option<&Value>,
    ) -> Result<ClaudeInitializeResponse, ClaudeError> {
        let mut extra = Map::from_iter([
            (
                "hooks".into(),
                Value::Object(Map::from_iter(OBSERVATION_HOOKS.map(|(event, id)| {
                    (event.into(), serde_json::json!([{"hookCallbackIds":[id]}]))
                }))),
            ),
            ("forwardSubagentText".into(), Value::Bool(true)),
            ("perTaskStopAffordance".into(), Value::Bool(true)),
        ]);
        if let Some(name) = server {
            extra.insert("sdkMcpServers".into(), serde_json::json!([name]));
        }
        if let Some(servers) = http_servers {
            extra.insert("mcpServers".into(), servers.clone());
        }
        let success = self
            .send_request(
                PendingControlKind::Initialize,
                ClaudeControlRequestInner::Initialize(ClaudeInitializeRequest { extra }),
            )
            .await?;
        let response = success.response.unwrap_or_default();
        for field in [
            "commands",
            "agents",
            "output_style",
            "available_output_styles",
            "models",
            "account",
        ] {
            if !response.contains_key(field) {
                return Err(ClaudeError::Control(
                    ClaudeControlError::MalformedResponse {
                        request_id: success.request_id.clone(),
                        reason: format!("initialize response is missing required field `{field}`"),
                    },
                ));
            }
        }
        let parsed = ClaudeInitializeResponse {
            claude_code_version: response
                .get("claude_code_version")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            raw: json_map_to_btree(&response),
        };
        Ok(parsed)
    }

    pub async fn interrupt(
        &self,
        cancel_queued: bool,
    ) -> Result<ClaudeInterruptReceipt, ClaudeError> {
        let success = self
            .send_request(
                PendingControlKind::Interrupt,
                ClaudeControlRequestInner::Interrupt(ClaudeInterruptRequest {
                    cancel_queued: cancel_queued.then_some(true),
                    extra: Map::new(),
                }),
            )
            .await?;
        let response = success.response.unwrap_or_default();
        let still_queued = response
            .get("still_queued")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect::<Vec<_>>()
            });
        let cancelled = response
            .get("cancelled")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect::<Vec<_>>()
            });
        Ok(ClaudeInterruptReceipt {
            still_queued,
            cancelled,
        })
    }

    pub async fn cancel_message(
        &self,
        message_uuid: impl Into<String>,
    ) -> Result<bool, ClaudeError> {
        let success = self
            .send_request(
                PendingControlKind::CancelAsyncMessage,
                ClaudeControlRequestInner::CancelAsyncMessage(ClaudeCancelAsyncMessageRequest {
                    message_uuid: message_uuid.into(),
                    extra: Map::new(),
                }),
            )
            .await?;
        let response = success.response.unwrap_or_default();
        match response.get("cancelled") {
            Some(Value::Bool(cancelled)) => Ok(*cancelled),
            Some(_) => Err(ClaudeError::Control(
                ClaudeControlError::MalformedResponse {
                    request_id: success.request_id.clone(),
                    reason: "cancel_async_message response field `cancelled` is not a boolean"
                        .to_string(),
                },
            )),
            None => Err(ClaudeError::Control(
                ClaudeControlError::MalformedResponse {
                    request_id: success.request_id.clone(),
                    reason: "cancel_async_message response is missing required field `cancelled`"
                        .to_string(),
                },
            )),
        }
    }
}

fn mark_stdin_closed(
    closing: &Arc<AtomicBool>,
    close_sender: &watch::Sender<bool>,
    submission: &Arc<std::sync::Mutex<()>>,
) {
    let _submission = submission
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !closing.swap(true, Ordering::SeqCst) {
        let _ = close_sender.send(true);
    }
}

async fn run_stdin_writer(
    mut queue: mpsc::UnboundedReceiver<QueuedStdinFrame>,
    mut writer: StdinWriter,
    closing: Arc<AtomicBool>,
    close_sender: watch::Sender<bool>,
    mut close_receiver: watch::Receiver<bool>,
    submission: Arc<std::sync::Mutex<()>>,
) {
    loop {
        if closing.load(Ordering::SeqCst) {
            break;
        }
        let frame = tokio::select! {
            _ = close_receiver.changed() => {
                break;
            }
            frame = queue.recv() => {
                let Some(frame) = frame else {
                    break;
                };
                frame
            }
        };
        let result = write_owned_stdin_frame(&mut writer, frame.encoded, &mut close_receiver).await;
        if matches!(&result, Err(ClaudeError::Io { .. })) {
            mark_stdin_closed(&closing, &close_sender, &submission);
        }
        let _ = frame.completion.send(result);
    }
    drop(writer);
    while let Ok(frame) = queue.try_recv() {
        let _ = frame.completion.send(Err(ClaudeError::Closed));
    }
}

async fn write_owned_stdin_frame(
    writer: &mut StdinWriter,
    encoded: String,
    close_receiver: &mut watch::Receiver<bool>,
) -> Result<(), ClaudeError> {
    if *close_receiver.borrow() {
        return Err(ClaudeError::Closed);
    }
    tokio::select! {
        result = async {
            writer
                .write_all(encoded.as_bytes())
                .await
                .map_err(|error| ClaudeError::io("write Claude stdin", error))?;
            writer
                .flush()
                .await
                .map_err(|error| ClaudeError::io("flush Claude stdin", error))
        } => result,
        _ = close_receiver.changed() => Err(ClaudeError::Closed),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClaudeInitializeResponse {
    pub claude_code_version: Option<String>,
    pub raw: BTreeMap<String, Value>,
}

/// Receipt returned by the verified interrupt control response. `still_queued`
/// is optional because older CLIs may return an empty success object.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClaudeInterruptReceipt {
    pub still_queued: Option<Vec<String>>,
    pub cancelled: Option<Vec<String>>,
}

#[cfg(test)]
mod permission_tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn plan_resume_survives_control_replacement() {
        let client = || {
            ClaudeControlClient::new(
                Arc::default(),
                Arc::new(StdinState::new(Box::new(tokio::io::sink()))),
            )
        };
        for prior in ["bypassPermissions", "auto"] {
            let previous = client();
            lock_control(&previous.state).observe_mode(prior);
            lock_control(&previous.state).observe_mode("plan");
            let replacement = client();
            lock_control(&replacement.state).observe_mode("plan");
            replacement.inherit_plan_resume_mode(&previous);
            assert_eq!(
                lock_control(&replacement.state).plan_resume_mode,
                Some(prior)
            );
        }
    }

    #[test]
    fn plan_resume_requires_an_eligible_prior_mode_and_explicit_action() {
        for (prior, action, expected) in [
            (
                "bypassPermissions",
                Some("implement_resume"),
                "bypassPermissions",
            ),
            ("auto", None, "acceptEdits"),
            ("auto", Some("other"), "acceptEdits"),
            ("default", Some("implement_resume"), "acceptEdits"),
        ] {
            let mut state = ControlState::default();
            state.observe_mode(prior);
            state.observe_mode("plan");
            assert!(state.register_permission(PendingPermission {
                kind: PermissionRequestKind::Plan,
                control_request_id: "control".into(),
                public_id: "public".into(),
                tool_use_id: "tool".into(),
                input: BTreeMap::new(),
            }));
            let response = AgentPermissionResponse::Allow {
                selected_action_id: action.map(str::to_owned),
                updated_input: None,
                updated_permissions: None,
            };
            let PermissionResponseStart::Write { target_mode, .. } =
                state.begin_permission_response("public", &response)
            else {
                panic!("expected a reserved approval")
            };
            assert_eq!(target_mode, Some(expected));
        }
    }

    #[test]
    fn question_input_matches_only_deliverable_answers() {
        let original = serde_json::from_value(json!({
            "questions":[{"question":"Pick one", "header":"Pick","allowOther":true},{"question":"Optional"}],
            "answers":{"Pick":"old"}, "keep":1
        })).unwrap();
        let normalize =
            |updated| question_input(&original, Some(&serde_json::from_value(updated).unwrap()));
        for invalid in [
            json!({}),
            json!({"answers":{"Pick":"  ","Optional":false,"extra":"ignored"}}),
            json!({"questions":[],"answers":{"Pick":"a"}}),
        ] {
            assert_eq!(normalize(invalid), None);
        }
        let input =
            normalize(json!({"answers":{"Pick":" a ","unknown":"b","Pick one":" "}})).unwrap();
        assert_eq!(input["answers"], json!({"Pick one":" a "}));
        assert_eq!(
            input["questions"],
            json!([{"question":"Pick one","header":"Pick"},{"question":"Optional"}])
        );
        assert_eq!(input["keep"], 1);
        assert_eq!(
            normalize(json!({"answers":{"Pick":"a","Pick one":"b"}})).unwrap()["answers"],
            json!({"Pick one":"b"})
        );
        assert_eq!(
            normalize(json!({"questions":[{"question":"New"}],"answers":{"New":"yes"}})).unwrap()["answers"],
            json!({"New":"yes"})
        );
    }
}
