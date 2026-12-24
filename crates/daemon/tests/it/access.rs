//! Accounts, their devices, and who may connect.
use std::{fs, time::Duration};

use paseo_client::{ClientError, ClientIdentity, DaemonClient, new_request_id};
use paseo_core::auth::{bcrypt_hash, read_local_credential};
use paseo_core::device_key::DeviceKey;
use paseo_daemon::DaemonHandle;
use paseo_protocol::{
    AccessStatusGetRequest, ClientType, SessionInboundMessage, SessionOutboundMessage,
    device_auth_transcript,
};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::transport::{
    ClientWebSocket, bounded, connect_with_hello_message, receive_close, receive_text, send_json,
    shutdown_cleanly, start_test_daemon, valid_hello,
};

struct Device {
    _home: TempDir,
    key: DeviceKey,
    id: String,
}

impl Device {
    fn new(id: &str) -> Self {
        let home = tempfile::tempdir().unwrap();
        let key = DeviceKey::load_or_create(home.path()).unwrap();
        Self {
            _home: home,
            key,
            id: id.to_owned(),
        }
    }

    /// Sends a hello that names this device, and answers the challenge with `signer`'s key.
    async fn prove(&self, daemon: &DaemonHandle, extra: Value, signer: &Self) -> ClientWebSocket {
        let mut hello = valid_hello();
        hello["clientId"] = json!(self.id);
        hello["capabilities"] = json!({"device_auth":true,"evolvable_hello_rejection":true});
        hello["device"] = json!({
            "alg":"ed25519","publicKeyB64":self.key.public_key_b64(),"label":self.id
        });
        for (name, value) in extra.as_object().unwrap() {
            hello[name] = value.clone();
        }
        let mut socket = connect_with_hello_message(daemon.local_addr(), hello).await;
        let challenge = receive(&mut socket).await;
        assert_eq!(challenge["type"], "hello.challenge", "{challenge}");
        let text = |name: &str| challenge[name].as_str().unwrap().to_owned();
        let signed = device_auth_transcript(
            &text("serverId"),
            &text("daemonPublicKeyB64"),
            &text("nonce"),
        );
        send_json(
            &mut socket,
            json!({"type":"hello.proof","alg":"ed25519","signatureB64":signer.key.sign_b64(&signed)}),
        )
        .await;
        socket
    }

    /// The connection, and the account the daemon says it is.
    async fn admitted(&self, daemon: &DaemonHandle, extra: Value) -> (ClientWebSocket, Value) {
        let mut socket = self.prove(daemon, extra, self).await;
        let info = receive(&mut socket).await;
        let payload = &info["message"]["payload"];
        assert_eq!(payload["status"], "server_info", "{info}");
        (socket, payload.clone())
    }

    async fn refused(&self, daemon: &DaemonHandle, extra: Value) -> (String, String) {
        let mut socket = self.prove(daemon, extra, self).await;
        refusal(&mut socket).await
    }
}

/// The reason in `hello.rejected`, and that of the close.
async fn refusal(socket: &mut ClientWebSocket) -> (String, String) {
    let rejected = receive(socket).await;
    assert_eq!(rejected["type"], "hello.rejected", "{rejected}");
    let (code, close) = receive_close(socket).await;
    assert_eq!(code, 4401);
    (rejected["reason"].as_str().unwrap().to_owned(), close)
}

/// The next one the daemon sends by itself.
async fn server_info(socket: &mut ClientWebSocket) -> Value {
    bounded(async {
        loop {
            let frame = receive(socket).await;
            let payload = &frame["message"]["payload"];
            if payload["status"] == "server_info" {
                return payload.clone();
            }
        }
    })
    .await
}

async fn workspace_update(socket: &mut ClientWebSocket) -> Value {
    bounded(async {
        loop {
            let frame = receive(socket).await;
            if frame["message"]["type"] == "workspace_update" {
                return frame["message"]["payload"].clone();
            }
        }
    })
    .await
}

async fn receive(socket: &mut ClientWebSocket) -> Value {
    serde_json::from_str(&receive_text(socket).await).unwrap()
}

