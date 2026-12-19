use paseo_protocol::binary_frames::*;
use paseo_protocol::*;
use serde_json::{Value, json};

fn inbound(message: Value) -> SessionInboundMessage {
    let input = json!({"type":"session","message":message});
    let decoded = decode_ws_inbound(&input.to_string()).unwrap();
    assert_eq!(serde_json::to_value(&decoded).unwrap(), input);
    let WSInboundMessage::Session { message } = decoded else {
        panic!()
    };
    message
}

fn outbound(message: Value) -> SessionOutboundMessage {
    let output = json!({"type":"session","message":message});
    let decoded = decode_ws_outbound(&output.to_string()).unwrap();
    assert_eq!(serde_json::to_value(&decoded).unwrap(), output);
    let WSOutboundMessage::Session { message } = decoded else {
        panic!()
    };
    message
}

fn inbound_fails(message: Value) {
    let input = json!({"type":"session","message":message});
    assert!(decode_ws_inbound(&input.to_string()).is_err(), "{input}");
}

fn outbound_fails(message: Value) {
    let output = json!({"type":"session","message":message});
    assert!(decode_ws_outbound(&output.to_string()).is_err(), "{output}");
}

#[test]
fn terminal_requests_roundtrip() {
    let cases = [
        (
            json!({"type":"list_terminals_request","cwd":"/w","workspaceId":"wks","requestId":"r"}),
            Some("r"),
        ),
        (
            json!({"type":"list_terminals_request","requestId":"r"}),
            Some("r"),
        ),
        (
            json!({"type":"subscribe_terminals_request","requestId":"r","cwd":"/w","workspaceId":"wks"}),
            Some("r"),
        ),
        (json!({"type":"subscribe_terminals_request"}), None),
        (
            json!({"type":"unsubscribe_terminals_request","cwd":"/w"}),
            None,
        ),
        (
            json!({"type":"create_terminal_request","cwd":"/w","workspaceId":"wks","name":"shell",
                "agentId":"a","command":"bash","args":["-l"],
                "defaultColors":{"foreground":"#fff","background":"#00000080","cursor":"#AbCdEf"},
                "size":{"rows":24,"cols":80},"requestId":"r"}),
            Some("r"),
        ),
        (
            json!({"type":"create_terminal_request","cwd":"/w","requestId":"r"}),
            Some("r"),
        ),
        (
            json!({"type":"terminal.rename.request","terminalId":"t","title":"T","requestId":"r"}),
            Some("r"),
        ),
        (
            json!({"type":"subscribe_terminal_request","terminalId":"t","requestId":"r"}),
            Some("r"),
        ),
        (
            json!({"type":"subscribe_terminal_request","terminalId":"t","requestId":"r",
                "restore":{"mode":"visible-snapshot","scrollbackLines":0,"size":{"rows":10,"cols":20}}}),
            Some("r"),
        ),
        (
            json!({"type":"subscribe_terminal_request","terminalId":"t","requestId":"r","restore":{"mode":"full-snapshot"}}),
            Some("r"),
        ),
        (
            json!({"type":"subscribe_terminal_request","terminalId":"t","requestId":"r","restore":{"mode":"live"}}),
            Some("r"),
        ),
        (
            json!({"type":"unsubscribe_terminal_request","terminalId":"t"}),
            None,
        ),
        (
            json!({"type":"kill_terminal_request","terminalId":"t","requestId":"r"}),
            Some("r"),
        ),
        (
            json!({"type":"capture_terminal_request","terminalId":"t","start":-5,"end":10,"stripAnsi":false,"requestId":"r"}),
            Some("r"),
        ),
    ];
    for (message, id) in cases {
        let decoded = inbound(message);
        assert_eq!(request_id(&decoded), id);
    }

    let SessionInboundMessage::SubscribeTerminal(payload) = inbound(
        json!({"type":"subscribe_terminal_request","terminalId":"t","requestId":"r","restore":{"mode":"visible-snapshot","scrollbackLines":3}}),
    ) else {
        panic!()
    };
    let restore = payload.restore.unwrap();
    assert_eq!(restore.mode, TerminalRestoreMode::VisibleSnapshot);
    assert_eq!(restore.scrollback_lines, Some(3));
    assert_eq!(restore.size, None);

    // `stripAnsi` defaults to true and is then emitted explicitly.
    let decoded = decode_ws_inbound(
        &json!({"type":"session","message":{"type":"capture_terminal_request","terminalId":"t","requestId":"r"}})
            .to_string(),
    )
    .unwrap();
    let WSInboundMessage::Session {
        message: SessionInboundMessage::CaptureTerminal(payload),
    } = &decoded
    else {
        panic!()
    };
    assert!(payload.strip_ansi);
    assert_eq!(payload.start, None);
    assert_eq!(
        serde_json::to_value(&decoded).unwrap()["message"],
        json!({"type":"capture_terminal_request","terminalId":"t","stripAnsi":true,"requestId":"r"})
    );

    for bad in [
        json!({"type":"list_terminals_request"}),
        json!({"type":"list_terminals_request","cwd":null,"requestId":"r"}),
        json!({"type":"create_terminal_request","requestId":"r"}),
        json!({"type":"create_terminal_request","cwd":"/w","requestId":"r","defaultColors":{"foreground":"white","background":"#000"}}),
        json!({"type":"create_terminal_request","cwd":"/w","requestId":"r","defaultColors":{"foreground":"#12345","background":"#000"}}),
        json!({"type":"create_terminal_request","cwd":"/w","requestId":"r","size":{"rows":0,"cols":80}}),
        json!({"type":"create_terminal_request","cwd":"/w","requestId":"r","size":{"rows":2.5,"cols":80}}),
        json!({"type":"subscribe_terminal_request","terminalId":"t","requestId":"r","restore":{"mode":"other"}}),
        json!({"type":"subscribe_terminal_request","terminalId":"t","requestId":"r","restore":{"mode":"live","scrollbackLines":-1}}),
        json!({"type":"capture_terminal_request","terminalId":"t","start":1.5,"requestId":"r"}),
        json!({"type":"capture_terminal_request","terminalId":"t","stripAnsi":null,"requestId":"r"}),
    ] {
        inbound_fails(bad);
    }
}

