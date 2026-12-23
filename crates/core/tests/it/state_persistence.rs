use paseo_core::agent_storage::{
    AgentPersistenceHandle, AgentSnapshot, AgentSnapshotOptions, AgentStatus, AgentStorage,
    StoredAgentRecord, append_unique_previous_session, merge_stored_agent_snapshot,
    parse_stored_agent_record, project_dir_name_from_cwd,
};
use paseo_core::paths::normalize_path_for_identity;
use paseo_core::registry::{
    FileBackedRegistry, ProjectKind, ProjectRecord, WorkspaceRecord, apply_metadata_patch,
    create_project_record, create_workspace_record, generate_project_id, generate_workspace_id,
    get_or_create_active_project_by_root, patch_workspace_metadata,
};
use paseo_core::storage_json::OptionalNullable;
use paseo_core::workspace_provisioning::{
    GitClient, ProcessRunner, SystemProcessRunner, WorktreeSource, create_paseo_worktree,
    derive_short_alphanumeric_hash, is_paseo_owned_worktree_path,
    resolve_paseo_worktrees_base_root, resolve_unique_branch_name_from_set,
    run_bounded_discarding_output, slugify, validate_branch_slug,
};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex};

fn object(entries: impl IntoIterator<Item = (&'static str, Value)>) -> Map<String, Value> {
    entries
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

fn stored_agent_minimum() -> Value {
    serde_json::from_str(include_str!(
        "../../../../tests/fixtures/state/agent/stored_agent_minimum.json"
    ))
    .expect("stored agent fixture must be JSON")
}

fn snapshot(id: &str) -> AgentSnapshot {
    AgentSnapshot {
        id: id.into(),
        provider: "claude".into(),
        cwd: "/repo".into(),
        workspace_id: Some("wks_0123456789abcdef".into()),
        created_at: "2026-01-01T00:00:00.000Z".into(),
        updated_at: "2026-01-02T00:00:00.000Z".into(),
        last_user_message_at: OptionalNullable::Null,
        labels: Default::default(),
        metadata: Map::new(),
        lifecycle: AgentStatus::Running,
        current_mode_id: None,
        config: None,
        launch_env: None,
        runtime_info: None,
        controls: None,
        persistence: Some(AgentPersistenceHandle::new("claude", "session-current")),
        session_metrics: None,
        last_error: None,
        requires_attention: None,
        attention_reason: None,
        attention_timestamp: None,
        internal: None,
        background: false,
        owner: None,
    }
}

#[test]
fn stored_agent_minimum_matches_upstream_defaults() {
    let record = parse_stored_agent_record(stored_agent_minimum()).expect("minimum record parses");
    assert_eq!(record.id, "agt_1");
    assert!(record.labels.is_empty());
    assert!(record.metadata.is_empty());
    assert_eq!(record.last_status, AgentStatus::Closed);
    assert!(record.config.is_missing());
    assert!(record.persistence.is_missing());

    let serialized = serde_json::to_value(&record).expect("record serializes");
    assert_eq!(serialized["labels"], json!({}));
    assert_eq!(serialized["metadata"], json!({}));
    assert_eq!(serialized["lastStatus"], json!("closed"));
    assert!(serialized.get("features").is_none());
    assert!(serialized.get("workspaceId").is_none());
}

#[test]
fn stored_agent_schema_nullability_and_unknown_keys_match_upstream() {
    let mut input = stored_agent_minimum();
    input["unknownFutureKey"] = json!({"ignored": true});
    input["workspaceId"] = Value::Null;
    assert!(parse_stored_agent_record(input.clone()).is_err());
    input.as_object_mut().unwrap().remove("workspaceId");
    input["lastActivityAt"] = Value::Null;
    assert!(parse_stored_agent_record(input.clone()).is_err());
    input.as_object_mut().unwrap().remove("lastActivityAt");
    input["title"] = Value::Null;
    input["archivedAt"] = Value::Null;
    let record = parse_stored_agent_record(input).expect("nullable keys accept explicit null");
    assert!(record.title.is_null());
    assert!(record.archived_at.is_null());
    assert!(
        serde_json::to_value(record)
            .unwrap()
            .get("unknownFutureKey")
            .is_none()
    );
}

#[test]
fn legacy_feature_values_fold_into_provider_options_exactly() {
    let mut input = stored_agent_minimum();
    input["config"] = json!({
        "featureValues": {"legacy": true, "shared": "legacy", "nullValue": null},
        "providerOptions": {"shared": "explicit", "explicit": 1}
    });
    let record = parse_stored_agent_record(input).unwrap();
    let config = record.config.as_option().expect("config");
    let options = config
        .provider_options
        .as_option()
        .expect("provider options");
    assert_eq!(options.get("legacy"), Some(&json!(true)));
    assert_eq!(options.get("shared"), Some(&json!("explicit")));
    assert_eq!(options.get("explicit"), Some(&json!(1)));
    assert_eq!(options.get("nullValue"), Some(&Value::Null));
    let serialized = serde_json::to_value(config).unwrap();
    assert!(serialized.get("featureValues").is_none());

    let mut empty = stored_agent_minimum();
    empty["config"] = json!({"featureValues": {}});
    let record = parse_stored_agent_record(empty).unwrap();
    assert!(
        record
            .config
            .as_option()
            .unwrap()
            .provider_options
            .is_missing()
    );
}

#[test]
fn tool_policy_is_strict_and_literal() {
    let mut input = stored_agent_minimum();
    input["config"] = json!({
        "toolPolicy": {"preapproved": [{"kind":"mcp","server":"s","tool":"t"}]}
    });
    assert!(parse_stored_agent_record(input).is_ok());

    for tool_policy in [
        json!({"preapproved": [{"kind":"other","server":"s","tool":"t"}]}),
        json!({"preapproved": [{"kind":"mcp","server":"s","tool":"t","extra":true}]}),
        json!({"preapproved": [], "extra": true}),
    ] {
        let mut input = stored_agent_minimum();
        input["config"] = json!({"toolPolicy": tool_policy});
        assert!(parse_stored_agent_record(input).is_err());
    }
}

#[test]
fn legacy_features_become_controls_without_values() {
    let mut input = stored_agent_minimum();
    input["features"] = json!([
        {"type":"toggle","id":"fast","label":"Fast","value":true},
        {"type":"select","id":"model","label":"Model","value":"two","options":[
            {"id":"one","label":"One"},
            {"id":"two","label":"Two","description":"Second","isDefault":true}
        ]}
    ]);
    let record = parse_stored_agent_record(input).unwrap();
    let controls = record.controls.as_ref().expect("features become controls");
    assert_eq!(controls.len(), 2);
    let serialized = serde_json::to_value(controls).unwrap();
    assert_eq!(serialized[0]["type"], json!("toggle"));
    assert!(serialized[0].get("defaultValue").is_none());
    assert_eq!(serialized[1]["type"], json!("select"));
    assert_eq!(serialized[1]["defaultValue"], json!("two"));
    assert_eq!(serialized[1]["choices"][1]["description"], json!("Second"));
    assert!(serialized[1]["choices"][1].get("isDefault").is_none());
    assert!(
        serde_json::to_value(record)
            .unwrap()
            .get("features")
            .is_none()
    );
}

#[test]
fn metrics_persistence_and_runtime_shapes_preserve_claude_resume_data() {
    let mut input = stored_agent_minimum();
    input["sessionMetrics"] = json!([{"label":"Turns","value":"3","tone":"warning"}]);
    input["persistence"] = json!({
        "provider":"claude",
        "sessionId":"session-1",
        "nativeHandle":{"resume":"token"},
        "metadata":{"claudeSession":"/tmp/session.jsonl"}
    });
    input["runtimeInfo"] = json!({
        "provider":"claude",
        "sessionId":null,
        "model":null,
        "thinkingOptionId":"high",
        "extra":{"claude":true}
    });
    let record = parse_stored_agent_record(input).unwrap();
    assert_eq!(record.session_metrics.as_ref().unwrap()[0].label, "Turns");
    let persistence = record.persistence.as_option().unwrap();
    assert_eq!(persistence.session_id, "session-1");
    assert!(matches!(
        &persistence.native_handle,
        OptionalNullable::Value(Value::Object(_))
    ));
    assert_eq!(
        persistence.metadata.as_ref().unwrap()["claudeSession"],
        json!("/tmp/session.jsonl")
    );
    assert!(
        record
            .runtime_info
            .as_ref()
            .unwrap()
            .session_id
            .as_option()
            .is_none()
    );
    let roundtrip = serde_json::to_value(&record).unwrap();
    assert_eq!(
        roundtrip["persistence"]["nativeHandle"]["resume"],
        json!("token")
    );
    assert_eq!(roundtrip["runtimeInfo"]["sessionId"], Value::Null);
}

#[test]
fn invalid_metric_shapes_are_rejected() {
    for metrics in [
        json!([{"name":"Turns","value":3}]),
        json!([{"label":"Turns","value":3}]),
        json!([{"label":"Turns","value":"3","tone":"bad"}]),
    ] {
        let mut input = stored_agent_minimum();
        input["sessionMetrics"] = metrics;
        assert!(parse_stored_agent_record(input).is_err());
    }
}

#[test]
fn project_directory_names_follow_win32_parse_roots() {
    assert_eq!(project_dir_name_from_cwd("/repo"), "repo");
    assert_eq!(project_dir_name_from_cwd("/"), "root");
    assert_eq!(
        project_dir_name_from_cwd("D:\\Users\\dev\\MyProject"),
        "D-Users-dev-MyProject"
    );
    assert_eq!(project_dir_name_from_cwd("C:\\"), "C");
    assert_eq!(
        project_dir_name_from_cwd("\\\\server\\share\\dir"),
        "server-share-dir"
    );
}

#[test]
fn previous_sessions_deduplicate_like_javascript_strict_equality() {
    let mut sessions = Vec::new();
    let mut first = AgentPersistenceHandle::new("claude", "s1");
    first.native_handle = OptionalNullable::Value(json!("native"));
    append_unique_previous_session(&mut sessions, first.clone());
    append_unique_previous_session(&mut sessions, first.clone());
    assert_eq!(sessions.len(), 1);

    let mut object_handle = AgentPersistenceHandle::new("claude", "s1");
    object_handle.native_handle = OptionalNullable::Value(json!({"id": 1}));
    append_unique_previous_session(&mut sessions, object_handle.clone());
    append_unique_previous_session(&mut sessions, object_handle);
    assert_eq!(sessions.len(), 3);

    let mut missing = AgentPersistenceHandle::new("claude", "s2");
    missing.native_handle = OptionalNullable::Missing;
    append_unique_previous_session(&mut sessions, missing.clone());
    append_unique_previous_session(&mut sessions, missing);
    assert_eq!(sessions.len(), 4);
}

#[test]
fn agent_storage_writes_moves_and_removes_temp_records() {
    let temp = tempfile::tempdir().unwrap();
    let storage = AgentStorage::new(temp.path());
    let mut record = StoredAgentRecord::minimal(
        "agt_test",
        "claude",
        "/repo/project",
        "2026-01-01T00:00:00.000Z",
    );
    record.title = OptionalNullable::Value("Original".into());
    storage.upsert(record.clone()).unwrap();
    let first_path = temp.path().join("repo-project").join("agt_test.json");
    assert!(first_path.exists());

    record.cwd = "/other/project".into();
    storage.upsert(record).unwrap();
    assert!(!first_path.exists());
    let moved_path = temp.path().join("other-project").join("agt_test.json");
    assert!(moved_path.exists());
    assert_eq!(
        storage.get("agt_test").unwrap().unwrap().cwd,
        "/other/project"
    );

    storage
        .set_title("agt_test", Some("Renamed".into()))
        .unwrap();
    assert_eq!(
        storage
            .get("agt_test")
            .unwrap()
            .unwrap()
            .title
            .as_option()
            .map(String::as_str),
        Some("Renamed")
    );
    assert!(storage.set_title("missing", None).is_err());
    storage.remove("agt_test").unwrap();
    assert!(!moved_path.exists());
    assert!(storage.get("agt_test").unwrap().is_none());
}

#[test]
fn agent_storage_remove_deletes_duplicate_record_files() {
    let temp = tempfile::tempdir().unwrap();
    let record =
        StoredAgentRecord::minimal("agt_dup", "claude", "/repo", "2026-01-01T00:00:00.000Z");
    let first = temp.path().join("repo").join("agt_dup.json");
    let second_dir = temp.path().join("duplicate");
    fs::create_dir_all(first.parent().unwrap()).unwrap();
    fs::create_dir_all(&second_dir).unwrap();
    let serialized = serde_json::to_string_pretty(&record).unwrap();
    fs::write(&first, &serialized).unwrap();
    fs::write(second_dir.join("agt_dup.json"), serialized).unwrap();

    let storage = AgentStorage::new(temp.path());
    assert!(storage.get("agt_dup").unwrap().is_some());
    storage.remove("agt_dup").unwrap();
    assert!(!first.exists());
    assert!(!second_dir.join("agt_dup.json").exists());
}

#[test]
fn provider_session_lookup_excludes_previous_sessions_by_default() {
    let temp = tempfile::tempdir().unwrap();
    let storage = AgentStorage::new(temp.path());
    let mut record =
        StoredAgentRecord::minimal("agt_lookup", "claude", "/repo", "2026-01-01T00:00:00.000Z");
    record.persistence = OptionalNullable::Value(AgentPersistenceHandle::new("claude", "current"));
    record.previous_sessions = Some(vec![AgentPersistenceHandle::new("claude", "previous")]);
    storage.upsert(record).unwrap();
    assert!(
        storage
            .list_by_provider_session("claude", "previous")
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        storage
            .list_by_provider_session_with_options("claude", "previous", true)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        storage
            .list_by_provider_session("claude", "current")
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn snapshot_merge_preserves_required_existing_state() {
    let mut existing = merge_stored_agent_snapshot(
        &snapshot("agt_merge"),
        None,
        &AgentSnapshotOptions::default(),
    );
    existing.created_at = "2026-01-01T00:00:00.000Z".into();
    existing.title = OptionalNullable::Value("Custom".into());
    existing.archived_at = OptionalNullable::Value("2026-01-03T00:00:00.000Z".into());
    existing.background = Some(true);
    existing.previous_sessions = Some(vec![AgentPersistenceHandle::new("claude", "old")]);
    existing.resume_on_startup = Some(true);

    let merged = merge_stored_agent_snapshot(
        &snapshot("agt_merge"),
        Some(&existing),
        &AgentSnapshotOptions::default(),
    );
    assert_eq!(merged.created_at, "2026-01-01T00:00:00.000Z");
    assert_eq!(merged.title.as_option().map(String::as_str), Some("Custom"));
    assert_eq!(
        merged.archived_at.as_option().map(String::as_str),
        Some("2026-01-03T00:00:00.000Z")
    );
    assert_eq!(merged.background, Some(true));
    assert_eq!(
        merged.previous_sessions.as_ref().unwrap()[0].session_id,
        "old"
    );
    assert_eq!(merged.resume_on_startup, Some(true));
    assert_eq!(
        merged.persistence.as_option().unwrap().session_id,
        "session-current"
    );

    let mut idle = snapshot("agt_merge");
    idle.lifecycle = AgentStatus::Idle;
    let merged =
        merge_stored_agent_snapshot(&idle, Some(&existing), &AgentSnapshotOptions::default());
    assert_eq!(merged.resume_on_startup, Some(false));
}

#[test]
fn registry_golden_fixtures_parse_without_writes() {
    let temp = tempfile::tempdir().unwrap();
    let projects_path = temp.path().join("projects.json");
    let workspaces_path = temp.path().join("workspaces.json");
    fs::write(
        &projects_path,
        include_str!("../../../../tests/fixtures/state/registry/projects.json"),
    )
    .unwrap();
    fs::write(
        &workspaces_path,
        include_str!("../../../../tests/fixtures/state/registry/workspaces.json"),
    )
    .unwrap();
    let before_projects = fs::read(&projects_path).unwrap();
    let before_workspaces = fs::read(&workspaces_path).unwrap();

    let projects = FileBackedRegistry::<ProjectRecord>::new(&projects_path);
    let workspaces = FileBackedRegistry::<WorkspaceRecord>::new(&workspaces_path);
    assert_eq!(projects.list_all().unwrap().len(), 1);
    assert_eq!(workspaces.list_all().unwrap().len(), 1);
    assert_eq!(fs::read(&projects_path).unwrap(), before_projects);
    assert_eq!(fs::read(&workspaces_path).unwrap(), before_workspaces);

    let project = projects.get("prj_0123456789abcdef").unwrap().unwrap();
    assert_eq!(project.custom_icon_revision, None);
    assert!(project.archived_at.as_option().is_none());
    let workspace = workspaces.get("wks_0123456789abcdef").unwrap().unwrap();
    assert_eq!(workspace.title, None);
    assert_eq!(workspace.branch, None);
    assert_eq!(workspace.worktree_root, None);
    assert!(!workspace.background);
}

#[test]
fn registry_normalizes_defaults_and_archive_timestamps_on_write() {
    let temp = tempfile::tempdir().unwrap();
    let registry = FileBackedRegistry::<WorkspaceRecord>::new(temp.path().join("workspaces.json"));
    let record = create_workspace_record(
        "prj_0123456789abcdef".to_owned(),
        "/repo".into(),
        paseo_core::registry::WorkspaceKind::Directory,
        "repo".into(),
        "2026-01-01T00:00:00.000Z".into(),
    );
    registry.upsert(record.clone()).unwrap();
    let json: Value = serde_json::from_str(&fs::read_to_string(registry.path()).unwrap()).unwrap();
    assert_eq!(json[0]["title"], Value::Null);
    assert_eq!(json[0]["branch"], Value::Null);
    assert_eq!(json[0]["worktreeRoot"], Value::Null);
    assert_eq!(json[0]["mainRepoRoot"], Value::Null);
    assert_eq!(json[0]["autoArchivedChangeRequestUrl"], Value::Null);
    assert_eq!(json[0]["pinnedAt"], Value::Null);
    assert_eq!(json[0]["metadata"], json!({}));
    assert_eq!(json[0]["background"], json!(false));
    assert!(json[0].get("parentWorkspaceId").is_none());

    assert!(
        registry
            .archive(&record.workspace_id, "2026-01-02T00:00:00.000Z")
            .unwrap()
    );
    let archived = registry.get(&record.workspace_id).unwrap().unwrap();
    assert_eq!(archived.updated_at, "2026-01-02T00:00:00.000Z");
    assert_eq!(
        archived.archived_at.as_option().map(String::as_str),
        Some("2026-01-02T00:00:00.000Z")
    );
    assert!(
        !registry
            .archive(&record.workspace_id, "2026-01-03T00:00:00.000Z")
            .unwrap()
    );
}

#[test]
fn registry_rejects_invalid_untrusted_source_and_null_optional_fields() {
    let base = json!({
        "workspaceId":"wks_0123456789abcdef",
        "projectId":"prj_0123456789abcdef",
        "cwd":"/repo",
        "kind":"directory",
        "displayName":"repo",
        "createdAt":"2026-01-01T00:00:00.000Z",
        "updatedAt":"2026-01-01T00:00:00.000Z",
        "archivedAt":null
    });
    for (key, value) in [
        ("parentWorkspaceId", Value::Null),
        ("head", Value::Null),
        ("labels", Value::Null),
        ("worktreeManagerPluginId", json!("")),
    ] {
        let mut input = base.clone();
        input[key] = value;
        assert!(
            serde_json::from_value::<WorkspaceRecord>(input).is_err(),
            "{key}"
        );
    }
    for number in [json!(0), json!(-1), json!(1.5), json!(9007199254740992_u64)] {
        let mut input = base.clone();
        input["untrustedSource"] = json!({
            "kind":"change_request",
            "forge":"github",
            "number":number,
            "headRepository":"owner/repo"
        });
        assert!(serde_json::from_value::<WorkspaceRecord>(input).is_err());
    }
    let mut input = base.clone();
    input["untrustedSource"] = json!({
        "kind":"issue",
        "forge":"github",
        "number":1,
        "headRepository":"owner/repo"
    });
    assert!(serde_json::from_value::<WorkspaceRecord>(input.clone()).is_err());
    input["untrustedSource"] = json!({
        "kind":"change_request",
        "forge":"github",
        "number":1,
        "headRepository":"owner/repo"
    });
    assert!(serde_json::from_value::<WorkspaceRecord>(input).is_ok());
}

#[test]
fn workspace_metadata_patch_replaces_and_deletes_without_placeholder_api() {
    let temp = tempfile::tempdir().unwrap();
    let registry = FileBackedRegistry::<WorkspaceRecord>::new(temp.path().join("workspaces.json"));
    let record = create_workspace_record(
        "prj_0123456789abcdef".to_owned(),
        "/repo".into(),
        paseo_core::registry::WorkspaceKind::Directory,
        "repo".into(),
        "2026-01-01T00:00:00.000Z".into(),
    );
    registry.upsert(record.clone()).unwrap();
    let patch = object([
        ("plugin.keep", json!({"value": 1})),
        ("plugin.remove", json!(true)),
    ]);
    patch_workspace_metadata(&registry, &record.workspace_id, patch).unwrap();
    let patch = object([("plugin.remove", Value::Null)]);
    let updated = patch_workspace_metadata(&registry, &record.workspace_id, patch)
        .unwrap()
        .unwrap();
    assert_eq!(updated.metadata["plugin.keep"], json!({"value": 1}));
    assert!(!updated.metadata.contains_key("plugin.remove"));

    let mut metadata = Map::new();
    apply_metadata_patch(&mut metadata, object([("x", json!(1)), ("y", json!(2))]));
    apply_metadata_patch(&mut metadata, object([("x", Value::Null)]));
    assert!(!metadata.contains_key("x"));
    assert_eq!(metadata["y"], json!(2));
}

#[test]
fn failed_agent_and_registry_writes_do_not_corrupt_memory_or_files() {
    let temp = tempfile::tempdir().unwrap();
    let storage = AgentStorage::new(temp.path().join("agents"));
    let record = StoredAgentRecord::minimal(
        "agt_fail",
        "claude",
        "/repo/project",
        "2026-01-01T00:00:00.000Z",
    );
    fs::create_dir_all(temp.path().join("agents")).unwrap();
    fs::write(
        temp.path().join("agents").join("repo-project"),
        "not a directory",
    )
    .unwrap();
    assert!(storage.upsert(record).is_err());
    assert!(storage.get("agt_fail").unwrap().is_none());

    let blocked = temp.path().join("blocked");
    fs::write(&blocked, "file").unwrap();
    let registry = FileBackedRegistry::<WorkspaceRecord>::new(blocked.join("workspaces.json"));
    let workspace = create_workspace_record(
        "prj_0123456789abcdef".to_owned(),
        "/repo".into(),
        paseo_core::registry::WorkspaceKind::Directory,
        "repo".into(),
        "2026-01-01T00:00:00.000Z".into(),
    );
    assert!(registry.upsert(workspace).is_err());
    assert!(!blocked.join("workspaces.json").exists());
}

#[test]
fn malformed_registry_is_not_silently_overwritten() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("workspaces.json");
    let malformed = b"[{\"workspaceId\":";
    fs::write(&path, malformed).unwrap();
    let registry = FileBackedRegistry::<WorkspaceRecord>::new(&path);
    assert!(registry.list_all().is_err());
    let workspace = create_workspace_record(
        "prj_0123456789abcdef".to_owned(),
        "/repo".into(),
        paseo_core::registry::WorkspaceKind::Directory,
        "repo".into(),
        "2026-01-01T00:00:00.000Z".into(),
    );
    assert!(registry.upsert(workspace).is_err());
    assert_eq!(fs::read(&path).unwrap().as_slice(), malformed);
}

#[test]
fn registry_rejects_file_changed_after_load_without_writing() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("workspaces.json");
    let original = include_str!("../../../../tests/fixtures/state/registry/workspaces.json");
    fs::write(&path, original).unwrap();
    let registry = FileBackedRegistry::<WorkspaceRecord>::new(&path);
    let loaded = registry.get("wks_0123456789abcdef").unwrap().unwrap();
    assert_eq!(loaded.display_name, "repo");

    let changed = original.replace(
        "\"displayName\": \"repo\"",
        "\"displayName\": \"externally-renamed\"",
    );
    assert_ne!(changed, original);
    fs::write(&path, &changed).unwrap();

    let workspace = create_workspace_record(
        "prj_0123456789abcdef".to_owned(),
        "/other".into(),
        paseo_core::registry::WorkspaceKind::Directory,
        "other".into(),
        "2026-01-02T00:00:00.000Z".into(),
    );
    let error = registry.upsert(workspace).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    let error = registry.remove("wks_0123456789abcdef").unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&path).unwrap().as_slice(), changed.as_bytes());
    assert_eq!(
        registry
            .get("wks_0123456789abcdef")
            .unwrap()
            .unwrap()
            .display_name,
        "repo"
    );
}