async fn local(daemon: &DaemonHandle, home: &TempDir) -> ClientWebSocket {
    let token = read_local_credential(home.path()).unwrap();
    let mut hello = valid_hello();
    hello["clientId"] = json!("local");
    hello["auth"] = json!({"kind":"localCredential","token":token});
    let mut socket = connect_with_hello_message(daemon.local_addr(), hello).await;
    let info = receive(&mut socket).await;
    let account = &info["message"]["payload"]["currentAccount"];
    assert_eq!(account["id"], "owner", "{info}");
    socket
}

/// The payload of the answer, which may be an `rpc_error`.
async fn call(socket: &mut ClientWebSocket, mut message: Value) -> Value {
    message["requestId"] = json!("call");
    send_json(socket, json!({"type":"session","message":message})).await;
    bounded(async {
        loop {
            let frame = receive(socket).await;
            if frame["message"]["payload"]["requestId"] == "call" {
                return frame["message"]["payload"].clone();
            }
        }
    })
    .await
}

async fn set_mode(socket: &mut ClientWebSocket, mode: &str) -> Value {
    let reply = call(
        socket,
        json!({"type":"access.policy.set.request","mode":mode}),
    )
    .await;
    assert_eq!(reply["policy"]["mode"], mode, "{reply}");
    reply
}

/// An invitation for a new account that may read and write, but manages nothing.
async fn invite(socket: &mut ClientWebSocket, label: &str) -> String {
    let reply = call(
        socket,
        json!({"type":"access.invitation.create.request","targetKind":"new_account",
            "targetLabel":label,"targetPermissions":["daemon.read","workspace.read"]}),
    )
    .await;
    reply["token"]
        .as_str()
        .unwrap_or_else(|| panic!("{reply}"))
        .to_owned()
}

