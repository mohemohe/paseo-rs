use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use paseo_client::{ClientIdentity, DaemonClient, daemon_status_request};
use paseo_protocol::frame_transport::{deflate_raw, inflate_raw};
use paseo_protocol::{ClientType, SessionInboundMessage, SessionOutboundMessage};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::super::transport::{
    ClientWebSocket, bounded, connect_with_hello_message, receive_close, receive_text, send_json,
    shutdown_cleanly, start_test_daemon, valid_hello,
};

async fn check_server_info(socket: &mut ClientWebSocket) {
    let frame: Value = serde_json::from_str(&receive_text(socket).await).unwrap();
    let payload = &frame["message"]["payload"];
    assert_eq!(payload["status"], "server_info");
    assert_eq!(payload["features"]["binaryChunkingV1"], true);
    assert_eq!(payload["features"]["frameCodecs"], json!(["deflate-raw"]));
}

fn ping(id: &str) -> Value {
    json!({"type":"session", "message":{"type":"ping", "requestId":id}})
}

fn assert_pong(bytes: &[u8], id: &str) {
    let frame: Value = serde_json::from_slice(bytes).unwrap();
    assert_eq!(frame["message"]["type"], "pong");
    assert_eq!(frame["message"]["payload"]["requestId"], id);
}

async fn send_envelope(socket: &mut ClientWebSocket, flags: u8, body: &[u8]) {
    let mut frame = vec![0x31, 1, 0, flags];
    frame.extend_from_slice(body);
    bounded(socket.send(Message::binary(frame))).await.unwrap();
}

async fn receive_envelope(socket: &mut ClientWebSocket, flags: u8) -> Vec<u8> {
    let Message::Binary(frame) = bounded(socket.next()).await.unwrap().unwrap() else {
        panic!("expected binary envelope")
    };
    assert!(frame.len() <= 512 * 1024);
    assert_eq!(&frame[..4], &[0x31, 1, 0, flags]);
    frame[4..].to_vec()
}

#[tokio::test]
async fn compressed_and_three_part_requests_then_invalid_envelope() {
    let home = tempfile::tempdir().unwrap();
    let handle = start_test_daemon(&home).await;
    let mut hello = valid_hello();
    hello["capabilities"] = json!({"binary_chunking_v1":true,"frame_codecs":["deflate-raw"]});
    let mut socket = connect_with_hello_message(handle.local_addr(), hello).await;
    check_server_info(&mut socket).await;

    let id = "compressed".repeat(200);
    let body = deflate_raw(ping(&id).to_string().as_bytes());
    send_envelope(&mut socket, 7, &body).await;
    let response = receive_envelope(&mut socket, 7).await;
    assert_pong(&inflate_raw(&response, 4096).unwrap(), &id);

    let request = ping("chunks").to_string();
    let split = request.len() / 3;
    let bytes = request.as_bytes();
    send_envelope(&mut socket, 1, &bytes[..split]).await;
    send_envelope(&mut socket, 0, &bytes[split..2 * split]).await;
    send_envelope(&mut socket, 2, &bytes[2 * split..]).await;
    assert_pong(receive_text(&mut socket).await.as_bytes(), "chunks");

    // An END with no START is a transport error.
    send_envelope(&mut socket, 2, b"x").await;
    assert_eq!(
        receive_close(&mut socket).await,
        (1002, "Invalid frame transport".into())
    );
    shutdown_cleanly(handle).await;
}

// Ping echoes the request ID verbatim. A deterministic noisy prefix and a
// compressible tail exercise large replies without file service size limits.
fn large_id() -> String {
    let mut state = 1u32;
    let mut id = String::with_capacity(704 * 1024);
    for _ in 0..576 * 1024 {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        id.push(char::from(b'0' + (state & 63) as u8));
    }
    id.extend(std::iter::repeat_n('x', 128 * 1024));
    id
}

#[tokio::test]
async fn large_reply_respects_chunking_opt_in_and_daemon_frame_limit() {
    let home = tempfile::tempdir().unwrap();
    let handle = start_test_daemon(&home).await;
    let id = large_id();
    let mut hello = valid_hello();
    hello["capabilities"] = json!({"binary_chunking_v1":true});
    let mut socket = connect_with_hello_message(handle.local_addr(), hello).await;
    check_server_info(&mut socket).await;
    send_json(&mut socket, ping(&id)).await;
    let mut reply = receive_envelope(&mut socket, 1).await;
    reply.extend(receive_envelope(&mut socket, 2).await);
    assert_pong(&reply, &id);

    let mut plain = connect_with_hello_message(handle.local_addr(), valid_hello()).await;
    check_server_info(&mut plain).await;
    send_json(&mut plain, ping(&id)).await;
    assert_pong(receive_text(&mut plain).await.as_bytes(), &id);
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn shared_client_forced_codec_round_trips_large_reply() {
    let home = tempfile::tempdir().unwrap();
    let handle = start_test_daemon(&home).await;
    let mut identity = ClientIdentity::new(ClientType::Cli, "cli", "1.0.0", "framed-client");
    identity.frame_codecs = Some(vec!["deflate-raw".to_owned()]);
    let mut client = DaemonClient::connect(
        &handle.local_addr().to_string(),
        home.path(),
        Duration::from_secs(15),
        &identity,
    )
    .await
    .unwrap();
    let status = client
        .request(daemon_status_request("status", false), "status")
        .await
        .unwrap();
    assert!(matches!(
        status,
        SessionOutboundMessage::DaemonGetStatusResponse { .. }
    ));
    let id = large_id();
    let request = SessionInboundMessage::Ping {
        request_id: id.clone(),
        client_sent_at: None,
    };
    let SessionOutboundMessage::Pong { payload } = client.request(request, &id).await.unwrap()
    else {
        panic!("expected large pong")
    };
    assert_eq!(payload.request_id, id);
    client.close().await;
    shutdown_cleanly(handle).await;
}

#[tokio::test]
async fn authorized_legacy_chat_list_is_silent_and_connection_stays_usable() {
    let home = tempfile::tempdir().unwrap();
    let handle = start_test_daemon(&home).await;
    let mut socket = connect_with_hello_message(handle.local_addr(), valid_hello()).await;
    check_server_info(&mut socket).await;
    send_json(
        &mut socket,
        json!({"type":"session","message":{"type":"chat/list","requestId":"legacy"}}),
    )
    .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(150), socket.next())
            .await
            .is_err()
    );
    send_json(&mut socket, ping("after")).await;
    assert_pong(receive_text(&mut socket).await.as_bytes(), "after");
    shutdown_cleanly(handle).await;
}