#[test]
fn registry_rejects_file_malformed_after_load_without_writing() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("workspaces.json");
    fs::write(
        &path,
        include_str!("../../../../tests/fixtures/state/registry/workspaces.json"),
    )
    .unwrap();
    let registry = FileBackedRegistry::<WorkspaceRecord>::new(&path);
    assert_eq!(registry.list_all().unwrap().len(), 1);

    let malformed = b"[{\"workspaceId\":";
    fs::write(&path, malformed).unwrap();
    let workspace = create_workspace_record(
        "prj_0123456789abcdef".to_owned(),
        "/other".into(),
        paseo_core::registry::WorkspaceKind::Directory,
        "other".into(),
        "2026-01-02T00:00:00.000Z".into(),
    );
    let error = registry.upsert(workspace).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    let error = registry.remove("wks_0123456789abcdef").unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&path).unwrap().as_slice(), malformed);
    assert_eq!(registry.list_all().unwrap().len(), 1);
}

#[test]
fn registry_allows_external_rewrite_with_identical_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("workspaces.json");
    let original = include_str!("../../../../tests/fixtures/state/registry/workspaces.json");
    fs::write(&path, original).unwrap();
    let registry = FileBackedRegistry::<WorkspaceRecord>::new(&path);
    assert_eq!(registry.list_all().unwrap().len(), 1);

    fs::remove_file(&path).unwrap();
    fs::write(&path, original).unwrap();
    let workspace = create_workspace_record(
        "prj_0123456789abcdef".to_owned(),
        "/other".into(),
        paseo_core::registry::WorkspaceKind::Directory,
        "other".into(),
        "2026-01-02T00:00:00.000Z".into(),
    );
    let workspace_id = workspace.workspace_id.clone();
    registry.upsert(workspace).unwrap();
    let json: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(json.as_array().unwrap().len(), 2);
    assert!(
        json.as_array()
            .unwrap()
            .iter()
            .any(|record| record["workspaceId"].as_str() == Some(workspace_id.as_str()))
    );
}

#[test]
fn registry_rejects_file_created_after_missing_baseline_without_writing() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("workspaces.json");
    let registry = FileBackedRegistry::<WorkspaceRecord>::new(&path);
    registry.initialize().unwrap();

    fs::write(&path, b"[]").unwrap();
    let workspace = create_workspace_record(
        "prj_0123456789abcdef".to_owned(),
        "/repo".into(),
        paseo_core::registry::WorkspaceKind::Directory,
        "repo".into(),
        "2026-01-01T00:00:00.000Z".into(),
    );
    let error = registry.upsert(workspace).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&path).unwrap().as_slice(), b"[]");
    assert!(registry.list_all().unwrap().is_empty());
}

#[test]
fn registry_noop_mutations_do_not_rewrite_loaded_file() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("workspaces.json");
    let original = format!(
        "  \n{}",
        include_str!("../../../../tests/fixtures/state/registry/workspaces.json")
    );
    fs::write(&path, &original).unwrap();
    let registry = FileBackedRegistry::<WorkspaceRecord>::new(&path);
    let loaded = registry.get("wks_0123456789abcdef").unwrap().unwrap();

    registry.upsert(loaded.clone()).unwrap();
    let updated = registry.update_with(&loaded.workspace_id, |_| {}).unwrap();
    assert_eq!(updated, Some(loaded));
    assert_eq!(fs::read(&path).unwrap().as_slice(), original.as_bytes());
}

#[test]
fn generated_ids_and_project_reuse_match_exact_shapes() {
    let project_id = generate_project_id();
    let workspace_id = generate_workspace_id();
    assert!(project_id.starts_with("prj_"));
    assert!(workspace_id.starts_with("wks_"));
    assert_eq!(project_id.len(), 20);
    assert_eq!(workspace_id.len(), 20);
    assert!(
        project_id[4..]
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
    );
    assert!(
        workspace_id[4..]
            .chars()
            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
    );

    let temp = tempfile::tempdir().unwrap();
    let registry = FileBackedRegistry::<ProjectRecord>::new(temp.path().join("projects.json"));
    let first = get_or_create_active_project_by_root(
        &registry,
        "/tmp/repo/./",
        ProjectKind::Git,
        "2026-01-01T00:00:00.000Z".into(),
    )
    .unwrap();
    let second = get_or_create_active_project_by_root(
        &registry,
        "/tmp/repo",
        ProjectKind::Git,
        "2026-01-02T00:00:00.000Z".into(),
    )
    .unwrap();
    assert_eq!(first.project_id, second.project_id);
    assert_eq!(registry.list_all().unwrap().len(), 1);
    assert!(
        create_project_record(
            "/repo".into(),
            ProjectKind::Git,
            "2026-01-01T00:00:00.000Z".into()
        )
        .project_key
        .is_none()
    );
}

#[test]
fn worktree_hash_slug_and_branch_name_helpers_match_upstream_rules() {
    let hash = derive_short_alphanumeric_hash("/repo");
    assert_eq!(hash.len(), 8);
    assert!(
        hash.chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
    );
    assert_eq!(hash, derive_short_alphanumeric_hash("/repo"));
    assert_ne!(hash, derive_short_alphanumeric_hash("/other"));

    assert_eq!(slugify("Fix My Feature!"), "fix-my-feature");
    assert_eq!(slugify("---"), "");
    assert!(slugify("abcdefghijklmnopqrstuvwxyz abcdefghijklmnopqrstuvwxyz abc").len() <= 50);
    assert!(validate_branch_slug("feature/name-1").is_ok());
    for slug in [
        "",
        "-bad",
        "bad-",
        "bad--name",
        "Bad",
        "bad_name",
        "/leading-slash",
    ] {
        assert!(validate_branch_slug(slug).is_err(), "{slug}");
    }

    let branches = HashSet::from([
        "feature".to_owned(),
        "feature/child".to_owned(),
        "feature-1".to_owned(),
    ]);
    assert_eq!(
        resolve_unique_branch_name_from_set("feature", &branches),
        "feature-2"
    );
    assert_eq!(resolve_unique_branch_name_from_set("new", &branches), "new");
}

#[test]
fn worktree_root_resolution_and_ownership_use_realpath_shape() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    assert_eq!(
        resolve_paseo_worktrees_base_root(&home, None),
        home.join("worktrees")
    );
    assert_eq!(
        resolve_paseo_worktrees_base_root(&home, Some("custom")),
        home.join("custom")
    );
    assert_eq!(
        resolve_paseo_worktrees_base_root(&home, Some("/tmp/paseo-worktrees")),
        PathBuf::from("/tmp/paseo-worktrees")
    );

    let worktree = home.join("worktrees").join("abcdef12").join("feature-name");
    fs::create_dir_all(&worktree).unwrap();
    assert!(is_paseo_owned_worktree_path(
        &worktree.to_string_lossy(),
        &home,
        None
    ));
    assert!(!is_paseo_owned_worktree_path(
        &home.join("worktrees").join("abcdef12").to_string_lossy(),
        &home,
        None
    ));
    assert!(!is_paseo_owned_worktree_path(
        "/not-paseo/feature-name",
        &home,
        None
    ));

    #[cfg(unix)]
    {
        let alias = temp.path().join("alias");
        std::os::unix::fs::symlink(&worktree, &alias).unwrap();
        assert!(is_paseo_owned_worktree_path(
            &alias.to_string_lossy(),
            &home,
            None
        ));
    }
}

#[test]
fn required_nullable_keys_must_be_present_but_accept_explicit_null() {
    let project = json!({
        "projectId":"prj_0123456789abcdef",
        "rootPath":"/repo",
        "kind":"git",
        "displayName":"repo",
        "createdAt":"2026-01-01T00:00:00.000Z",
        "updatedAt":"2026-01-01T00:00:00.000Z",
        "archivedAt":null
    });
    assert!(serde_json::from_value::<ProjectRecord>(project.clone()).is_ok());
    let mut missing = project;
    missing.as_object_mut().unwrap().remove("archivedAt");
    assert!(
        serde_json::from_value::<ProjectRecord>(missing).is_err(),
        "missing archivedAt must be rejected for projects"
    );

    let workspace = json!({
        "workspaceId":"wks_0123456789abcdef",
        "projectId":"prj_0123456789abcdef",
        "cwd":"/repo",
        "kind":"directory",
        "displayName":"repo",
        "createdAt":"2026-01-01T00:00:00.000Z",
        "updatedAt":"2026-01-01T00:00:00.000Z",
        "archivedAt":null
    });
    assert!(serde_json::from_value::<WorkspaceRecord>(workspace.clone()).is_ok());
    let mut missing = workspace;
    missing.as_object_mut().unwrap().remove("archivedAt");
    assert!(
        serde_json::from_value::<WorkspaceRecord>(missing).is_err(),
        "missing archivedAt must be rejected for workspaces"
    );

    let mut missing_session = stored_agent_minimum();
    missing_session["runtimeInfo"] = json!({"provider":"claude"});
    assert!(
        parse_stored_agent_record(missing_session).is_err(),
        "missing runtimeInfo.sessionId must be rejected"
    );
    let mut explicit_null = stored_agent_minimum();
    explicit_null["runtimeInfo"] = json!({"provider":"claude","sessionId":null});
    let record = parse_stored_agent_record(explicit_null).unwrap();
    assert!(
        record
            .runtime_info
            .as_ref()
            .unwrap()
            .session_id
            .as_option()
            .is_none()
    );
}

#[test]
fn project_dir_names_collapse_separator_runs_into_one_hyphen() {
    assert_eq!(project_dir_name_from_cwd("/a//b"), "a-b");
    assert_eq!(project_dir_name_from_cwd("/a///b"), "a-b");
    assert_eq!(project_dir_name_from_cwd("/a/\\/b"), "a-b");
    assert_eq!(project_dir_name_from_cwd("/a\\//b"), "a-b");
    assert_eq!(project_dir_name_from_cwd("/a//b\\\\c"), "a-b-c");
    assert_eq!(project_dir_name_from_cwd("/a/b"), "a-b");
}

