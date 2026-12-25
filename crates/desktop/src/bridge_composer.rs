//! The composer's daemon requests, run on the bridge's composer connection: messages with
//! images and uploaded files, new agents from drafts, control changes, uploads, the provider
//! catalogue and a draft's toggle controls.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use paseo_client::{
    DaemonClient, agent_config_apply_request, list_provider_features_request,
    list_provider_models_request, list_provider_modes_request, new_request_id,
    provider_controls_list_request, providers_snapshot_request_with_if_none_match,
    set_agent_mode_request, set_agent_model_request, set_agent_thinking_request,
};
use paseo_protocol::workspace::{
    FirstAgentContext, WorkspaceCreateRequestPayload, WorkspaceInitialAgent,
};
use paseo_protocol::{
    AgentAttachment, AgentConfigApply, AgentCreateFields, AgentCreateRequest, AgentFeature,
    AgentMetadataUpdateRequest, AgentOptionControl, AgentProviderSwitchRequestPayload,
    AgentSessionConfig, AgentSnapshot, EntityMetadata, ImageAttachment, NonEmptyString,
    NormalizedAttachments, OptionalNullable, ProviderDraftConfig, ProviderOptions,
    ProviderSnapshotEntry, ProviderStatus, ProviderSwitchTurnBehavior,
    SendAgentMessageRequestPayload, SessionInboundMessage, SessionOutboundMessage, UuidString,
};
use serde_json::Value;

use crate::bridge::{BridgeEvent, SEND_AGENT_MESSAGE_TIMEOUT};
use crate::composer::{
    self, AgentConfig, ComposerImage, ConfigChange, ContextUsage, DraftControlsQuery, ForkSetup,
    ImageSource, ListedControls, ModeChoice, ModelChoice, NewAgentRequest, OutgoingMessage,
    ProviderCatalog, ProviderNotice, SendBehavior, SendDispatch, SessionReport, ThinkingChoice,
    ToggleControl, UploadedFile,
};
use crate::i18n::{Lang, LangHandle, tr, trf};
use crate::timeline::NoticeLevel;

/// How long agent creation and control changes may take to be answered. The daemon waits up
/// to 30 seconds for each of Claude's control responses (and launches Claude to create an
/// agent) before it answers, so the connection's short default would give up on a change the
/// daemon still applies.
pub(crate) const COMPOSER_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// How long an agent creation (`agent.create` or `workspace.create`) may wait to be answered:
/// no client-side deadline. Upstream sends both through `CreationClient` with `timeout: 0`
/// (`packages/client/src/daemon-client-core.ts`), so only a broken connection or an error
/// reply fails them. The daemon waits up to 120 seconds for the run to start before answering
/// (`AGENT_RUN_START_TIMEOUT_MS`), plus the time to prepare the workspace and provider.
/// `Duration::MAX` is safe here: `read_response_within` hands these replies (read in
/// `BinaryMode::None`) to `tokio::time::timeout`, which leaves its timer unset when
/// `Instant::checked_add` overflows instead of panicking.
pub(crate) const CREATION_REQUEST_TIMEOUT: Duration = Duration::MAX;

/// How long a composer request may take to be answered: a message send allows the daemon's
/// 120-second wait for the run to start (upstream `SEND_AGENT_MESSAGE_TIMEOUT_MS`), so a send
/// that is merely slow to start is not reported as failed; every other request keeps
/// `COMPOSER_REQUEST_TIMEOUT`.
pub(crate) fn request_timeout(message: &SessionInboundMessage) -> Duration {
    match message {
        SessionInboundMessage::SendAgentMessage(_)
        | SessionInboundMessage::AgentProviderSwitch(_) => SEND_AGENT_MESSAGE_TIMEOUT,
        _ => COMPOSER_REQUEST_TIMEOUT,
    }
}

/// How long a model change may take to be answered: the daemon can wait on three of Claude's
/// control responses for it (`set_model`, then the Ultracode and fast-mode flag settings), each
/// for up to 30 seconds.
const MODEL_CHANGE_TIMEOUT: Duration = Duration::from_secs(100);

/// Inline images share one WebSocket message with the rest of the request, whose limit is
/// 100 MiB on both daemons; the base64 of the images must leave room for the rest.
const MAX_INLINE_IMAGE_BASE64_BYTES: usize = 90 * 1024 * 1024;

/// A message's images, as the host takes them: uploaded files with `role: "image"` when it
/// advertises `uploadedImageAttachments` (upstream `prepareImageAttachmentsForSend`), else
/// inline base64 `images[]` for Claude formats and ordinary uploads for BMP/TIFF.
#[derive(Clone, Default)]
struct PreparedImages {
    inline: Vec<ImageAttachment>,
    uploaded: Vec<AgentAttachment>,
}

/// Bound retained upload references separately for sends and creations.
const MAX_PREPARED: usize = 8;

/// The uploaded images of pending sends and recent creations: a resend under the same message
/// id, or an unchanged draft sent again, carries the same uploaded references, so the host's
/// receipt or creation fingerprint still matches the first attempt's. Images sent inline need
/// no keeping (encoded again, they are the same), and a creation's are kept apart from the
/// sends', so failed sends never push them out.
#[derive(Default)]
pub(crate) struct PreparedSends {
    by_message: Vec<(String, PreparedImages)>,
    by_creation: Vec<(String, PreparedImages)>,
}

fn take_prepared(list: &mut Vec<(String, PreparedImages)>, id: &str) -> Option<PreparedImages> {
    let index = list.iter().position(|(kept, _)| kept == id)?;
    Some(list.remove(index).1)
}

fn keep_prepared(list: &mut Vec<(String, PreparedImages)>, id: String, images: PreparedImages) {
    list.retain(|(kept, _)| *kept != id);
    if images.uploaded.is_empty() {
        return;
    }
    list.push((id, images));
    if list.len() > MAX_PREPARED {
        list.remove(0);
    }
}

impl PreparedSends {
    /// The daemon accepted the message: its images are not needed again.
    pub(crate) fn forget(&mut self, message_id: &str) {
        self.by_message.retain(|(id, _)| id != message_id);
    }
}

/// Reads (off the runtime's worker threads) the images of a message and uploads or encodes
/// them. A withdrawn send can leave a prefix of completed uploads for an unchanged retry.
async fn prepare_images(
    client: &mut DaemonClient,
    images: Vec<ComposerImage>,
    prepared: &mut PreparedImages,
    dispatch: Option<&SendDispatch>,
    lang: &LangHandle,
) -> Result<(), String> {
    let upload = client.supports_uploaded_image_attachments();
    // A retry can resume a mixed prefix of inline images and ordinary uploads.
    let mut inline_bytes: usize = prepared.inline.iter().map(|image| image.data.len()).sum();
    for image in images
        .into_iter()
        .skip(prepared.uploaded.len() + prepared.inline.len())
    {
        if dispatch.is_some_and(SendDispatch::withdrawn) {
            break;
        }
        let (file_name, bytes) = match image.source {
            ImageSource::Bytes(bytes) => (image_file_name(&image.mime_type), bytes.to_vec()),
            ImageSource::File { name, bytes } => (name, bytes.to_vec()),
            ImageSource::Path(path) => {
                let name = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| image_file_name(&image.mime_type));
                (name, read_file(path, lang).await?)
            }
        };
        if dispatch.is_some_and(SendDispatch::withdrawn) {
            break;
        }
        if bytes.len() as u64 > composer::MAX_ATTACHMENT_BYTES {
            return Err(trf(
                lang.get(),
                "{0}が大きすぎます（最大50 MB）",
                &[&file_name],
            ));
        }
        if let composer::ImageDelivery::Upload(role) =
            composer::image_delivery(&image.mime_type, upload)
        {
            let file = client
                .upload_file(&file_name, &image.mime_type, &bytes, None)
                .await
                .map_err(|error| trf(lang.get(), "{0}：{1}", &[&file_name, &error.to_string()]))?;
            prepared.uploaded.push(AgentAttachment::UploadedFile {
                id: file.id,
                file_name: file.file_name,
                mime_type: file.mime_type,
                size: file.size,
                path: file.path,
                role,
            });
            #[cfg(debug_assertions)]
            if prepared.uploaded.len() == 1
                && let Some(gate) = dispatch.and_then(|send| send.pause_after_upload.as_ref())
            {
                gate.wait().await;
                gate.wait().await;
            }
        } else {
            let data = composer::base64_encode(&bytes);
            inline_bytes = inline_bytes.saturating_add(data.len());
            if inline_bytes > MAX_INLINE_IMAGE_BASE64_BYTES {
                return Err(tr(
                    lang.get(),
                    "画像の合計サイズが大きすぎます。一度に送信する枚数を減らしてください。",
                )
                .to_owned());
            }
            prepared.inline.push(ImageAttachment {
                data,
                mime_type: image.mime_type,
            });
        }
    }
    Ok(())
}

