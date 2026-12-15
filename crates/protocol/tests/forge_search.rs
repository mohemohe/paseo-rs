use paseo_protocol::{SessionInboundMessage, SessionOutboundMessage, request_id};
use serde_json::{from_value, json, to_value};

#[test]
fn upstream_search_frames() {
    for (prefix, kind) in [
        ("forge.search.", "change_request"),
        ("github_search_", "pr"),
    ] {
        let mut frame = json!({"type":format!("{prefix}request"),"cwd":"/repo","query":"","limit":50,
            "kinds":["github-issue","github-pr","pr","issue","change_request"],"requestId":"s"});
        let msg: SessionInboundMessage = from_value(frame.clone()).unwrap();
        assert_eq!(request_id(&msg), Some("s"));
        assert_eq!(to_value(msg).unwrap(), frame);
        for limit in [json!(0), json!(51), json!(null), json!(1.5)] {
            frame["limit"] = limit;
            assert!(from_value::<SessionInboundMessage>(frame.clone()).is_err());
        }
        let mut reply = json!({"type":format!("{prefix}response"),"payload":{"items":[{
            "kind":kind,"forge":"github","number":1,"title":"test","url":"https://github.com/a/b/pull/1",
            "state":"OPEN","body":null,"labels":["ui"],"baseRefName":null,"headRefName":"topic",
            "projectPath":"a/b","updatedAt":"2026-01-01T00:00:00Z"}],
            "authState":"authenticated","error":null,"requestId":"s"}});
        if kind == "pr" {
            reply["payload"]["featuresEnabled"] = json!(true);
            reply["payload"]["githubFeaturesEnabled"] = json!(true);
        }
        let msg: SessionOutboundMessage = from_value(reply.clone()).unwrap();
        assert_eq!(to_value(msg).unwrap(), reply);
    }
}