#[tokio::test]
async fn an_invited_device_joins_and_leaves_with_its_account() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start_test_daemon(&home).await;
    let mut owner = local(&daemon, &home).await;

    // Whoever is in without an account goes when access control comes on.
    let stranger = Device::new("stranger");
    let (mut open, info) = stranger.admitted(&daemon, json!({})).await;
    assert_eq!(info["currentAccount"]["id"], "owner", "{info}");
    let reply = set_mode(&mut owner, "protected").await;
    assert_eq!(reply["disconnectedSessionCount"], 1, "{reply}");
    assert_eq!(
        receive_close(&mut open).await,
        (4401, "Authentication required".into())
    );
    assert_eq!(
        stranger.refused(&daemon, json!({})).await,
        ("auth_required".into(), "Authentication required".into())
    );

    let watched = call(
        &mut owner,
        json!({"type":"access.accounts.list.request","observe":true}),
    )
    .await;
    assert_eq!(watched["accounts"].as_array().unwrap().len(), 1);
    let token = invite(&mut owner, "Teammate").await;

    // Naming a device takes its key.
    let (phone, thief) = (Device::new("phone"), Device::new("thief"));
    let mut forged = phone.prove(&daemon, json!({"invite":token}), &thief).await;
    assert_eq!(refusal(&mut forged).await.0, "invalid_credential");

    let (mut member, info) = phone.admitted(&daemon, json!({"invite":token})).await;
    let account = info["currentAccount"].clone();
    assert_eq!(account["label"], "Teammate", "{info}");
    assert_eq!(
        info["permissions"],
        json!(["daemon.read", "workspace.read"])
    );
    let denied = call(
        &mut member,
        json!({"type":"access.policy.set.request","mode":"open"}),
    )
    .await;
    assert!(denied["error"].is_string(), "{denied}");

    let changed = bounded(async {
        loop {
            let frame = receive(&mut owner).await;
            let message = &frame["message"];
            if message["type"] == "access.accounts.changed"
                && message["payload"]["accounts"].as_array().unwrap().len() == 2
            {
                return message["payload"].clone();
            }
        }
    })
    .await;
    assert_eq!(changed["subscriptionId"], watched["subscriptionId"]);
    assert_eq!(changed["accounts"][1]["credentials"][0]["label"], "phone");

    // The invitation is spent, and the key alone signs in from now on.
    assert_eq!(
        stranger.refused(&daemon, json!({"invite":token})).await,
        ("invalid_invite".into(), "Invalid invite".into())
    );
    let list = json!({"type":"access.accounts.list.request"});
    let used = |listed: Value| listed["accounts"][1]["credentials"][0]["lastUsedAt"].clone();
    let before = used(call(&mut owner, list.clone()).await);
    tokio::time::sleep(Duration::from_millis(5)).await;
    let (mut again, info) = phone.admitted(&daemon, json!({"clientId":"phone-2"})).await;
    let after = used(call(&mut owner, list).await);
    assert!(
        before.as_str().unwrap() < after.as_str().unwrap(),
        "{after}"
    );
    assert_eq!(info["currentAccount"], account);

    // New permissions apply at once, also to what is open already.
    let watch = json!({"type":"fetch_workspaces_request","subscribe":{}});
    for socket in [&mut owner, &mut member] {
        call(socket, watch.clone()).await;
    }
    let updated = call(
        &mut owner,
        json!({"type":"access.account.update.request","accountId":account["id"],
            "permissions":["daemon.read"]}),
    )
    .await;
    assert_eq!(updated["account"]["permissions"], json!(["daemon.read"]));
    for socket in [&mut member, &mut again] {
        let info = server_info(socket).await;
        assert_eq!(info["permissions"], json!(["daemon.read"]), "{info}");
        assert_eq!(info["currentAccount"], account, "{info}");
        let denied = call(socket, json!({"type":"project.list.request"})).await;
        assert_eq!(denied["code"], "access_denied", "{denied}");
    }
    let list = json!({"type":"daemon.clients.list.request","includeInternal":true});
    let sessions = call(&mut owner, list).await;
    let mut sessions = sessions["sessions"].as_array().unwrap().iter();
    let own = sessions.find(|own| own["accountId"] == account["id"]);
    assert_eq!(own.unwrap()["permissions"], json!(["daemon.read"]));
    let work = tempfile::tempdir().unwrap();
    let source = json!({"kind":"directory","path":work.path()});
    let created = call(
        &mut owner,
        json!({"type":"workspace.create.request","source":source}),
    )
    .await;
    let workspace = created["workspace"]["id"].clone();
    let rename = |title: &str| json!({"type":"workspace.title.set.request","workspaceId":workspace,"title":title});
    call(&mut owner, rename("hidden")).await;
    while workspace_update(&mut owner).await["workspace"]["title"] != "hidden" {}
    send_json(&mut member, json!({"type":"ping"})).await;
    let mut heard = bounded(receive(&mut member)).await;
    while heard["type"] != "pong" {
        assert_ne!(heard["message"]["type"], "workspace_update", "{heard}");
        heard = bounded(receive(&mut member)).await;
    }
    call(
        &mut owner,
        json!({"type":"access.account.update.request","accountId":account["id"],
            "permissions":["daemon.read","workspace.read"]}),
    )
    .await;
    let info = server_info(&mut member).await;
    assert_eq!(
        info["permissions"],
        json!(["daemon.read", "workspace.read"])
    );
    let listed = call(&mut member, json!({"type":"project.list.request"})).await;
    assert_eq!(listed["projects"].as_array().unwrap().len(), 1, "{listed}");
    call(&mut owner, rename("shown")).await;
    let update = workspace_update(&mut member).await;
    assert_eq!(update["workspace"]["title"], "shown", "{update}");

    let revoked = call(
        &mut owner,
        json!({"type":"access.account.revoke.request","accountId":account["id"]}),
    )
    .await;
    assert_eq!(revoked["revoked"], true, "{revoked}");
    assert_eq!(
        receive_close(&mut member).await,
        (4401, "Account revoked".into())
    );
    assert_eq!(
        phone.refused(&daemon, json!({})).await,
        ("account_revoked".into(), "Account revoked".into())
    );
    shutdown_cleanly(daemon).await;
}