#[test]
fn concurrent_first_writes_survive_initialization() {
    for _ in 0..10 {
        let temp = tempfile::tempdir().unwrap();
        let storage = Arc::new(AgentStorage::new(temp.path()));
        let mut handles = Vec::new();
        for index in 0..4_u32 {
            let storage = Arc::clone(&storage);
            handles.push(std::thread::spawn(move || {
                let id = format!("agt_init_{index}");
                storage
                    .upsert(StoredAgentRecord::minimal(
                        &id,
                        "claude",
                        "/repo",
                        "2026-01-01T00:00:00.000Z",
                    ))
                    .unwrap();
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        for index in 0..4_u32 {
            let id = format!("agt_init_{index}");
            assert!(
                storage.get(&id).unwrap().is_some(),
                "concurrent first write {id} must survive initialization"
            );
            assert!(temp.path().join("repo").join(format!("{id}.json")).exists());
        }
    }
}

#[test]
fn remove_keeps_deletion_tombstone_until_explicit_abandonment() {
    let temp = tempfile::tempdir().unwrap();
    let storage = AgentStorage::new(temp.path());
    let record =
        StoredAgentRecord::minimal("agt_tomb", "claude", "/repo", "2026-01-01T00:00:00.000Z");
    storage.upsert(record.clone()).unwrap();
    let path = temp.path().join("repo").join("agt_tomb.json");
    assert!(path.exists());

    storage.remove("agt_tomb").unwrap();
    assert!(!path.exists());

    storage.upsert(record.clone()).unwrap();
    assert!(
        storage.get("agt_tomb").unwrap().is_none(),
        "queued write after remove must not resurrect the record"
    );
    assert!(!path.exists());

    storage.abandon_delete("agt_tomb");
    storage.upsert(record).unwrap();
    assert!(storage.get("agt_tomb").unwrap().is_some());
    assert!(path.exists());
}

#[test]
fn agent_ids_must_be_single_safe_filename_components() {
    let temp = tempfile::tempdir().unwrap();
    let storage = AgentStorage::new(temp.path());
    for id in [
        "",
        ".",
        "..",
        "a/b",
        "a\\b",
        "../escape",
        "..\\escape",
        "a\0b",
    ] {
        let record = StoredAgentRecord::minimal(id, "claude", "/repo", "2026-01-01T00:00:00.000Z");
        let error = storage.upsert(record).unwrap_err();
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::InvalidInput,
            "upsert {id:?}"
        );
        assert_eq!(
            storage.remove(id).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput,
            "remove {id:?}"
        );
    }
    assert!(!temp.path().join("repo").exists());
}

#[test]
fn cwd_derived_parent_project_component_is_rejected_with_nonexistent_storage_root() {
    let temp = tempfile::tempdir().unwrap();
    let storage_root = temp.path().join("missing-agents");
    assert!(!storage_root.exists());

    for (index, cwd) in [".", ".."].into_iter().enumerate() {
        let storage = AgentStorage::new(storage_root.as_path());
        let id = format!("agt_parent_{index}");
        let record = StoredAgentRecord::minimal(&id, "claude", cwd, "2026-01-01T00:00:00.000Z");
        assert_eq!(
            storage.upsert(record).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput,
            "cwd {cwd:?}"
        );
        assert!(
            !storage_root.exists(),
            "rejected cwd {cwd:?} must not create the storage root"
        );
        assert!(
            !temp.path().join(format!("{id}.json")).exists(),
            "rejected cwd {cwd:?} must not write beside the storage root"
        );
    }
}

#[test]
fn malformed_canonical_record_file_requires_explicit_repair() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join(project_dir_name_from_cwd("/repo"));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("agt_bad.json");
    let malformed = b"{ not json";
    fs::write(&path, malformed).unwrap();

    let storage = AgentStorage::new(temp.path());
    assert!(storage.get("agt_bad").unwrap().is_none());
    let record =
        StoredAgentRecord::minimal("agt_bad", "claude", "/repo", "2026-01-01T00:00:00.000Z");
    assert_eq!(
        storage.upsert(record.clone()).unwrap_err().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(&path).unwrap(), malformed);
    assert!(storage.get("agt_bad").unwrap().is_none());

    storage.upsert_repairing_malformed(record).unwrap();
    assert!(storage.get("agt_bad").unwrap().is_some());
    assert!(serde_json::from_str::<Value>(&fs::read_to_string(&path).unwrap()).is_ok());
}

#[test]
fn valid_unindexed_record_file_is_never_replaced() {
    let temp = tempfile::tempdir().unwrap();
    let storage = AgentStorage::new(temp.path());
    storage.initialize().unwrap();
    let dir = temp.path().join(project_dir_name_from_cwd("/repo"));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("agt_valid.json");
    let original =
        StoredAgentRecord::minimal("agt_valid", "claude", "/repo", "2026-01-01T00:00:00.000Z");
    let original_text = serde_json::to_string_pretty(&original).unwrap();
    fs::write(&path, &original_text).unwrap();

    let mut updated = original.clone();
    updated.title = OptionalNullable::Value("changed".into());
    assert_eq!(
        storage.upsert(updated.clone()).unwrap_err().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert_eq!(
        storage
            .upsert_repairing_malformed(updated)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::AlreadyExists,
        "explicit repair must not replace parseable records"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), original_text);
}

#[test]
fn indexed_record_file_is_revalidated_before_replacement() {
    let temp = tempfile::tempdir().unwrap();
    let storage = AgentStorage::new(temp.path());
    let original =
        StoredAgentRecord::minimal("agt_indexed", "claude", "/repo", "2026-01-01T00:00:00.000Z");
    storage.upsert(original.clone()).unwrap();
    let path = temp
        .path()
        .join(project_dir_name_from_cwd("/repo"))
        .join("agt_indexed.json");
    assert!(path.exists());

    let indexed = storage.get("agt_indexed").unwrap().unwrap();
    fs::write(
        &path,
        serde_json::to_string(&indexed).expect("serialize indexed record"),
    )
    .unwrap();
    let mut updated = indexed.clone();
    updated.title = OptionalNullable::Value("updated".into());
    storage.upsert(updated.clone()).unwrap();
    assert_eq!(
        storage
            .get("agt_indexed")
            .unwrap()
            .unwrap()
            .title
            .as_option()
            .map(String::as_str),
        Some("updated"),
        "a valid copy of the indexed record must not block a normal update"
    );

    let mut externally_replaced = updated.clone();
    externally_replaced.title = OptionalNullable::Value("external".into());
    fs::write(
        &path,
        serde_json::to_string(&externally_replaced).expect("serialize replacement"),
    )
    .unwrap();
    let mut newer = updated;
    newer.title = OptionalNullable::Value("newer".into());
    assert_eq!(
        storage.upsert(newer.clone()).unwrap_err().kind(),
        std::io::ErrorKind::AlreadyExists,
        "normal upsert must not overwrite an externally replaced indexed record"
    );
    assert_eq!(
        storage
            .upsert_repairing_malformed(newer.clone())
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::AlreadyExists,
        "explicit malformed-file repair must not overwrite a parseable replacement"
    );

    fs::write(&path, b"{ externally corrupted").unwrap();
    assert_eq!(
        storage.upsert(newer.clone()).unwrap_err().kind(),
        std::io::ErrorKind::AlreadyExists,
        "normal upsert must not overwrite malformed indexed contents"
    );
    assert_eq!(
        fs::read(&path).unwrap().as_slice(),
        b"{ externally corrupted"
    );

    storage.upsert_repairing_malformed(newer).unwrap();
    assert_eq!(
        storage
            .get("agt_indexed")
            .unwrap()
            .unwrap()
            .title
            .as_option()
            .map(String::as_str),
        Some("newer")
    );
    assert!(serde_json::from_str::<Value>(&fs::read_to_string(&path).unwrap()).is_ok());
}

#[test]
fn relocation_stops_when_previous_indexed_record_file_changes() {
    let temp = tempfile::tempdir().unwrap();
    let storage = AgentStorage::new(temp.path());
    let original = StoredAgentRecord::minimal(
        "agt_relocate",
        "claude",
        "/repo/project",
        "2026-01-01T00:00:00.000Z",
    );
    storage.upsert(original.clone()).unwrap();
    let old_path = temp
        .path()
        .join(project_dir_name_from_cwd(&original.cwd))
        .join("agt_relocate.json");
    assert!(old_path.exists());

    let mut externally_replaced = original.clone();
    externally_replaced.title = OptionalNullable::Value("external".into());
    let externally_replaced_text =
        serde_json::to_string_pretty(&externally_replaced).expect("serialize replacement");
    fs::write(&old_path, &externally_replaced_text).unwrap();

    let mut relocated = original.clone();
    relocated.cwd = "/other/project".into();
    relocated.title = OptionalNullable::Value("relocated".into());
    let new_path = temp
        .path()
        .join(project_dir_name_from_cwd(&relocated.cwd))
        .join("agt_relocate.json");
    assert_eq!(
        storage.upsert(relocated.clone()).unwrap_err().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert_eq!(
        fs::read_to_string(&old_path).unwrap(),
        externally_replaced_text
    );
    assert!(!new_path.exists());
    assert_eq!(
        storage.get("agt_relocate").unwrap().unwrap().cwd,
        original.cwd
    );

    fs::write(&old_path, b"{ externally corrupted").unwrap();
    assert_eq!(
        storage.upsert(relocated).unwrap_err().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert_eq!(
        fs::read(&old_path).unwrap().as_slice(),
        b"{ externally corrupted"
    );
    assert!(!new_path.exists());
    assert_eq!(
        storage.get("agt_relocate").unwrap().unwrap().cwd,
        original.cwd
    );
}

#[test]
fn archive_and_unarchive_transitions_are_atomic_across_threads() {
    for _ in 0..10 {
        let temp = tempfile::tempdir().unwrap();
        let registry =
            FileBackedRegistry::<WorkspaceRecord>::new(temp.path().join("workspaces.json"));
        let record = create_workspace_record(
            "prj_0123456789abcdef".to_owned(),
            "/repo".into(),
            paseo_core::registry::WorkspaceKind::Directory,
            "repo".into(),
            "2026-01-01T00:00:00.000Z".into(),
        );
        registry.upsert(record.clone()).unwrap();
        let id = record.workspace_id.clone();

        let mut handles = Vec::new();
        for index in 0..2_u32 {
            let registry = registry.clone();
            let id = id.clone();
            handles.push(std::thread::spawn(move || {
                registry
                    .archive(&id, format!("2026-01-0{}T00:00:00.000Z", 2 + index))
                    .unwrap()
            }));
        }
        let outcomes: Vec<bool> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(outcomes.iter().filter(|won| **won).count(), 1);
        let winning_timestamp = registry
            .get(&id)
            .unwrap()
            .unwrap()
            .archived_at
            .as_option()
            .unwrap()
            .clone();
        assert!(!registry.archive(&id, "2026-01-09T00:00:00.000Z").unwrap());
        assert_eq!(
            registry
                .get(&id)
                .unwrap()
                .unwrap()
                .archived_at
                .as_option()
                .unwrap(),
            &winning_timestamp,
            "second archive must not rewrite the timestamp"
        );

        let mut handles = Vec::new();
        for _ in 0..2 {
            let registry = registry.clone();
            let id = id.clone();
            handles.push(std::thread::spawn(move || registry.unarchive(&id).unwrap()));
        }
        let outcomes: Vec<bool> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(outcomes.iter().filter(|won| **won).count(), 1);
        assert!(
            registry
                .get(&id)
                .unwrap()
                .unwrap()
                .archived_at
                .as_option()
                .is_none()
        );
    }
}

fn git(dir: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git must run");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn git_stdout(dir: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git must run");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-b", "main"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    git(dir, &["config", "user.name", "Test"]);
    fs::write(dir.join("README.md"), "root").unwrap();
    fs::create_dir_all(dir.join("sub")).unwrap();
    fs::write(dir.join("sub").join("keep.txt"), "sub").unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-m", "init"]);
}

fn init_git_repo_with_origin(repo: &Path, origin: &Path) {
    fs::create_dir_all(origin).unwrap();
    git(origin, &["init", "--bare", "-b", "main"]);
    init_git_repo(repo);
    let origin_text = origin.to_string_lossy().into_owned();
    git(repo, &["remote", "add", "origin", origin_text.as_str()]);
    git(repo, &["push", "origin", "main"]);
    git(repo, &["checkout", "-b", "remote-feature"]);
    fs::write(repo.join("feature.txt"), "feature").unwrap();
    git(repo, &["add", "."]);
    git(repo, &["commit", "-m", "feature"]);
    git(repo, &["push", "origin", "remote-feature"]);
    git(repo, &["checkout", "main"]);
    git(repo, &["branch", "-D", "remote-feature"]);
}

fn fetch_origin_and_point_remote_head_at_main(repo: &Path) {
    git(repo, &["fetch", "origin"]);
    git(
        repo,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
}

fn branch_off_source(name: &str) -> WorktreeSource {
    WorktreeSource::BranchOff {
        base_ref: "main".into(),
        branch_name: name.into(),
        start_point: None,
    }
}

fn read_worktree_metadata(worktree_root: &Path) -> Value {
    let git_path = worktree_root.join(".git");
    let git_dir = if git_path.is_dir() {
        git_path
    } else {
        let content = fs::read_to_string(&git_path).unwrap();
        let raw = content
            .lines()
            .find_map(|line| line.strip_prefix("gitdir:"))
            .map(str::trim)
            .expect("worktree .git file must contain gitdir");
        let path = PathBuf::from(raw);
        if path.is_absolute() {
            path
        } else {
            worktree_root.join(path)
        }
    };
    serde_json::from_str(&fs::read_to_string(git_dir.join("paseo").join("worktree.json")).unwrap())
        .unwrap()
}

#[derive(Clone)]
struct ControlledWorktreeAddRunner {
    plan_barrier: Arc<Barrier>,
    winner_claimed: Arc<AtomicBool>,
    winner_finished: Arc<(Mutex<bool>, Condvar)>,
}

impl ControlledWorktreeAddRunner {
    fn new() -> Self {
        Self {
            plan_barrier: Arc::new(Barrier::new(2)),
            winner_claimed: Arc::new(AtomicBool::new(false)),
            winner_finished: Arc::new((Mutex::new(false), Condvar::new())),
        }
    }
}

impl ProcessRunner for ControlledWorktreeAddRunner {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        cwd: &Path,
    ) -> std::io::Result<std::process::Output> {
        if program == "git" && args.len() >= 2 && args[0] == "worktree" && args[1] == "add" {
            if !self.winner_claimed.swap(true, Ordering::SeqCst) {
                let output = <SystemProcessRunner as ProcessRunner>::run(
                    &SystemProcessRunner,
                    program,
                    args,
                    cwd,
                );
                let (lock, condvar) = &*self.winner_finished;
                *lock.lock().expect("worktree winner mutex poisoned") = true;
                condvar.notify_all();
                return output;
            }
            let (lock, condvar) = &*self.winner_finished;
            let mut finished = lock.lock().expect("worktree winner mutex poisoned");
            while !*finished {
                finished = condvar
                    .wait(finished)
                    .expect("worktree winner mutex poisoned");
            }
            drop(finished);
            return <SystemProcessRunner as ProcessRunner>::run(
                &SystemProcessRunner,
                "git",
                &["rev-parse", "--verify", "--quiet", "definitely-missing-ref"],
                cwd,
            );
        }
        if program == "git"
            && args.len() == 3
            && args[0] == "check-ref-format"
            && args[1] == "--branch"
            && args[2] == "race-branch"
        {
            let _ = self.plan_barrier.wait();
        }
        <SystemProcessRunner as ProcessRunner>::run(&SystemProcessRunner, program, args, cwd)
    }
}

fn init_bare_backed_checkouts(base: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let bare = base.join("bare.git");
    fs::create_dir_all(&bare).unwrap();
    git(&bare, &["init", "--bare", "-b", "main"]);

    let seed = base.join("seed");
    init_git_repo(&seed);
    let bare_text = bare.to_string_lossy().into_owned();
    git(&seed, &["remote", "add", "origin", bare_text.as_str()]);
    git(&seed, &["push", "origin", "main"]);

    let main = base.join("main");
    let side = base.join("side");
    let main_text = main.to_string_lossy().into_owned();
    let side_text = side.to_string_lossy().into_owned();
    git(&bare, &["worktree", "add", main_text.as_str(), "main"]);
    git(
        &bare,
        &[
            "worktree",
            "add",
            "-b",
            "side-branch",
            side_text.as_str(),
            "main",
        ],
    );
    (bare, main, side)
}

#[test]
fn primary_checkout_has_no_main_repo_root_but_linked_worktree_points_back() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_git_repo(&repo);
    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let checkout = client.checkout(&repo).unwrap();
    assert_eq!(
        checkout.main_repo_root, None,
        "primary checkout must not report itself as main repo root"
    );

    let home = temp.path().join("home");
    let created = create_paseo_worktree(
        &client,
        &repo,
        &home,
        None,
        "linked-back",
        branch_off_source("linked-back"),
    )
    .unwrap();
    let linked = client.checkout(&created.worktree_root).unwrap();
    let expected_main = normalize_path_for_identity(&repo.to_string_lossy());
    assert_eq!(
        linked.main_repo_root.as_deref(),
        Some(expected_main.as_str())
    );
}

#[test]
fn worktree_project_hash_is_shared_from_main_and_linked_checkouts() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_git_repo(&repo);
    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let home = temp.path().join("home");
    let created = create_paseo_worktree(
        &client,
        &repo,
        &home,
        None,
        "hash-share",
        branch_off_source("hash-share"),
    )
    .unwrap();
    let from_main = client.worktree_project_hash(&repo);
    let from_linked = client.worktree_project_hash(&created.worktree_root);
    assert_eq!(from_main, from_linked);
    assert_eq!(
        created
            .worktree_root
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|name| name.to_str()),
        Some(from_main.as_str()),
        "worktree directory must use the shared project hash"
    );
}

#[test]
fn worktree_creation_preserves_subdirectory_cwd_and_seeds_config_there() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_git_repo(&repo);
    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let sub = repo.join("sub");
    fs::write(sub.join("paseo.json"), "{\"key\":1}").unwrap();

    let home = temp.path().join("home");
    let created = create_paseo_worktree(
        &client,
        &sub,
        &home,
        None,
        "sub-cwd",
        branch_off_source("sub-cwd"),
    )
    .unwrap();
    assert_eq!(created.workspace_cwd, created.worktree_root.join("sub"));
    assert_ne!(created.workspace_cwd, created.worktree_root);
    assert_eq!(created.path, created.worktree_root);
    assert_eq!(
        fs::read_to_string(created.workspace_cwd.join("paseo.json")).unwrap(),
        "{\"key\":1}"
    );
    assert!(
        !created.worktree_root.join("paseo.json").exists(),
        "config must be seeded in the workspace cwd, not the worktree root"
    );
    assert!(created.workspace_cwd.join("keep.txt").exists());

    // Creating from the repo root keeps the worktree root as the workspace cwd.
    let root_created = create_paseo_worktree(
        &client,
        &repo,
        &home,
        None,
        "root-cwd",
        branch_off_source("root-cwd"),
    )
    .unwrap();
    assert_eq!(root_created.workspace_cwd, root_created.worktree_root);
}

#[test]
fn branch_off_short_base_resolves_local_branch_when_tag_shares_name() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_git_repo(&repo);
    git(&repo, &["checkout", "-b", "shared"]);
    fs::write(repo.join("branch.txt"), "branch").unwrap();
    git(&repo, &["add", "branch.txt"]);
    git(&repo, &["commit", "-m", "branch"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["checkout", "-b", "tag-source"]);
    fs::write(repo.join("tag.txt"), "tag").unwrap();
    git(&repo, &["add", "tag.txt"]);
    git(&repo, &["commit", "-m", "tag"]);
    git(&repo, &["tag", "shared"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "tag-source"]);

    let branch_tip = git_stdout(&repo, &["rev-parse", "refs/heads/shared"]);
    let tag_tip = git_stdout(&repo, &["rev-parse", "refs/tags/shared"]);
    assert_ne!(branch_tip, tag_tip);

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "shared-base",
        WorktreeSource::BranchOff {
            base_ref: "shared".into(),
            branch_name: "shared-base".into(),
            start_point: None,
        },
    )
    .unwrap();

    assert_eq!(created.base_ref.as_deref(), Some("refs/heads/shared"));
    assert_eq!(created.base_ref_name.as_deref(), Some("shared"));
    assert_eq!(
        git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
        branch_tip
    );
    assert!(created.worktree_root.join("branch.txt").exists());
    assert!(!created.worktree_root.join("tag.txt").exists());
    let metadata = read_worktree_metadata(&created.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("shared"));
    assert_eq!(metadata["baseRef"], json!("refs/heads/shared"));
}

#[test]
fn branch_off_remote_qualified_base_uses_same_named_local_branch_when_remote_ref_is_missing() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let origin = temp.path().join("origin.git");
    init_git_repo_with_origin(&repo, &origin);
    git(&repo, &["fetch", "origin"]);

    git(&repo, &["checkout", "-b", "origin/release"]);
    fs::write(repo.join("release.txt"), "release").unwrap();
    git(&repo, &["add", "release.txt"]);
    git(&repo, &["commit", "-m", "local origin-release"]);
    git(&repo, &["checkout", "main"]);
    let local_tip = git_stdout(&repo, &["rev-parse", "refs/heads/origin/release"]);

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "qualified-local-base",
        WorktreeSource::BranchOff {
            base_ref: "origin/release".into(),
            branch_name: "qualified-local-base".into(),
            start_point: None,
        },
    )
    .unwrap();

    assert_eq!(
        created.base_ref.as_deref(),
        Some("refs/heads/origin/release")
    );
    assert_eq!(created.base_ref_name.as_deref(), Some("origin/release"));
    assert_eq!(
        git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
        local_tip
    );
    assert!(created.worktree_root.join("release.txt").exists());
    let metadata = read_worktree_metadata(&created.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("origin/release"));
    assert_eq!(metadata["baseRef"], json!("refs/heads/origin/release"));
}

