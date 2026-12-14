//! User-message content for the Claude CLI, built like upstream Paseo
//! (`agent/prompt-attachments.ts` `buildAgentPrompt` /
//! `renderPromptAttachmentAsText` and `providers/claude/agent.ts`
//! `toSdkUserMessage`).

use paseo_protocol::{
    AgentAttachment, ImageAttachment, ReviewAttachmentContextLine, ReviewAttachmentContextLineType,
    ReviewCommentSide, ReviewMode,
};
use serde_json::{Value, json};

/// Image MIME types Claude accepts as base64 image blocks. Upstream drops
/// any other image chunk when it builds the SDK user message.
pub const CLAUDE_IMAGE_MIME_TYPES: [&str; 4] =
    ["image/jpeg", "image/png", "image/gif", "image/webp"];

/// One chunk of a user prompt (upstream `AgentPromptContentBlock`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaudePromptBlock {
    /// Text the user typed. Only this kind may be a `/command`.
    Text(String),
    /// An inline image: base64 `data` with its MIME type.
    Image { data: String, mime_type: String },
    /// An attachment already rendered as text (upstream sends these as text
    /// blocks too, but they carry a MIME type and are never slash commands).
    Attachment(String),
}

/// A user prompt: plain text, or content blocks (upstream `AgentPromptInput`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaudePromptInput {
    Text(String),
    Blocks(Vec<ClaudePromptBlock>),
}