#[test]
fn terminal_input_union() {
    let messages = [
        json!({"type":"input","data":"ls\r"}),
        json!({"type":"resize","rows":24,"cols":80}),
        json!({"type":"resize","rows":24,"cols":80,"intent":"claim"}),
        json!({"type":"mouse","row":1,"col":2,"button":0,"action":"down"}),
        json!({"type":"mouse","row":1,"col":2,"button":0,"action":"move"}),
        json!({"type":"palette","defaultColors":{"foreground":"#ffffff","background":"#000000"}}),
        json!({"type":"palette","defaultColors":{"foreground":"#fff","background":"#000","cursor":"#f00"},"intent":"update"}),
    ];
    for message in messages {
        let decoded =
            inbound(json!({"type":"terminal_input","terminalId":"t","message":message.clone()}));
        assert_eq!(request_id(&decoded), None);
        let SessionInboundMessage::TerminalInput(payload) = decoded else {
            panic!()
        };
        assert_eq!(payload.terminal_id, "t");
        match (&payload.message, message["type"].as_str().unwrap()) {
            (TerminalClientMessage::Input { data }, "input") => assert_eq!(data, "ls\r"),
            (TerminalClientMessage::Resize { rows, cols, .. }, "resize") => {
                assert_eq!((*rows, *cols), (24, 80));
            }
            (TerminalClientMessage::Mouse { row, col, .. }, "mouse") => {
                assert_eq!((*row, *col), (1, 2));
            }
            (TerminalClientMessage::Palette { .. }, "palette") => {}
            other => panic!("{other:?}"),
        }
    }
    for bad in [
        json!({"type":"key","data":"x"}),
        json!({"type":"input"}),
        json!({"type":"resize","rows":24,"cols":80,"intent":"steal"}),
        json!({"type":"mouse","row":1,"col":2,"button":0,"action":"click"}),
        json!({"type":"palette","defaultColors":{"foreground":"#fff"}}),
    ] {
        inbound_fails(json!({"type":"terminal_input","terminalId":"t","message":bad}));
    }
}

