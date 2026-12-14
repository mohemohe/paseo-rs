use paseo_protocol::FetchAgentsRequestPayload;
use serde_json::json;

#[test]
fn agent_order_is_optional_and_closed() {
    for order in [None, Some("updated_at"), Some("attention")] {
        let mut wire = json!({"requestId":"r"});
        if let Some(order) = order {
            wire["order"] = json!(order);
        }
        let request: FetchAgentsRequestPayload = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(request).unwrap(), wire);
    }
    for order in [json!(null), json!("priority")] {
        let wire = json!({"requestId":"r","order":order});
        assert!(serde_json::from_value::<FetchAgentsRequestPayload>(wire).is_err());
    }
}
