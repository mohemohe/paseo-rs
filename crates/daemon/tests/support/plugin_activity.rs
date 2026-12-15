use super::{ClientWebSocket, send_session_message};
use serde_json::json;

// Owned sessions only receive the activity log accompanying an RPC error
// when they explicitly select it.
pub async fn subscribe(client: &mut ClientWebSocket) {
    send_session_message(
        client,
        json!({
            "type": "session.events.set_subscription.request",
            "requestId": "activity",
            "events": ["activity_log"],
        }),
    )
    .await;
}