#[test]
fn branch_off_bare_base_uses_remote_and_explicit_local_ref_uses_local_tip() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let origin = temp.path().join("origin.git");
    init_git_repo_with_origin(&repo, &origin);
    fetch_origin_and_point_remote_head_at_main(&repo);

    fs::write(repo.join("unpushed.txt"), "unpushed").unwrap();
    git(&repo, &["add", "unpushed.txt"]);
    git(&repo, &["commit", "-m", "unpushed local commit"]);
    let local_tip = git_stdout(&repo, &["rev-parse", "refs/heads/main"]);
    let remote_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/origin/main"]);
    assert_ne!(local_tip, remote_tip);

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let remote_created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "remote-first-base",
        WorktreeSource::BranchOff {
            base_ref: "main".into(),
            branch_name: "remote-first-base".into(),
            start_point: None,
        },
    )
    .unwrap();
    assert_eq!(
        remote_created.base_ref.as_deref(),
        Some("refs/remotes/origin/main")
    );
    assert_eq!(remote_created.base_ref_name.as_deref(), Some("main"));
    assert_eq!(
        git_stdout(&remote_created.worktree_root, &["rev-parse", "HEAD"]),
        remote_tip
    );
    assert!(!remote_created.worktree_root.join("unpushed.txt").exists());
    let metadata = read_worktree_metadata(&remote_created.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("main"));
    assert_eq!(metadata["baseRef"], json!("refs/remotes/origin/main"));

    let local_created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "explicit-local-base",
        WorktreeSource::BranchOff {
            base_ref: "refs/heads/main".into(),
            branch_name: "explicit-local-base".into(),
            start_point: None,
        },
    )
    .unwrap();
    assert_eq!(local_created.base_ref.as_deref(), Some("refs/heads/main"));
    assert_eq!(
        git_stdout(&local_created.worktree_root, &["rev-parse", "HEAD"]),
        local_tip
    );
    assert!(local_created.worktree_root.join("unpushed.txt").exists());
}

#[test]
fn branch_off_missing_base_is_rejected_even_when_checkout_target_is_valid() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_git_repo(&repo);
    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let home = temp.path().join("home");
    let start_point = git_stdout(&repo, &["rev-parse", "refs/heads/main"]);

    let start_point_result = create_paseo_worktree(
        &client,
        &repo,
        &home,
        None,
        "valid-start-point",
        WorktreeSource::BranchOff {
            base_ref: "missing-base".into(),
            branch_name: "valid-start-point".into(),
            start_point: Some(start_point),
        },
    );
    assert_eq!(
        start_point_result.unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert!(
        !client
            .local_branch_exists(&repo, "valid-start-point")
            .unwrap()
    );

    git(&repo, &["branch", "existing-target"]);
    let existing_branch_result = create_paseo_worktree(
        &client,
        &repo,
        &home,
        None,
        "existing-target-slug",
        WorktreeSource::BranchOff {
            base_ref: "missing-base".into(),
            branch_name: "existing-target".into(),
            start_point: None,
        },
    );
    assert_eq!(
        existing_branch_result.unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert!(
        client
            .local_branch_exists(&repo, "existing-target")
            .unwrap()
    );
    assert!(
        !client
            .local_branch_exists(&repo, "existing-target-slug")
            .unwrap()
    );
}

#[test]
fn branch_off_revision_expressions_and_unsupported_refs_are_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let origin = temp.path().join("origin.git");
    init_git_repo_with_origin(&repo, &origin);
    fetch_origin_and_point_remote_head_at_main(&repo);

    git(&repo, &["checkout", "-b", "current"]);
    fs::write(repo.join("current.txt"), "current").unwrap();
    git(&repo, &["add", "current.txt"]);
    git(&repo, &["commit", "-m", "current commit"]);
    git(&repo, &["checkout", "main"]);
    let main_tip = git_stdout(&repo, &["rev-parse", "refs/heads/main"]);
    git(
        &repo,
        &["update-ref", "refs/pull/1/head", main_tip.as_str()],
    );

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    for (index, base_ref) in [
        "@",
        "current~1",
        "origin",
        "heads/main",
        "remotes/origin/main",
        "refs/pull/1/head",
    ]
    .iter()
    .enumerate()
    {
        let slug = format!("invalid-base-{index}");
        let result = create_paseo_worktree(
            &client,
            &repo,
            &temp.path().join("home"),
            None,
            &slug,
            WorktreeSource::BranchOff {
                base_ref: (*base_ref).into(),
                branch_name: slug.clone(),
                start_point: None,
            },
        );
        assert_eq!(
            result.unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput,
            "base ref {base_ref} must be rejected"
        );
        assert!(
            !client.local_branch_exists(&repo, &slug).unwrap(),
            "base ref {base_ref} created an unexpected branch"
        );
    }
}

#[test]
fn branch_off_tag_explicit_ref_and_hex_commit_bases_are_accepted() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let origin = temp.path().join("origin.git");
    init_git_repo_with_origin(&repo, &origin);
    fetch_origin_and_point_remote_head_at_main(&repo);
    let initial_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/origin/main"]);
    git(&repo, &["tag", "base-tag", initial_tip.as_str()]);

    fs::write(repo.join("unpushed.txt"), "unpushed").unwrap();
    git(&repo, &["add", "unpushed.txt"]);
    git(&repo, &["commit", "-m", "unpushed local commit"]);
    assert_ne!(
        git_stdout(&repo, &["rev-parse", "refs/heads/main"]),
        initial_tip
    );

    let cases = [
        (
            initial_tip.clone(),
            initial_tip.clone(),
            initial_tip.clone(),
        ),
        (
            "base-tag".to_owned(),
            "refs/tags/base-tag".to_owned(),
            "base-tag".to_owned(),
        ),
        (
            "refs/tags/base-tag".to_owned(),
            "refs/tags/base-tag".to_owned(),
            "base-tag".to_owned(),
        ),
        (
            "refs/remotes/origin/main".to_owned(),
            "refs/remotes/origin/main".to_owned(),
            "main".to_owned(),
        ),
    ];
    let client = GitClient {
        runner: SystemProcessRunner,
    };
    for (index, (base_ref, expected_ref, expected_name)) in cases.iter().enumerate() {
        let slug = format!("valid-base-{index}");
        let created = create_paseo_worktree(
            &client,
            &repo,
            &temp.path().join("home"),
            None,
            &slug,
            WorktreeSource::BranchOff {
                base_ref: base_ref.as_str().into(),
                branch_name: slug.clone(),
                start_point: None,
            },
        )
        .unwrap();

        assert_eq!(created.base_ref.as_deref(), Some(expected_ref.as_str()));
        assert_eq!(
            created.base_ref_name.as_deref(),
            Some(expected_name.as_str())
        );
        assert_eq!(
            git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
            initial_tip,
            "base ref {base_ref} must start from the initial commit"
        );
        assert!(!created.worktree_root.join("unpushed.txt").exists());
    }
}

#[test]
fn branch_off_inputs_ending_head_are_rejected_including_slash_named_remotes() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let origin = temp.path().join("origin.git");
    let team = temp.path().join("team.git");
    init_git_repo_with_origin(&repo, &origin);
    fetch_origin_and_point_remote_head_at_main(&repo);

    fs::create_dir_all(&team).unwrap();
    git(&team, &["init", "--bare", "-b", "main"]);
    let team_text = team.to_string_lossy().into_owned();
    git(
        &repo,
        &["remote", "add", "team/upstream", team_text.as_str()],
    );
    git(&repo, &["push", "team/upstream", "main"]);
    git(&repo, &["fetch", "team/upstream"]);
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/team/upstream/HEAD",
            "refs/remotes/team/upstream/main",
        ],
    );

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    for (index, base_ref) in [
        "origin/HEAD",
        "refs/remotes/origin/HEAD",
        "team/upstream/HEAD",
        "refs/remotes/team/upstream/HEAD",
    ]
    .iter()
    .enumerate()
    {
        let slug = format!("invalid-head-base-{index}");
        let result = create_paseo_worktree(
            &client,
            &repo,
            &temp.path().join("home"),
            None,
            &slug,
            WorktreeSource::BranchOff {
                base_ref: (*base_ref).into(),
                branch_name: slug.clone(),
                start_point: None,
            },
        );
        assert_eq!(
            result.unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput,
            "base ref {base_ref} must be rejected"
        );
        assert!(
            !client.local_branch_exists(&repo, &slug).unwrap(),
            "base ref {base_ref} created an unexpected branch"
        );
    }
}

#[test]
fn branch_off_literal_namespace_branch_and_tag_names_are_accepted() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_git_repo(&repo);

    git(&repo, &["checkout", "-b", "heads/release"]);
    fs::write(repo.join("heads.txt"), "heads branch").unwrap();
    git(&repo, &["add", "heads.txt"]);
    git(&repo, &["commit", "-m", "heads branch"]);
    git(&repo, &["checkout", "main"]);
    let heads_tip = git_stdout(&repo, &["rev-parse", "refs/heads/heads/release"]);

    git(&repo, &["checkout", "-b", "tag-source"]);
    fs::write(repo.join("remotes-tag.txt"), "remotes tag").unwrap();
    git(&repo, &["add", "remotes-tag.txt"]);
    git(&repo, &["commit", "-m", "remotes tag"]);
    git(&repo, &["tag", "remotes/release"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "tag-source"]);
    let tag_tip = git_stdout(&repo, &["rev-parse", "refs/tags/remotes/release"]);
    assert_ne!(heads_tip, tag_tip);

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let branch_created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "literal-heads-base",
        WorktreeSource::BranchOff {
            base_ref: "heads/release".into(),
            branch_name: "literal-heads-base".into(),
            start_point: None,
        },
    )
    .unwrap();
    assert_eq!(
        branch_created.base_ref.as_deref(),
        Some("refs/heads/heads/release")
    );
    assert_eq!(
        branch_created.base_ref_name.as_deref(),
        Some("heads/release")
    );
    assert_eq!(
        git_stdout(&branch_created.worktree_root, &["rev-parse", "HEAD"]),
        heads_tip
    );
    assert!(branch_created.worktree_root.join("heads.txt").exists());

    let tag_created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "literal-remotes-base",
        WorktreeSource::BranchOff {
            base_ref: "remotes/release".into(),
            branch_name: "literal-remotes-base".into(),
            start_point: None,
        },
    )
    .unwrap();
    assert_eq!(
        tag_created.base_ref.as_deref(),
        Some("refs/tags/remotes/release")
    );
    assert_eq!(
        tag_created.base_ref_name.as_deref(),
        Some("remotes/release")
    );
    assert_eq!(
        git_stdout(&tag_created.worktree_root, &["rev-parse", "HEAD"]),
        tag_tip
    );
    assert!(tag_created.worktree_root.join("remotes-tag.txt").exists());
}

#[test]
fn branch_off_namespace_shorthand_prefers_configured_remote_over_same_named_local_branch() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let heads = temp.path().join("heads.git");
    init_git_repo(&repo);
    fs::create_dir_all(&heads).unwrap();
    git(&heads, &["init", "--bare", "-b", "main"]);
    let heads_text = heads.to_string_lossy().into_owned();
    git(&repo, &["remote", "add", "heads", heads_text.as_str()]);

    git(&repo, &["checkout", "-b", "heads/release"]);
    fs::write(repo.join("remote-release.txt"), "remote release").unwrap();
    git(&repo, &["add", "remote-release.txt"]);
    git(&repo, &["commit", "-m", "remote release commit"]);
    git(&repo, &["push", "heads", "heads/release:release"]);
    fs::write(repo.join("local-release.txt"), "local release").unwrap();
    git(&repo, &["add", "local-release.txt"]);
    git(&repo, &["commit", "-m", "local release commit"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["fetch", "heads"]);
    let remote_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/heads/release"]);
    let local_tip = git_stdout(&repo, &["rev-parse", "refs/heads/heads/release"]);
    assert_ne!(remote_tip, local_tip);

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "remote-heads-namespace",
        WorktreeSource::BranchOff {
            base_ref: "heads/release".into(),
            branch_name: "remote-heads-namespace".into(),
            start_point: None,
        },
    )
    .unwrap();

    assert_eq!(
        created.base_ref.as_deref(),
        Some("refs/remotes/heads/release")
    );
    assert_eq!(created.base_ref_name.as_deref(), Some("release"));
    assert_eq!(
        git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
        remote_tip
    );
    assert!(created.worktree_root.join("remote-release.txt").exists());
    assert!(!created.worktree_root.join("local-release.txt").exists());
    let metadata = read_worktree_metadata(&created.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("release"));
    assert_eq!(metadata["baseRef"], json!("refs/remotes/heads/release"));
}

#[test]
fn branch_off_bare_base_prefers_same_name_upstream_over_origin() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let upstream = temp.path().join("upstream.git");
    let origin = temp.path().join("origin.git");
    fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "--bare", "-b", "main"]);
    fs::create_dir_all(&origin).unwrap();
    git(&origin, &["init", "--bare", "-b", "main"]);
    init_git_repo(&repo);
    let upstream_text = upstream.to_string_lossy().into_owned();
    let origin_text = origin.to_string_lossy().into_owned();
    git(
        &repo,
        &["remote", "add", "upstream", upstream_text.as_str()],
    );
    git(&repo, &["push", "upstream", "main"]);
    git(&repo, &["remote", "add", "origin", origin_text.as_str()]);
    git(&repo, &["push", "origin", "main"]);

    fs::write(repo.join("upstream.txt"), "upstream").unwrap();
    git(&repo, &["add", "upstream.txt"]);
    git(&repo, &["commit", "-m", "upstream commit"]);
    git(&repo, &["push", "upstream", "main"]);
    git(&repo, &["fetch", "upstream"]);
    git(&repo, &["fetch", "origin"]);
    let upstream_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/upstream/main"]);
    let origin_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/origin/main"]);
    assert_ne!(upstream_tip, origin_tip);

    git(&repo, &["reset", "--hard", "refs/remotes/origin/main"]);
    git(
        &repo,
        &["branch", "--set-upstream-to=upstream/main", "main"],
    );
    fs::write(repo.join("local-only.txt"), "local only").unwrap();
    git(&repo, &["add", "local-only.txt"]);
    git(&repo, &["commit", "-m", "unpushed local commit"]);

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "same-name-upstream",
        WorktreeSource::BranchOff {
            base_ref: "main".into(),
            branch_name: "same-name-upstream".into(),
            start_point: None,
        },
    )
    .unwrap();

    assert_eq!(
        created.base_ref.as_deref(),
        Some("refs/remotes/upstream/main")
    );
    assert_eq!(created.base_ref_name.as_deref(), Some("main"));
    assert_eq!(
        git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
        upstream_tip
    );
    assert!(created.worktree_root.join("upstream.txt").exists());
    assert!(!created.worktree_root.join("local-only.txt").exists());
}

#[test]
fn branch_off_bare_base_ignores_upstream_ref_when_fetch_mapping_source_has_another_name() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let upstream = temp.path().join("upstream.git");
    let origin = temp.path().join("origin.git");
    init_git_repo_with_origin(&repo, &origin);
    git(&repo, &["fetch", "origin"]);
    fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "--bare", "-b", "develop"]);
    let upstream_text = upstream.to_string_lossy().into_owned();
    git(
        &repo,
        &["remote", "add", "upstream", upstream_text.as_str()],
    );
    git(&repo, &["config", "--unset-all", "remote.upstream.fetch"]);
    git(
        &repo,
        &[
            "config",
            "--add",
            "remote.upstream.fetch",
            "+refs/heads/develop:refs/remotes/upstream/main",
        ],
    );

    git(&repo, &["checkout", "-b", "upstream-develop"]);
    fs::write(repo.join("upstream.txt"), "upstream develop").unwrap();
    git(&repo, &["add", "upstream.txt"]);
    git(&repo, &["commit", "-m", "upstream develop commit"]);
    git(&repo, &["push", "upstream", "upstream-develop:develop"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "upstream-develop"]);
    git(&repo, &["fetch", "upstream"]);
    git(&repo, &["config", "branch.main.remote", "upstream"]);
    git(
        &repo,
        &["config", "branch.main.merge", "refs/heads/develop"],
    );

    assert_eq!(
        git_stdout(
            &repo,
            &["for-each-ref", "--format=%(upstream)", "refs/heads/main"],
        ),
        "refs/remotes/upstream/main"
    );
    assert_eq!(
        git_stdout(
            &repo,
            &[
                "for-each-ref",
                "--format=%(upstream:remoteref)",
                "refs/heads/main",
            ],
        ),
        "refs/heads/develop"
    );
    let upstream_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/upstream/main"]);
    let origin_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/origin/main"]);
    assert_ne!(upstream_tip, origin_tip);

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "mapped-upstream-base",
        WorktreeSource::BranchOff {
            base_ref: "main".into(),
            branch_name: "mapped-upstream-base".into(),
            start_point: None,
        },
    )
    .unwrap();

    assert_eq!(
        created.base_ref.as_deref(),
        Some("refs/remotes/origin/main")
    );
    assert_eq!(created.base_ref_name.as_deref(), Some("main"));
    assert_eq!(
        git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
        origin_tip
    );
    assert!(!created.worktree_root.join("upstream.txt").exists());
    let metadata = read_worktree_metadata(&created.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("main"));
    assert_eq!(metadata["baseRef"], json!("refs/remotes/origin/main"));
}