#[test]
fn terminal_responses_roundtrip() {
    let info = json!({"createdAt":"2026-01-01T00:00:00.000Z","isScript":false,"id":"t","name":"shell",
        "cwd":"/w","workspaceId":"wks","title":"vim","activity":{"state":"working","attentionReason":null,"changedAt":1767225600000_i64}});
    let partial = json!({"id":"t2","name":"zsh","createdAt":null,"activity":null});
    let cases = [
        json!({"type":"list_terminals_response","payload":{"cwd":"/w","terminals":[info, partial],"requestId":"r"}}),
        json!({"type":"list_terminals_response","payload":{"terminals":[],"requestId":"r"}}),
        json!({"type":"terminals_changed","payload":{"subscriptionId":"s","requestId":"r","workspaceId":"wks","cwd":"/w","terminals":[partial]}}),
        json!({"type":"terminals_changed","payload":{"terminals":[]}}),
        json!({"type":"create_terminal_response","payload":{"terminal":info,"error":null,"requestId":"r"}}),
        json!({"type":"create_terminal_response","payload":{"terminal":null,"error":"boom","requestId":"r"}}),
        json!({"type":"terminal.rename.response","payload":{"requestId":"r","success":true,"error":null}}),
        json!({"type":"terminal.rename.response","payload":{"requestId":"r","success":false,"error":"nope"}}),
        json!({"type":"subscribe_terminal_response","payload":{"terminalId":"t","slot":0,"subscriptionId":"s","error":null,"requestId":"r"}}),
        json!({"type":"subscribe_terminal_response","payload":{"terminalId":"t","slot":255,"error":null,"requestId":"r"}}),
        json!({"type":"subscribe_terminal_response","payload":{"terminalId":"t","error":"Terminal not found","requestId":"r"}}),
        json!({"type":"kill_terminal_response","payload":{"terminalId":"t","success":true,"requestId":"r"}}),
        json!({"type":"capture_terminal_response","payload":{"terminalId":"t","lines":["$ ls","a"],"totalLines":2,"requestId":"r"}}),
        json!({"type":"terminal_stream_exit","payload":{"subscriptionId":"s","terminalId":"t","error":"lost"}}),
        json!({"type":"terminal_stream_exit","payload":{"terminalId":"t"}}),
    ];
    for message in cases {
        outbound(message);
    }

    let SessionOutboundMessage::SubscribeTerminalResponse { payload } = outbound(
        json!({"type":"subscribe_terminal_response","payload":{"terminalId":"t","slot":7,"error":null,"requestId":"r"}}),
    ) else {
        panic!()
    };
    let SubscribeTerminalResponsePayload::Success(success) = *payload else {
        panic!()
    };
    assert_eq!(success.slot, 7);
    let SessionOutboundMessage::SubscribeTerminalResponse { payload } = outbound(
        json!({"type":"subscribe_terminal_response","payload":{"terminalId":"t","error":"x","requestId":"r"}}),
    ) else {
        panic!()
    };
    assert!(matches!(
        *payload,
        SubscribeTerminalResponsePayload::Failure(_)
    ));
    assert_eq!(payload.request_id(), "r");

    for bad in [
        json!({"type":"subscribe_terminal_response","payload":{"terminalId":"t","slot":256,"error":null,"requestId":"r"}}),
        json!({"type":"subscribe_terminal_response","payload":{"terminalId":"t","slot":1,"requestId":"r"}}),
        json!({"type":"subscribe_terminal_response","payload":{"terminalId":"t","error":null,"requestId":"r"}}),
        json!({"type":"create_terminal_response","payload":{"error":null,"requestId":"r"}}),
        json!({"type":"create_terminal_response","payload":{"terminal":{"id":"t","name":"n"},"error":null,"requestId":"r"}}),
        json!({"type":"capture_terminal_response","payload":{"terminalId":"t","lines":[],"totalLines":-1,"requestId":"r"}}),
    ] {
        outbound_fails(bad);
    }
}

