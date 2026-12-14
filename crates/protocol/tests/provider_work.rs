use paseo_protocol::{WSInboundMessage, decode_ws_inbound, decode_ws_outbound, request_id};
use serde_json::json;

#[test]
fn provider_requests_round_trip() {
    for message in [
        json!({"type":"agent.provider_subagents.list.request","parentAgentId":"p","requestId":"r"}),
        json!({"type":"agent.provider_subagents.timeline.get.request","parentAgentId":"p","subagentId":"s","requestId":"r"}),
        json!({"type":"agent.provider_subagents.timeline.get.request","parentAgentId":"p","subagentId":"s","requestId":"r","direction":"before","limit":0,"cursor":{"epoch":"e","seq":2}}),
        json!({"type":"agent.detach.request","agentId":"p","requestId":"r"}),
        json!({"type":"agent.background_work.list.request","agentId":"p","requestId":"r"}),
        json!({"type":"agent.background_work.stop.request","agentId":"p","itemId":"i","stopToken":"token","requestId":"r"}),
    ] {
        let frame = json!({"type":"session","message":message});
        let decoded = decode_ws_inbound(&frame.to_string()).unwrap();
        let WSInboundMessage::Session { message } = &decoded else {
            panic!()
        };
        assert_eq!(request_id(message), Some("r"));
        assert_eq!(serde_json::to_value(decoded).unwrap(), frame);
    }
}

#[test]
fn provider_responses_and_pushes_round_trip() {
    let child = json!({"id":"s","parentAgentId":"p","provider":"claude","title":null,
        "description":null,"status":"canceled","createdAt":"now","updatedAt":"now","toolCallId":null});
    let item = json!({"type":"assistant_message","text":"done"});
    let task = json!({"id":"i","kind":"shell","description":null,"startedAt":"now","command":"pwd","canStop":true,"stopToken":"token"});
    for message in [
        json!({"type":"agent.provider_subagents.list.response","payload":{"requestId":"r","parentAgentId":"p","subagents":[child],"error":null}}),
        json!({"type":"agent.provider_subagents.timeline.get.response","payload":{
            "requestId":"r","parentAgentId":"p","subagentId":"s","provider":null,"direction":"tail","epoch":"e",
            "projection":"projected","startCursor":null,"endCursor":{"epoch":"e","seq":2},
            "reset":false,"staleCursor":false,"gap":false,"window":{"minSeq":1,"maxSeq":2,"nextSeq":3},
            "hasOlder":false,"hasNewer":false,"rows":[{"item":item,"timestamp":"now","seq":2,
            "seqStart":1,"seqEnd":2,"sourceSeqRanges":[{"startSeq":1,"endSeq":2}]}],"error":null}}),
        json!({"type":"agent.detach.response","payload":{"agentId":"p","requestId":"r","accepted":true,"error":null,"notice":null}}),
        json!({"type":"agent.background_work.list.response","payload":{"agentId":"p","requestId":"r","items":[task],"error":null}}),
        json!({"type":"agent.background_work.stop.response","payload":{"agentId":"p","requestId":"r","itemId":"i","error":null}}),
        json!({"type":"agent.background_work.update","payload":{"agentId":"p","items":[{"id":"i","kind":"unknown","description":null,"startedAt":"now"}]}}),
        json!({"type":"agent.provider_subagents.update","payload":{"kind":"upsert","subscriptionId":"sub","subagent":child}}),
        json!({"type":"agent.provider_subagents.update","payload":{"kind":"timeline","parentAgentId":"p","subagentId":"s","provider":"claude","item":item,"timestamp":"now","seq":1,"epoch":"e"}}),
        json!({"type":"agent.provider_subagents.update","payload":{"kind":"remove","parentAgentId":"p","subagentId":"s"}}),
    ] {
        let frame = json!({"type":"session","message":message});
        let decoded = decode_ws_outbound(&frame.to_string()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), frame);
    }
    for key in ["description", "title", "toolCallId"] {
        let mut invalid = child.clone();
        invalid.as_object_mut().unwrap().remove(key);
        assert!(
            serde_json::from_value::<paseo_protocol::ProviderSubagentDescriptor>(invalid).is_err()
        );
    }
}