/// Upstream `resolveUploadedImageFileName` for an image without a file name: `image.<subtype>`.
fn image_file_name(mime_type: &str) -> String {
    let subtype: String = mime_type
        .split('/')
        .nth(1)
        .unwrap_or_default()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    if subtype.is_empty() {
        "image.bin".to_owned()
    } else {
        format!("image.{subtype}")
    }
}

/// Reads an attachment, which must still be a regular file of at most 50 MB: the file may have
/// changed since it was attached, and a grown one is never read whole.
async fn read_file(path: PathBuf, lang: &LangHandle) -> Result<Vec<u8>, String> {
    let shown = path.display().to_string();
    let file_lang = lang.clone();
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let file = std::fs::File::open(&path).map_err(|error| error.to_string())?;
        let metadata = file.metadata().map_err(|error| error.to_string())?;
        if !metadata.is_file() {
            return Err(tr(file_lang.get(), "通常のファイルではありません").to_owned());
        }
        let too_large = || tr(file_lang.get(), "ファイルサイズが50 MBを超えています").to_owned();
        if metadata.len() > composer::MAX_ATTACHMENT_BYTES {
            return Err(too_large());
        }
        let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
        file.take(composer::MAX_ATTACHMENT_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| error.to_string())?;
        if bytes.len() as u64 > composer::MAX_ATTACHMENT_BYTES {
            return Err(too_large());
        }
        Ok(bytes)
    })
    .await
    .map_err(|error| trf(lang.get(), "{0}：{1}", &[&shown, &error.to_string()]))?
    .map_err(|error| trf(lang.get(), "{0}：{1}", &[&shown, &error]))
}

/// Prepares a message's images for a host (uploads or inlines them), keeping uploaded
/// references for retries of the same message id.
pub(crate) async fn prepare_send_images(
    client: &mut DaemonClient,
    message_id: &str,
    images: Vec<ComposerImage>,
    prepared: &Mutex<PreparedSends>,
    lang: &LangHandle,
) -> Result<(Vec<ImageAttachment>, Vec<AgentAttachment>), String> {
    let lock = || prepared.lock().unwrap_or_else(PoisonError::into_inner);
    let mut cached = take_prepared(&mut lock().by_message, message_id).unwrap_or_default();
    let result = prepare_images(client, images, &mut cached, None, lang).await;
    if !cached.uploaded.is_empty() {
        keep_prepared(
            &mut lock().by_message,
            message_id.to_owned(),
            cached.clone(),
        );
    }
    result?;
    Ok((cached.inline, cached.uploaded))
}

/// The `send_agent_message_request` for a composer message, its images uploaded first when the
/// host takes them as files (or taken from an earlier send of the same message).
pub(crate) async fn send_message_request(
    client: &mut DaemonClient,
    message: OutgoingMessage,
    request_id: &str,
    prepared: &Mutex<PreparedSends>,
    lang: &LangHandle,
) -> Result<SessionInboundMessage, String> {
    let lock = || prepared.lock().unwrap_or_else(PoisonError::into_inner);
    let mut images = take_prepared(&mut lock().by_message, &message.message_id).unwrap_or_default();
    let result = prepare_images(
        client,
        message.images,
        &mut images,
        Some(&message.dispatch),
        lang,
    )
    .await;
    if !images.uploaded.is_empty() {
        keep_prepared(
            &mut lock().by_message,
            message.message_id.clone(),
            images.clone(),
        );
    }
    result?;
    let PreparedImages {
        inline: images,
        uploaded,
    } = images;
    // Image uploads follow the other attachments.
    let attachments: Vec<AgentAttachment> =
        message.attachments.into_iter().chain(uploaded).collect();
    if let Some(switch) = message.switch {
        return provider_switch_request(
            request_id,
            &message.agent_id,
            *switch,
            &message.text,
            &message.message_id,
            message.behavior,
            images,
            attachments,
        );
    }
    Ok(SessionInboundMessage::SendAgentMessage(Box::new(
        SendAgentMessageRequestPayload {
            request_id: request_id.to_owned(),
            agent_id: message.agent_id,
            text: message.text,
            source_agent_id: None,
            source_agent_server_id: None,
            session_mode: None,
            message_id: Some(message.message_id),
            active_turn_behavior: Some(message.behavior),
            images: (!images.is_empty()).then_some(images),
            attachments: (!attachments.is_empty()).then_some(NormalizedAttachments(attachments)),
        },
    )))
}

/// `agent.provider.switch.request`: the message that takes the agent to another provider.
#[allow(clippy::too_many_arguments)]
pub(crate) fn provider_switch_request(
    request_id: &str,
    agent_id: &str,
    target: paseo_protocol::QueuedProviderSwitch,
    text: &str,
    message_id: &str,
    behavior: SendBehavior,
    images: Vec<ImageAttachment>,
    attachments: Vec<AgentAttachment>,
) -> Result<SessionInboundMessage, String> {
    Ok(SessionInboundMessage::AgentProviderSwitch(Box::new(
        AgentProviderSwitchRequestPayload {
            request_id: request_id.to_owned(),
            agent_id: agent_id.to_owned(),
            target,
            text: text.to_owned(),
            message_id: NonEmptyString::new(message_id).map_err(|error| error.to_string())?,
            images: (!images.is_empty()).then_some(images),
            attachments: (!attachments.is_empty()).then_some(NormalizedAttachments(attachments)),
            active_turn_behavior: (behavior == SendBehavior::Queue)
                .then_some(ProviderSwitchTurnBehavior::Queue),
        },
    )))
}