impl From<String> for ClaudePromptInput {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<&str> for ClaudePromptInput {
    fn from(value: &str) -> Self {
        Self::Text(value.to_string())
    }
}

impl ClaudePromptInput {
    /// The `message.content` array of the stream-json user message
    /// (`toSdkUserMessage`): text blocks, base64 image blocks for supported
    /// MIME types, and rendered attachments as text. A typed `/command` block
    /// is moved last, because Claude Code expands a slash command only when it
    /// is the last content block.
    pub fn to_content(&self) -> Value {
        let mut content = Vec::new();
        let mut typed_slash_command_index = None;
        match self {
            Self::Text(text) => content.push(text_block(text)),
            Self::Blocks(blocks) => {
                for block in blocks {
                    match block {
                        ClaudePromptBlock::Text(text) => {
                            if is_slash_command_input(text) {
                                typed_slash_command_index = Some(content.len());
                            }
                            content.push(text_block(text));
                        }
                        ClaudePromptBlock::Image { data, mime_type } => {
                            if CLAUDE_IMAGE_MIME_TYPES.contains(&mime_type.as_str()) {
                                content.push(json!({
                                    "type": "image",
                                    "source": {
                                        "type": "base64",
                                        "media_type": mime_type,
                                        "data": data,
                                    }
                                }));
                            }
                        }
                        ClaudePromptBlock::Attachment(text) => content.push(text_block(text)),
                    }
                }
            }
        }
        if let Some(index) = typed_slash_command_index
            && index + 1 < content.len()
        {
            let slash_command = content.remove(index);
            content.push(slash_command);
        }
        Value::Array(content)
    }
}

fn text_block(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

/// Upstream `parseSlashCommandInput(text) !== null`.
fn is_slash_command_input(text: &str) -> bool {
    let trimmed = text.trim();
    let Some(without_prefix) = trimmed.strip_prefix('/') else {
        return false;
    };
    let command_name = without_prefix
        .split(char::is_whitespace)
        .next()
        .unwrap_or_default();
    !command_name.is_empty() && !command_name.contains('/')
}

/// Upstream `buildAgentPrompt(text, images, attachments)`: plain trimmed text
/// when there is nothing else; otherwise chat-history text attachments, the
/// typed text, the images, then every other attachment rendered as text.
///
/// Uploaded images (`uploaded_file` with `role: "image"`) must already have
/// been read back into `images` by the caller, as upstream's
/// `resolveAgentPrompt` does; any left in `attachments` render as text.
pub fn build_claude_prompt(
    text: &str,
    images: &[ImageAttachment],
    attachments: &[AgentAttachment],
) -> ClaudePromptInput {
    let normalized = text.trim();
    if images.is_empty() && attachments.is_empty() {
        return ClaudePromptInput::Text(normalized.to_string());
    }
    let is_chat_history = |attachment: &AgentAttachment| {
        matches!(
            attachment,
            AgentAttachment::Text {
                context_kind: Some(_),
                ..
            }
        )
    };
    let mut blocks = attachments
        .iter()
        .filter(|attachment| is_chat_history(attachment))
        .map(|attachment| {
            ClaudePromptBlock::Attachment(render_prompt_attachment_as_text(attachment))
        })
        .collect::<Vec<_>>();
    if !normalized.is_empty() {
        blocks.push(ClaudePromptBlock::Text(normalized.to_string()));
    }
    blocks.extend(images.iter().map(|image| ClaudePromptBlock::Image {
        data: image.data.clone(),
        mime_type: image.mime_type.clone(),
    }));
    blocks.extend(
        attachments
            .iter()
            .filter(|attachment| !is_chat_history(attachment))
            .map(|attachment| {
                ClaudePromptBlock::Attachment(render_prompt_attachment_as_text(attachment))
            }),
    );
    ClaudePromptInput::Blocks(blocks)
}

/// Upstream `renderPromptAttachmentAsText`.
pub fn render_prompt_attachment_as_text(attachment: &AgentAttachment) -> String {
    match attachment {
        AgentAttachment::ForgeChangeRequest {
            forge,
            number,
            title,
            url,
            body,
            project_path,
            base_ref_name,
            head_ref_name,
            ..
        } => render_change_request(ChangeRequestText {
            forge,
            number: *number,
            title,
            url,
            body: body.as_value().map(String::as_str),
            project_path: project_path.as_deref(),
            base_ref_name: base_ref_name.as_value().map(String::as_str),
            head_ref_name: head_ref_name.as_value().map(String::as_str),
        }),
        AgentAttachment::GitHubPr {
            number,
            title,
            url,
            body,
            base_ref_name,
            head_ref_name,
            ..
        } => render_change_request(ChangeRequestText {
            forge: "github",
            number: *number,
            title,
            url,
            body: body.as_value().map(String::as_str),
            project_path: None,
            base_ref_name: base_ref_name.as_value().map(String::as_str),
            head_ref_name: head_ref_name.as_value().map(String::as_str),
        }),
        AgentAttachment::ForgeIssue {
            forge,
            number,
            title,
            url,
            body,
            project_path,
            ..
        } => render_issue(
            forge,
            *number,
            title,
            url,
            body.as_value().map(String::as_str),
            project_path.as_deref(),
        ),
        AgentAttachment::GitHubIssue {
            number,
            title,
            url,
            body,
            ..
        } => render_issue(
            "github",
            *number,
            title,
            url,
            body.as_value().map(String::as_str),
            None,
        ),
        AgentAttachment::Text { text, .. } => text.clone(),
        AgentAttachment::Review {
            cwd,
            mode,
            base_ref,
            comments,
            ..
        } => {
            let mode = match mode {
                ReviewMode::Uncommitted => "uncommitted",
                ReviewMode::Base => "base",
                ReviewMode::All => "all",
            };
            let mut lines = vec![
                format!("Paseo review attachment ({mode})"),
                format!("CWD: {cwd}"),
            ];
            if let Some(base_ref) = base_ref.as_value().filter(|value| !value.is_empty()) {
                lines.push(format!("Base: {base_ref}"));
            }
            for (index, comment) in comments.iter().enumerate() {
                let side = match comment.side {
                    ReviewCommentSide::Old => "old",
                    ReviewCommentSide::New => "new",
                };
                lines.push(String::new());
                lines.push(format!(
                    "Comment {}: {}:{side}:{}",
                    index + 1,
                    comment.file_path,
                    comment.line_number
                ));
                lines.push(comment.body.clone());
                lines.push(comment.context.hunk_header.clone());
                let target = &comment.context.target_line;
                for line in &comment.context.lines {
                    let prefix = if is_same_review_line(line, target) {
                        "> "
                    } else {
                        "  "
                    };
                    let marker = match line.kind {
                        ReviewAttachmentContextLineType::Add => "+",
                        ReviewAttachmentContextLineType::Remove => "-",
                        ReviewAttachmentContextLineType::Context => " ",
                    };
                    lines.push(format!(
                        "{prefix}{} {} {marker}{}",
                        pad_line_number(line.old_line_number.as_option().copied()),
                        pad_line_number(line.new_line_number.as_option().copied()),
                        line.content
                    ));
                }
            }
            lines.join("\n")
        }
        AgentAttachment::UploadedFile {
            file_name,
            mime_type,
            size,
            path,
            ..
        } => [
            format!("Uploaded file: {file_name}"),
            format!("Path: {path}"),
            format!("MIME: {mime_type}"),
            format!("Size: {size} bytes"),
        ]
        .join("\n"),
    }
}

fn is_same_review_line(
    line: &ReviewAttachmentContextLine,
    target: &ReviewAttachmentContextLine,
) -> bool {
    line.old_line_number.as_option() == target.old_line_number.as_option()
        && line.new_line_number.as_option() == target.new_line_number.as_option()
        && line.kind == target.kind
        && line.content == target.content
}

/// `(lineNumber?.toString() ?? "-").padStart(2)`.
fn pad_line_number(line_number: Option<u64>) -> String {
    let value = line_number.map_or_else(|| "-".to_string(), |number| number.to_string());
    format!("{value:>2}")
}

/// The fields of upstream's forge manifest the renderer uses
/// (`protocol/src/forge-manifest.ts` `getForgeDefinitionOrNeutral`).
struct ForgeText<'a> {
    display_name: &'a str,
    change_request_abbrev: &'static str,
    change_request_number_prefix: &'static str,
    issue_number_prefix: &'static str,
}

fn forge_text(forge: &str) -> ForgeText<'_> {
    let (display_name, change_request_abbrev, change_request_number_prefix) = match forge {
        "github" => ("GitHub", "PR", "#"),
        "gitlab" => ("GitLab", "MR", "!"),
        "gitea" => ("Gitea", "PR", "#"),
        "forgejo" => ("Forgejo", "PR", "#"),
        "codeberg" => ("Codeberg", "PR", "#"),
        neutral => (neutral, "PR", "#"),
    };
    ForgeText {
        display_name,
        change_request_abbrev,
        change_request_number_prefix,
        issue_number_prefix: "#",
    }
}

