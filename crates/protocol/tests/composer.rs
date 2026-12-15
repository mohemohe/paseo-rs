//! Composer wire types (agent config controls, provider catalogue, uploads and prompt
//! attachments) against upstream-shaped frames (`packages/protocol/src/messages.ts`, v0.20.3).

use paseo_protocol::*;
use serde_json::{Value, json};

fn session(message: Value) -> String {
    json!({"type": "session", "message": message}).to_string()
}

/// Decodes an inbound session frame and checks it re-encodes to the same JSON.
fn inbound(message: Value) -> SessionInboundMessage {
    let frame = session(message.clone());
    let decoded = decode_ws_inbound(&frame).unwrap_or_else(|error| panic!("{message}: {error}"));
    let encoded: Value = serde_json::from_str(&encode_ws_inbound(&decoded).unwrap()).unwrap();
    assert_eq!(encoded["message"], message, "inbound roundtrip");
    match decoded {
        WSInboundMessage::Session { message } => message,
        other => panic!("expected a session message, got {other:?}"),
    }
}

/// Decodes an outbound session frame and checks it re-encodes to the same JSON.
fn outbound(message: Value) -> SessionOutboundMessage {
    let frame = session(message.clone());
    let decoded = decode_ws_outbound(&frame).unwrap_or_else(|error| panic!("{message}: {error}"));
    let encoded: Value = serde_json::from_str(&encode_ws_outbound(&decoded).unwrap()).unwrap();
    assert_eq!(encoded["message"], message, "outbound roundtrip");
    match decoded {
        WSOutboundMessage::Session { message } => message,
        other => panic!("expected a session message, got {other:?}"),
    }
}

#[test]
fn image_attachments_use_mime_type() {
    let SessionInboundMessage::SendAgentMessage(request) = inbound(json!({
        "type": "send_agent_message_request",
        "requestId": "send-1",
        "agentId": "agent-1",
        "text": "look",
        "images": [{"data": "aGVsbG8=", "mimeType": "image/png"}],
        "attachments": [{
            "type": "uploaded_file",
            "id": "upload_1",
            "fileName": "shot.png",
            "mimeType": "image/png",
            "size": 5,
            "path": "/home/uploads/upload_1/shot.png",
            "role": "image",
        }],
    })) else {
        panic!("expected send_agent_message_request");
    };
    let images = request.images.as_deref().expect("images");
    assert_eq!(images[0].mime_type, "image/png");
}

#[test]
fn agent_control_requests_roundtrip() {
    let SessionInboundMessage::SetAgentModel(model) = inbound(json!({
        "type": "set_agent_model_request",
        "agentId": "agent-1",
        "modelId": null,
        "requestId": "model-1",
    })) else {
        panic!("expected set_agent_model_request");
    };
    assert!(model.model_id.as_option().is_none());

    inbound(json!({
        "type": "set_agent_mode_request",
        "agentId": "agent-1",
        "modeId": "plan",
        "expectedProvider": "claude",
        "requestId": "mode-1",
    }));
    inbound(json!({
        "type": "set_agent_thinking_request",
        "agentId": "agent-1",
        "thinkingOptionId": "xhigh",
        "requestId": "thinking-1",
    }));
    inbound(json!({
        "type": "set_agent_feature_request",
        "agentId": "agent-1",
        "featureId": "fast_mode",
        "value": true,
        "requestId": "feature-1",
    }));

    // Omitted fields are left alone; null clears model and thinking.
    let SessionInboundMessage::AgentConfigApply(apply) = inbound(json!({
        "type": "agent.config.apply.request",
        "agentId": "agent-1",
        "config": {"thinkingOptionId": null, "options": {"ultracode": true}},
        "requestId": "apply-1",
    })) else {
        panic!("expected agent.config.apply.request");
    };
    assert_eq!(apply.config.model_id, OptionalNullable::Missing);
    assert_eq!(apply.config.thinking_option_id, OptionalNullable::Null);

    for response_type in [
        "set_agent_mode_response",
        "set_agent_model_response",
        "set_agent_thinking_response",
        "set_agent_feature_response",
        "agent.config.apply.response",
    ] {
        outbound(json!({
            "type": response_type,
            "payload": {
                "requestId": "r",
                "agentId": "agent-1",
                "accepted": true,
                "error": null,
                "notice": {"type": "warning", "message": "Thinking level applies next turn"},
            },
        }));
    }
}