/// `agent.create.request` for a draft; the outcome names the draft so the UI can close it.
///
/// In an existing workspace the composer looks for the requested agent id after a lost
/// reply. Lifecycle hosts also get that id as the idempotency key so an unchanged resend
/// joins or replays the same creation. Keep the initial message id and images stable too.
pub(crate) async fn create_agent(
    client: &mut DaemonClient,
    mut request: NewAgentRequest,
    prepared: &Mutex<PreparedSends>,
    setup: Option<Box<ForkSetup>>,
    lang: &LangHandle,
) -> BridgeEvent {
    let workspace_id = request.workspace_id.clone();
    let draft_id = request.draft_id.clone();
    let requested_id = request.agent_id.clone();
    let lifecycle = client.supports_creation_lifecycle();
    let agent_id = match UuidString::new(requested_id.clone()) {
        Ok(agent_id) => agent_id,
        Err(error) => {
            return BridgeEvent::AgentCreateFailed {
                workspace_id,
                draft_id,
                message: trf(
                    lang.get(),
                    "エージェントID「{0}」が無効です: {1}",
                    &[&requested_id, &error.to_string()],
                ),
                agent_id_spent: true,
            };
        }
    };
    let failed = |message: String| BridgeEvent::AgentCreateFailed {
        workspace_id: workspace_id.clone(),
        draft_id: draft_id.clone(),
        message,
        agent_id_spent: false,
    };
    let lock = || prepared.lock().unwrap_or_else(PoisonError::into_inner);
    let earlier = take_prepared(&mut lock().by_creation, &requested_id);
    let images = match earlier {
        Some(images) => images,
        None => {
            let mut images = PreparedImages::default();
            let sources = std::mem::take(&mut request.images);
            if let Err(message) = prepare_images(client, sources, &mut images, None, lang).await {
                return failed(message);
            }
            images
        }
    };
    keep_prepared(
        &mut lock().by_creation,
        requested_id.clone(),
        images.clone(),
    );
    let request_id = new_request_id();
    let workspace_fork = setup
        .as_ref()
        .is_some_and(|setup| setup.new_workspace.is_some());
    let mut message = creation_message(
        request,
        setup.map(|setup| *setup),
        images,
        agent_id,
        lifecycle,
        request_id.clone(),
    );
    if uses_legacy_options(client)
        && let Err(error) = route_legacy_options(lang, client, &mut message).await
    {
        return failed(error);
    }
    let outcome = match client
        .request_with_timeout(message, &request_id, CREATION_REQUEST_TIMEOUT)
        .await
    {
        Ok(SessionOutboundMessage::WorkspaceCreateResponse { payload }) if workspace_fork => {
            let payload = *payload;
            match (
                payload.workspace.into_option(),
                payload.agent,
                payload.error.into_option(),
            ) {
                (_, _, Some(error)) => failed(error),
                (Some(workspace), Some(agent), None) => BridgeEvent::ForkWorkspaceCreated {
                    workspace_id,
                    draft_id,
                    created_workspace_id: workspace.id,
                    agent_id: agent.id,
                },
                _ => failed(tr(lang.get(), composer::FAILED_TO_CREATE_AGENT).to_owned()),
            }
        }
        Ok(SessionOutboundMessage::AgentCreateResponse { payload }) if !workspace_fork => {
            let payload = *payload;
            match (payload.agent.into_option(), payload.error.into_option()) {
                (Some(agent), None) => BridgeEvent::AgentCreated {
                    workspace_id,
                    draft_id,
                    agent_id: agent.id,
                },
                // The id is this draft's own: an earlier send of the same draft, whose answer
                // never arrived, created the agent (a host without `creationLifecycle` refuses
                // an existing id). The id stays the draft's either way: an unchanged resend
                // asks again instead of creating a second agent with the same prompt.
                (_, Some(error)) if !lifecycle && agent_id_taken(&error) => {
                    match agent_exists(client, &requested_id).await {
                        Some(true) => BridgeEvent::AgentCreated {
                            workspace_id,
                            draft_id,
                            agent_id: requested_id.clone(),
                        },
                        Some(false) => failed(trf(
                            lang.get(),
                            "{0}: 前回の送信でエージェント {1} を作成中ですが、まだ表示されていません。再送信してもう一度確認するか、メッセージを編集して別のエージェントを作成してください。",
                            &[&error, &requested_id],
                        )),
                        None => failed(error),
                    }
                }
                (_, Some(error)) => failed(error),
                (None, None) => {
                    failed(tr(lang.get(), "デーモンがエージェントを作成しませんでした").to_owned())
                }
            }
        }
        Ok(_) => failed(
            tr(
                lang.get(),
                "エージェントの作成要求に対するデーモンの応答が不正です",
            )
            .to_owned(),
        ),
        Err(error) => failed(error.to_string()),
    };
    // A lifecycle reply can be lost between the bridge and the draft. Keep its uploaded
    // references in the bounded cache so replay sends the same creation fingerprint.
    if matches!(outcome, BridgeEvent::ForkWorkspaceCreated { .. })
        || (!lifecycle && matches!(outcome, BridgeEvent::AgentCreated { .. }))
    {
        lock()
            .by_creation
            .retain(|(creation_id, _)| *creation_id != requested_id);
    }
    outcome
}

/// Both destinations share the same agent config and attachments. Only workspace creation
/// includes the checkout and the separate naming prompt, which excludes chat history.
fn creation_message(
    request: NewAgentRequest,
    setup: Option<ForkSetup>,
    images: PreparedImages,
    agent_id: UuidString,
    lifecycle: bool,
    request_id: String,
) -> SessionInboundMessage {
    let PreparedImages {
        inline: images,
        uploaded,
    } = images;
    let (provider, seed, history, destination) = match setup {
        Some(setup) => (
            setup.provider,
            setup.options,
            setup.history,
            setup.new_workspace,
        ),
        None => (request.provider, ProviderOptions::new(), None, None),
    };
    let options = crate::composer::merge_creation_options(seed, request.options);
    let given = |metadata: EntityMetadata| (!metadata.is_empty()).then_some(metadata);
    let attachments: Vec<AgentAttachment> = history
        .into_iter()
        .map(AgentAttachment::from)
        .chain(request.attachments)
        .chain(uploaded)
        .collect();
    let fields = AgentCreateFields {
        config: AgentSessionConfig {
            provider,
            cwd: request.cwd,
            mode_id: request.mode_id,
            model: request.model,
            thinking_option_id: request.thinking_option_id,
            feature_values: None,
            title: OptionalNullable::Missing,
            provider_options: (!options.is_empty()).then_some(options),
            tool_policy: None,
            system_prompt: request.system_prompt,
            mcp_servers: None,
        },
        env: None,
        caller_agent_id: None,
        // A draft keeps its initial message id across retries, including attachment-only sends.
        client_message_id: (!request.prompt.is_empty()
            || !images.is_empty()
            || !attachments.is_empty())
        .then(|| initial_message_id(&request.agent_id)),
        initial_prompt: (!request.prompt.is_empty()).then_some(request.prompt),
        output_schema: None,
        images: (!images.is_empty()).then_some(images),
        auto_archive: None,
        internal: None,
        background: None,
        detached: false,
        labels: BTreeMap::new(),
        metadata: given(request.metadata),
    };
    let attachments = (!attachments.is_empty()).then_some(attachments);
    if let Some(mut form) = destination {
        let first_agent_context = fields
            .initial_prompt
            .clone()
            .map(|prompt| FirstAgentContext {
                prompt: Some(prompt),
                attachments: None,
            });
        return SessionInboundMessage::WorkspaceCreate(Box::new(WorkspaceCreateRequestPayload {
            workspace_id: None,
            agent: Some(WorkspaceInitialAgent {
                fields,
                attachments,
                agent_id: (!lifecycle).then_some(agent_id),
            }),
            subscribe: None,
            request_id,
            idempotency_key: Some(request.agent_id),
            title: None,
            metadata: given(std::mem::take(&mut form.metadata)),
            first_agent_context,
            internal: None,
            background: None,
            caller_agent_id: None,
            source: form.into_source(),
        }));
    }
    SessionInboundMessage::AgentCreate(Box::new(AgentCreateRequest {
        idempotency_key: lifecycle.then_some(request.agent_id),
        fields,
        workspace_id: Some(request.workspace_id),
        worktree_name: None,
        git: None,
        worktree: None,
        attachments,
        agent_id: Some(agent_id),
        subscribe: None,
        request_id,
    }))
}

/// The client message id of a draft's first message: the same for every attempt of one
/// creation (upstream `${draftId}:initial-message`).
pub(crate) fn initial_message_id(creation_id: &str) -> String {
    format!("{creation_id}:initial-message")
}

/// Whether the daemon lists agent `agent_id`; `None` when it could not be asked.
async fn agent_exists(client: &mut DaemonClient, agent_id: &str) -> Option<bool> {
    let request_id = new_request_id();
    let response = client
        .request(
            SessionInboundMessage::FetchAgent {
                request_id: request_id.clone(),
                agent_id: agent_id.to_owned(),
            },
            &request_id,
        )
        .await;
    match response {
        Ok(SessionOutboundMessage::FetchAgentResponse { payload }) => {
            Some(payload.agent.into_option().is_some())
        }
        _ => None,
    }
}

/// Whether a creation failed only because its agent id is taken: upstream's creation service
/// answers `agent_id_conflict`, ours `Agent already exists: <id>`.
fn agent_id_taken(error: &str) -> bool {
    error.contains("agent_id_conflict") || error.starts_with("Agent already exists")
}