#[test]
fn checkout_branch_comparison_uses_upstream_head_trunk_before_origin_and_local_main() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let origin = temp.path().join("origin.git");
    let upstream = temp.path().join("upstream.git");
    init_git_repo_with_origin(&repo, &origin);
    git(&repo, &["fetch", "origin"]);
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/missing",
        ],
    );
    fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "--bare", "-b", "trunk"]);
    let upstream_text = upstream.to_string_lossy().into_owned();
    git(
        &repo,
        &["remote", "add", "upstream", upstream_text.as_str()],
    );

    git(&repo, &["checkout", "-b", "trunk-source"]);
    fs::write(repo.join("upstream-trunk.txt"), "upstream trunk").unwrap();
    git(&repo, &["add", "upstream-trunk.txt"]);
    git(&repo, &["commit", "-m", "upstream trunk commit"]);
    git(&repo, &["push", "upstream", "trunk-source:trunk"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "trunk-source"]);
    git(&repo, &["fetch", "upstream"]);
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/upstream/HEAD",
            "refs/remotes/upstream/trunk",
        ],
    );
    let upstream_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/upstream/trunk"]);
    let origin_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/origin/main"]);
    assert_ne!(upstream_tip, origin_tip);

    git(
        &repo,
        &[
            "checkout",
            "-b",
            "feature/upstream-head",
            "refs/remotes/upstream/trunk",
        ],
    );
    fs::write(repo.join("upstream-feature.txt"), "feature").unwrap();
    git(&repo, &["add", "upstream-feature.txt"]);
    git(&repo, &["commit", "-m", "feature on upstream trunk"]);
    git(&repo, &["checkout", "main"]);
    let feature_tip = git_stdout(&repo, &["rev-parse", "refs/heads/feature/upstream-head"]);

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "upstream-head-feature",
        WorktreeSource::CheckoutBranch {
            branch_name: "feature/upstream-head".into(),
        },
    )
    .unwrap();

    assert_eq!(
        created.base_ref.as_deref(),
        Some("refs/remotes/upstream/trunk")
    );
    assert_eq!(created.base_ref_name.as_deref(), Some("trunk"));
    assert_eq!(
        git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
        feature_tip
    );
    assert_eq!(
        git_stdout(
            &created.worktree_root,
            &["rev-list", "--count", "refs/remotes/upstream/trunk..HEAD",],
        ),
        "1"
    );
    let metadata = read_worktree_metadata(&created.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("trunk"));
    assert_eq!(metadata["baseRef"], json!("refs/remotes/upstream/trunk"));
}

#[test]
fn checkout_branch_comparison_prefers_valid_origin_head_over_upstream_head() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let origin = temp.path().join("origin.git");
    let upstream = temp.path().join("upstream.git");
    init_git_repo_with_origin(&repo, &origin);
    fetch_origin_and_point_remote_head_at_main(&repo);
    fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "--bare", "-b", "main"]);
    let upstream_text = upstream.to_string_lossy().into_owned();
    git(
        &repo,
        &["remote", "add", "upstream", upstream_text.as_str()],
    );

    git(&repo, &["checkout", "-b", "upstream-main"]);
    fs::write(repo.join("upstream-main.txt"), "upstream").unwrap();
    git(&repo, &["add", "upstream-main.txt"]);
    git(&repo, &["commit", "-m", "upstream main commit"]);
    git(&repo, &["push", "upstream", "upstream-main:main"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "upstream-main"]);
    git(&repo, &["fetch", "upstream"]);
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/upstream/HEAD",
            "refs/remotes/upstream/main",
        ],
    );
    let upstream_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/upstream/main"]);
    let origin_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/origin/main"]);
    assert_ne!(upstream_tip, origin_tip);

    git(&repo, &["checkout", "-b", "feature/origin-head"]);
    fs::write(repo.join("origin-head-feature.txt"), "feature").unwrap();
    git(&repo, &["add", "origin-head-feature.txt"]);
    git(&repo, &["commit", "-m", "feature commit"]);
    git(&repo, &["checkout", "main"]);
    let feature_tip = git_stdout(&repo, &["rev-parse", "refs/heads/feature/origin-head"]);

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "origin-head-wins",
        WorktreeSource::CheckoutBranch {
            branch_name: "feature/origin-head".into(),
        },
    )
    .unwrap();

    assert_eq!(
        created.base_ref.as_deref(),
        Some("refs/remotes/origin/main")
    );
    assert_eq!(created.base_ref_name.as_deref(), Some("main"));
    assert_eq!(
        git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
        feature_tip
    );
    let metadata = read_worktree_metadata(&created.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("main"));
    assert_eq!(metadata["baseRef"], json!("refs/remotes/origin/main"));
}

#[test]
fn checkout_branch_comparison_keeps_valid_origin_head_ahead_of_tracked_remote_heads() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let origin = temp.path().join("origin.git");
    let alpha = temp.path().join("alpha.git");
    init_git_repo_with_origin(&repo, &origin);
    fetch_origin_and_point_remote_head_at_main(&repo);
    fs::create_dir_all(&alpha).unwrap();
    git(&alpha, &["init", "--bare", "-b", "main"]);
    let alpha_text = alpha.to_string_lossy().into_owned();
    git(&repo, &["remote", "add", "alpha", alpha_text.as_str()]);

    git(&repo, &["checkout", "-b", "alpha-main"]);
    fs::write(repo.join("alpha-main.txt"), "alpha main").unwrap();
    git(&repo, &["add", "alpha-main.txt"]);
    git(&repo, &["commit", "-m", "alpha main commit"]);
    git(&repo, &["push", "alpha", "alpha-main:main"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "alpha-main"]);

    git(&repo, &["checkout", "-b", "stable"]);
    fs::write(repo.join("alpha-stable.txt"), "alpha stable").unwrap();
    git(&repo, &["add", "alpha-stable.txt"]);
    git(&repo, &["commit", "-m", "alpha stable commit"]);
    git(&repo, &["push", "alpha", "stable:stable"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "stable"]);
    git(&repo, &["fetch", "alpha"]);
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/alpha/HEAD",
            "refs/remotes/alpha/stable",
        ],
    );
    git(&repo, &["branch", "--set-upstream-to=alpha/main", "main"]);
    let origin_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/origin/main"]);
    let alpha_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/alpha/stable"]);
    assert_ne!(origin_tip, alpha_tip);

    git(&repo, &["checkout", "-b", "feature/origin-head-precedence"]);
    fs::write(repo.join("origin-precedence-feature.txt"), "feature").unwrap();
    git(&repo, &["add", "origin-precedence-feature.txt"]);
    git(&repo, &["commit", "-m", "origin precedence feature"]);
    git(&repo, &["checkout", "main"]);
    let feature_tip = git_stdout(
        &repo,
        &["rev-parse", "refs/heads/feature/origin-head-precedence"],
    );

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "tracked-origin-head",
        WorktreeSource::CheckoutBranch {
            branch_name: "feature/origin-head-precedence".into(),
        },
    )
    .unwrap();

    assert_eq!(
        created.base_ref.as_deref(),
        Some("refs/remotes/origin/main")
    );
    assert_eq!(created.base_ref_name.as_deref(), Some("main"));
    assert_eq!(
        git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
        feature_tip
    );
    let metadata = read_worktree_metadata(&created.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("main"));
    assert_eq!(metadata["baseRef"], json!("refs/remotes/origin/main"));
}

#[test]
fn checkout_branch_comparison_prefers_cached_origin_head_after_origin_config_is_removed() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let origin = temp.path().join("origin.git");
    let upstream = temp.path().join("upstream.git");
    init_git_repo_with_origin(&repo, &origin);
    fetch_origin_and_point_remote_head_at_main(&repo);

    fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "--bare", "-b", "main"]);
    let upstream_text = upstream.to_string_lossy().into_owned();
    git(
        &repo,
        &["remote", "add", "upstream", upstream_text.as_str()],
    );
    git(&repo, &["checkout", "-b", "upstream-main"]);
    fs::write(repo.join("upstream-main.txt"), "upstream").unwrap();
    git(&repo, &["add", "upstream-main.txt"]);
    git(&repo, &["commit", "-m", "upstream main commit"]);
    git(&repo, &["push", "upstream", "upstream-main:main"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "upstream-main"]);
    git(&repo, &["fetch", "upstream"]);
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/upstream/HEAD",
            "refs/remotes/upstream/main",
        ],
    );
    let origin_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/origin/main"]);
    let upstream_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/upstream/main"]);
    assert_ne!(origin_tip, upstream_tip);

    git(&repo, &["config", "--remove-section", "remote.origin"]);
    assert_eq!(git_stdout(&repo, &["remote"]), "upstream");

    git(&repo, &["checkout", "-b", "feature/cached-origin-head"]);
    fs::write(repo.join("cached-origin-feature.txt"), "feature").unwrap();
    git(&repo, &["add", "cached-origin-feature.txt"]);
    git(&repo, &["commit", "-m", "cached origin feature"]);
    git(&repo, &["checkout", "main"]);
    let feature_tip = git_stdout(
        &repo,
        &["rev-parse", "refs/heads/feature/cached-origin-head"],
    );

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "cached-origin-head",
        WorktreeSource::CheckoutBranch {
            branch_name: "feature/cached-origin-head".into(),
        },
    )
    .unwrap();

    assert_eq!(
        created.base_ref.as_deref(),
        Some("refs/remotes/origin/main")
    );
    assert_eq!(created.base_ref_name.as_deref(), Some("main"));
    assert_eq!(
        git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
        feature_tip
    );
    let metadata = read_worktree_metadata(&created.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("main"));
    assert_eq!(metadata["baseRef"], json!("refs/remotes/origin/main"));
}

#[test]
fn checkout_branch_comparison_uses_tracked_remote_head_when_branch_name_differs() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let alpha = temp.path().join("alpha.git");
    let upstream = temp.path().join("upstream.git");
    init_git_repo(&repo);
    fs::create_dir_all(&alpha).unwrap();
    git(&alpha, &["init", "--bare", "-b", "main"]);
    fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "--bare", "-b", "main"]);
    let alpha_text = alpha.to_string_lossy().into_owned();
    let upstream_text = upstream.to_string_lossy().into_owned();
    git(&repo, &["remote", "add", "alpha", alpha_text.as_str()]);
    git(
        &repo,
        &["remote", "add", "upstream", upstream_text.as_str()],
    );

    git(&repo, &["push", "alpha", "main"]);
    git(&repo, &["checkout", "-b", "stable"]);
    fs::write(repo.join("alpha-stable.txt"), "alpha stable").unwrap();
    git(&repo, &["add", "alpha-stable.txt"]);
    git(&repo, &["commit", "-m", "alpha stable commit"]);
    git(&repo, &["push", "alpha", "stable:stable"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "stable"]);

    git(&repo, &["checkout", "-b", "upstream-main"]);
    fs::write(repo.join("upstream-main.txt"), "upstream main").unwrap();
    git(&repo, &["add", "upstream-main.txt"]);
    git(&repo, &["commit", "-m", "upstream main commit"]);
    git(&repo, &["push", "upstream", "upstream-main:main"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "upstream-main"]);
    git(&repo, &["fetch", "alpha"]);
    git(&repo, &["fetch", "upstream"]);
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/alpha/HEAD",
            "refs/remotes/alpha/stable",
        ],
    );
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/upstream/HEAD",
            "refs/remotes/upstream/main",
        ],
    );
    git(&repo, &["branch", "--set-upstream-to=alpha/main", "main"]);
    let alpha_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/alpha/stable"]);
    let upstream_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/upstream/main"]);
    assert_ne!(alpha_tip, upstream_tip);

    git(&repo, &["checkout", "-b", "feature/tracked-alpha-head"]);
    fs::write(repo.join("tracked-alpha-feature.txt"), "feature").unwrap();
    git(&repo, &["add", "tracked-alpha-feature.txt"]);
    git(&repo, &["commit", "-m", "tracked alpha feature"]);
    git(&repo, &["checkout", "main"]);
    let feature_tip = git_stdout(
        &repo,
        &["rev-parse", "refs/heads/feature/tracked-alpha-head"],
    );

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "tracked-alpha-head",
        WorktreeSource::CheckoutBranch {
            branch_name: "feature/tracked-alpha-head".into(),
        },
    )
    .unwrap();

    assert_eq!(
        created.base_ref.as_deref(),
        Some("refs/remotes/alpha/stable")
    );
    assert_eq!(created.base_ref_name.as_deref(), Some("stable"));
    assert_eq!(
        git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
        feature_tip
    );
    let metadata = read_worktree_metadata(&created.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("stable"));
    assert_eq!(metadata["baseRef"], json!("refs/remotes/alpha/stable"));
}

#[test]
fn checkout_branch_comparison_ignores_tracked_remote_head_when_upstream_branch_name_differs() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let alpha = temp.path().join("alpha.git");
    let upstream = temp.path().join("upstream.git");
    init_git_repo(&repo);
    fs::create_dir_all(&alpha).unwrap();
    git(&alpha, &["init", "--bare", "-b", "main"]);
    fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "--bare", "-b", "main"]);
    let alpha_text = alpha.to_string_lossy().into_owned();
    let upstream_text = upstream.to_string_lossy().into_owned();
    git(&repo, &["remote", "add", "alpha", alpha_text.as_str()]);
    git(
        &repo,
        &["remote", "add", "upstream", upstream_text.as_str()],
    );

    git(&repo, &["checkout", "-b", "stable"]);
    fs::write(repo.join("alpha-stable.txt"), "alpha stable").unwrap();
    git(&repo, &["add", "alpha-stable.txt"]);
    git(&repo, &["commit", "-m", "alpha stable commit"]);
    git(&repo, &["push", "alpha", "stable:stable"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "stable"]);

    git(&repo, &["checkout", "-b", "upstream-main"]);
    fs::write(repo.join("upstream-main.txt"), "upstream main").unwrap();
    git(&repo, &["add", "upstream-main.txt"]);
    git(&repo, &["commit", "-m", "upstream main commit"]);
    git(&repo, &["push", "upstream", "upstream-main:main"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "upstream-main"]);
    git(&repo, &["fetch", "alpha"]);
    git(&repo, &["fetch", "upstream"]);
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/alpha/HEAD",
            "refs/remotes/alpha/stable",
        ],
    );
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/upstream/HEAD",
            "refs/remotes/upstream/main",
        ],
    );
    git(&repo, &["branch", "--set-upstream-to=alpha/stable", "main"]);
    let alpha_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/alpha/stable"]);
    let upstream_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/upstream/main"]);
    assert_ne!(alpha_tip, upstream_tip);

    git(
        &repo,
        &["checkout", "-b", "feature/mismatched-tracked-head"],
    );
    fs::write(repo.join("mismatched-tracked-feature.txt"), "feature").unwrap();
    git(&repo, &["add", "mismatched-tracked-feature.txt"]);
    git(&repo, &["commit", "-m", "mismatched tracked feature"]);
    git(&repo, &["checkout", "main"]);
    let feature_tip = git_stdout(
        &repo,
        &["rev-parse", "refs/heads/feature/mismatched-tracked-head"],
    );

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "mismatched-tracked-head",
        WorktreeSource::CheckoutBranch {
            branch_name: "feature/mismatched-tracked-head".into(),
        },
    )
    .unwrap();

    assert_eq!(
        created.base_ref.as_deref(),
        Some("refs/remotes/upstream/main")
    );
    assert_eq!(created.base_ref_name.as_deref(), Some("main"));
    assert_eq!(
        git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
        feature_tip
    );
    let metadata = read_worktree_metadata(&created.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("main"));
    assert_eq!(metadata["baseRef"], json!("refs/remotes/upstream/main"));
}

#[test]
fn checkout_branch_comparison_counts_only_valid_remote_heads_for_tracked_preference() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let alpha = temp.path().join("alpha.git");
    let zulu = temp.path().join("zulu.git");
    let upstream = temp.path().join("upstream.git");
    init_git_repo(&repo);
    fs::create_dir_all(&alpha).unwrap();
    git(&alpha, &["init", "--bare", "-b", "main"]);
    fs::create_dir_all(&zulu).unwrap();
    git(&zulu, &["init", "--bare", "-b", "main"]);
    fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "--bare", "-b", "main"]);
    let alpha_text = alpha.to_string_lossy().into_owned();
    let zulu_text = zulu.to_string_lossy().into_owned();
    let upstream_text = upstream.to_string_lossy().into_owned();
    git(&repo, &["remote", "add", "alpha", alpha_text.as_str()]);
    git(&repo, &["remote", "add", "zulu", zulu_text.as_str()]);
    git(
        &repo,
        &["remote", "add", "upstream", upstream_text.as_str()],
    );

    git(&repo, &["checkout", "-b", "alpha-main"]);
    fs::write(repo.join("alpha-main.txt"), "alpha main").unwrap();
    git(&repo, &["add", "alpha-main.txt"]);
    git(&repo, &["commit", "-m", "alpha main commit"]);
    git(&repo, &["push", "alpha", "alpha-main:main"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "alpha-main"]);

    git(&repo, &["checkout", "-b", "upstream-main"]);
    fs::write(repo.join("upstream-main.txt"), "upstream main").unwrap();
    git(&repo, &["add", "upstream-main.txt"]);
    git(&repo, &["commit", "-m", "upstream main commit"]);
    git(&repo, &["push", "upstream", "upstream-main:main"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "upstream-main"]);

    git(&repo, &["checkout", "-b", "develop"]);
    fs::write(repo.join("zulu-develop.txt"), "zulu develop").unwrap();
    git(&repo, &["add", "zulu-develop.txt"]);
    git(&repo, &["commit", "-m", "zulu develop commit"]);
    git(&repo, &["push", "zulu", "develop:develop"]);
    git(&repo, &["fetch", "alpha"]);
    git(&repo, &["fetch", "zulu"]);
    git(&repo, &["fetch", "upstream"]);
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/alpha/HEAD",
            "refs/remotes/alpha/main",
        ],
    );
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/upstream/HEAD",
            "refs/remotes/upstream/main",
        ],
    );
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/zulu/HEAD",
            "refs/remotes/zulu/missing",
        ],
    );
    git(
        &repo,
        &["branch", "--set-upstream-to=zulu/develop", "develop"],
    );
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "--set-upstream-to=alpha/main", "main"]);
    let alpha_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/alpha/main"]);
    let upstream_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/upstream/main"]);
    assert_ne!(alpha_tip, upstream_tip);

    git(&repo, &["checkout", "-b", "feature/valid-tracked-head"]);
    fs::write(repo.join("valid-tracked-feature.txt"), "feature").unwrap();
    git(&repo, &["add", "valid-tracked-feature.txt"]);
    git(&repo, &["commit", "-m", "valid tracked feature"]);
    git(&repo, &["checkout", "main"]);
    let feature_tip = git_stdout(
        &repo,
        &["rev-parse", "refs/heads/feature/valid-tracked-head"],
    );

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "valid-tracked-head",
        WorktreeSource::CheckoutBranch {
            branch_name: "feature/valid-tracked-head".into(),
        },
    )
    .unwrap();

    assert_eq!(created.base_ref.as_deref(), Some("refs/remotes/alpha/main"));
    assert_eq!(created.base_ref_name.as_deref(), Some("main"));
    assert_eq!(
        git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
        feature_tip
    );
    let metadata = read_worktree_metadata(&created.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("main"));
    assert_eq!(metadata["baseRef"], json!("refs/remotes/alpha/main"));
}

