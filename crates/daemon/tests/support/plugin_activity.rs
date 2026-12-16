use serde_json::{Value, json};

// Owned sessions only receive the activity log accompanying an RPC error
// when they explicitly select it.
pub fn subscription() -> Value {
    json!({
        "type": "session.events.set_subscription.request",
        "requestId": "activity",
        "events": ["activity_log"],
    })
}