/// `set_agent_model_request`, `set_agent_thinking_request`, `set_agent_mode_request`, or
/// `agent.config.apply.request` for a toggle or several settings.
pub(crate) async fn apply_config(
    client: &mut DaemonClient,
    agent_id: String,
    provider: String,
    seq: u64,
    change: ConfigChange,
    lang: &LangHandle,
) -> BridgeEvent {
    let request_id = new_request_id();
    let expected = Some(provider.as_str()).filter(|provider| !provider.is_empty());
    let message = match &change {
        ConfigChange::Model(model) => {
            set_agent_model_request(&request_id, &agent_id, model.as_deref(), expected)
        }
        ConfigChange::Thinking(thinking) => {
            set_agent_thinking_request(&request_id, &agent_id, thinking.as_deref(), expected)
        }
        ConfigChange::Mode(mode) => set_agent_mode_request(&request_id, &agent_id, mode, expected),
        ConfigChange::Toggle { key, value } => agent_config_apply_request(
            &request_id,
            &agent_id,
            AgentConfigApply {
                options: Some(BTreeMap::from([(key.clone(), Value::Bool(*value))])),
                ..AgentConfigApply::default()
            },
            expected,
        ),
        ConfigChange::Apply(config) => {
            agent_config_apply_request(&request_id, &agent_id, config.as_ref().clone(), expected)
        }
        ConfigChange::Metadata(patch) => {
            SessionInboundMessage::AgentMetadataUpdate(Box::new(AgentMetadataUpdateRequest {
                request_id: request_id.clone(),
                agent_id: agent_id.clone(),
                patch: patch.clone(),
            }))
        }
    };
    let refused = |error: Option<String>| {
        error.unwrap_or_else(|| tr(lang.get(), "デーモンが変更を拒否しました").to_owned())
    };
    let timeout = match change {
        ConfigChange::Model(_) | ConfigChange::Apply(_) => MODEL_CHANGE_TIMEOUT,
        _ => COMPOSER_REQUEST_TIMEOUT,
    };
    let (error, notice) = match client
        .request_with_timeout(message, &request_id, timeout)
        .await
    {
        Ok(
            SessionOutboundMessage::SetAgentModeResponse { payload }
            | SessionOutboundMessage::SetAgentModelResponse { payload }
            | SessionOutboundMessage::SetAgentThinkingResponse { payload }
            | SessionOutboundMessage::AgentConfigApplyResponse { payload },
        ) => {
            let payload = *payload;
            let notice = payload.notice.as_value().map(|notice| {
                let (level, message) = match notice {
                    paseo_protocol::AgentProviderNotice::Info { message } => {
                        (NoticeLevel::Info, message)
                    }
                    paseo_protocol::AgentProviderNotice::Warning { message } => {
                        (NoticeLevel::Warning, message)
                    }
                    paseo_protocol::AgentProviderNotice::Error { message } => {
                        (NoticeLevel::Error, message)
                    }
                };
                ProviderNotice {
                    level,
                    message: message.clone(),
                }
            });
            let error = payload.error.into_option();
            let error = if payload.accepted {
                error
            } else {
                Some(refused(error))
            };
            (error, notice)
        }
        Ok(SessionOutboundMessage::AgentMetadataUpdateResponse { payload }) => {
            let accepted = payload.accepted;
            let error = (!accepted).then(|| refused(payload.error.into_option()));
            (error, None)
        }
        Ok(_) => (
            Some(tr(lang.get(), "設定の変更要求に対するデーモンの応答が不正です").to_owned()),
            None,
        ),
        Err(error) => (Some(error.to_string()), None),
    };
    BridgeEvent::AgentConfigFinished {
        agent_id,
        seq,
        error,
        notice,
    }
}

pub(crate) async fn fetch_message_image(
    client: &mut DaemonClient,
    server_id: Option<String>,
    path: String,
) -> BridgeEvent {
    match read_message_image(client, path.trim()).await {
        Some(bytes) => BridgeEvent::MessageImageLoaded {
            server_id,
            path,
            bytes,
        },
        None => BridgeEvent::MessageImageFailed { server_id, path },
    }
}

pub(crate) const MAX_MESSAGE_IMAGE_BYTES: u64 = 11 * 1024 * 1024;

pub(crate) fn image_root(path: &str) -> Option<String> {
    // Resolve the daemon's filesystem root independently of the desktop's OS.
    let cwd = if path.starts_with('/') {
        "/".to_owned()
    } else if path == "~" || path.starts_with("~/") || path.starts_with("~\\") {
        "~".to_owned()
    } else if let [drive, b':', b'/' | b'\\', ..] = path.as_bytes()
        && drive.is_ascii_alphabetic()
    {
        format!("{}:/", char::from(*drive))
    } else {
        let mut parts = path.strip_prefix("\\\\")?.split('\\');
        let host = parts.next().filter(|s| !s.is_empty())?;
        let share = parts.next().filter(|s| !s.is_empty())?;
        format!("\\\\{host}\\{share}")
    };
    Some(cwd)
}

async fn read_message_image(client: &mut DaemonClient, path: &str) -> Option<Vec<u8>> {
    let cwd = image_root(path)?;
    let request_id = new_request_id();
    let request = paseo_protocol::FileExplorerRequest {
        cwd,
        path: Some(path.to_owned()),
        mode: "file".into(),
        request_id: request_id.clone(),
        accept_binary: None,
        // DaemonClient uses connect_async defaults (16 MiB frame, 64 MiB message).
        // 4 * ceil(11 MiB / 3) = 15,379,116 bytes, leaving >1 MiB for JSON.
        max_bytes: Some(MAX_MESSAGE_IMAGE_BYTES),
    };
    let SessionOutboundMessage::FileExplorerResponse { payload } = client
        .request_with_timeout(
            SessionInboundMessage::FileExplorer(Box::new(request)),
            &request_id,
            Duration::from_secs(30),
        )
        .await
        .ok()?
    else {
        return None;
    };
    let file = payload.file?;
    if payload.error.is_some() || file.encoding != "base64" {
        return None;
    }
    decode_image_content(&file.content?)
}

fn decode_image_content(content: &str) -> Option<Vec<u8>> {
    let digits = content.trim_end_matches('=');
    if !content.len().is_multiple_of(4) || content.len() - digits.len() > 2 {
        return None;
    }
    let mut bytes = Vec::with_capacity(content.len() / 4 * 3);
    let mut bits = 0u16;
    let mut count = 0;
    for digit in digits.bytes() {
        let value = match digit {
            b'A'..=b'Z' => digit - b'A',
            b'a'..=b'z' => digit - b'a' + 26,
            b'0'..=b'9' => digit - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = (bits << 6) | u16::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            bytes.push((bits >> count) as u8);
        }
    }
    (bits & ((1 << count) - 1) == 0).then_some(bytes)
}

/// `file.upload.request` plus the file's binary frames.
pub(crate) async fn upload_file(
    client: &mut DaemonClient,
    attachment_id: u64,
    path: PathBuf,
    file_name: String,
    mime_type: String,
    lang: &LangHandle,
) -> BridgeEvent {
    let result = match read_file(path, lang).await {
        Ok(bytes) => client
            .upload_file(&file_name, &mime_type, &bytes, None)
            .await
            .map(|file| UploadedFile {
                id: file.id,
                file_name: file.file_name,
                mime_type: file.mime_type,
                size: file.size,
                path: file.path,
            })
            .map_err(|error| error.to_string()),
        Err(message) => Err(message),
    };
    BridgeEvent::FileUploadFinished {
        attachment_id,
        result,
    }
}

pub(crate) async fn directory_suggestions(
    client: &mut DaemonClient,
    request: paseo_protocol::DirectorySuggestionsRequest,
) -> BridgeEvent {
    let request_id = request.request_id.clone();
    let entries = match client.directory_suggestions(request).await {
        Ok(response) if response.error.as_option().is_none() => {
            // Older daemons may only return the directory paths.
            if response.entries.is_empty() {
                response
                    .directories
                    .into_iter()
                    .map(|path| paseo_protocol::DirectorySuggestionEntry {
                        path,
                        kind: paseo_protocol::DirectorySuggestionKind::Directory,
                    })
                    .collect()
            } else {
                response.entries
            }
        }
        _ => Vec::new(),
    };
    BridgeEvent::DirectorySuggestions {
        request_id,
        entries,
    }
}

pub(crate) async fn list_commands(
    client: &mut DaemonClient,
    request: paseo_protocol::ListCommandsRequest,
) -> BridgeEvent {
    let request_id = request.request_id.clone();
    let agent_id = request.agent_id.clone();
    let commands = client
        .list_commands(request)
        .await
        .ok()
        .filter(|response| response.agent_id == agent_id && response.error.as_option().is_none())
        .map(|response| response.commands);
    BridgeEvent::ListCommands {
        request_id,
        commands,
    }
}

/// Resolve both compact and full snapshots before the composer selects its provider.
pub(crate) async fn fetch_provider_entries(
    client: &mut DaemonClient,
    cwd: Option<&str>,
    lang: &LangHandle,
) -> Result<Vec<ProviderSnapshotEntry>, String> {
    fetch_snapshot(client, cwd, None, Some(lang))
        .await?
        .resolved_entries()
}