#[test]
fn checkout_branch_comparison_orders_cached_and_configured_remote_heads_by_name() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let alpha = temp.path().join("alpha.git");
    let zulu = temp.path().join("zulu.git");
    init_git_repo(&repo);
    fs::create_dir_all(&alpha).unwrap();
    git(&alpha, &["init", "--bare", "-b", "main"]);
    fs::create_dir_all(&zulu).unwrap();
    git(&zulu, &["init", "--bare", "-b", "main"]);
    let alpha_text = alpha.to_string_lossy().into_owned();
    let zulu_text = zulu.to_string_lossy().into_owned();
    git(&repo, &["remote", "add", "zulu", zulu_text.as_str()]);
    git(&repo, &["remote", "add", "alpha", alpha_text.as_str()]);

    git(&repo, &["checkout", "-b", "alpha-main"]);
    fs::write(repo.join("alpha-main.txt"), "alpha main").unwrap();
    git(&repo, &["add", "alpha-main.txt"]);
    git(&repo, &["commit", "-m", "alpha main commit"]);
    git(&repo, &["push", "alpha", "alpha-main:main"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "alpha-main"]);

    git(&repo, &["checkout", "-b", "zulu-main"]);
    fs::write(repo.join("zulu-main.txt"), "zulu main").unwrap();
    git(&repo, &["add", "zulu-main.txt"]);
    git(&repo, &["commit", "-m", "zulu main commit"]);
    git(&repo, &["push", "zulu", "zulu-main:main"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "zulu-main"]);
    git(&repo, &["fetch", "alpha"]);
    git(&repo, &["fetch", "zulu"]);
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/alpha/HEAD",
            "refs/remotes/alpha/main",
        ],
    );
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/zulu/HEAD",
            "refs/remotes/zulu/main",
        ],
    );
    let alpha_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/alpha/main"]);
    let zulu_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/zulu/main"]);
    assert_ne!(alpha_tip, zulu_tip);

    git(&repo, &["checkout", "-b", "feature/fallback-before"]);
    fs::write(repo.join("fallback-feature.txt"), "feature").unwrap();
    git(&repo, &["add", "fallback-feature.txt"]);
    git(&repo, &["commit", "-m", "fallback feature"]);
    git(&repo, &["branch", "feature/fallback-after"]);
    git(&repo, &["checkout", "main"]);
    let feature_tip = git_stdout(&repo, &["rev-parse", "refs/heads/feature/fallback-before"]);

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let before = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "fallback-before",
        WorktreeSource::CheckoutBranch {
            branch_name: "feature/fallback-before".into(),
        },
    )
    .unwrap();

    git(&repo, &["config", "--remove-section", "remote.alpha"]);
    assert_eq!(git_stdout(&repo, &["remote"]), "zulu");

    let after = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "fallback-after",
        WorktreeSource::CheckoutBranch {
            branch_name: "feature/fallback-after".into(),
        },
    )
    .unwrap();

    assert_eq!(before.base_ref.as_deref(), Some("refs/remotes/alpha/main"));
    assert_eq!(after.base_ref.as_deref(), before.base_ref.as_deref());
    assert_eq!(after.base_ref_name.as_deref(), Some("main"));
    assert_eq!(
        git_stdout(&after.worktree_root, &["rev-parse", "HEAD"]),
        feature_tip
    );
    let metadata = read_worktree_metadata(&after.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("main"));
    assert_eq!(metadata["baseRef"], json!("refs/remotes/alpha/main"));
}

#[test]
fn checkout_branch_comparison_breaks_remote_head_collation_ties_by_git_refname() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let alpha = temp.path().join("alpha.git");
    let alpha_zwsp = temp.path().join("alpha-zwsp.git");
    init_git_repo(&repo);
    fs::create_dir_all(&alpha).unwrap();
    git(&alpha, &["init", "--bare", "-b", "main"]);
    fs::create_dir_all(&alpha_zwsp).unwrap();
    git(&alpha_zwsp, &["init", "--bare", "-b", "main"]);
    let alpha_zwsp_remote = "alpha\u{200b}";
    let alpha_text = alpha.to_string_lossy().into_owned();
    let alpha_zwsp_text = alpha_zwsp.to_string_lossy().into_owned();
    git(&repo, &["remote", "add", "alpha", alpha_text.as_str()]);
    git(
        &repo,
        &["remote", "add", alpha_zwsp_remote, alpha_zwsp_text.as_str()],
    );

    git(&repo, &["checkout", "-b", "alpha-main"]);
    fs::write(repo.join("alpha-main.txt"), "alpha main").unwrap();
    git(&repo, &["add", "alpha-main.txt"]);
    git(&repo, &["commit", "-m", "alpha main commit"]);
    git(&repo, &["push", "alpha", "alpha-main:main"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "alpha-main"]);

    git(&repo, &["checkout", "-b", "alpha-zwsp-main"]);
    fs::write(repo.join("alpha-zwsp-main.txt"), "alpha zwsp main").unwrap();
    git(&repo, &["add", "alpha-zwsp-main.txt"]);
    git(&repo, &["commit", "-m", "alpha zwsp main commit"]);
    git(&repo, &["push", alpha_zwsp_remote, "alpha-zwsp-main:main"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "alpha-zwsp-main"]);
    git(&repo, &["fetch", "alpha"]);
    git(&repo, &["fetch", alpha_zwsp_remote]);
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/alpha/HEAD",
            "refs/remotes/alpha/main",
        ],
    );
    let alpha_zwsp_head_reference = format!("refs/remotes/{alpha_zwsp_remote}/HEAD");
    let alpha_zwsp_main_reference = format!("refs/remotes/{alpha_zwsp_remote}/main");
    git(
        &repo,
        &[
            "symbolic-ref",
            alpha_zwsp_head_reference.as_str(),
            alpha_zwsp_main_reference.as_str(),
        ],
    );
    let alpha_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/alpha/main"]);
    let alpha_zwsp_tip = git_stdout(&repo, &["rev-parse", alpha_zwsp_main_reference.as_str()]);
    assert_ne!(alpha_tip, alpha_zwsp_tip);

    git(&repo, &["checkout", "-b", "feature/collation-tie-before"]);
    fs::write(repo.join("collation-tie-feature.txt"), "feature").unwrap();
    git(&repo, &["add", "collation-tie-feature.txt"]);
    git(&repo, &["commit", "-m", "collation tie feature"]);
    git(&repo, &["branch", "feature/collation-tie-after"]);
    git(&repo, &["checkout", "main"]);
    let feature_tip = git_stdout(
        &repo,
        &["rev-parse", "refs/heads/feature/collation-tie-before"],
    );

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let before = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "collation-tie-before",
        WorktreeSource::CheckoutBranch {
            branch_name: "feature/collation-tie-before".into(),
        },
    )
    .unwrap();

    git(&repo, &["config", "--remove-section", "remote.alpha"]);
    assert_eq!(git_stdout(&repo, &["remote"]), alpha_zwsp_remote);
    assert_eq!(
        git_stdout(&repo, &["symbolic-ref", "refs/remotes/alpha/HEAD"]),
        "refs/remotes/alpha/main"
    );
    assert_eq!(
        git_stdout(&repo, &["symbolic-ref", alpha_zwsp_head_reference.as_str()],),
        alpha_zwsp_main_reference
    );
    assert_eq!(
        git_stdout(&repo, &["rev-parse", "refs/remotes/alpha/main"]),
        alpha_tip
    );
    assert_eq!(
        git_stdout(&repo, &["rev-parse", alpha_zwsp_main_reference.as_str()]),
        alpha_zwsp_tip
    );

    let after = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "collation-tie-after",
        WorktreeSource::CheckoutBranch {
            branch_name: "feature/collation-tie-after".into(),
        },
    )
    .unwrap();

    assert_eq!(before.base_ref.as_deref(), Some("refs/remotes/alpha/main"));
    assert_eq!(after.base_ref.as_deref(), before.base_ref.as_deref());
    assert_eq!(after.base_ref_name.as_deref(), Some("main"));
    assert_eq!(
        git_stdout(&after.worktree_root, &["rev-parse", "HEAD"]),
        feature_tip
    );
    let metadata = read_worktree_metadata(&after.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("main"));
    assert_eq!(metadata["baseRef"], json!("refs/remotes/alpha/main"));
}

#[test]
fn checkout_branch_comparison_uses_exact_upstream_remote_name_for_nested_remotes() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let alpha = temp.path().join("alpha.git");
    let alpha_team = temp.path().join("alpha-team.git");
    init_git_repo(&repo);
    fs::create_dir_all(&alpha).unwrap();
    git(&alpha, &["init", "--bare", "-b", "main"]);
    fs::create_dir_all(&alpha_team).unwrap();
    git(&alpha_team, &["init", "--bare", "-b", "main"]);
    let alpha_text = alpha.to_string_lossy().into_owned();
    let alpha_team_text = alpha_team.to_string_lossy().into_owned();
    git(&repo, &["remote", "add", "alpha", alpha_text.as_str()]);
    git(
        &repo,
        &["config", "remote.alpha/team.url", alpha_team_text.as_str()],
    );
    git(
        &repo,
        &[
            "config",
            "remote.alpha/team.fetch",
            "+refs/heads/*:refs/remotes/alpha/team/*",
        ],
    );

    git(&repo, &["checkout", "-b", "alpha-main"]);
    fs::write(repo.join("alpha-main.txt"), "alpha main").unwrap();
    git(&repo, &["add", "alpha-main.txt"]);
    git(&repo, &["commit", "-m", "alpha main commit"]);
    git(&repo, &["push", "alpha", "alpha-main:main"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "alpha-main"]);

    git(&repo, &["checkout", "-b", "team/current"]);
    fs::write(repo.join("team-current.txt"), "team current").unwrap();
    git(&repo, &["add", "team-current.txt"]);
    git(&repo, &["commit", "-m", "team current commit"]);
    git(&repo, &["push", "alpha", "team/current:team/current"]);
    git(&repo, &["config", "branch.team/current.remote", "alpha"]);
    git(
        &repo,
        &[
            "config",
            "branch.team/current.merge",
            "refs/heads/team/current",
        ],
    );

    git(&repo, &["checkout", "-b", "nested-main", "main"]);
    fs::write(repo.join("nested-main.txt"), "nested main").unwrap();
    git(&repo, &["add", "nested-main.txt"]);
    git(&repo, &["commit", "-m", "nested main commit"]);
    git(&repo, &["push", "alpha/team", "nested-main:main"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "nested-main"]);

    git(&repo, &["fetch", "alpha"]);
    git(&repo, &["fetch", "alpha/team"]);
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/alpha/HEAD",
            "refs/remotes/alpha/main",
        ],
    );
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/alpha/team/HEAD",
            "refs/remotes/alpha/team/main",
        ],
    );
    assert_eq!(
        git_stdout(
            &repo,
            &[
                "for-each-ref",
                "--format=%(upstream:remotename)",
                "refs/heads/team/current",
            ],
        ),
        "alpha"
    );
    let alpha_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/alpha/main"]);
    let nested_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/alpha/team/main"]);
    assert_ne!(alpha_tip, nested_tip);

    git(&repo, &["checkout", "-b", "feature/exact-remote-name"]);
    fs::write(repo.join("exact-remote-feature.txt"), "feature").unwrap();
    git(&repo, &["add", "exact-remote-feature.txt"]);
    git(&repo, &["commit", "-m", "exact remote feature"]);
    git(&repo, &["checkout", "team/current"]);
    let feature_tip = git_stdout(
        &repo,
        &["rev-parse", "refs/heads/feature/exact-remote-name"],
    );

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "exact-remote-name",
        WorktreeSource::CheckoutBranch {
            branch_name: "feature/exact-remote-name".into(),
        },
    )
    .unwrap();

    assert_eq!(created.base_ref.as_deref(), Some("refs/remotes/alpha/main"));
    assert_eq!(created.base_ref_name.as_deref(), Some("main"));
    assert_eq!(
        git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
        feature_tip
    );
    let metadata = read_worktree_metadata(&created.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("main"));
    assert_eq!(metadata["baseRef"], json!("refs/remotes/alpha/main"));
}

#[test]
fn checkout_branch_comparison_requires_exact_local_ref_before_using_its_upstream() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let alpha = temp.path().join("alpha.git");
    let upstream = temp.path().join("upstream.git");
    init_git_repo(&repo);
    fs::create_dir_all(&alpha).unwrap();
    git(&alpha, &["init", "--bare", "-b", "main"]);
    fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "--bare", "-b", "main"]);
    let alpha_text = alpha.to_string_lossy().into_owned();
    let upstream_text = upstream.to_string_lossy().into_owned();
    git(&repo, &["remote", "add", "alpha", alpha_text.as_str()]);
    git(
        &repo,
        &["remote", "add", "upstream", upstream_text.as_str()],
    );

    git(&repo, &["push", "alpha", "main"]);
    git(&repo, &["checkout", "-b", "upstream-main"]);
    fs::write(repo.join("upstream-main.txt"), "upstream main").unwrap();
    git(&repo, &["add", "upstream-main.txt"]);
    git(&repo, &["commit", "-m", "upstream main commit"]);
    git(&repo, &["push", "upstream", "upstream-main:main"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "upstream-main"]);
    git(&repo, &["fetch", "alpha"]);
    git(&repo, &["fetch", "upstream"]);
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/alpha/HEAD",
            "refs/remotes/alpha/main",
        ],
    );
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/upstream/HEAD",
            "refs/remotes/upstream/main",
        ],
    );

    git(&repo, &["checkout", "-b", "feature/exact-local-ref"]);
    git(&repo, &["branch", "-D", "main"]);
    git(&repo, &["checkout", "-b", "main/topic"]);
    git(
        &repo,
        &["branch", "--set-upstream-to=alpha/main", "main/topic"],
    );
    git(&repo, &["checkout", "feature/exact-local-ref"]);
    fs::write(repo.join("exact-local-feature.txt"), "feature").unwrap();
    git(&repo, &["add", "exact-local-feature.txt"]);
    git(&repo, &["commit", "-m", "exact local feature"]);
    git(&repo, &["checkout", "main/topic"]);
    assert_eq!(
        git_stdout(&repo, &["branch", "--show-current"]),
        "main/topic"
    );
    assert_eq!(
        git_stdout(
            &repo,
            &["for-each-ref", "--format=%(refname)", "refs/heads/main",],
        ),
        "refs/heads/main/topic"
    );
    let alpha_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/alpha/main"]);
    let upstream_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/upstream/main"]);
    assert_ne!(alpha_tip, upstream_tip);
    let feature_tip = git_stdout(&repo, &["rev-parse", "refs/heads/feature/exact-local-ref"]);

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "exact-local-ref",
        WorktreeSource::CheckoutBranch {
            branch_name: "feature/exact-local-ref".into(),
        },
    )
    .unwrap();

    assert_eq!(
        created.base_ref.as_deref(),
        Some("refs/remotes/upstream/main")
    );
    assert_eq!(created.base_ref_name.as_deref(), Some("main"));
    assert_eq!(
        git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
        feature_tip
    );
    let metadata = read_worktree_metadata(&created.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("main"));
    assert_eq!(metadata["baseRef"], json!("refs/remotes/upstream/main"));
}

#[test]
fn checkout_branch_comparison_orders_remote_heads_with_fixed_locale_collation() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let alpha = temp.path().join("alpha.git");
    let zeta = temp.path().join("zeta.git");
    init_git_repo(&repo);
    fs::create_dir_all(&alpha).unwrap();
    git(&alpha, &["init", "--bare", "-b", "main"]);
    fs::create_dir_all(&zeta).unwrap();
    git(&zeta, &["init", "--bare", "-b", "main"]);
    let alpha_text = alpha.to_string_lossy().into_owned();
    let zeta_text = zeta.to_string_lossy().into_owned();
    git(&repo, &["remote", "add", "Zeta", zeta_text.as_str()]);
    git(&repo, &["remote", "add", "alpha", alpha_text.as_str()]);

    git(&repo, &["checkout", "-b", "alpha-main"]);
    fs::write(repo.join("alpha-main.txt"), "alpha main").unwrap();
    git(&repo, &["add", "alpha-main.txt"]);
    git(&repo, &["commit", "-m", "alpha main commit"]);
    git(&repo, &["push", "alpha", "alpha-main:main"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "alpha-main"]);

    git(&repo, &["checkout", "-b", "zeta-main"]);
    fs::write(repo.join("zeta-main.txt"), "zeta main").unwrap();
    git(&repo, &["add", "zeta-main.txt"]);
    git(&repo, &["commit", "-m", "zeta main commit"]);
    git(&repo, &["push", "Zeta", "zeta-main:main"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "zeta-main"]);
    git(&repo, &["fetch", "alpha"]);
    git(&repo, &["fetch", "Zeta"]);
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/alpha/HEAD",
            "refs/remotes/alpha/main",
        ],
    );
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/Zeta/HEAD",
            "refs/remotes/Zeta/main",
        ],
    );
    let alpha_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/alpha/main"]);
    let zeta_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/Zeta/main"]);
    assert_ne!(alpha_tip, zeta_tip);

    git(&repo, &["checkout", "-b", "feature/fixed-collation"]);
    fs::write(repo.join("fixed-collation-feature.txt"), "feature").unwrap();
    git(&repo, &["add", "fixed-collation-feature.txt"]);
    git(&repo, &["commit", "-m", "fixed collation feature"]);
    git(&repo, &["checkout", "main"]);
    let feature_tip = git_stdout(&repo, &["rev-parse", "refs/heads/feature/fixed-collation"]);

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "fixed-collation",
        WorktreeSource::CheckoutBranch {
            branch_name: "feature/fixed-collation".into(),
        },
    )
    .unwrap();

    assert_eq!(created.base_ref.as_deref(), Some("refs/remotes/alpha/main"));
    assert_eq!(created.base_ref_name.as_deref(), Some("main"));
    assert_eq!(
        git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
        feature_tip
    );
    let metadata = read_worktree_metadata(&created.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("main"));
    assert_eq!(metadata["baseRef"], json!("refs/remotes/alpha/main"));
}