#[tokio::test]
async fn a_device_that_knew_the_password_stays_the_owner_without_it() {
    let home = tempfile::tempdir().unwrap();
    fs::write(
        home.path().join("config.json"),
        json!({"daemon":{"auth":{"password":bcrypt_hash("secret", 4).unwrap()}}}).to_string(),
    )
    .unwrap();
    let daemon = start_test_daemon(&home).await;
    let laptop = Device::new("laptop");
    let auth = json!({"auth":{"kind":"password","password":"secret"}});
    let (mut first, info) = laptop.admitted(&daemon, auth).await;
    assert_eq!(info["currentAccount"]["id"], "owner", "{info}");

    let mut owner = local(&daemon, &home).await;
    let removed = call(
        &mut owner,
        json!({"type":"daemon.auth.password.set.request","password":null}),
    )
    .await;
    assert_eq!(removed["passwordConfigured"], false, "{removed}");
    let (mut second, info) = laptop.admitted(&daemon, json!({"clientId":"second"})).await;
    assert_eq!(info["currentAccount"]["id"], "owner", "{info}");

    // Taking the device away ends what it runs.
    let listed = call(&mut owner, json!({"type":"access.accounts.list.request"})).await;
    let devices = listed["accounts"][0]["credentials"].as_array().unwrap();
    assert_eq!(devices.len(), 1, "{listed}");
    let revoked = call(
        &mut owner,
        json!({"type":"access.credential.revoke.request","credentialId":devices[0]["id"]}),
    )
    .await;
    assert_eq!(revoked["revoked"], true, "{revoked}");
    for socket in [&mut first, &mut second] {
        assert_eq!(
            receive_close(socket).await,
            (4401, "Credential revoked".into())
        );
    }
    shutdown_cleanly(daemon).await;
}

/// Opens a network tunnel for whoever is behind `socket`.
async fn tunnel(daemon: &DaemonHandle, socket: &mut ClientWebSocket) -> ClientWebSocket {
    let ticket = ticket(socket).await;
    let hello = json!({"type":"tunnel_hello","ticket":ticket});
    let mut tunnel = connect_with_hello_message(daemon.local_addr(), hello).await;
    assert_eq!(receive(&mut tunnel).await["type"], "tunnel_ready");
    tunnel
}

async fn ticket(socket: &mut ClientWebSocket) -> Value {
    let request = json!({"type":"network.tunnel.create_ticket.request"});
    call(socket, request).await["ticket"].clone()
}

#[tokio::test]
async fn tunnels_end_with_the_right_to_them() {
    let home = tempfile::tempdir().unwrap();
    fs::write(
        home.path().join("config.json"),
        json!({"daemon":{"auth":{"password":bcrypt_hash("secret", 4).unwrap()}}}).to_string(),
    )
    .unwrap();
    let daemon = start_test_daemon(&home).await;
    let mut owner = local(&daemon, &home).await;
    let ended = (4401, "Tunnel permission revoked".to_owned());
    let created = call(
        &mut owner,
        json!({"type":"access.invitation.create.request","targetKind":"new_account",
            "targetLabel":"Teammate",
            "targetPermissions":["daemon.read","workspace.read","workspace.write"]}),
    )
    .await;
    let phone = Device::new("phone");
    let invite = json!({"invite":created["token"]});
    let (mut member, info) = phone.admitted(&daemon, invite).await;
    let account = info["currentAccount"]["id"].clone();

    // Another name changes nothing, and neither does the end of the connection that asked.
    let mut kept = tunnel(&daemon, &mut member).await;
    let update = |permissions: Value| {
        json!({"type":"access.account.update.request","accountId":account,
            "label":"Renamed","permissions":permissions})
    };
    call(
        &mut owner,
        update(json!(["workspace.read", "workspace.write"])),
    )
    .await;
    drop(member);
    let (mut member, _) = phone.admitted(&daemon, json!({})).await;
    let unused = ticket(&mut member).await;
    send_json(&mut kept, json!("still open?")).await;
    let (code, reason) = receive_close(&mut kept).await;
    assert_ne!((code, reason), ended);

    let mut writing = tunnel(&daemon, &mut member).await;
    call(&mut owner, update(json!(["workspace.read"]))).await;
    assert_eq!(receive_close(&mut writing).await, ended);
    let hello = json!({"type":"tunnel_hello","ticket":unused});
    let mut late = connect_with_hello_message(daemon.local_addr(), hello).await;
    assert_eq!(receive(&mut late).await["code"], "invalid_ticket");

    // The owner's device signed in with the password.
    let laptop = Device::new("laptop");
    let auth = json!({"auth":{"kind":"password","password":"secret"}});
    let (mut session, _) = laptop.admitted(&daemon, auth.clone()).await;
    let mut open = tunnel(&daemon, &mut session).await;
    let sessions = call(&mut session, json!({"type":"daemon.clients.list.request"})).await;
    let mut all = sessions["sessions"].as_array().unwrap().iter();
    let current = all.find(|session| session["isCurrentSession"] == true);
    let current = current.unwrap_or_else(|| panic!("{sessions}"));
    assert_eq!(current["accountId"], "owner", "{current}");
    assert!(current["accountLabel"].is_string(), "{current}");
    assert!(
        current["credentialId"]
            .as_str()
            .unwrap()
            .starts_with("cred_"),
        "{current}"
    );
    let id = current["sessionId"].clone();
    let evicted = call(
        &mut owner,
        json!({"type":"access.session.evict.request","sessionId":id}),
    )
    .await;
    assert_eq!(evicted["evicted"], 1, "{evicted}");
    assert_eq!(receive_close(&mut open).await, ended);

    let (mut session, _) = laptop.admitted(&daemon, auth).await;
    let mut open = tunnel(&daemon, &mut session).await;
    let listed = call(&mut owner, json!({"type":"access.accounts.list.request"})).await;
    let credential = &listed["accounts"][0]["credentials"][0]["id"];
    call(
        &mut owner,
        json!({"type":"access.credential.revoke.request","credentialId":credential}),
    )
    .await;
    assert_eq!(receive_close(&mut open).await, ended);
    shutdown_cleanly(daemon).await;
}