#[test]
fn provider_catalogue_requests_and_compact_snapshots() {
    inbound(json!({"type": "get_providers_snapshot_request", "requestId": "snap-1"}));
    inbound(
        json!({"type": "list_provider_models_request", "provider": "claude", "requestId": "m-1"}),
    );
    inbound(
        json!({"type": "list_provider_modes_request", "provider": "claude", "cwd": "/w", "requestId": "m-2"}),
    );
    inbound(json!({
        "type": "provider.controls.list.request",
        "draftConfig": {"provider": "claude", "cwd": "/w", "model": "claude-opus-5-5", "featureValues": {"fast_mode": true}},
        "requestId": "c-1",
    }));

    let thinking = json!([
        {"id": "low", "label": "Low"},
        {"id": "medium", "label": "Medium", "isDefault": true},
    ]);
    let SessionOutboundMessage::GetProvidersSnapshotResponse { payload } = outbound(json!({
        "type": "get_providers_snapshot_response",
        "payload": {
            "entries": [],
            "compactSnapshot": {
                "entries": [{
                    "provider": "claude",
                    "status": "ready",
                    "enabled": true,
                    "label": "Claude",
                    "models": [
                        {"id": "claude-opus-5-5", "label": "Opus 5.5", "isDefault": true, "thinkingSet": 0},
                        {"id": "claude-sonnet-5", "label": "Sonnet 5", "thinkingSet": 0},
                    ],
                    "modes": [{"id": "plan", "label": "Plan Mode", "icon": "ShieldEllipsis", "colorTier": "planning"}],
                    "defaultModeId": "auto",
                }],
                "thinkingSets": [{"options": thinking, "defaultOptionId": "medium"}],
            },
            "snapshotHash": "hash",
            "fetchedAt": {"claude": "2026-01-01T00:00:00.000Z"},
            "generatedAt": "2026-01-01T00:00:00.000Z",
            "requestId": "snap-1",
        },
    })) else {
        panic!("expected get_providers_snapshot_response");
    };
    let entries = payload
        .resolved_entries()
        .expect("compact snapshot expands");
    let models = entries[0].models.as_ref().expect("models");
    assert_eq!(models.len(), 2);
    assert_eq!(models[1].provider, "claude");
    assert_eq!(
        serde_json::to_value(models[1].thinking_options.as_ref().unwrap()).unwrap(),
        thinking
    );
    assert_eq!(
        models[1].default_thinking_option_id.as_deref(),
        Some("medium")
    );

    // A compacted snapshot expands back to the same entries.
    let compact = CompactProviderSnapshot::compact(&entries);
    assert_eq!(compact.thinking_sets.len(), 1);
    assert_eq!(compact.expand().unwrap(), entries);

    let broken = CompactProviderSnapshot {
        thinking_sets: Vec::new(),
        ..compact
    };
    assert!(broken.expand().is_err());

    outbound(json!({
        "type": "provider.controls.list.response",
        "payload": {
            "provider": "claude",
            "controls": [{"type": "toggle", "key": "fast_mode", "label": "Fast", "icon": "zap"}],
            "options": {"fast_mode": true},
            "error": null,
            "fetchedAt": "2026-01-01T00:00:00.000Z",
            "requestId": "c-1",
        },
    }));
}

