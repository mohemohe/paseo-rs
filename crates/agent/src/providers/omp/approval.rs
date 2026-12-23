//! OMP asks for the approval of a tool with a plain choice dialog. This reads the tool out of it
//! (upstream `rpc-ui-permission-mapper.ts`).

use std::collections::BTreeMap;

use paseo_protocol::{
    AgentPermissionAction, AgentPermissionRequest, AgentPermissionResponse, McpToolIdentity,
    OptionalNullable, PermissionActionBehavior, PermissionActionIntent, PermissionActionVariant,
    PermissionRequestKind, ToolCallDetail,
};
use serde_json::{Value, json};

const DENY: &str = "Deny";
const EXTRA_ACTION: &str = "approve-option-";

/// The labels OMP offers, which are also the answers it takes.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Choices {
    approve: String,
    /// Grants that remember more than this call.
    extra: Vec<String>,
}

impl Choices {
    fn read(options: &Value) -> Option<Self> {
        let labels: Vec<&str> = options
            .as_array()?
            .iter()
            .map(Value::as_str)
            .collect::<Option<_>>()?;
        let (last, offered) = labels.split_last()?;
        if *last != DENY || offered.contains(&DENY) {
            return None;
        }
        // Beside "Approve Once", a plain "Approve" is a grant that remembers more.
        let approve = ["Approve Once", "Approve"]
            .into_iter()
            .find(|label| offered.contains(label))?;
        let extra: Vec<String> = offered
            .iter()
            .filter(|label| **label != approve)
            .map(|label| (*label).to_owned())
            .collect();
        extra.iter().all(|label| is_grant(label)).then(|| Self {
            approve: approve.to_owned(),
            extra,
        })
    }

    pub(super) fn answer(&self, response: &AgentPermissionResponse) -> &str {
        let AgentPermissionResponse::Allow {
            selected_action_id, ..
        } = response
        else {
            return DENY;
        };
        selected_action_id
            .as_deref()
            .and_then(|id| id.strip_prefix(EXTRA_ACTION)?.parse::<usize>().ok())
            .and_then(|index| self.extra.get(index))
            .unwrap_or(&self.approve)
    }

    fn actions(&self) -> Vec<AgentPermissionAction> {
        let allow = |id: String, label: &str, variant| AgentPermissionAction {
            id,
            label: label.to_owned(),
            behavior: PermissionActionBehavior::Allow,
            variant: Some(variant),
            intent: None,
        };
        let mut actions = vec![
            AgentPermissionAction {
                id: "deny".to_owned(),
                label: DENY.to_owned(),
                behavior: PermissionActionBehavior::Deny,
                variant: Some(PermissionActionVariant::Danger),
                intent: Some(PermissionActionIntent::Dismiss),
            },
            allow(
                "approve".to_owned(),
                &self.approve,
                PermissionActionVariant::Primary,
            ),
        ];
        actions.extend(self.extra.iter().enumerate().map(|(index, label)| {
            let id = format!("{EXTRA_ACTION}{index}");
            allow(id, label, PermissionActionVariant::Secondary)
        }));
        actions
    }
}

fn is_grant(label: &str) -> bool {
    label
        .strip_prefix("Always ")
        .unwrap_or(label)
        .strip_prefix("Approve")
        .is_some_and(|rest| {
            !rest.starts_with(|next: char| next.is_ascii_alphanumeric() || next == '_')
        })
}

/// The tool that a dialog asks to approve, or `None` when it asks something else.
pub(super) fn read<'a>(
    event: &Value,
    provider: &str,
    request_id: &str,
    bridged: impl FnOnce(&str) -> Option<&'a McpToolIdentity>,
) -> Option<(AgentPermissionRequest, Choices)> {
    if event["method"] != "select" {
        return None;
    }
    let choices = Choices::read(&event["options"])?;
    let title = event["title"].as_str()?;
    let (first, body) = title.split_once('\n').unwrap_or((title, ""));
    let tool = first.trim().strip_prefix("Allow tool: ")?.trim();
    let mcp = bridged(tool).cloned();
    let (name, args, description, detail) = match &mcp {
        Some(mcp) => {
            let body = body.trim();
            let description = (!body.is_empty()).then(|| body.to_owned());
            let name = format!("{} / {}", mcp.server, mcp.tool);
            (name, json!({}), description, None)
        }
        None => {
            let (args, description, detail) = native(tool, body)?;
            (tool.to_owned(), args, Some(description), Some(detail))
        }
    };
    let metadata = BTreeMap::from([
        ("extensionUiMethod".to_owned(), json!("select")),
        ("toolApproval".to_owned(), json!("omp_rpc_ui_tool_approval")),
        ("toolName".to_owned(), json!(name)),
        ("toolArgs".to_owned(), args),
        ("approveValue".to_owned(), json!(choices.approve)),
        ("denyValue".to_owned(), json!(DENY)),
    ]);
    let request = AgentPermissionRequest {
        id: request_id.to_owned(),
        provider: provider.to_owned(),
        title: Some(format!("Allow tool: {name}")),
        name,
        mcp,
        kind: PermissionRequestKind::Tool,
        description,
        input: None,
        detail,
        suggestions: None,
        actions: Some(choices.actions()),
        metadata: Some(metadata),
    };
    Some((request, choices))
}