async fn fetch_snapshot(
    client: &mut DaemonClient,
    cwd: Option<&str>,
    condition: Option<&str>,
    display_lang: Option<&LangHandle>,
) -> Result<paseo_protocol::GetProvidersSnapshotResponsePayload, String> {
    let request_id = new_request_id();
    let request = providers_snapshot_request_with_if_none_match(&request_id, cwd, condition);
    match client
        .request(request, &request_id)
        .await
        .map_err(|error| error.to_string())?
    {
        SessionOutboundMessage::GetProvidersSnapshotResponse { payload } => Ok(*payload),
        _ => Err(tr(
            display_lang.map_or(Lang::En, LangHandle::get),
            "プロバイダーの取得要求に対するデーモンの応答が不正です",
        )
        .to_owned()),
    }
}

// Persisted catalogs omit SVGs. Only the matching in-memory snapshot can
// satisfy a hash-only response.
fn provider_condition<'a>(cached: Option<&'a str>, icons: Option<&str>) -> Option<&'a str> {
    cached.filter(|hash| Some(*hash) == icons)
}

pub(crate) fn provider_hydration(
    cached: Option<&str>,
    received: Option<&str>,
    server: &str,
    icons: &mut std::collections::HashMap<String, String>,
) -> Option<BridgeEvent> {
    let hash = cached.filter(|hash| Some(*hash) == received)?;
    Some(BridgeEvent::ProviderIconsHydrated {
        server_id: server.to_owned(),
        hash: hash.to_owned(),
        icons: std::mem::take(icons),
    })
}

pub(crate) async fn fetch_providers(
    client: &mut DaemonClient,
    cwd: Option<String>,
    generation: u64,
    cached_hash: Option<String>,
    icon_hash: Option<&str>,
) -> BridgeEvent {
    let if_none_match = provider_condition(cached_hash.as_deref(), icon_hash);
    let failed = |message| BridgeEvent::ProvidersFailed {
        generation,
        message,
    };
    // ProvidersFailed is logged only. Host settings display the same request's errors.
    let snapshot = match fetch_snapshot(client, cwd.as_deref(), if_none_match, None).await {
        Ok(snapshot) => snapshot,
        Err(error) => return failed(error),
    };
    if crate::provider_catalog_cache::normalize(snapshot.cwd.as_deref())
        != crate::provider_catalog_cache::normalize(cwd.as_deref())
    {
        return failed("provider snapshot cwd mismatch".into());
    }
    if snapshot.not_modified == Some(true) {
        return match snapshot.snapshot_hash {
            Some(hash) if Some(hash.as_str()) == if_none_match => {
                BridgeEvent::ProvidersNotModified { generation, hash }
            }
            _ => failed("provider snapshot hash mismatch".into()),
        };
    }
    let entries = match snapshot.resolved_entries() {
        Ok(entries) => entries,
        Err(error) => return failed(error),
    };
    let mut icons = crate::plugin_icons::snapshot_icons(&entries);
    if let Some(reply) = provider_hydration(
        cached_hash.as_deref(),
        snapshot.snapshot_hash.as_deref(),
        client.server_info().server_id.as_str(),
        &mut icons,
    ) {
        return reply;
    }
    let (claude_disabled, entries) = match enabled_entries(entries) {
        Ok(result) => result,
        Err(error) => return failed(error),
    };
    let cwd = cwd.as_deref();
    let mut catalogs = Vec::new();
    for mut entry in entries {
        if entry.status == ProviderStatus::Ready
            && let Err(message) = complete_provider_models(client, cwd, &mut entry).await
        {
            entry.status = ProviderStatus::Error;
            entry.error = Some(message);
        }
        let mode_error = if entry.status == ProviderStatus::Ready {
            complete_provider_modes(client, cwd, &mut entry).await.err()
        } else {
            None
        };
        catalogs.push(provider_catalog(entry, mode_error));
    }
    BridgeEvent::ProvidersLoaded {
        server_id: client.server_info().server_id.as_str().to_owned(),
        icons,
        generation,
        hash: snapshot.snapshot_hash,
        catalogs,
        claude_disabled,
    }
}

/// An omitted or temporarily unavailable Claude entry is not an explicit disable.
pub(crate) fn enabled_entries(
    mut entries: Vec<ProviderSnapshotEntry>,
) -> Result<(bool, Vec<ProviderSnapshotEntry>), String> {
    let claude_disabled = entries
        .iter()
        .any(|entry| entry.provider == composer::PROVIDER_CLAUDE && !entry.is_enabled());
    entries.retain(ProviderSnapshotEntry::is_enabled);
    if entries.is_empty() && !claude_disabled {
        Err("the daemon lists no available providers".into())
    } else {
        Ok((claude_disabled, entries))
    }
}

/// An explicit empty list is authoritative. Only request fields omitted from a ready snapshot.
async fn complete_provider_models(
    client: &mut DaemonClient,
    cwd: Option<&str>,
    entry: &mut ProviderSnapshotEntry,
) -> Result<(), String> {
    if entry.models.is_none() {
        let id = new_request_id();
        let request = list_provider_models_request(&id, &entry.provider, cwd);
        match client
            .request(request, &id)
            .await
            .map_err(|error| error.to_string())?
        {
            SessionOutboundMessage::ListProviderModelsResponse { payload }
                if payload.provider == entry.provider =>
            {
                if let Some(error) = payload.error.as_value() {
                    return Err(error.clone());
                }
                entry.models = payload.models;
            }
            _ => return Err("unexpected daemon response to the provider models request".to_owned()),
        }
    }
    Ok(())
}

async fn complete_provider_modes(
    client: &mut DaemonClient,
    cwd: Option<&str>,
    entry: &mut ProviderSnapshotEntry,
) -> Result<(), String> {
    if entry.modes.is_none() {
        let id = new_request_id();
        let request = list_provider_modes_request(&id, &entry.provider, cwd);
        match client
            .request(request, &id)
            .await
            .map_err(|error| error.to_string())?
        {
            SessionOutboundMessage::ListProviderModesResponse { payload }
                if payload.provider == entry.provider =>
            {
                if let Some(error) = payload.error.as_value() {
                    return Err(error.clone());
                }
                entry.modes = payload.modes;
            }
            _ => return Err("unexpected daemon response to the provider modes request".to_owned()),
        }
    }
    Ok(())
}

pub(crate) fn provider_catalog(
    entry: ProviderSnapshotEntry,
    mode_error: Option<String>,
) -> ProviderCatalog {
    let models = entry
        .models
        .unwrap_or_default()
        .into_iter()
        .filter(|model| model.is_selectable != Some(false))
        .map(|model| ModelChoice {
            id: model.id,
            label: model.label,
            description: model.description,
            aliases: model.aliases.unwrap_or_default(),
            is_default: model.is_default.unwrap_or(false),
            legacy: model.legacy.unwrap_or(false),
            thinking: model
                .thinking_options
                .unwrap_or_default()
                .into_iter()
                .map(|option| ThinkingChoice {
                    id: option.id,
                    label: option.label,
                })
                .collect(),
            default_thinking: model.default_thinking_option_id,
        })
        .collect();
    ProviderCatalog {
        mode_error,
        error: matches!(
            entry.status,
            ProviderStatus::Error | ProviderStatus::Unavailable
        )
        .then(|| {
            entry
                .error
                .unwrap_or_else(|| format!("failed to load {}", entry.provider))
        }),
        provider: entry.provider,
        label: entry.label,
        shown_models: entry.shown_models.unwrap_or_default(),
        models,
        modes: entry
            .modes
            .unwrap_or_default()
            .into_iter()
            .map(mode_choice)
            .collect(),
        default_mode: entry.default_mode_id.as_value().cloned(),
        loading: entry.status == ProviderStatus::Loading,
        ..Default::default()
    }
}

pub(crate) fn mode_choice(mode: paseo_protocol::AgentMode) -> ModeChoice {
    ModeChoice {
        id: mode.id,
        label: mode.label,
        description: mode.description,
        color_tier: mode.color_tier,
        is_unattended: mode.is_unattended,
    }
}

