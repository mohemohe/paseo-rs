# Protocol fixture provenance

These JSON fixtures are derived from the Paseo protocol reconnaissance notes in
`logs/R05.out` and the fixed upstream checkout `reference/paseo` at commit
`becf09459737a086d8af4b8d5e6e009317ccb101` (upstream license: Apache-2.0).

They are not byte-for-byte upstream test files. The R05 examples for hello,
`server_info`, agent/workspace create, agent snapshot, workspace descriptor, and
plugin RPC/enable are preserved byte-for-byte in the correspondingly named JSON
files. `agent_create_request.canonical.json` is the same agent-create example
after upstream's `labels: z.record(...).default({})` parse transform is applied.
The remaining fixtures preserve the wire shape of the corresponding upstream Zod
schema or wire-compatibility test example:

- WebSocket and session ping/pong: `packages/protocol/src/messages.ts`, `WSPingMessageSchema`, `WSPongMessageSchema`, ping/pong session schemas; `packages/protocol/tests/messages.wire-compat.test.ts`.
- Hello and hello rejection: `WSHelloMessageSchema` and `WSHelloRejectedMessageSchema`; `packages/protocol/tests/validation/evolvability.test.ts`.
- Server info: `ServerInfoStatusPayloadSchema` and the first post-hello daemon frame described by upstream tests.
- Agent/workspace create and directory payloads: `AgentCreateRequestSchema`, `WorkspaceCreateRequestSchema`, `AgentSnapshotPayloadSchema`, and `WorkspaceDescriptorPayloadSchema`.
- Plugin RPC/lifecycle payloads: `PluginRpc*Schema`, `PluginReload/Enable/Disable/Remove` schemas, and `PluginListItemSchema`.

Repository-local fixture files use the minimal fields needed by the native MVP
vertical slice. Optional compatibility fields are exercised in Rust tests rather
than duplicated in every golden file. The populated hello clientInfo fixture and
the attachment-only firstAgentContext fixture are repository-local compatibility
examples derived from the exact upstream schemas rather than byte-for-byte R05
examples. `server_info_extra.json` was corrected to exercise valid upstream
`capabilities.voice` normalization; passthrough `os`/`arch` remain unknown-key
extras rather than typed server-info schema fields. The mixed valid/unknown
`fetch_agents_response_mixed_unknown_status.json` fixture is a repository-local
compatibility example for entry-level enum pruning rather than an upstream
byte-for-byte example. Entry-level pruning drops the `entries` element carrying
an unknown agent enum even when another same-entry field is malformed; malformed
entries without such an unknown enum remain frame errors, as do malformed elements
inside deeper nested arrays. Where null is not valid, present non-string enum
values count as unknown enum values, while absent required enum fields remain
schema errors.
`fetch_agents_response_unknown_search_match.json` is a repository-local
compatibility example for nested `searchMatches` enum pruning with original wire
indexes. Present non-string or unknown-string `field` values prune only their
match. Missing, null, or otherwise malformed `ranges` containers belong to that
same match, but malformed elements inside a `ranges` list belong to the nested
list element and remain frame errors; retained matches still require valid range
objects with safe integer bounds. `fetch_agents_response_nested_multi_error.json`
combines an unknown outer agent status, an unknown session-metric tone, and an
unknown search-match field in one entry; only the outer entry path is reported
when that entry is dropped.
Unknown enum-valued nested list elements such as session-metric tones are skipped
as list elements, and other invalid fields in the same metric belong to that
metric's error group. A malformed sibling metric without an unknown tone remains
a frame error.

Select feature/control elements with a present but unknown `desktopTrigger` are
likewise pruned as list elements. The predicate is select-only: `desktopTrigger`
on a toggle is merely an unknown object key and does not prune the toggle.
Malformed elements inside the nested `options`/`choices` arrays belong to those
nested lists, so they remain frame errors instead of being hidden by the parent
select's unknown trigger. A malformed sibling feature/control is also fatal.
Unknown `pendingPermissions[].kind` values prune only their own permission entry;
missing or malformed retained entries remain fatal. A known permission kind with
a present but unknown `detail.type` likewise prunes only its own permission
entry. Unknown enum values inside
`pendingPermissions[].actions[]` prune only their own action when the enclosing
permission kind is known; when the permission kind is also unknown, the enclosing
permission path is reported instead of nested action paths. Malformed sibling
elements inside a nested `actions` array belong to that nested list, so they
remain frame errors instead of being hidden by the parent permission's unknown
kind or another action's unknown enum. Malformed elements inside `suggestions`
must likewise remain frame errors rather than being hidden by an unknown kind.
Malformed elements inside a known detail variant's nested `commands`,
`filePaths`, `webResults`, `annotations`, or sub-agent `actions` arrays must
also remain frame errors rather than being hidden by an unknown kind. Unknown
worktree `commands[].status` values are prunable nested enum values rather than
malformed content: a known permission kind reports only the command element at
its original index, while an unknown permission kind reports only the enclosing
permission path. Malformed sibling command elements remain frame errors.
Retained worktree commands, search web results, and sub-agent actions are JSON
objects; positional arrays are rejected. Retained worktree-command and
sub-agent-action indexes are positive JavaScript-safe integers, and retained
worktree-command `durationMs` values are nonnegative. Retained select options,
control choices, permission actions, and permission suggestions are likewise
JSON objects; positional arrays are rejected.
Unknown enum values inside a stream `permission_requested` request's `actions`
prune only their own action at its original index; unknown worktree command
statuses prune only their own command at its original index; other stream
events do not inspect extra `request` fields. An object-shaped stream
`permission_requested` request with a present but unknown `kind` is a
future-variant frame error, even when it also carries an independently prunable
unknown action enum. Positional requests stay malformed, as do requests whose
nested `actions`, `suggestions`, or known-detail list elements are malformed.
Before classifying such a kind as future, the complete frame is validated with
the request replaced by a valid retained request, so unrelated malformed frame
fields remain malformed rather than looking skippable.