/// What one of OMP's own tools is about to do.
fn native(tool: &str, body: &str) -> Option<(Value, String, ToolCallDetail)> {
    let lines: Vec<&str> = body
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let field = |line: &str, prefix: &str| {
        let value = line.trim().strip_prefix(prefix)?.trim();
        (!value.is_empty()).then(|| value.to_owned())
    };
    match tool {
        "bash" => {
            let start = lines
                .iter()
                .position(|line| line.trim_start().starts_with("Command:"))?;
            // A command can span lines.
            let text = body.split('\n').skip(start).collect::<Vec<_>>().join("\n");
            let command = text.trim_start().strip_prefix("Command:")?;
            let command = command.strip_prefix([' ', '\t']).unwrap_or(command);
            (!command.is_empty()).then(|| {
                let detail = ToolCallDetail::Shell {
                    command: command.to_owned(),
                    cwd: None,
                    output: None,
                    exit_code: OptionalNullable::Missing,
                };
                let description = format!("Command: {command}");
                (json!({"command": command}), description, detail)
            })
        }
        "edit" => {
            let path = lines.iter().find_map(|line| field(line, "File:"))?;
            let detail = ToolCallDetail::Edit {
                file_path: path.clone(),
                old_string: None,
                new_string: None,
                unified_diff: None,
            };
            Some((json!({"path": path}), format!("File: {path}"), detail))
        }
        "write" => {
            let at = lines
                .iter()
                .position(|line| line.trim().starts_with("Path:"))?;
            let path = field(lines[at], "Path:")?;
            let rest = &lines[at + 1..];
            let start = rest.iter().position(|line| line.trim() == "Content:")?;
            let content = rest[start + 1..].join("\n");
            let args = json!({"path": path, "content": content});
            let description = format!("Path: {path}");
            let detail = ToolCallDetail::Write {
                file_path: path,
                content: Some(content),
            };
            Some((args, description, detail))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dialog(title: &str, options: &[&str]) -> Value {
        json!({"type": "extension_ui_request", "id": "ui", "method": "select", "title": title, "options": options})
    }

    fn allow(action: Option<&str>) -> AgentPermissionResponse {
        AgentPermissionResponse::Allow {
            selected_action_id: action.map(str::to_owned),
            updated_input: None,
            updated_permissions: None,
        }
    }

    #[test]
    fn a_tool_dialog_becomes_an_approval_that_answers_with_its_labels() {
        let once = [
            "Approve Once",
            "Approve bash for this session",
            "Always Approve",
            "Deny",
        ];
        let event = dialog("Allow tool: bash\nCommand: ls\n  | wc", &once);
        let (request, choices) = read(&event, "omp", "r", |_| None).unwrap();
        assert_eq!(request.name, "bash");
        assert!(matches!(
            request.detail,
            Some(ToolCallDetail::Shell { command, .. }) if command == "ls\n  | wc"
        ));
        let actions = request.actions.unwrap();
        let ids: Vec<_> = actions.iter().map(|action| action.id.as_str()).collect();
        assert_eq!(
            ids,
            ["deny", "approve", "approve-option-0", "approve-option-1"]
        );
        assert_eq!(choices.answer(&allow(None)), "Approve Once");
        assert_eq!(
            choices.answer(&allow(Some("approve-option-1"))),
            "Always Approve"
        );
        let write = dialog(
            "Allow tool: write\r\nPath: a.txt\r\nContent:\r\none\r\ntwo",
            &["Approve", "Deny"],
        );
        let (request, _) = read(&write, "omp", "r", |_| None).unwrap();
        assert!(matches!(
            request.detail,
            Some(ToolCallDetail::Write { file_path, content: Some(content) })
                if file_path == "a.txt" && content == "one\ntwo"
        ));
    }

    #[test]
    fn a_bridged_tool_shows_its_server_and_other_dialogs_stay_questions() {
        let tool = McpToolIdentity {
            server: "files".into(),
            tool: "read".into(),
        };
        let event = dialog("Allow tool: mcp_files__read_1\nn: 1", &["Approve", "Deny"]);
        let (request, _) = read(&event, "omp", "r", |_| Some(&tool)).unwrap();
        assert_eq!(request.name, "files / read");
        assert_eq!(request.description.as_deref(), Some("n: 1"));
        assert_eq!(request.mcp, Some(tool));
        for (title, options) in [
            ("Allow tool: other\nn: 1", &["Approve", "Deny"][..]),
            ("Pick one", &["Approve", "Deny"]),
            (
                "Allow tool: bash\nCommand: ls",
                &["Approve", "Approved", "Deny"],
            ),
            ("Allow tool: bash\nCommand: ls", &["Yes", "No"]),
        ] {
            let event = dialog(title, options);
            assert!(
                read(&event, "omp", "r", |_| None).is_none(),
                "{title} {options:?}"
            );
        }
    }
}