/// Toggle controls with their values (`options[key]`, else the control's default).
fn toggles(
    controls: Option<&[AgentOptionControl]>,
    options: Option<&ProviderOptions>,
) -> Vec<ToggleControl> {
    controls
        .unwrap_or_default()
        .iter()
        .filter_map(|control| match control {
            AgentOptionControl::Toggle {
                key,
                label,
                tooltip,
                default_value,
                ..
            } => Some(ToggleControl {
                key: key.clone(),
                label: label.clone(),
                tooltip: tooltip.clone(),
                value: options
                    .and_then(|options| options.get(key))
                    .and_then(Value::as_bool)
                    .or(*default_value)
                    .unwrap_or(false),
            }),
            AgentOptionControl::Select { .. } => None,
        })
        .collect()
}

// As in upstream branchPickerItems, prefer origin when both tips coincide.
fn branch_refs(
    payload: paseo_protocol::BranchSuggestionsResponsePayload,
) -> Result<Vec<String>, String> {
    if let Some(error) = payload.error.as_option() {
        return Err(error.clone());
    }
    let Some(details) = payload.branch_details.filter(|rows| !rows.is_empty()) else {
        return Ok(payload.branches);
    };
    let mut refs = Vec::new();
    for detail in details {
        let name = detail.name;
        let remote = detail.has_remote == Some(true);
        let local = detail.has_local == Some(true);
        if remote {
            refs.push(format!("refs/remotes/origin/{name}"));
        }
        if local && (!remote || (detail.local_ahead, detail.local_behind) != (Some(0), Some(0))) {
            refs.push(format!("refs/heads/{name}"));
        }
        if !remote && !local {
            refs.push(name);
        }
    }
    Ok(refs)
}

async fn pull_requests(
    client: &mut DaemonClient,
    cwd: String,
    query: String,
) -> Result<Vec<paseo_protocol::ForgeSearchItem>, String> {
    use paseo_protocol::{ForgeSearchItemKind, ForgeSearchKind, ForgeSearchRequest};
    let modern = client.supports_forge_search();
    let request = ForgeSearchRequest {
        cwd,
        query,
        limit: Some(20),
        kinds: Some(vec![if modern {
            ForgeSearchKind::ChangeRequest
        } else {
            ForgeSearchKind::GithubPr
        }]),
        request_id: new_request_id(),
    };
    let (auth, error, mut items) = if modern {
        let response = client
            .forge_search(request)
            .await
            .map_err(|e| e.to_string())?;
        (response.auth_state, response.error.0, response.items)
    } else {
        let id = request.request_id.clone();
        let SessionOutboundMessage::GithubSearchResponse { payload } = client
            .request(SessionInboundMessage::GithubSearch(Box::new(request)), &id)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Err("GitHub からの応答が不正です".into());
        };
        let enabled = payload
            .features_enabled
            .or(payload.github_features_enabled)
            .unwrap_or(true);
        let auth = payload.auth_state.unwrap_or_else(|| {
            if enabled {
                "authenticated"
            } else {
                "unauthenticated"
            }
            .into()
        });
        let items = payload
            .items
            .into_iter()
            .filter_map(|mut item| {
                if item["kind"] != "pr" {
                    return None;
                }
                item["kind"] = "change_request".into();
                serde_json::from_value(item).ok()
            })
            .collect();
        (Some(auth), payload.error.0, items)
    };
    match auth.as_deref() {
        Some("authenticated") => (),
        Some("cli_missing") => return Err("GitHub CLI (gh) がインストールされていません。".into()),
        Some("no_remote") => return Err("GitHub リモートがありません。".into()),
        Some("error") => return Err(error.unwrap_or_else(|| "PR を取得できませんでした。".into())),
        _ => return Err("GitHub CLI でログインしてください (gh auth login)。".into()),
    }
    if let Some(error) = error {
        return Err(error);
    }
    items.retain(|item| {
        item.kind == ForgeSearchItemKind::ChangeRequest
            && item.forge.as_deref().is_none_or(|forge| forge == "github")
            && item
                .head_ref_name
                .as_value()
                .is_some_and(|head| !head.is_empty())
    });
    Ok(items)
}

pub(super) async fn branch_query(
    client: &mut DaemonClient,
    query: crate::bridge::BranchQuery,
    lang: &LangHandle,
) {
    use crate::bridge::BranchQuery;
    let id = new_request_id();
    match query {
        BranchQuery::PullRequests { cwd, query, reply } => {
            let _ = reply.set(pull_requests(client, cwd, query).await);
        }
        BranchQuery::DefaultBase { cwd, reply } => {
            let message = paseo_client::checkout_status_request(&id, &cwd);
            let result = match client.request(message, &id).await {
                Ok(SessionOutboundMessage::CheckoutStatusResponse { payload })
                    if payload.cwd == cwd =>
                {
                    Ok(crate::composer::default_base_ref(&payload))
                }
                Ok(_) => Err(tr(lang.get(), "ホストから予期しない応答がありました").into()),
                Err(error) => Err(error.to_string()),
            };
            let _ = reply.set(result);
        }
        BranchQuery::ExactRefs { cwd, query, reply } => {
            let message = paseo_client::branch_suggestions_request(
                &id,
                &cwd,
                Some(&query),
                Some(paseo_protocol::PageLimit::new(200).unwrap()),
                Some(paseo_protocol::BranchRefMode),
            );
            let result = match client.request(message, &id).await {
                Ok(SessionOutboundMessage::BranchSuggestionsResponse { payload }) => {
                    match payload.error.as_option() {
                        Some(error) => Err(error.clone()),
                        None => Ok(payload.branches),
                    }
                }
                Ok(_) => Err(tr(lang.get(), "ブランチ候補の取得要求に対する応答が不正です").into()),
                Err(error) => Err(error.to_string()),
            };
            let _ = reply.set(result);
        }
        BranchQuery::Suggestions { cwd, query, reply } => {
            let message =
                paseo_client::branch_suggestions_request(&id, &cwd, Some(query.trim()), None, None);
            let result = match client.request(message, &id).await {
                Ok(SessionOutboundMessage::BranchSuggestionsResponse { payload }) => {
                    branch_refs(*payload)
                }
                Ok(_) => Err(tr(lang.get(), "ブランチ候補の取得要求に対する応答が不正です").into()),
                Err(error) => Err(error.to_string()),
            };
            let _ = reply.set(result);
        }
        BranchQuery::Validate { cwd, name, reply } => {
            let message = paseo_client::validate_branch_request(&id, &cwd, &name);
            let result = match client.request(message, &id).await {
                Ok(SessionOutboundMessage::ValidateBranchResponse { payload }) => {
                    if let Some(error) = payload.error.as_option() {
                        Err(error.clone())
                    } else if payload.exists {
                        Err(format!("Branch '{name}' already exists"))
                    } else {
                        Ok(())
                    }
                }
                Ok(_) => Err(tr(lang.get(), "ブランチの検証要求に対する応答が不正です").into()),
                Err(error) => Err(error.to_string()),
            };
            let _ = reply.set(result);
        }
    }
}

fn uses_legacy_options(client: &DaemonClient) -> bool {
    client
        .server_info()
        .features
        .as_ref()
        .and_then(|features| features.get("providerOptionControls"))
        != Some(&Value::Bool(true))
}

async fn legacy_features(
    lang: &LangHandle,
    client: &mut DaemonClient,
    draft: ProviderDraftConfig,
) -> Result<Vec<AgentFeature>, String> {
    let id = new_request_id();
    let message = list_provider_features_request(&id, draft);
    match client
        .request(message, &id)
        .await
        .map_err(|error| error.to_string())?
    {
        SessionOutboundMessage::ListProviderFeaturesResponse { payload } => {
            if let Some(error) = payload.error.as_value() {
                return Err(error.clone());
            }
            Ok(payload.features.unwrap_or_default())
        }
        _ => Err(tr(lang.get(), "ホストから予期しない応答がありました").to_owned()),
    }
}

// Legacy daemons list features for the exact creation config, including non-toggle controls.
// The draft UI's cached toggles alone cannot identify those keys.
async fn route_legacy_options(
    lang: &LangHandle,
    client: &mut DaemonClient,
    message: &mut SessionInboundMessage,
) -> Result<(), String> {
    let config = match message {
        SessionInboundMessage::AgentCreate(request) => &mut request.fields.config,
        SessionInboundMessage::WorkspaceCreate(request) => {
            let Some(agent) = &mut request.agent else {
                return Ok(());
            };
            &mut agent.fields.config
        }
        _ => return Ok(()),
    };
    if config.provider_options.is_none() {
        return Ok(());
    }
    let features = legacy_features(
        lang,
        client,
        ProviderDraftConfig {
            provider: config.provider.clone(),
            cwd: config.cwd.clone(),
            model: config.model.clone(),
            mode_id: config.mode_id.clone(),
            thinking_option_id: config.thinking_option_id.clone(),
            feature_values: config.provider_options.clone(),
            provider_options: None,
        },
    )
    .await?;
    split_legacy_options(config, features);
    Ok(())
}