async fn connect(listen: &str, home: &TempDir) -> Result<DaemonClient, ClientError> {
    let identity = ClientIdentity::new(ClientType::Cli, "cli", "1.0.0", "test-client-id");
    DaemonClient::connect(listen, home.path(), Duration::from_secs(10), &identity).await
}

async fn account(client: &mut DaemonClient) -> String {
    let request_id = new_request_id();
    let request = AccessStatusGetRequest {
        request_id: request_id.clone(),
    };
    let request = SessionInboundMessage::AccessStatusGet(Box::new(request));
    let reply = bounded(client.request(request, &request_id)).await.unwrap();
    let SessionOutboundMessage::AccessStatusGetResponse { payload } = reply else {
        panic!("{reply:?}");
    };
    payload.current_account.label
}

#[tokio::test]
async fn clients_join_through_a_link_and_then_sign_in_by_themselves() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start_test_daemon(&home).await;
    let mut owner = local(&daemon, &home).await;
    set_mode(&mut owner, "protected").await;
    let token = invite(&mut owner, "Teammate").await;

    let machine = tempfile::tempdir().unwrap();
    let address = format!("tcp://{}", daemon.local_addr());
    let Err(ClientError::Rejected { reason, .. }) = connect(&address, &machine).await else {
        panic!("a stranger was let in");
    };
    assert_eq!(reason, "auth_required");

    let link = format!("{address}?invite={token}");
    let mut client = connect(&link, &machine).await.unwrap();
    assert_eq!(account(&mut client).await, "Teammate");
    client.close().await;
    // The link keeps working on the device it let in.
    let (first, second) = tokio::join!(connect(&link, &machine), connect(&link, &machine));
    for client in [first, second] {
        let mut client = client.unwrap();
        assert_eq!(account(&mut client).await, "Teammate");
        client.close().await;
    }
    let mut client = connect(&address, &machine).await.unwrap();
    assert_eq!(account(&mut client).await, "Teammate");
    client.close().await;

    let other = tempfile::tempdir().unwrap();
    let Err(ClientError::Rejected { reason, .. }) = connect(&link, &other).await else {
        panic!("the invitation worked twice");
    };
    assert_eq!(reason, "invalid_invite");

    // Not even while the host lets everybody in without one.
    set_mode(&mut owner, "open").await;
    let Err(ClientError::Rejected { reason, .. }) = connect(&link, &other).await else {
        panic!("a used invitation passed for a valid one");
    };
    assert_eq!(reason, "invalid_invite");
    let mut client = connect(&link, &machine).await.unwrap();
    assert_eq!(account(&mut client).await, "Teammate");
    client.close().await;
    shutdown_cleanly(daemon).await;
}
