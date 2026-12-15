//! Search result conversion shared by the composer and the queue editor.
use super::*;
use paseo_protocol::{
    ExternalResourceAttachmentMetadata, ForgeChangeRequestMime, ForgeIssueMime, OptionalNullable,
    TextMime,
    forge::{ForgeSearchItem, ForgeSearchItemKind},
};

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginAttachmentItem {
    pub id: String,
    pub identifier: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub url: String,
    pub text: String,
    pub resource_type: String,
}

impl ComposerAttachment {
    pub(super) fn from_wire(id: u64, value: AgentAttachment, source_id: Option<String>) -> Self {
        let (name, size, mime_type) = match &value {
            AgentAttachment::UploadedFile {
                file_name,
                size,
                mime_type,
                ..
            } => (file_name.clone(), *size, mime_type.clone()),
            AgentAttachment::Text { title, text, .. } => (
                title
                    .as_value()
                    .cloned()
                    .unwrap_or_else(|| "テキスト".into()),
                text.len() as u64,
                "text/plain".into(),
            ),
            AgentAttachment::Review { .. } => ("レビュー".into(), 0, String::new()),
            AgentAttachment::ForgeChangeRequest { title, number, .. }
            | AgentAttachment::GitHubPr { title, number, .. } => (
                format!("#{number} {title}"),
                0,
                "application/paseo-forge-change-request".into(),
            ),
            AgentAttachment::ForgeIssue { title, number, .. }
            | AgentAttachment::GitHubIssue { title, number, .. } => (
                format!("#{number} {title}"),
                0,
                "application/paseo-forge-issue".into(),
            ),
        };
        Self {
            id,
            name,
            size,
            mime_type,
            kind: AttachmentKind::Restored {
                value: Box::new(value),
                source_id,
            },
        }
    }
}

fn attach(
    state: &mut State,
    key: &ComposerDraftKey,
    value: AgentAttachment,
    source_id: Option<String>,
) {
    let id = state.compose.next_attachment_id();
    push_attachment(
        state,
        key,
        ComposerAttachment::from_wire(id, value, source_id),
    );
}

/// Upstream buildForgeAttachmentFromSearchItem omits empty optional strings.
pub(crate) fn attach_forge(state: &mut State, key: &ComposerDraftKey, item: ForgeSearchItem) {
    let optional = |value: Option<String>| {
        value
            .filter(|s| !s.is_empty())
            .map_or(OptionalNullable::Missing, OptionalNullable::Value)
    };
    let forge = item.forge.unwrap_or_else(|| "github".into());
    let body = optional(item.body.into_option());
    let project_path = item.project_path.filter(|s| !s.is_empty());
    let value = match item.kind {
        ForgeSearchItemKind::Issue => AgentAttachment::ForgeIssue {
            mime_type: ForgeIssueMime,
            forge,
            number: item.number,
            title: item.title,
            url: item.url,
            body,
            project_path,
        },
        ForgeSearchItemKind::ChangeRequest => AgentAttachment::ForgeChangeRequest {
            mime_type: ForgeChangeRequestMime,
            forge,
            number: item.number,
            title: item.title,
            url: item.url,
            body,
            project_path,
            base_ref_name: optional(item.base_ref_name.into_option()),
            head_ref_name: optional(item.head_ref_name.into_option()),
        },
    };
    attach(state, key, value, None);
}

pub(crate) fn attach_plugin(
    state: &mut State,
    key: &ComposerDraftKey,
    plugin_id: String,
    source_id: String,
    source_title: String,
    item: PluginAttachmentItem,
) {
    let value = AgentAttachment::Text {
        mime_type: TextMime,
        context_kind: None,
        title: OptionalNullable::Value(format!("{} {}", item.identifier, item.title)),
        text: item.text,
        external_resource: Some(ExternalResourceAttachmentMetadata {
            provider: plugin_id,
            provider_label: source_title,
            resource_type: item.resource_type,
            id: item.id,
            identifier: item.identifier,
            title: item.title,
            url: item.url,
        }),
    };
    attach(state, key, value, Some(source_id));
}