#[test]
fn terminal_activity_catches_unknown_values() {
    let SessionOutboundMessage::TerminalsChanged { payload } = decode_outbound_message(
        json!({"type":"terminals_changed","payload":{"terminals":[
            {"id":"a","name":"a","activity":{"state":"future","attentionReason":"later","changedAt":1}},
            {"id":"b","name":"b","activity":{"attentionReason":"needs_input","changedAt":2}},
            {"id":"c","name":"c","activity":{"state":"attention","changedAt":3}}
        ]}}),
    ) else {
        panic!()
    };
    let activity = |index: usize| {
        payload.terminals[index]
            .activity
            .as_value()
            .unwrap()
            .clone()
    };
    assert_eq!(activity(0).state, TerminalActivityState::Idle);
    assert!(activity(0).attention_reason.is_null());
    assert_eq!(activity(1).state, TerminalActivityState::Idle);
    assert_eq!(
        activity(1).attention_reason.as_value(),
        Some(&TerminalAttentionReason::NeedsInput)
    );
    assert_eq!(activity(2).state, TerminalActivityState::Attention);
    assert!(activity(2).attention_reason.is_missing());
}

fn decode_outbound_message(message: Value) -> SessionOutboundMessage {
    let WSOutboundMessage::Session { message } =
        decode_ws_outbound(&json!({"type":"session","message":message}).to_string()).unwrap()
    else {
        panic!()
    };
    message
}

#[test]
fn terminal_snapshot_frame() {
    let state = json!({
        "rows":2,"cols":3,
        "grid":[[{"char":"a","fg":1,"bg":16777215,"fgMode":1,"bgMode":2,"bold":true,"italic":false,
            "underline":true,"dim":false,"inverse":true,"strikethrough":false},{"char":" "}],[]],
        "scrollback":[[{"char":"z"}]],
        "cursor":{"row":1,"col":2,"hidden":false,"style":"bar","blink":true},
        "title":"t","gridWrapped":[true,false],"scrollbackWrapped":[false]
    });
    let bytes = serde_json::to_vec(&state).unwrap();
    let frame = encode_terminal_stream_frame(TerminalStreamOpcode::Snapshot, 3, &bytes);
    assert_eq!(&frame[..2], &[0x04, 3]);
    let decoded = decode_terminal_stream_frame(&frame).unwrap();
    let snapshot = decode_terminal_snapshot_payload(decoded.payload).unwrap();
    assert_eq!(snapshot.cursor.style, Some(TerminalCursorStyle::Bar));
    assert_eq!(
        serde_json::from_slice::<Value>(&encode_terminal_snapshot_payload(&snapshot)).unwrap(),
        state
    );
    let minimal = json!({"rows":1,"cols":1,"grid":[],"scrollback":[],"cursor":{"row":0,"col":0}});
    let snapshot = decode_terminal_snapshot_payload(minimal.to_string().as_bytes()).unwrap();
    assert_eq!(serde_json::to_value(&snapshot).unwrap(), minimal);
    assert_eq!(decode_terminal_snapshot_payload(br#"{"rows":1}"#), None);
}

#[test]
fn terminal_frames_upstream_vectors() {
    // encodeTerminalStreamFrame({ opcode: Input, slot: 2, payload: "ls\r" })
    assert_eq!(
        encode_terminal_stream_frame(TerminalStreamOpcode::Input, 2, b"ls\r"),
        b"\x02\x02ls\r"
    );
    let replay = encode_terminal_replay_metadata(&TerminalReplayMetadata {
        rows: 24,
        cols: 80,
        retained_history_lines: 100,
    });
    let frame = encode_terminal_stream_frame(TerminalStreamOpcode::ReplayBegin, 9, &replay);
    assert_eq!(
        frame,
        [
            &[0x06, 9][..],
            br#"{"rows":24,"cols":80,"retainedHistoryLines":100}"#
        ]
        .concat()
    );
    let decoded = decode_terminal_stream_frame(&frame).unwrap();
    assert_eq!(decoded.opcode, TerminalStreamOpcode::ReplayBegin);
    assert_eq!(
        decode_terminal_replay_metadata(decoded.payload)
            .unwrap()
            .retained_history_lines,
        100
    );
    // Plugin frames are not terminal frames and vice versa.
    assert_eq!(decode_terminal_stream_frame(b"\x20\x05sub-1"), None);
    assert!(decode_plugin_frame(&frame).is_err());
}