fn split_legacy_options(config: &mut AgentSessionConfig, features: Vec<AgentFeature>) {
    let Some(options) = &mut config.provider_options else {
        return;
    };
    for feature in features {
        let (AgentFeature::Toggle { id, .. } | AgentFeature::Select { id, .. }) = feature;
        if let Some(value) = options.remove(&id) {
            config
                .feature_values
                .get_or_insert_default()
                .insert(id, value);
        }
    }
    if options.is_empty() {
        config.provider_options = None;
    }
}

/// The controls a host lists for `draft` (`provider.controls.list.request`).
pub(crate) async fn list_controls(
    lang: &LangHandle,
    client: &mut DaemonClient,
    draft: ProviderDraftConfig,
) -> Option<ListedControls> {
    if uses_legacy_options(client) {
        legacy_features(lang, client, draft)
            .await
            .ok()
            .map(|features| {
                let mut listed = ListedControls::default();
                for feature in features {
                    match feature {
                        AgentFeature::Toggle {
                            id,
                            label,
                            tooltip,
                            value,
                            ..
                        } => {
                            listed.options.insert(id.clone(), value.into());
                            listed.toggles.push(ToggleControl {
                                key: id,
                                label,
                                tooltip,
                                value,
                            });
                        }
                        AgentFeature::Select { id, value, .. } => {
                            if let Some(value) = value.into_option() {
                                listed.options.insert(id.clone(), value.into());
                            }
                            listed.selects.push(id);
                        }
                    }
                }
                listed
            })
    } else {
        let request_id = new_request_id();
        let message = provider_controls_list_request(&request_id, draft);
        match client.request(message, &request_id).await {
            // Upstream answers a failure with `error` and no controls
            // (provider-catalog-session.ts:380-383): retried like a failed request.
            Ok(SessionOutboundMessage::ProviderControlsListResponse { payload })
                if payload.error.as_value().is_none() =>
            {
                let controls = payload.controls.as_deref();
                let selects = controls.unwrap_or_default().iter();
                let selects = selects.filter_map(|control| match control {
                    AgentOptionControl::Select { key, .. } => Some(key.clone()),
                    AgentOptionControl::Toggle { .. } => None,
                });
                Some(ListedControls {
                    toggles: toggles(controls, payload.options.as_ref()),
                    selects: selects.collect(),
                    options: payload.options.unwrap_or_default(),
                })
            }
            _ => None,
        }
    }
}

/// `provider.controls.list.request` for a draft.
pub(crate) async fn fetch_draft_controls(
    lang: &LangHandle,
    client: &mut DaemonClient,
    query: DraftControlsQuery,
) -> BridgeEvent {
    let options = query.options.clone();
    let draft = ProviderDraftConfig {
        provider: query.provider.clone(),
        cwd: query.cwd,
        mode_id: query.mode_id,
        model: query.model.clone(),
        thinking_option_id: query.thinking_option_id,
        feature_values: None,
        provider_options: (!query.options.is_empty()).then_some(query.options),
    };
    let listed = list_controls(lang, client, draft).await;
    match listed {
        Some(controls) => BridgeEvent::DraftControlsLoaded {
            provider: query.provider,
            workspace_id: query.workspace_id,
            draft_id: query.draft_id,
            model: query.model,
            options,
            controls,
        },
        None => BridgeEvent::DraftControlsFailed {
            provider: query.provider,
            workspace_id: query.workspace_id,
            draft_id: query.draft_id,
            model: query.model,
            options,
        },
    }
}

/// Lists an existing agent's controls for its current model through a routed host.
pub(crate) async fn remote_agent_controls(
    lang: &LangHandle,
    client: &mut DaemonClient,
    query: DraftControlsQuery,
    options: ProviderOptions,
) -> Result<Vec<ToggleControl>, String> {
    let draft = ProviderDraftConfig {
        provider: query.provider.clone(),
        cwd: query.cwd,
        mode_id: query.mode_id,
        model: query.model,
        thinking_option_id: query.thinking_option_id,
        feature_values: None,
        provider_options: (!options.is_empty()).then_some(options),
    };
    let listed = list_controls(lang, client, draft).await;
    listed.map(|listed| listed.toggles).ok_or_else(|| {
        tr(
            lang.get(),
            "プロバイダーのコントロールを取得できませんでした",
        )
        .to_owned()
    })
}