#[test]
fn checkout_branch_comparison_preserves_upstream_remote_name_trailing_nbsp() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let alpha = temp.path().join("alpha.git");
    let aardvark = temp.path().join("aardvark.git");
    init_git_repo(&repo);
    fs::create_dir_all(&alpha).unwrap();
    git(&alpha, &["init", "--bare", "-b", "main"]);
    fs::create_dir_all(&aardvark).unwrap();
    git(&aardvark, &["init", "--bare", "-b", "main"]);
    let alpha_remote = "alpha\u{a0}";
    let alpha_text = alpha.to_string_lossy().into_owned();
    let aardvark_text = aardvark.to_string_lossy().into_owned();
    git(&repo, &["remote", "add", alpha_remote, alpha_text.as_str()]);
    git(
        &repo,
        &["remote", "add", "aardvark", aardvark_text.as_str()],
    );

    git(&repo, &["checkout", "-b", "alpha-main"]);
    fs::write(repo.join("alpha-nbsp-main.txt"), "alpha main").unwrap();
    git(&repo, &["add", "alpha-nbsp-main.txt"]);
    git(&repo, &["commit", "-m", "alpha main commit"]);
    git(&repo, &["push", alpha_remote, "alpha-main:main"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "alpha-main"]);

    git(&repo, &["checkout", "-b", "aardvark-main"]);
    fs::write(repo.join("aardvark-main.txt"), "aardvark main").unwrap();
    git(&repo, &["add", "aardvark-main.txt"]);
    git(&repo, &["commit", "-m", "aardvark main commit"]);
    git(&repo, &["push", "aardvark", "aardvark-main:main"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "aardvark-main"]);
    git(&repo, &["fetch", alpha_remote]);
    git(&repo, &["fetch", "aardvark"]);

    let alpha_head_reference = format!("refs/remotes/{alpha_remote}/HEAD");
    let alpha_main_reference = format!("refs/remotes/{alpha_remote}/main");
    git(
        &repo,
        &[
            "symbolic-ref",
            alpha_head_reference.as_str(),
            alpha_main_reference.as_str(),
        ],
    );
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/aardvark/HEAD",
            "refs/remotes/aardvark/main",
        ],
    );
    let set_upstream = format!("--set-upstream-to={alpha_remote}/main");
    git(&repo, &["branch", set_upstream.as_str(), "main"]);
    let alpha_tip = git_stdout(&repo, &["rev-parse", alpha_main_reference.as_str()]);
    let aardvark_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/aardvark/main"]);
    assert_ne!(alpha_tip, aardvark_tip);

    git(&repo, &["checkout", "-b", "feature/nbsp-remote"]);
    fs::write(repo.join("nbsp-remote-feature.txt"), "feature").unwrap();
    git(&repo, &["add", "nbsp-remote-feature.txt"]);
    git(&repo, &["commit", "-m", "nbsp remote feature"]);
    git(&repo, &["checkout", "main"]);
    let feature_tip = git_stdout(&repo, &["rev-parse", "refs/heads/feature/nbsp-remote"]);

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "nbsp-remote",
        WorktreeSource::CheckoutBranch {
            branch_name: "feature/nbsp-remote".into(),
        },
    )
    .unwrap();

    assert_eq!(
        created.base_ref.as_deref(),
        Some(alpha_main_reference.as_str())
    );
    assert_eq!(created.base_ref_name.as_deref(), Some("main"));
    assert_eq!(
        git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
        feature_tip
    );
    let metadata = read_worktree_metadata(&created.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("main"));
    assert_eq!(metadata["baseRef"], json!(alpha_main_reference.as_str()));
}

#[test]
fn branch_off_bare_and_remote_qualified_bases_preserve_trailing_nbsp_remote_names() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let alpha = temp.path().join("alpha.git");
    init_git_repo(&repo);
    fs::create_dir_all(&alpha).unwrap();
    git(&alpha, &["init", "--bare", "-b", "main"]);
    let alpha_remote = "alpha\u{a0}";
    let alpha_text = alpha.to_string_lossy().into_owned();
    git(&repo, &["remote", "add", alpha_remote, alpha_text.as_str()]);

    git(&repo, &["checkout", "-b", "topic"]);
    fs::write(repo.join("topic.txt"), "topic").unwrap();
    git(&repo, &["add", "topic.txt"]);
    git(&repo, &["commit", "-m", "topic commit"]);
    git(&repo, &["push", alpha_remote, "topic:topic"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "topic"]);
    git(&repo, &["fetch", alpha_remote]);

    let remote_reference = format!("refs/remotes/{alpha_remote}/topic");
    let remote_tip = git_stdout(&repo, &["rev-parse", remote_reference.as_str()]);
    let qualified_base = format!("{alpha_remote}/topic");
    let client = GitClient {
        runner: SystemProcessRunner,
    };
    assert!(!client.local_branch_exists(&repo, "topic").unwrap());

    for (slug, branch_name, base_ref) in [
        ("nbsp-bare-base", "nbsp-bare-base-branch", "topic"),
        (
            "nbsp-qualified-base",
            "nbsp-qualified-base-branch",
            qualified_base.as_str(),
        ),
    ] {
        let created = create_paseo_worktree(
            &client,
            &repo,
            &temp.path().join("home"),
            None,
            slug,
            WorktreeSource::BranchOff {
                base_ref: base_ref.into(),
                branch_name: branch_name.into(),
                start_point: None,
            },
        )
        .unwrap();

        assert_eq!(created.base_ref.as_deref(), Some(remote_reference.as_str()));
        assert_eq!(created.base_ref_name.as_deref(), Some("topic"));
        assert_eq!(
            git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
            remote_tip
        );
        assert!(created.worktree_root.join("topic.txt").exists());
        let metadata = read_worktree_metadata(&created.worktree_root);
        assert_eq!(metadata["baseRefName"], json!("topic"));
        assert_eq!(metadata["baseRef"], json!(remote_reference.as_str()));
    }
}

#[test]
fn checkout_branch_comparison_orders_remote_head_punctuation_with_fixed_locale_collation() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let alpha_team = temp.path().join("Alpha_Team.git");
    let alpha_hyphen = temp.path().join("alpha-team.git");
    init_git_repo(&repo);
    fs::create_dir_all(&alpha_team).unwrap();
    git(&alpha_team, &["init", "--bare", "-b", "main"]);
    fs::create_dir_all(&alpha_hyphen).unwrap();
    git(&alpha_hyphen, &["init", "--bare", "-b", "main"]);
    let alpha_team_text = alpha_team.to_string_lossy().into_owned();
    let alpha_hyphen_text = alpha_hyphen.to_string_lossy().into_owned();
    git(
        &repo,
        &["remote", "add", "alpha-team", alpha_hyphen_text.as_str()],
    );
    git(
        &repo,
        &["remote", "add", "Alpha_Team", alpha_team_text.as_str()],
    );

    git(&repo, &["checkout", "-b", "alpha-team-main"]);
    fs::write(repo.join("alpha-team-main.txt"), "alpha-team main").unwrap();
    git(&repo, &["add", "alpha-team-main.txt"]);
    git(&repo, &["commit", "-m", "alpha-team main commit"]);
    git(&repo, &["push", "alpha-team", "alpha-team-main:main"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "alpha-team-main"]);

    git(&repo, &["checkout", "-b", "alpha-team-underscore-main"]);
    fs::write(
        repo.join("alpha-team-underscore-main.txt"),
        "Alpha_Team main",
    )
    .unwrap();
    git(&repo, &["add", "alpha-team-underscore-main.txt"]);
    git(&repo, &["commit", "-m", "Alpha_Team main commit"]);
    git(
        &repo,
        &["push", "Alpha_Team", "alpha-team-underscore-main:main"],
    );
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "alpha-team-underscore-main"]);
    git(&repo, &["fetch", "alpha-team"]);
    git(&repo, &["fetch", "Alpha_Team"]);
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/alpha-team/HEAD",
            "refs/remotes/alpha-team/main",
        ],
    );
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/Alpha_Team/HEAD",
            "refs/remotes/Alpha_Team/main",
        ],
    );
    let alpha_hyphen_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/alpha-team/main"]);
    let alpha_team_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/Alpha_Team/main"]);
    assert_ne!(alpha_hyphen_tip, alpha_team_tip);

    git(&repo, &["checkout", "-b", "feature/punctuation-collation"]);
    fs::write(repo.join("punctuation-collation-feature.txt"), "feature").unwrap();
    git(&repo, &["add", "punctuation-collation-feature.txt"]);
    git(&repo, &["commit", "-m", "punctuation collation feature"]);
    git(&repo, &["checkout", "main"]);
    let feature_tip = git_stdout(
        &repo,
        &["rev-parse", "refs/heads/feature/punctuation-collation"],
    );

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "punctuation-collation",
        WorktreeSource::CheckoutBranch {
            branch_name: "feature/punctuation-collation".into(),
        },
    )
    .unwrap();

    assert_eq!(
        created.base_ref.as_deref(),
        Some("refs/remotes/Alpha_Team/main")
    );
    assert_eq!(created.base_ref_name.as_deref(), Some("main"));
    assert_eq!(
        git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
        feature_tip
    );
    let metadata = read_worktree_metadata(&created.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("main"));
    assert_eq!(metadata["baseRef"], json!("refs/remotes/Alpha_Team/main"));
}

#[test]
fn checkout_branch_comparison_orders_unicode_punctuation_with_fixed_locale_collation() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let alpha_en_dash = temp.path().join("alpha-en-dash.git");
    let alpha_dot = temp.path().join("alpha-dot.git");
    init_git_repo(&repo);
    fs::create_dir_all(&alpha_en_dash).unwrap();
    git(&alpha_en_dash, &["init", "--bare", "-b", "main"]);
    fs::create_dir_all(&alpha_dot).unwrap();
    git(&alpha_dot, &["init", "--bare", "-b", "main"]);
    let en_dash_remote = "alpha\u{2013}team";
    let dot_remote = "alpha.team";
    let alpha_en_dash_text = alpha_en_dash.to_string_lossy().into_owned();
    let alpha_dot_text = alpha_dot.to_string_lossy().into_owned();
    git(
        &repo,
        &["remote", "add", en_dash_remote, alpha_en_dash_text.as_str()],
    );
    git(
        &repo,
        &["remote", "add", dot_remote, alpha_dot_text.as_str()],
    );

    git(&repo, &["push", en_dash_remote, "main:main"]);
    git(&repo, &["push", dot_remote, "main:main"]);
    git(&repo, &["fetch", en_dash_remote]);
    git(&repo, &["fetch", dot_remote]);
    let en_dash_head_reference = format!("refs/remotes/{en_dash_remote}/HEAD");
    let en_dash_main_reference = format!("refs/remotes/{en_dash_remote}/main");
    let dot_head_reference = format!("refs/remotes/{dot_remote}/HEAD");
    let dot_main_reference = format!("refs/remotes/{dot_remote}/main");
    git(
        &repo,
        &[
            "symbolic-ref",
            en_dash_head_reference.as_str(),
            en_dash_main_reference.as_str(),
        ],
    );
    git(
        &repo,
        &[
            "symbolic-ref",
            dot_head_reference.as_str(),
            dot_main_reference.as_str(),
        ],
    );

    git(&repo, &["checkout", "-b", "feature/unicode-punctuation"]);
    fs::write(repo.join("unicode-punctuation-feature.txt"), "feature").unwrap();
    git(&repo, &["add", "unicode-punctuation-feature.txt"]);
    git(&repo, &["commit", "-m", "unicode punctuation feature"]);
    git(&repo, &["checkout", "main"]);
    let feature_tip = git_stdout(
        &repo,
        &["rev-parse", "refs/heads/feature/unicode-punctuation"],
    );

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "unicode-punctuation-collation",
        WorktreeSource::CheckoutBranch {
            branch_name: "feature/unicode-punctuation".into(),
        },
    )
    .unwrap();

    assert_eq!(
        created.base_ref.as_deref(),
        Some(en_dash_main_reference.as_str())
    );
    assert_eq!(created.base_ref_name.as_deref(), Some("main"));
    assert_eq!(
        git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
        feature_tip
    );
    let metadata = read_worktree_metadata(&created.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("main"));
    assert_eq!(metadata["baseRef"], json!(en_dash_main_reference.as_str()));
}

#[test]
fn checkout_branch_comparison_discovers_cached_upstream_head_after_remote_config_is_removed() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let alpha = temp.path().join("alpha.git");
    let upstream = temp.path().join("upstream.git");
    init_git_repo(&repo);
    fs::create_dir_all(&alpha).unwrap();
    git(&alpha, &["init", "--bare", "-b", "main"]);
    fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "--bare", "-b", "main"]);
    let alpha_text = alpha.to_string_lossy().into_owned();
    let upstream_text = upstream.to_string_lossy().into_owned();
    git(&repo, &["remote", "add", "alpha", alpha_text.as_str()]);
    git(
        &repo,
        &["remote", "add", "upstream", upstream_text.as_str()],
    );

    git(&repo, &["push", "alpha", "main"]);
    git(&repo, &["checkout", "-b", "upstream-main"]);
    fs::write(repo.join("cached-upstream-main.txt"), "upstream main").unwrap();
    git(&repo, &["add", "cached-upstream-main.txt"]);
    git(&repo, &["commit", "-m", "cached upstream main commit"]);
    git(&repo, &["push", "upstream", "upstream-main:main"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "upstream-main"]);
    git(&repo, &["fetch", "alpha"]);
    git(&repo, &["fetch", "upstream"]);
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/alpha/HEAD",
            "refs/remotes/alpha/main",
        ],
    );
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/upstream/HEAD",
            "refs/remotes/upstream/main",
        ],
    );
    let alpha_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/alpha/main"]);
    let upstream_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/upstream/main"]);
    assert_ne!(alpha_tip, upstream_tip);

    git(&repo, &["config", "--remove-section", "remote.upstream"]);
    assert_eq!(git_stdout(&repo, &["remote"]), "alpha");

    git(&repo, &["checkout", "-b", "feature/cached-upstream-head"]);
    fs::write(repo.join("cached-upstream-feature.txt"), "feature").unwrap();
    git(&repo, &["add", "cached-upstream-feature.txt"]);
    git(&repo, &["commit", "-m", "cached upstream feature"]);
    git(&repo, &["checkout", "main"]);
    let feature_tip = git_stdout(
        &repo,
        &["rev-parse", "refs/heads/feature/cached-upstream-head"],
    );

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "cached-upstream-head",
        WorktreeSource::CheckoutBranch {
            branch_name: "feature/cached-upstream-head".into(),
        },
    )
    .unwrap();

    assert_eq!(
        created.base_ref.as_deref(),
        Some("refs/remotes/upstream/main")
    );
    assert_eq!(created.base_ref_name.as_deref(), Some("main"));
    assert_eq!(
        git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
        feature_tip
    );
    let metadata = read_worktree_metadata(&created.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("main"));
    assert_eq!(metadata["baseRef"], json!("refs/remotes/upstream/main"));
}

#[test]
fn checkout_branch_comparison_prefers_upstream_head_over_other_remote_heads() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let alpha = temp.path().join("alpha.git");
    let upstream = temp.path().join("upstream.git");
    init_git_repo(&repo);
    fs::create_dir_all(&alpha).unwrap();
    git(&alpha, &["init", "--bare", "-b", "main"]);
    fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "--bare", "-b", "main"]);
    let alpha_text = alpha.to_string_lossy().into_owned();
    let upstream_text = upstream.to_string_lossy().into_owned();
    git(&repo, &["remote", "add", "alpha", alpha_text.as_str()]);
    git(
        &repo,
        &["remote", "add", "upstream", upstream_text.as_str()],
    );

    git(&repo, &["push", "alpha", "main"]);
    git(&repo, &["checkout", "-b", "upstream-main"]);
    fs::write(repo.join("upstream-main.txt"), "upstream").unwrap();
    git(&repo, &["add", "upstream-main.txt"]);
    git(&repo, &["commit", "-m", "upstream main commit"]);
    git(&repo, &["push", "upstream", "upstream-main:main"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "upstream-main"]);
    git(&repo, &["fetch", "alpha"]);
    git(&repo, &["fetch", "upstream"]);
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/alpha/HEAD",
            "refs/remotes/alpha/main",
        ],
    );
    git(
        &repo,
        &[
            "symbolic-ref",
            "refs/remotes/upstream/HEAD",
            "refs/remotes/upstream/main",
        ],
    );
    let alpha_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/alpha/main"]);
    let upstream_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/upstream/main"]);
    assert_ne!(alpha_tip, upstream_tip);

    git(&repo, &["checkout", "-b", "feature/multi-remote-head"]);
    fs::write(repo.join("multi-remote-feature.txt"), "feature").unwrap();
    git(&repo, &["add", "multi-remote-feature.txt"]);
    git(&repo, &["commit", "-m", "multi-remote feature"]);
    git(&repo, &["checkout", "main"]);
    let feature_tip = git_stdout(
        &repo,
        &["rev-parse", "refs/heads/feature/multi-remote-head"],
    );

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "multi-remote-head",
        WorktreeSource::CheckoutBranch {
            branch_name: "feature/multi-remote-head".into(),
        },
    )
    .unwrap();

    assert_eq!(
        created.base_ref.as_deref(),
        Some("refs/remotes/upstream/main")
    );
    assert_eq!(created.base_ref_name.as_deref(), Some("main"));
    assert_eq!(
        git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
        feature_tip
    );
    let metadata = read_worktree_metadata(&created.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("main"));
    assert_eq!(metadata["baseRef"], json!("refs/remotes/upstream/main"));
}

#[test]
fn checkout_branch_comparison_without_remote_heads_uses_conventional_remote_trunk() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let upstream = temp.path().join("upstream.git");
    init_git_repo(&repo);
    fs::create_dir_all(&upstream).unwrap();
    git(&upstream, &["init", "--bare", "-b", "trunk"]);
    let upstream_text = upstream.to_string_lossy().into_owned();
    git(
        &repo,
        &["remote", "add", "upstream", upstream_text.as_str()],
    );

    git(&repo, &["checkout", "-b", "trunk"]);
    fs::write(repo.join("trunk.txt"), "trunk").unwrap();
    git(&repo, &["add", "trunk.txt"]);
    git(&repo, &["commit", "-m", "trunk commit"]);
    git(&repo, &["push", "upstream", "trunk"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["branch", "-D", "trunk"]);
    git(&repo, &["fetch", "upstream"]);

    git(
        &repo,
        &[
            "checkout",
            "-b",
            "feature/upstream-trunk",
            "refs/remotes/upstream/trunk",
        ],
    );
    fs::write(repo.join("trunk-feature.txt"), "feature").unwrap();
    git(&repo, &["add", "trunk-feature.txt"]);
    git(&repo, &["commit", "-m", "trunk feature commit"]);
    git(&repo, &["checkout", "main"]);
    let feature_tip = git_stdout(&repo, &["rev-parse", "refs/heads/feature/upstream-trunk"]);
    git(&repo, &["checkout", "-b", "current"]);
    git(&repo, &["branch", "-D", "main"]);

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "remote-trunk-default",
        WorktreeSource::CheckoutBranch {
            branch_name: "feature/upstream-trunk".into(),
        },
    )
    .unwrap();

    assert_eq!(
        created.base_ref.as_deref(),
        Some("refs/remotes/upstream/trunk")
    );
    assert_eq!(created.base_ref_name.as_deref(), Some("trunk"));
    assert_eq!(
        git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
        feature_tip
    );
    assert_eq!(
        git_stdout(
            &created.worktree_root,
            &["rev-list", "--count", "refs/remotes/upstream/trunk..HEAD"],
        ),
        "1"
    );
    let metadata = read_worktree_metadata(&created.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("trunk"));
    assert_eq!(metadata["baseRef"], json!("refs/remotes/upstream/trunk"));
}