struct ChangeRequestText<'a> {
    forge: &'a str,
    number: u64,
    title: &'a str,
    url: &'a str,
    body: Option<&'a str>,
    project_path: Option<&'a str>,
    base_ref_name: Option<&'a str>,
    head_ref_name: Option<&'a str>,
}

fn render_change_request(input: ChangeRequestText<'_>) -> String {
    let forge = forge_text(input.forge);
    let mut lines = vec![
        format!(
            "{} {} {}{}: {}",
            forge.display_name,
            forge.change_request_abbrev,
            forge.change_request_number_prefix,
            input.number,
            input.title
        ),
        input.url.to_string(),
    ];
    if let Some(project_path) = input.project_path.filter(|value| !value.is_empty()) {
        lines.push(format!("Project: {project_path}"));
    }
    if let Some(base) = input.base_ref_name.filter(|value| !value.is_empty()) {
        lines.push(format!("Base: {base}"));
    }
    if let Some(head) = input.head_ref_name.filter(|value| !value.is_empty()) {
        lines.push(format!("Head: {head}"));
    }
    if let Some(body) = input.body.filter(|value| !value.is_empty()) {
        lines.push(String::new());
        lines.push(body.to_string());
    }
    lines.join("\n")
}

fn render_issue(
    forge: &str,
    number: u64,
    title: &str,
    url: &str,
    body: Option<&str>,
    project_path: Option<&str>,
) -> String {
    let forge = forge_text(forge);
    let mut lines = vec![
        format!(
            "{} Issue {}{number}: {title}",
            forge.display_name, forge.issue_number_prefix
        ),
        url.to_string(),
    ];
    if let Some(project_path) = project_path.filter(|value| !value.is_empty()) {
        lines.push(format!("Project: {project_path}"));
    }
    if let Some(body) = body.filter(|value| !value.is_empty()) {
        lines.push(String::new());
        lines.push(body.to_string());
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn attachment(value: Value) -> AgentAttachment {
        serde_json::from_value(value).expect("attachment")
    }

    #[test]
    fn plain_text_is_one_text_block() {
        assert_eq!(
            ClaudePromptInput::from("hello").to_content(),
            json!([{"type":"text","text":"hello"}])
        );
    }

    #[test]
    fn images_become_base64_blocks_and_unsupported_mime_types_are_dropped() {
        let prompt = build_claude_prompt(
            "  look  ",
            &[
                ImageAttachment {
                    data: "iVBORw0KGgo=".to_string(),
                    mime_type: "image/png".to_string(),
                },
                ImageAttachment {
                    data: "AAAA".to_string(),
                    mime_type: "image/bmp".to_string(),
                },
            ],
            &[],
        );
        assert_eq!(
            prompt.to_content(),
            json!([
                {"type":"text","text":"look"},
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":"iVBORw0KGgo="}}
            ])
        );
    }

    #[test]
    fn chat_history_leads_and_other_attachments_follow_images() {
        let prompt = build_claude_prompt(
            "fix it",
            &[ImageAttachment {
                data: "R0lG".to_string(),
                mime_type: "image/gif".to_string(),
            }],
            &[
                attachment(
                    json!({"type":"uploaded_file","id":"u1","fileName":"a.txt","mimeType":"text/plain","size":12,"path":"/up/u1/a.txt"}),
                ),
                attachment(
                    json!({"type":"text","mimeType":"text/plain","contextKind":"chat_history","text":"earlier chat"}),
                ),
            ],
        );
        assert_eq!(
            prompt.to_content(),
            json!([
                {"type":"text","text":"earlier chat"},
                {"type":"text","text":"fix it"},
                {"type":"image","source":{"type":"base64","media_type":"image/gif","data":"R0lG"}},
                {"type":"text","text":"Uploaded file: a.txt\nPath: /up/u1/a.txt\nMIME: text/plain\nSize: 12 bytes"}
            ])
        );
    }

    #[test]
    fn typed_slash_command_moves_last_but_attachment_text_never_does() {
        let prompt = build_claude_prompt(
            "/review now",
            &[ImageAttachment {
                data: "x".to_string(),
                mime_type: "image/webp".to_string(),
            }],
            &[attachment(
                json!({"type":"text","mimeType":"text/plain","text":"/not-a-command"}),
            )],
        );
        let content = prompt.to_content();
        let content = content.as_array().expect("array");
        assert_eq!(content.len(), 3);
        assert_eq!(content[0]["type"], "image");
        assert_eq!(content[1], json!({"type":"text","text":"/not-a-command"}));
        assert_eq!(content[2], json!({"type":"text","text":"/review now"}));

        assert!(is_slash_command_input(" /compact "));
        assert!(!is_slash_command_input("/"));
        assert!(!is_slash_command_input("/usr/bin x"));
        assert!(!is_slash_command_input("hello /x"));
    }

    #[test]
    fn empty_text_with_attachments_has_no_text_block() {
        let prompt = build_claude_prompt(
            "   ",
            &[],
            &[attachment(
                json!({"type":"github_issue","mimeType":"application/github-issue","number":7,"title":"Crash","url":"https://github.com/o/r/issues/7"}),
            )],
        );
        assert_eq!(
            prompt,
            ClaudePromptInput::Blocks(vec![ClaudePromptBlock::Attachment(
                "GitHub Issue #7: Crash\nhttps://github.com/o/r/issues/7".to_string()
            )])
        );
        assert_eq!(
            build_claude_prompt("  hi ", &[], &[]),
            ClaudePromptInput::Text("hi".to_string())
        );
    }

    #[test]
    fn forge_attachments_render_like_upstream() {
        let gitlab = attachment(json!({
            "type":"forge_change_request","mimeType":"application/paseo-forge-change-request",
            "forge":"gitlab","number":12,"title":"Add x","url":"https://gl/mr/12",
            "body":"Body text","projectPath":"group/proj","baseRefName":"main","headRefName":"feat"
        }));
        assert_eq!(
            render_prompt_attachment_as_text(&gitlab),
            "GitLab MR !12: Add x\nhttps://gl/mr/12\nProject: group/proj\nBase: main\nHead: feat\n\nBody text"
        );
        let legacy_pr = attachment(json!({
            "type":"github_pr","mimeType":"application/github-pr","number":3,"title":"T",
            "url":"https://github.com/o/r/pull/3","body":null
        }));
        assert_eq!(
            render_prompt_attachment_as_text(&legacy_pr),
            "GitHub PR #3: T\nhttps://github.com/o/r/pull/3"
        );
        let neutral = attachment(json!({
            "type":"forge_issue","mimeType":"application/paseo-forge-issue","forge":"selfhost",
            "number":4,"title":"Bug","url":"https://s/4"
        }));
        assert_eq!(
            render_prompt_attachment_as_text(&neutral),
            "selfhost Issue #4: Bug\nhttps://s/4"
        );
    }

    #[test]
    fn review_attachment_renders_context_with_target_marker() {
        let review = attachment(json!({
            "type":"review","mimeType":"application/paseo-review","cwd":"/repo","mode":"base","baseRef":"main",
            "comments":[{
                "filePath":"src/a.rs","side":"new","lineNumber":10,"body":"Why?",
                "context":{
                    "hunkHeader":"@@ -9,2 +9,2 @@",
                    "targetLine":{"oldLineNumber":null,"newLineNumber":10,"type":"add","content":"let x = 1;"},
                    "lines":[
                        {"oldLineNumber":9,"newLineNumber":9,"type":"context","content":"fn a() {"},
                        {"oldLineNumber":null,"newLineNumber":10,"type":"add","content":"let x = 1;"}
                    ]
                }
            }]
        }));
        assert_eq!(
            render_prompt_attachment_as_text(&review),
            "Paseo review attachment (base)\nCWD: /repo\nBase: main\n\nComment 1: src/a.rs:new:10\nWhy?\n@@ -9,2 +9,2 @@\n   9  9  fn a() {\n>  - 10 +let x = 1;"
        );
    }
}