/// The composer's view of an agent snapshot's controls.
pub(crate) fn agent_config(snapshot: &AgentSnapshot) -> AgentConfig {
    let runtime = snapshot.runtime_info.as_ref();
    AgentConfig {
        provider: snapshot.provider.clone(),
        cwd: snapshot.cwd.clone(),
        project: None,
        options: snapshot.options.clone().unwrap_or_default(),
        model: snapshot.model.as_option().cloned(),
        runtime_model: runtime.and_then(|info| info.model.as_value().cloned()),
        thinking_option_id: snapshot.thinking_option_id.as_value().cloned(),
        runtime_thinking_option_id: runtime
            .and_then(|info| info.thinking_option_id.as_value().cloned())
            .or_else(|| snapshot.effective_thinking_option_id.as_value().cloned()),
        mode_id: snapshot
            .current_mode_id
            .as_option()
            .cloned()
            .or_else(|| runtime.and_then(|info| info.mode_id.as_value().cloned())),
        modes: snapshot
            .available_modes
            .iter()
            .cloned()
            .map(mode_choice)
            .collect(),
        toggles: toggles(snapshot.controls.as_deref(), snapshot.options.as_ref()),
        metadata: snapshot.metadata.clone().unwrap_or_default(),
        usage: snapshot.last_usage.as_ref().and_then(|usage| {
            let max = usage.context_window_max_tokens?;
            let used = usage.context_window_used_tokens?;
            (max > 0.0).then(|| ContextUsage {
                used_tokens: used.max(0.0).round() as u64,
                max_tokens: max.round() as u64,
            })
        }),
        session: Box::new(SessionReport {
            cost_micros: snapshot
                .last_usage
                .as_ref()
                .and_then(|usage| usage.total_cost_usd)
                .map(|cost| (cost.max(0.0) * 1_000_000.0).round() as u64),
            metrics: snapshot.session_metrics.clone().unwrap_or_default(),
            usage_scope_key: snapshot.usage_scope_key.clone(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::composer::{ForkProject, NewWorkspaceForm, WorkspaceIsolation};
    use serde_json::json;

    #[test]
    fn message_sends_wait_the_send_timeout_and_other_requests_stay_short() {
        let send =
            SessionInboundMessage::SendAgentMessage(Box::new(SendAgentMessageRequestPayload {
                request_id: "request".into(),
                agent_id: "agent".into(),
                text: "hello".into(),
                source_agent_id: None,
                source_agent_server_id: None,
                session_mode: None,
                message_id: Some("message".into()),
                active_turn_behavior: None,
                images: None,
                attachments: None,
            }));
        assert_eq!(request_timeout(&send), SEND_AGENT_MESSAGE_TIMEOUT);
        assert_eq!(request_timeout(&send), Duration::from_secs(150));

        let other = SessionInboundMessage::FetchAgent {
            request_id: "request".into(),
            agent_id: "agent".into(),
        };
        assert_eq!(request_timeout(&other), COMPOSER_REQUEST_TIMEOUT);
        assert_eq!(request_timeout(&other), Duration::from_secs(60));
    }

    #[test]
    fn creation_requests_outwait_the_daemon_run_start_wait() {
        // The daemon waits up to 120 seconds for the run to start, plus preparation time.
        assert!(CREATION_REQUEST_TIMEOUT > Duration::from_secs(120) + Duration::from_secs(60));
    }

    #[test]
    fn provider_condition_requires_matching_icons() {
        assert_eq!(provider_condition(Some("a"), Some("a")), Some("a"));
        assert_eq!(provider_condition(Some("a"), None), None);
        assert_eq!(provider_condition(Some("a"), Some("b")), None);
        assert_eq!(provider_condition(None, Some("a")), None);
    }

    fn draft_request(provider: &str) -> NewAgentRequest {
        NewAgentRequest {
            provider: provider.to_owned(),
            workspace_id: "source".to_owned(),
            draft_id: "draft:5".to_owned(),
            agent_id: new_request_id(),
            cwd: "/repo/subdirectory".to_owned(),
            model: Some("custom".to_owned()),
            mode_id: Some("plan".to_owned()),
            thinking_option_id: Some("high".to_owned()),
            system_prompt: None,
            options: BTreeMap::from([("fast".to_owned(), json!(false))]),
            metadata: Default::default(),
            prompt: "continue".to_owned(),
            images: vec![],
            attachments: vec![],
        }
    }

    #[test]
    fn ordinary_creation_serializes_the_selected_provider() {
        let request = draft_request("codex");
        let creation_id = UuidString::new(request.agent_id.clone()).unwrap();
        let message = creation_message(
            request,
            None,
            PreparedImages::default(),
            creation_id,
            true,
            "request".to_owned(),
        );
        let json = serde_json::to_value(message).unwrap();
        assert_eq!(json["config"]["provider"], "codex");
        assert_eq!(json["config"]["model"], "custom");
        assert_eq!(json["config"]["thinkingOptionId"], "high");
    }

    #[test]
    fn profile_creation_serializes_only_config_values_for_both_destinations() {
        for workspace in [false, true] {
            let mut request = draft_request("codex");
            request.system_prompt = Some("Review carefully.".into());
            request.options.insert("tier".into(), json!("fast"));
            request
                .options
                .insert("opaque".into(), json!({"keys":[1,2]}));
            let setup = workspace.then(|| ForkSetup {
                from_agent: false,
                source_is_git: None,
                provider: request.provider.clone(),
                cwd: request.cwd.clone(),
                options: ProviderOptions::new(),
                history: None,
                new_workspace: Some(NewWorkspaceForm {
                    project: ForkProject {
                        id: "prj_a".into(),
                        name: "Source".into(),
                        checkout: "/repo".into(),
                        is_git: false,
                        branch: None,
                    },
                    isolation: WorkspaceIsolation::Directory,
                    worktree: Default::default(),
                    metadata: Default::default(),
                }),
            });
            let id = UuidString::new(request.agent_id.clone()).unwrap();
            let message = creation_message(
                request,
                setup,
                PreparedImages::default(),
                id,
                true,
                "r".into(),
            );
            let wire = serde_json::to_value(message).unwrap();
            let agent = if workspace { &wire["agent"] } else { &wire };
            assert_eq!(
                agent["config"],
                json!({
                    "provider":"codex","cwd":"/repo/subdirectory","model":"custom","modeId":"plan",
                    "thinkingOptionId":"high","systemPrompt":"Review carefully.",
                    "providerOptions":{"fast":false,"tier":"fast","opaque":{"keys":[1,2]}}
                })
            );
        }
    }

    #[test]
    fn empty_profile_values_are_omitted() {
        let mut request = draft_request("claude");
        request.options = BTreeMap::from([("removed".into(), Value::Null)]);
        let id = UuidString::new(request.agent_id.clone()).unwrap();
        let message = creation_message(
            request,
            None,
            PreparedImages::default(),
            id,
            true,
            "r".into(),
        );
        let wire = serde_json::to_value(message).unwrap();
        for key in ["systemPrompt", "providerOptions", "featureValues"] {
            assert!(wire["config"].get(key).is_none());
        }
    }

    #[test]
    fn legacy_creation_routes_only_listed_options_including_selects() {
        let mut request = draft_request("codex");
        request.options.insert("tier".into(), json!("fast"));
        request.options.insert("opaque".into(), json!([1, 2]));
        let id = UuidString::new(request.agent_id.clone()).unwrap();
        let mut message = creation_message(
            request,
            None,
            PreparedImages::default(),
            id,
            true,
            "r".into(),
        );
        let SessionInboundMessage::AgentCreate(agent) = &mut message else {
            unreachable!()
        };
        let features = serde_json::from_value(json!([
            {"type":"toggle","id":"fast","label":"Fast","value":true},
            {"type":"select","id":"tier","label":"Tier","value":"fast","options":[]}
        ]))
        .unwrap();
        split_legacy_options(&mut agent.fields.config, features);
        let wire = serde_json::to_value(message).unwrap();
        assert_eq!(
            wire["config"]["featureValues"],
            json!({"fast":false,"tier":"fast"})
        );
        assert_eq!(wire["config"]["providerOptions"], json!({"opaque":[1,2]}));
    }

    #[test]
    fn provider_explicit_disable_is_distinct_from_transient_unavailability() {
        let mut entry: ProviderSnapshotEntry = serde_json::from_value(json!({
            "provider": "claude", "status": "unavailable"
        }))
        .unwrap();
        let (disabled, mut entries) = enabled_entries(vec![entry.clone()]).unwrap();
        assert!(!disabled);
        assert!(
            provider_catalog(entries.pop().unwrap(), None)
                .error
                .is_some()
        );
        entry.enabled = Some(false);
        let (disabled, entries) = enabled_entries(vec![entry]).unwrap();
        assert!(disabled);
        assert!(entries.is_empty());
    }

    #[test]
    fn fork_creation_serializes_the_same_initial_agent_for_both_destinations() {
        let history = json!({
            "type": "text", "mimeType": "text/plain", "contextKind": "chat_history",
            "title": "Chat history", "text": "<chat-history-summary>previous</chat-history-summary>"
        });
        for isolation in [
            None,
            Some(WorkspaceIsolation::Directory),
            Some(WorkspaceIsolation::Worktree),
        ] {
            let request = draft_request("claude");
            let creation_id = request.agent_id.clone();
            let setup = ForkSetup {
                from_agent: true,
                source_is_git: None,
                provider: "codex".to_owned(),
                cwd: request.cwd.clone(),
                options: BTreeMap::from([
                    ("fast".to_owned(), json!(true)),
                    ("other".to_owned(), json!([1, 2])),
                ]),
                new_workspace: isolation.map(|isolation| NewWorkspaceForm {
                    project: ForkProject {
                        id: "prj_a".to_owned(),
                        name: "Source".to_owned(),
                        checkout: "/repo".to_owned(),
                        is_git: true,
                        branch: Some("topic/fork".to_owned()),
                    },
                    isolation,
                    worktree: Default::default(),
                    metadata: Default::default(),
                }),
                history: Some(serde_json::from_value(history.clone()).unwrap()),
            };
            let message = creation_message(
                request,
                Some(setup),
                PreparedImages::default(),
                UuidString::new(creation_id.clone()).unwrap(),
                true,
                "request".to_owned(),
            );
            let json = serde_json::to_value(message).unwrap();
            assert_eq!(json["idempotencyKey"], creation_id);
            let agent = if let Some(isolation) = isolation {
                assert_eq!(json["type"], "workspace.create.request");
                let source = match isolation {
                    WorkspaceIsolation::Directory => {
                        json!({"kind":"directory", "path":"/repo", "projectId":"prj_a"})
                    }
                    WorkspaceIsolation::Worktree => {
                        json!({"kind":"worktree", "cwd":"/repo", "projectId":"prj_a",
                        "action":"branch-off", "refName":"refs/heads/topic/fork"})
                    }
                };
                assert_eq!(json["source"], source);
                assert_eq!(json["firstAgentContext"], json!({"prompt": "continue"}));
                assert!(json["agent"].get("workspaceId").is_none());
                &json["agent"]
            } else {
                assert_eq!(json["type"], "agent.create.request");
                assert_eq!(json["agentId"], creation_id);
                assert_eq!(json["workspaceId"], "source");
                &json
            };
            assert_eq!(agent["initialPrompt"], "continue");
            assert_eq!(agent["attachments"], json!([history]));
            assert_eq!(agent["config"]["provider"], "codex");
            assert_eq!(agent["config"]["cwd"], "/repo/subdirectory");
            assert_eq!(agent["config"]["model"], "custom");
            assert_eq!(agent["config"]["modeId"], "plan");
            assert_eq!(agent["config"]["thinkingOptionId"], "high");
            assert_eq!(
                agent["config"]["providerOptions"],
                json!({"fast": false,"other":[1,2]})
            );
        }
    }
}