#[test]
fn file_upload_messages_and_frames() {
    let SessionInboundMessage::FileUpload(request) = inbound(json!({
        "type": "file.upload.request",
        "fileName": "shot.png",
        "mimeType": "image/png",
        "size": 5,
        "modifiedAt": "2026-01-01T00:00:00.000Z",
        "requestId": "upload-req",
    })) else {
        panic!("expected file.upload.request");
    };
    assert_eq!(request.size, 5);

    let SessionOutboundMessage::FileUploadResponse { payload } = outbound(json!({
        "type": "file.upload.response",
        "payload": {
            "requestId": "upload-req",
            "file": {
                "type": "uploaded_file",
                "id": "upload_1",
                "fileName": "shot.png",
                "mimeType": "image/png",
                "size": 5,
                "path": "/home/uploads/upload_1/shot.png",
            },
            "error": null,
        },
    })) else {
        panic!("expected file.upload.response");
    };
    let file = payload.file.into_option().expect("file");
    assert!(matches!(
        file.into_agent_attachment(),
        AgentAttachment::UploadedFile { .. }
    ));

    // A whole upload: begin, chunk, end, decoded back with the same request id.
    let metadata = FileBeginMetadata {
        mime: "image/png".to_owned(),
        size: 5,
        encoding: FileTransferEncoding::Binary,
        modified_at: "2026-01-01T00:00:00.000Z".to_owned(),
        revision: None,
        file_name: Some("shot.png".to_owned()),
    };
    let begin = encode_file_begin("upload-req", &metadata).unwrap();
    assert_eq!(begin[0], 0x10);
    match decode_file_transfer_frame(&begin) {
        Some(FileTransferFrame::Begin {
            request_id,
            metadata: decoded,
        }) => {
            assert_eq!(request_id, "upload-req");
            assert_eq!(decoded, metadata);
        }
        other => panic!("expected FileBegin, got {other:?}"),
    }
    let chunk = encode_file_chunk("upload-req", b"hello").unwrap();
    assert_eq!(chunk[0], 0x11);
    assert_eq!(
        decode_file_transfer_frame(&chunk),
        Some(FileTransferFrame::Chunk {
            request_id: "upload-req".to_owned(),
            payload: b"hello".to_vec(),
        })
    );
    let end = encode_file_end("upload-req").unwrap();
    assert_eq!(end[0], 0x12);
    assert_eq!(
        decode_file_transfer_frame(&end),
        Some(FileTransferFrame::End {
            request_id: "upload-req".to_owned(),
        })
    );
}

#[test]
fn provider_features_and_availability_round_trip() {
    let request = inbound(json!({
        "type":"list_provider_features_request","requestId":"features",
        "draftConfig":{"provider":"claude","cwd":"/repo","modeId":"plan","model":"opus",
            "thinkingOptionId":"high","featureValues":{"fast":true},"providerOptions":{"fast":false}}
    }));
    assert_eq!(request_id(&request), Some("features"));
    assert!(matches!(
        request,
        SessionInboundMessage::ListProviderFeatures(_)
    ));
    assert!(matches!(
        outbound(json!({
            "type":"list_provider_features_response","payload":{"requestId":"features","provider":"claude",
            "features":[{"type":"toggle","id":"fast","label":"Fast","value":true}],
            "error":null,"fetchedAt":"2026-01-01T00:00:00Z"}
        })),
        SessionOutboundMessage::ListProviderFeaturesResponse { .. }
    ));
    outbound(json!({"type":"list_provider_features_response","payload":{
        "requestId":"features","provider":"claude","error":"missing","fetchedAt":"2026-01-01T00:00:00Z"
    }}));
    let request =
        inbound(json!({"type":"list_available_providers_request","requestId":"available"}));
    assert_eq!(request_id(&request), Some("available"));
    assert!(matches!(
        request,
        SessionInboundMessage::ListAvailableProviders(_)
    ));
    assert!(matches!(
        outbound(
            json!({"type":"list_available_providers_response","payload":{
                "requestId":"available","providers":[{"provider":"claude","available":true,"error":null},
                {"provider":"codex","available":false,"error":"missing"}],"error":null,"fetchedAt":"2026-01-01T00:00:00Z"
            }})
        ),
        SessionOutboundMessage::ListAvailableProvidersResponse { .. }
    ));
}

#[test]
fn refresh_and_conditional_provider_snapshots_round_trip() {
    inbound(json!({"type":"refresh_providers_snapshot_request","requestId":"global"}));
    let request = inbound(
        json!({"type":"refresh_providers_snapshot_request","requestId":"refresh",
        "cwd":"/repo","providers":["claude"]}),
    );
    assert_eq!(request_id(&request), Some("refresh"));
    assert!(matches!(
        request,
        SessionInboundMessage::RefreshProvidersSnapshot(_)
    ));
    assert!(matches!(
        outbound(json!({"type":"refresh_providers_snapshot_response",
        "payload":{"requestId":"refresh","acknowledged":true}})),
        SessionOutboundMessage::RefreshProvidersSnapshotResponse { .. }
    ));
    inbound(
        json!({"type":"get_providers_snapshot_request","requestId":"get","ifNoneMatch":"hash"}),
    );
    assert!(matches!(
        outbound(json!({"type":"get_providers_snapshot_response","payload":{
            "requestId":"get","entries":[],"snapshotHash":"hash","notModified":true,
            "generatedAt":"2026-01-01T00:00:00Z"
        }})),
        SessionOutboundMessage::GetProvidersSnapshotResponse { .. }
    ));
}