Nested session-message pruning is gated on the outer envelope being
`type: "session"`. Extra `message` keys on non-session ping/pong envelopes are
ignored without reporting skips, while root hello `sessionPermissions` pruning
continues to apply at the root path. Timeline todo entries are JSON objects:
positional arrays are rejected even when their field order matches the Rust
struct, and pruning an adjacent unknown-status todo cannot hide such a malformed
entry. Timeline tool-call `error` values are required by status: `failed`
requires a non-null error, while `running`, `completed`, and `canceled` require
an explicit null; the same invariant is enforced while encoding. A timeline
tool-call `agentMessage` is the typed upstream payload (`event`, `sender`, and
`text`); omission remains valid, while explicit null or incomplete/arbitrary
objects are rejected. Sender `serverId` and `title` may be omitted, but empty
strings are rejected while decoding and encoding. Timeline tool-call worktree
details use the strict retained decoder: unknown command statuses there are
unknown-variant frame errors rather than prunable nested enum values. Before
classifying such a status as a future value, the complete frame is validated
under the same pruning rules with only those unknown command status strings
normalized, so malformed metrics, unrelated malformed frame fields, malformed
sibling commands, invalid agent messages, and invalid status/error pairs remain
malformed rather than looking skippable.

`activity_log.json` preserves the wire shape of upstream
`ActivityLogMessageSchema` as emitted by upstream `Session` error paths
(`packages/server/src/server/session.ts`: `id: uuidv4()`, `timestamp: new Date()`,
`type: "error"`, `content`). `activity_log_optional_fields.json` is a
repository-local example of the optional `subscriptionId` and `metadata`
(`z.record(z.string(), z.unknown())`) fields. Upstream coerces `timestamp` with
`z.coerce.date()`; the Rust codec keeps the ISO UTC string that `new Date()`
serializes to and rejects other timestamp forms.

Sidebar, git, GitHub and usage fixtures (`workspace_update_git_runtime.json`,
`fetch_workspaces_response_runtime_no_pr.json`, `workspace_pin_set_*`,
`project_list_*`, `project_update_*`, `usage_list_reports_*`,
`status_usage_report_changed.json`, `checkout_status_*`, `checkout_pr_status_*`,
`checkout_commit_*`, `checkout_pull_*`, `checkout_push_*`) are repository-local
examples written against upstream v0.20.3 `packages/protocol/src/messages.ts`:
`WorkspaceDescriptorPayloadSchema` / `WorkspaceGitHubRuntimePayloadSchema`,
`WorkspacePinSetRequestSchema` / `WorkspacePinSetResponseSchema`,
`ProjectListRequestMessageSchema` / `ProjectListResponseMessageSchema` /
`ProjectUpdateMessageSchema`, the `UsageListReports*` schemas with
`UsageReportEntrySchema` and `UsageReportChangedStatusPayloadSchema`,
`CheckoutStatusRequestSchema` / `CheckoutStatusResponseSchema` (all three union
branches) / `CheckoutStatusUpdateSchema`, `CheckoutPrStatus*Schema`, and the
checkout commit/pull/push request and response schemas.
`fetch_workspaces_response_runtime_no_pr.json` is the "older workspace parsers
ignore additive runtime fields" example from upstream
`messages.workspaces.test.ts` after upstream's parse defaults
(`workspaceDirectory`, `archivingAt`, `statusEnteredAt`, `scripts`,
`emptyProjects`). The PR object in `workspace_update_git_runtime.json` carries
keys the upstream server writes beyond the schema (`headSha`, `forgeSpecific`,
`checks[].checkRunId/workflowRunId`, see `buildWorkspaceGitHubRuntimePayload`);
the Rust reader keeps them. Unlike upstream's zod schema, the Rust reader also
keeps unknown spellings of open value enums (`state`, check `status`,
`checksStatus`, `reviewDecision`) instead of failing the descriptor; `mergeable`
follows upstream's `.catch("UNKNOWN")`. `f64` fields re-serialize integral
values as floats, so `crates/protocol/tests/it/sidebar_git.rs` compares numbers by
value.

The workspace title, attention, unread, label, archive, archive undo and fork
frames, plus `workspace_create_with_agent.json`, are derived from Paseo 0.20.3
(`8fab148489763598fcc7fbf32ec7c0b035861592`), `packages/protocol/src/messages.ts`
and `workspace-labels.ts`. IDs, names, error strings and chat history content are
illustrative. Both branches of `WorkspaceLabelUpdateSchema` are included.

The checkout refresh, switch branch, merge, merge from base, diff get,
stash save/pop/list and workspace base branch set request/response pairs
follow Paseo v0.20.3 `packages/protocol/src/messages.ts` at the same
`8fab1484` revision. Paths, IDs, diff contents and errors are illustrative.
The optional commit `paths` extension is tested separately in Rust.
