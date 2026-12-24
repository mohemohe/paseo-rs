//! Search result conversion shared by the composer and the queue editor.
use super::*;
use paseo_protocol::{
    ExternalResourceAttachmentMetadata, ForgeChangeRequestMime, ForgeIssueMime, OptionalNullable,
    TextMime,
    forge::{ForgeSearchItem, ForgeSearchItemKind},
};

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginAttachmentItem {
    pub id: String,
    pub identifier: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    pub url: String,
    pub text: String,
    pub resource_type: String,
}

pub(super) fn workspace_file_wire(
    name: &str,
    path: &str,
    selection: WorkspaceFileSelection,
) -> AgentAttachment {
    let mut text = format!("Workspace file: {path}");
    if let WorkspaceFileSelection::LineRange { start, end } = selection {
        text.push_str(&format!("\nLines: {start}-{end}"));
    }
    AgentAttachment::Text {
        mime_type: TextMime,
        context_kind: None,
        title: OptionalNullable::Value(name.into()),
        text,
        external_resource: None,
    }
}

// Only reinterpret text that can be sent back unchanged by the queue editor.
fn restored_workspace_file(id: u64, value: &AgentAttachment) -> Option<ComposerAttachment> {
    let AgentAttachment::Text { text, .. } = value else {
        return None;
    };
    let body = text.strip_prefix("Workspace file: ")?;
    let (path, selection) = match body.split_once('\n') {
        None => (body, WorkspaceFileSelection::WholeFile),
        Some((path, lines)) => {
            let (start, end) = lines.strip_prefix("Lines: ")?.split_once('-')?;
            let start = start.parse().ok()?;
            let end = end.parse().ok()?;
            if start == 0 || end < start {
                return None;
            }
            (path, WorkspaceFileSelection::LineRange { start, end })
        }
    };
    let attachment = ComposerAttachment::workspace_file(id, path, selection);
    let AttachmentKind::WorkspaceFile { path, .. } = &attachment.kind else {
        return None;
    };
    (!path.is_empty() && workspace_file_wire(&attachment.name, path, selection) == *value)
        .then_some(attachment)
}

impl ComposerAttachment {
    pub(super) fn from_wire(id: u64, value: AgentAttachment, source_id: Option<String>) -> Self {
        if source_id.is_none()
            && let Some(file) = restored_workspace_file(id, &value)
        {
            return file;
        }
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
                subtitle: None,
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

/// What the plugins attached to a composer: the plugin, its source and the item.
pub(crate) fn plugin_items<'a>(
    state: &'a State,
    key: &ComposerDraftKey,
) -> impl Iterator<Item = (&'a str, &'a str, PluginAttachmentItem)> {
    let attachments = state.compose.attachments.get(key);
    attachments.into_iter().flatten().filter_map(plugin_item)
}

fn plugin_item(attachment: &ComposerAttachment) -> Option<(&str, &str, PluginAttachmentItem)> {
    let AttachmentKind::Restored {
        value,
        source_id: Some(source_id),
        subtitle,
    } = &attachment.kind
    else {
        return None;
    };
    let AgentAttachment::Text {
        text,
        external_resource: Some(resource),
        ..
    } = value.as_ref()
    else {
        return None;
    };
    let item = PluginAttachmentItem {
        id: resource.id.clone(),
        identifier: resource.identifier.clone(),
        title: resource.title.clone(),
        subtitle: subtitle.clone(),
        url: resource.url.clone(),
        text: text.clone(),
        resource_type: resource.resource_type.clone(),
    };
    Some((&resource.provider, source_id, item))
}

pub(crate) fn detach_plugin(
    state: &mut State,
    key: &ComposerDraftKey,
    plugin_id: &str,
    source_id: &str,
    item_id: &str,
) {
    if let Some(attachments) = state.compose.attachments.get_mut(key) {
        attachments.retain(|attachment| {
            !plugin_item(attachment).is_some_and(|(plugin, source, item)| {
                (plugin, source, item.id.as_str()) == (plugin_id, source_id, item_id)
            })
        });
    }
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
    let id = state.compose.next_attachment_id();
    let mut attachment = ComposerAttachment::from_wire(id, value, Some(source_id));
    if let AttachmentKind::Restored { subtitle, .. } = &mut attachment.kind {
        *subtitle = item.subtitle;
    }
    push_attachment(state, key, attachment);
}