#[test]
fn checkout_branch_comparison_keeps_origin_head_remote_base_and_feature_commit() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let origin = temp.path().join("origin.git");
    init_git_repo_with_origin(&repo, &origin);
    fetch_origin_and_point_remote_head_at_main(&repo);

    git(&repo, &["checkout", "-b", "feature/existing"]);
    fs::write(repo.join("feature.txt"), "feature change").unwrap();
    git(&repo, &["add", "feature.txt"]);
    git(&repo, &["commit", "-m", "feature change"]);
    git(&repo, &["checkout", "main"]);
    git(&repo, &["merge", "--ff-only", "feature/existing"]);
    assert_eq!(
        git_stdout(
            &repo,
            &[
                "rev-list",
                "--count",
                "refs/remotes/origin/main..refs/heads/main",
            ],
        ),
        "1",
        "local main must contain the feature commit that origin/main lacks"
    );

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "existing-feature",
        WorktreeSource::CheckoutBranch {
            branch_name: "feature/existing".into(),
        },
    )
    .unwrap();

    assert_eq!(
        created.base_ref.as_deref(),
        Some("refs/remotes/origin/main")
    );
    assert_eq!(created.base_ref_name.as_deref(), Some("main"));
    let metadata = read_worktree_metadata(&created.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("main"));
    assert_eq!(metadata["baseRef"], json!("refs/remotes/origin/main"));
    let base_ref = created.base_ref.as_deref().unwrap();
    let commit_range = format!("{base_ref}..HEAD");
    assert_eq!(
        git_stdout(
            &created.worktree_root,
            &["rev-list", "--count", commit_range.as_str()],
        ),
        "1"
    );
}

fn assert_existing_branch_checkout_uses_default_base(already_checked_out: bool) {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_git_repo(&repo);
    git(&repo, &["checkout", "-b", "feature/existing"]);
    fs::write(repo.join("file.txt"), "feature change\n").unwrap();
    git(&repo, &["add", "file.txt"]);
    git(&repo, &["commit", "-m", "feature change"]);
    if !already_checked_out {
        git(&repo, &["checkout", "main"]);
    }

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "existing-feature",
        WorktreeSource::CheckoutBranch {
            branch_name: "feature/existing".into(),
        },
    )
    .unwrap();

    let expected_branch = if already_checked_out {
        "feature/existing-1"
    } else {
        "feature/existing"
    };
    assert_eq!(created.branch_name, expected_branch);
    assert_eq!(created.base_ref.as_deref(), Some("refs/heads/main"));
    assert_eq!(created.base_ref_name.as_deref(), Some("main"));
    let metadata = read_worktree_metadata(&created.worktree_root);
    assert_eq!(metadata["baseRefName"], json!("main"));
    assert_eq!(metadata["baseRef"], json!("refs/heads/main"));

    let base_ref = created.base_ref.as_deref().unwrap();
    let commit_range = format!("{base_ref}..HEAD");
    assert_eq!(
        git_stdout(
            &created.worktree_root,
            &["rev-list", "--count", commit_range.as_str()],
        ),
        "1",
        "already_checked_out={already_checked_out}"
    );
}

#[test]
fn existing_branch_checkout_records_default_base_and_keeps_branch_commits() {
    for already_checked_out in [false, true] {
        assert_existing_branch_checkout_uses_default_base(already_checked_out);
    }
}

#[test]
fn leading_slash_worktree_slug_is_rejected_before_any_checkout_or_directory_creation() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_git_repo(&repo);
    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let home = temp.path().join("home");
    let result = create_paseo_worktree(
        &client,
        &repo,
        &home,
        None,
        "/leading-slash",
        branch_off_source("valid-branch"),
    );
    assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::InvalidInput);
    assert!(
        !home.exists(),
        "an absolute slug must be rejected before the worktrees root is created"
    );
}

#[test]
fn invalid_worktree_destination_is_rejected_before_branch_mutations() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let origin = temp.path().join("origin.git");
    init_git_repo_with_origin(&repo, &origin);
    let client = GitClient {
        runner: SystemProcessRunner,
    };
    // A paseo home nested inside the repository makes the worktree destination
    // overlap the source repository, which must fail preflight validation.
    let home_inside_repo = repo.join("nested-home");
    let result = create_paseo_worktree(
        &client,
        &repo,
        &home_inside_repo,
        None,
        "bad-dest",
        WorktreeSource::CheckoutBranch {
            branch_name: "remote-feature".into(),
        },
    );
    assert!(result.is_err());
    assert!(
        !client.local_branch_exists(&repo, "remote-feature").unwrap(),
        "no fetched branch may remain when preflight validation fails"
    );
}

#[test]
fn failed_worktree_creation_rolls_back_fetched_branch_and_removes_worktree() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let origin = temp.path().join("origin.git");
    init_git_repo_with_origin(&repo, &origin);
    let client = GitClient {
        runner: SystemProcessRunner,
    };
    // An uncommitted directory exists in the source checkout but not in the
    // committed tree, so the preserved workspace cwd cannot exist in the new
    // worktree and creation must fail after the branch fetch.
    let local_only = repo.join("local-only");
    fs::create_dir_all(&local_only).unwrap();

    let home = temp.path().join("home");
    let project_hash = client.worktree_project_hash(&local_only);
    let worktree_path = home
        .join("worktrees")
        .join(&project_hash)
        .join("rollback-test");
    let result = create_paseo_worktree(
        &client,
        &local_only,
        &home,
        None,
        "rollback-test",
        WorktreeSource::CheckoutBranch {
            branch_name: "remote-feature".into(),
        },
    );
    assert!(result.is_err());
    assert!(
        !client.local_branch_exists(&repo, "remote-feature").unwrap(),
        "fetched branch must be rolled back"
    );
    assert!(
        !worktree_path.exists(),
        "partially created worktree must be removed"
    );
    // The rollback must not delete the pre-existing remote tracking state or main.
    assert!(client.local_branch_exists(&repo, "main").unwrap());
}

#[test]
fn concurrent_same_slug_creation_does_not_delete_winning_worktree() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_git_repo(&repo);
    let home = temp.path().join("home");
    let runner = ControlledWorktreeAddRunner::new();

    let mut handles = Vec::new();
    for _ in 0..2 {
        let runner = runner.clone();
        let repo = repo.clone();
        let home = home.clone();
        handles.push(std::thread::spawn(move || {
            let client = GitClient { runner };
            create_paseo_worktree(
                &client,
                &repo,
                &home,
                None,
                "same-slug",
                branch_off_source("race-branch"),
            )
        }));
    }
    let mut successes = Vec::new();
    let mut failures = 0;
    for handle in handles {
        match handle
            .join()
            .expect("worktree creation thread must not panic")
        {
            Ok(created) => successes.push(created),
            Err(_) => failures += 1,
        }
    }

    assert_eq!(
        successes.len(),
        1,
        "the controlled winning creation must survive"
    );
    assert_eq!(failures, 1, "the controlled losing request must fail");
    let winner = &successes[0];
    assert!(
        winner.worktree_root.exists(),
        "the losing request must not roll back the winning checkout"
    );
    assert!(winner.worktree_root.join(".git").exists());
    assert!(winner.worktree_root.join("README.md").exists());
}

#[test]
fn bare_backed_main_and_side_checkouts_select_the_main_worktree() {
    let temp = tempfile::tempdir().unwrap();
    let (bare, main, side) = init_bare_backed_checkouts(temp.path());
    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let bare_identity = normalize_path_for_identity(&bare.to_string_lossy());
    let main_identity = normalize_path_for_identity(&main.to_string_lossy());

    let main_checkout = client.checkout(&main).unwrap();
    assert_eq!(
        main_checkout.main_repo_root, None,
        "the main bare-backed checkout must not report itself or bare storage as main"
    );

    let side_checkout = client.checkout(&side).unwrap();
    assert_eq!(
        side_checkout.main_repo_root.as_deref(),
        Some(main_identity.as_str())
    );
    assert_ne!(
        side_checkout.main_repo_root.as_deref(),
        Some(bare_identity.as_str()),
        "bare storage must never be reported as the main checkout"
    );
}

#[cfg(unix)]
#[test]
fn failing_post_checkout_hook_removes_registered_worktree_and_rolls_back_branch() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let origin = temp.path().join("origin.git");
    init_git_repo_with_origin(&repo, &origin);
    let hooks = repo.join(".git").join("hooks");
    let hooks_text = hooks.to_string_lossy().into_owned();
    git(&repo, &["config", "core.hooksPath", hooks_text.as_str()]);
    let hook = hooks.join("post-checkout");
    fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let home = temp.path().join("home");
    let project_hash = client.worktree_project_hash(&repo);
    let worktree_path = home
        .join("worktrees")
        .join(&project_hash)
        .join("hook-rollback");
    let result = create_paseo_worktree(
        &client,
        &repo,
        &home,
        None,
        "hook-rollback",
        WorktreeSource::CheckoutBranch {
            branch_name: "remote-feature".into(),
        },
    );
    assert!(result.is_err());
    assert!(
        !worktree_path.exists(),
        "the checkout populated before the failing hook must be removed"
    );
    assert!(
        !client.local_branch_exists(&repo, "remote-feature").unwrap(),
        "the fetched branch must be rolled back after worktree removal"
    );

    let output = std::process::Command::new("git")
        .args(["worktree", "list", "--porcelain"])
        .current_dir(&repo)
        .output()
        .expect("git worktree list must run");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let worktree_path_text = worktree_path.to_string_lossy().into_owned();
    assert!(
        !stdout.contains(worktree_path_text.as_str()),
        "the failed checkout must not remain registered: {stdout}"
    );

    let branch_off_path = home
        .join("worktrees")
        .join(&project_hash)
        .join("hook-branch-off");
    let branch_off_result = create_paseo_worktree(
        &client,
        &repo,
        &home,
        None,
        "hook-branch-off",
        branch_off_source("hook-branch-off"),
    );
    assert!(branch_off_result.is_err());
    assert!(
        !branch_off_path.exists(),
        "the branch-off checkout populated before the failing hook must be removed"
    );
    assert!(
        !client
            .local_branch_exists(&repo, "hook-branch-off")
            .unwrap(),
        "the branch created by git worktree add must be rolled back"
    );
}

#[cfg(unix)]
#[test]
fn seeded_paseo_config_preserves_source_mode() {
    use std::os::unix::fs::PermissionsExt;

    // A process-wide umask also affects files created by other tests and their children.
    if !crate::isolated::in_child(
        "state_persistence::seeded_paseo_config_preserves_source_mode",
        |_, _| {},
    ) {
        return;
    }
    let _ = rustix::process::umask(rustix::fs::Mode::empty());

    let temp = tempfile::tempdir().unwrap();
    let client = GitClient {
        runner: SystemProcessRunner,
    };

    let private_repo = temp.path().join("private-repo");
    init_git_repo(&private_repo);
    let private_source = private_repo.join("paseo.json");
    fs::write(&private_source, "{\"private\":true}").unwrap();
    fs::set_permissions(&private_source, fs::Permissions::from_mode(0o600)).unwrap();
    let private_home = temp.path().join("private-home");
    let private_created = create_paseo_worktree(
        &client,
        &private_repo,
        &private_home,
        None,
        "private-config",
        branch_off_source("private-config"),
    )
    .unwrap();
    let private_destination = private_created.workspace_cwd.join("paseo.json");
    assert_eq!(
        fs::read_to_string(&private_destination).unwrap(),
        "{\"private\":true}"
    );
    assert_eq!(
        fs::metadata(&private_destination)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600,
        "a permissive process umask must not broaden the copied config"
    );
}

#[cfg(unix)]
#[test]
fn seeded_paseo_config_never_overwrites_existing_file() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let client = GitClient {
        runner: SystemProcessRunner,
    };
    let exclusive_repo = temp.path().join("exclusive-repo");
    init_git_repo(&exclusive_repo);
    fs::write(exclusive_repo.join("paseo.json"), "{\"committed\":true}").unwrap();
    git(&exclusive_repo, &["add", "paseo.json"]);
    git(&exclusive_repo, &["commit", "-m", "track config"]);
    fs::write(exclusive_repo.join("paseo.json"), "{\"local\":true}").unwrap();
    fs::set_permissions(
        exclusive_repo.join("paseo.json"),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let exclusive_home = temp.path().join("exclusive-home");
    let exclusive_created = create_paseo_worktree(
        &client,
        &exclusive_repo,
        &exclusive_home,
        None,
        "exclusive-config",
        branch_off_source("exclusive-config"),
    )
    .unwrap();
    assert_eq!(
        fs::read_to_string(exclusive_created.workspace_cwd.join("paseo.json")).unwrap(),
        "{\"committed\":true}",
        "exclusive creation must leave the checkout-provided paseo.json untouched"
    );
}

/// One bounded command: its arguments, how long it ran, and the error it reported.
#[derive(Clone, Debug)]
struct BoundedRun {
    args: Vec<String>,
    elapsed: std::time::Duration,
    error: Option<std::io::ErrorKind>,
}

/// Delegates to the system runner but bounds background commands by a short, injectable deadline
/// and records each bounded command's outcome.
#[derive(Clone)]
struct ShortDeadlineRunner {
    deadline: std::time::Duration,
    bounded: Arc<Mutex<Vec<BoundedRun>>>,
}

impl ProcessRunner for ShortDeadlineRunner {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        cwd: &Path,
    ) -> std::io::Result<std::process::Output> {
        <SystemProcessRunner as ProcessRunner>::run(&SystemProcessRunner, program, args, cwd)
    }

    fn run_bounded(
        &self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        _timeout: std::time::Duration,
    ) -> std::io::Result<std::process::ExitStatus> {
        let started = std::time::Instant::now();
        let result = run_bounded_discarding_output(program, args, cwd, self.deadline);
        self.bounded
            .lock()
            .expect("bounded log poisoned")
            .push(BoundedRun {
                args: args.iter().map(|arg| (*arg).to_owned()).collect(),
                elapsed: started.elapsed(),
                error: result.as_ref().err().map(std::io::Error::kind),
            });
        result
    }
}

/// Kills the stalled helper if an assertion fails before the bounded fetch cleaned it up.
#[cfg(unix)]
struct HelperProcessGuard(Option<rustix::process::Pid>);

#[cfg(unix)]
impl Drop for HelperProcessGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
    }
}

/// Creates a FIFO and opens its read end. A process tree that opens the write end holds it open
/// until every process sharing that descriptor has exited, so end-of-file on the read end proves
/// that they are all gone, without listing processes and without pid reuse or zombie ambiguity.
/// The open does not block for a writer, and no other child inherits the read end.
#[cfg(unix)]
fn open_liveness_fifo(path: &Path) -> fs::File {
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("mkfifo must run");
    assert!(status.success(), "mkfifo failed: {status}");
    let flags =
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC;
    let fd = rustix::fs::open(path, flags, rustix::fs::Mode::empty()).expect("open FIFO read end");
    fs::File::from(fd)
}

/// Once a writer has opened the FIFO, waits up to `timeout` for every writer to close it.
#[cfg(unix)]
fn liveness_fifo_reaches_eof(mut reader: fs::File, timeout: std::time::Duration) -> bool {
    use std::io::Read;

    let flags = rustix::fs::fcntl_getfl(&reader).expect("read FIFO flags");
    rustix::fs::fcntl_setfl(&reader, flags.difference(rustix::fs::OFlags::NONBLOCK))
        .expect("make the FIFO read end blocking");
    let (eof, wait_eof) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buffer = [0_u8; 64];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => {
                    let _ = eof.send(());
                    return;
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return,
            }
        }
    });
    wait_eof.recv_timeout(timeout).is_ok()
}

#[cfg(unix)]
#[test]
fn stalled_base_refresh_kills_transport_helpers_at_deadline_and_uses_cached_ref() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let origin = temp.path().join("origin.git");
    init_git_repo_with_origin(&repo, &origin);
    fetch_origin_and_point_remote_head_at_main(&repo);
    let cached_tip = git_stdout(&repo, &["rev-parse", "refs/remotes/origin/main"]);

    // An SSH transport that stalls: it opens the write end of a liveness FIFO, starts a
    // long-lived child inheriting it, records that child only after the FIFO is open, then
    // blocks on it.
    let helper_pid_file = temp.path().join("helper.pid");
    let liveness_fifo = temp.path().join("helpers-alive.fifo");
    let liveness_reader = open_liveness_fifo(&liveness_fifo);
    let ssh = temp.path().join("stalled-ssh");
    fs::write(
        &ssh,
        format!(
            "#!/bin/sh\nexec 9>'{}'\nsleep 600 &\necho $! > '{}'\nwait\n",
            liveness_fifo.display(),
            helper_pid_file.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
    let ssh_command = format!("'{}'", ssh.display());
    git(
        &repo,
        &[
            "remote",
            "set-url",
            "origin",
            "ssh://paseo-stalled.invalid/repo.git",
        ],
    );
    git(&repo, &["config", "core.sshCommand", ssh_command.as_str()]);
    git(&repo, &["config", "ssh.variant", "ssh"]);

    let deadline = std::time::Duration::from_secs(2);
    let bounded = Arc::new(Mutex::new(Vec::new()));
    let client = GitClient {
        runner: ShortDeadlineRunner {
            deadline,
            bounded: Arc::clone(&bounded),
        },
    };
    let created = create_paseo_worktree(
        &client,
        &repo,
        &temp.path().join("home"),
        None,
        "stalled-refresh",
        branch_off_source("stalled-refresh"),
    );

    let helper_pid: i32 = fs::read_to_string(&helper_pid_file)
        .expect("the stalled transport must have started its helper before the deadline")
        .trim()
        .parse()
        .expect("helper pid");
    let _guard = HelperProcessGuard(rustix::process::Pid::from_raw(helper_pid));
    let created = created.expect("a stalled refresh must fall back to the cached base ref");
    assert_eq!(
        created.base_ref.as_deref(),
        Some("refs/remotes/origin/main")
    );
    assert_eq!(
        git_stdout(&created.worktree_root, &["rev-parse", "HEAD"]),
        cached_tip
    );

    let bounded = bounded.lock().unwrap().clone();
    assert_eq!(bounded.len(), 1, "{bounded:?}");
    let run = &bounded[0];
    assert_eq!(run.args[0], "fetch");
    assert_eq!(run.error, Some(std::io::ErrorKind::TimedOut));
    assert!(
        run.elapsed < deadline + std::time::Duration::from_secs(5),
        "bounded fetch returned after {:?}",
        run.elapsed
    );

    // The helper's pid file exists, so the transport opened the FIFO's write end before it.
    // SIGKILL delivery is asynchronous: wait a bounded time for the transport and its helper,
    // the only writers, to exit and close it.
    assert!(
        liveness_fifo_reaches_eof(liveness_reader, std::time::Duration::from_secs(5)),
        "the stalled transport and its helper must not outlive the bounded fetch"
    );
}
