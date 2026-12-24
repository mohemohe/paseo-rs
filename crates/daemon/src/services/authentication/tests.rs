use futures_util::FutureExt;
use tokio::sync::Notify;

use super::*;

/// A source whose calls the test answers. Its status is what the test sets.
#[derive(Default)]
struct Port {
    status: Mutex<Value>,
    calls: Mutex<Vec<(Operation, oneshot::Sender<Option<Value>>)>>,
    called: Notify,
    cancelled: Mutex<Vec<String>>,
}

impl SourcePort for Port {
    fn call(&self, operation: Operation, _: Value) -> BoxFuture<'static, Option<Value>> {
        if operation == Operation::Status {
            let status = self.status.lock().unwrap().clone();
            return async move { Some(status) }.boxed();
        }
        let (reply, answer) = oneshot::channel();
        self.calls.lock().unwrap().push((operation, reply));
        self.called.notify_one();
        async move { answer.await.ok().flatten() }.boxed()
    }

    fn cancel(&self, attempt_id: &str) {
        self.cancelled.lock().unwrap().push(attempt_id.to_owned());
    }
}

impl Port {
    fn answer(&self, operation: Operation, answer: Option<Value>) {
        let (own, reply) = self.calls.lock().unwrap().remove(0);
        assert_eq!(own, operation);
        let _ = reply.send(answer);
    }
}

fn missing() -> Value {
    json!({"status": "sign_in_required", "reason": "missing"})
}

fn plugin(id: &str) -> PluginRun {
    PluginRun {
        id: id.into(),
        instance: 1,
    }
}

fn metadata(id: &str) -> AuthSourceMetadata {
    serde_json::from_value(json!({
        "id": id, "label": "Fixture", "credentialType": "fixture.v1", "supportsRevoke": true,
        "methods": [{"id": "key", "label": "Key"}],
    }))
    .unwrap()
}

fn register(
    host: &AuthenticationService,
    id: &str,
    status: Value,
    binding: Option<&str>,
) -> Arc<Port> {
    let port = Arc::new(Port {
        status: Mutex::new(status),
        ..Port::default()
    });
    let own = Arc::clone(&port);
    host.register(&plugin(id), metadata(id), binding.map(str::to_owned), own)
        .unwrap();
    port
}

fn acquire(id: &str, credential_type: &str, force_refresh: bool) -> AcquireRequest {
    AcquireRequest {
        source_id: id.into(),
        credential_type: credential_type.into(),
        force_refresh,
    }
}

fn ask(label: &str) -> Value {
    json!({"message": label, "actions": [], "input": {"label": label, "secret": true}})
}

fn get(host: &AuthenticationService, id: &str) -> AuthAttempt {
    host.observe("owner", id).unwrap().0
}

/// The attempt once it is in `state`.
async fn wait(host: &AuthenticationService, id: &str, state: AuthAttemptState) -> AuthAttempt {
    let (mut attempt, mut updates) = host.observe("owner", id).unwrap();
    while attempt.state != state {
        let next = tokio::time::timeout(Duration::from_secs(10), updates.recv()).await;
        attempt = next.expect("the attempt changes").unwrap();
    }
    attempt
}

async fn wait_status(host: &AuthenticationService, id: &str, status: Value) {
    let mut changes = host.changes();
    loop {
        let sources = host.list();
        let source = sources.iter().find(|source| source.metadata.id == id);
        if serde_json::to_value(&source.unwrap().status).unwrap() == status {
            return;
        }
        let next = tokio::time::timeout(Duration::from_secs(10), changes.recv()).await;
        next.unwrap_or_else(|_| panic!("{status} does not come: {sources:?}"));
    }
}

#[tokio::test]
async fn only_the_owner_answers_the_current_prompt() {
    let host = AuthenticationService::default();
    let port = register(&host, "fixture", missing(), None);
    let run = plugin("fixture");
    assert!(
        host.start("owner", "fixture", "other", false)
            .unwrap_err()
            .contains("Unknown")
    );
    let id = host.start("owner", "fixture", "key", false).unwrap().id;
    assert_eq!(host.start("owner", "fixture", "key", false).unwrap().id, id);
    assert_eq!(
        host.start("other", "fixture", "key", false).unwrap_err(),
        BUSY
    );
    assert!(host.cancel("other", &id).is_err());

    let first = host.request_input(&run, &id, ask("First")).unwrap();
    let first_prompt = get(&host, &id).prompt.unwrap();
    let second = host.request_input(&run, &id, ask("Second")).unwrap();
    assert!(first.await.is_err(), "another prompt ends the first");
    let prompt = get(&host, &id).prompt.unwrap();
    let stale = host.input("owner", &id, &first_prompt.id, "stale".into());
    assert!(stale.unwrap_err().contains("stale"));
    assert!(
        host.input("other", &id, &prompt.id, "theirs".into())
            .unwrap_err()
            .contains("unavailable")
    );
    let answered = host
        .input("owner", &id, &prompt.id, "secret".into())
        .unwrap();
    assert_eq!(answered.state, AuthAttemptState::Waiting);
    assert_eq!(answered.prompt, None);
    assert_eq!(answered.step.unwrap().message, "Second");
    assert_eq!(second.await.as_deref(), Ok("secret"));

    let link = |url: &str| json!({"message": "m", "actions": [{"type": "open_url", "url": url, "label": "l"}]});
    assert!(host.publish(&run, &id, link("file:///etc/passwd")).is_err());
    assert_eq!(
        host.publish(&plugin("other"), &id, link("https://example.org")),
        Err(INACTIVE.into())
    );
    host.publish(&run, &id, link("https://example.org"))
        .unwrap();

    let (outcome, attempt) = host.cancel("owner", &id).unwrap();
    assert_eq!(
        (outcome, attempt.state),
        (AuthCancelOutcome::Cancelled, AuthAttemptState::Cancelled)
    );
    assert_eq!(*port.cancelled.lock().unwrap(), std::slice::from_ref(&id));
    assert_eq!(host.admit_commit(&run, &id), Err(INACTIVE.into()));
    assert_eq!(
        host.cancel("owner", &id).unwrap().0,
        AuthCancelOutcome::Terminal
    );
}

#[tokio::test]
async fn a_save_is_final_and_errors_of_the_vendor_stay_private() {
    let host = AuthenticationService::default();
    let port = register(&host, "fixture", missing(), None);
    let run = plugin("fixture");
    let id = host.start("owner", "fixture", "key", false).unwrap().id;
    host.admit_commit(&run, &id).unwrap();
    assert_eq!(
        host.cancel("owner", &id).unwrap().0,
        AuthCancelOutcome::TooLate
    );
    assert_eq!(
        host.disconnect("other", "fixture", false).await,
        Err(BUSY.into())
    );
    assert_eq!(
        host.disconnect("owner", "fixture", false).await,
        Err(FINISHING.into())
    );
    port.answer(Operation::Authenticate, None);
    let failed = wait(&host, &id, AuthAttemptState::Failed).await;
    assert_eq!(
        failed.error.as_deref(),
        Some("Authentication failed; check source status and retry")
    );

    // What the plugin wrote for the person arrives, and only a save succeeds.
    for (answer, saves, error) in [
        (json!({"failure": "No keys"}), false, Some("No keys")),
        (
            Value::Null,
            false,
            Some("Authentication completed without saving"),
        ),
        (Value::Null, true, None),
    ] {
        let id = host.start("owner", "fixture", "key", false).unwrap().id;
        if saves {
            assert!(host.saved(&run, &id).is_err());
            host.admit_commit(&run, &id).unwrap();
            host.saved(&run, &id).unwrap();
            let connected = json!({"status": "connected", "accountLabel": "Ada"});
            *port.status.lock().unwrap() = connected;
        }
        port.answer(Operation::Authenticate, Some(answer));
        let state = match error {
            Some(_) => AuthAttemptState::Failed,
            None => AuthAttemptState::Succeeded,
        };
        assert_eq!(wait(&host, &id, state).await.error.as_deref(), error);
    }
    wait_status(
        &host,
        "fixture",
        json!({"status": "connected", "accountLabel": "Ada"}),
    )
    .await;
}

#[tokio::test]
async fn attempts_expire_and_are_forgotten() {
    let host = AuthenticationService::new(Options {
        probe: Duration::from_secs(30),
        attempt: Duration::from_millis(50),
        finalization: Duration::from_millis(50),
        retention: Duration::from_millis(200),
    });
    let port = register(&host, "fixture", missing(), None);
    let run = plugin("fixture");
    let id = host.start("owner", "fixture", "key", false).unwrap().id;
    let input = host.request_input(&run, &id, ask("Key")).unwrap();
    wait(&host, &id, AuthAttemptState::Expired).await;
    assert!(input.await.is_err());
    assert_eq!(*port.cancelled.lock().unwrap(), std::slice::from_ref(&id));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(host.observe("owner", &id).is_err());

    // One that saves stays until the plugin answers.
    let id = host.start("owner", "fixture", "key", false).unwrap().id;
    host.admit_commit(&run, &id).unwrap();
    let failed = wait(&host, &id, AuthAttemptState::Failed).await;
    assert!(failed.error.unwrap().contains("save timed out"));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        host.start("owner", "fixture", "key", false).unwrap_err(),
        FINISHING
    );
    port.answer(Operation::Authenticate, None);
    port.answer(Operation::Authenticate, Some(Value::Null));
    tokio::time::sleep(Duration::from_millis(400)).await;
    host.start("owner", "fixture", "key", false).unwrap();
}

#[tokio::test]
async fn credentials_go_to_who_knows_their_format() {
    let host = AuthenticationService::default();
    let port = register(&host, "fixture", missing(), None);
    let host = &host;
    let answered = |answer: Option<Value>| {
        let port = Arc::clone(&port);
        async move {
            let request = host.acquire("consumer", acquire("fixture", "fixture.v1", false));
            let answers = async {
                port.called.notified().await;
                port.answer(Operation::Acquire, answer);
            };
            tokio::join!(request, answers).0.unwrap()
        }
    };
    let credential = json!({"status": "available", "value": {"key": "k"}});
    assert_eq!(answered(Some(credential.clone())).await, credential);
    assert_eq!(answered(Some(missing())).await, missing());
    let old = json!({"status": "available", "value": 1, "expiresAt": "2020-01-01T00:00:00Z"});
    assert_eq!(answered(Some(old)).await["reason"], "expired");
    let failed = json!({"status": "error", "message": "Unable to acquire authentication"});
    assert_eq!(answered(None).await, failed);
    assert_eq!(answered(Some(json!({"status": "connected"}))).await, failed);

    let other = host.acquire("consumer", acquire("fixture", "other.v1", false));
    assert!(other.await.unwrap_err().contains("mismatch"));
    let unknown = host.acquire("consumer", acquire("unknown", "fixture.v1", false));
    assert_eq!(unknown.await, Ok(unavailable(UNAVAILABLE)));

    let request = host.acquire("consumer", acquire("fixture", "fixture.v1", false));
    let stopped = async {
        port.called.notified().await;
        host.unregister(&plugin("fixture"));
    };
    let (result, ()) = tokio::join!(request, stopped);
    assert_eq!(result, Ok(unavailable(UNAVAILABLE)));
    assert!(host.list().is_empty());
}

#[tokio::test]
async fn a_stopped_plugin_keeps_its_source_until_it_saved() {
    let host = AuthenticationService::default();
    let port = register(&host, "fixture", missing(), None);
    let duplicate = || {
        host.register(
            &plugin("other"),
            metadata("fixture"),
            None,
            Arc::new(Port::default()),
        )
        .unwrap_err()
    };
    assert!(duplicate().contains("Duplicate"));
    let id = host.start("owner", "fixture", "key", false).unwrap().id;
    host.admit_commit(&plugin("fixture"), &id).unwrap();
    host.unregister(&plugin("fixture"));
    let failed = get(&host, &id);
    assert_eq!(failed.state, AuthAttemptState::Failed);
    assert!(failed.error.unwrap().contains("source stopped"));
    assert_eq!(duplicate(), "Authentication is finishing");
    port.answer(Operation::Authenticate, None);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !host.lock().sources.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the source is forgotten");
    register(&host, "fixture", missing(), None);
}

#[tokio::test]
async fn sources_of_one_login_change_together() {
    let host = AuthenticationService::default();
    let first = register(&host, "first", missing(), Some("login"));
    let second = register(&host, "second", missing(), Some("login"));
    register(&host, "third", missing(), None);
    for id in ["first", "second", "third"] {
        wait_status(&host, id, missing()).await;
    }
    let attempt = host.start("owner", "first", "key", false).unwrap();
    assert_eq!(
        host.start("owner", "second", "key", false).unwrap_err(),
        BUSY
    );
    assert_eq!(
        host.disconnect("owner", "second", false).await,
        Err(BUSY.into())
    );
    host.start("owner", "third", "key", false).unwrap();
    host.cancel("owner", &attempt.id).unwrap();

    let connected = json!({"status": "connected"});
    *second.status.lock().unwrap() = connected.clone();
    *first.status.lock().unwrap() = connected.clone();
    assert!(host.changed_by(&plugin("other"), "first").is_err());
    host.changed_by(&plugin("first"), "first").unwrap();
    wait_status(&host, "second", connected).await;
}

#[tokio::test]
async fn revoking_keeps_the_login_when_it_fails() {
    let host = AuthenticationService::default();
    let port = register(&host, "fixture", missing(), None);
    for (revoke, answers, error) in [
        (
            true,
            vec![(Operation::Revoke, false)],
            Some("Unable to revoke authentication; local login retained"),
        ),
        (
            true,
            vec![(Operation::Revoke, true), (Operation::Disconnect, false)],
            Some(
                "Authentication was revoked, but the local login could not be cleared; disconnect to finish",
            ),
        ),
        (
            false,
            vec![(Operation::Disconnect, false)],
            Some("Unable to disconnect authentication"),
        ),
        (false, vec![(Operation::Disconnect, true)], None),
    ] {
        let respond = async {
            for (operation, works) in answers {
                port.called.notified().await;
                assert_eq!(
                    host.start("owner", "fixture", "key", false).unwrap_err(),
                    BUSY
                );
                port.answer(operation, works.then_some(Value::Null));
            }
        };
        let (result, ()) = tokio::join!(host.disconnect("owner", "fixture", revoke), respond);
        assert_eq!(result.err().as_deref(), error);
    }
}

#[tokio::test]
async fn a_connection_expires_by_itself() {
    let host = AuthenticationService::default();
    let at = iso(now() + 300).unwrap();
    let connected = json!({"status": "connected", "expiresAt": at});
    register(&host, "fixture", connected.clone(), None);
    wait_status(&host, "fixture", connected).await;
    let expired = json!({"status": "sign_in_required", "reason": "expired"});
    wait_status(&host, "fixture", expired).await;
}

#[tokio::test]
async fn a_source_that_hangs_fails_its_check() {
    struct Hangs;
    impl SourcePort for Hangs {
        fn call(&self, _: Operation, _: Value) -> BoxFuture<'static, Option<Value>> {
            std::future::pending().boxed()
        }
        fn cancel(&self, _: &str) {}
    }
    let host = AuthenticationService::new(Options {
        probe: Duration::from_millis(200),
        ..Options::default()
    });
    host.register(&plugin("hangs"), metadata("hangs"), None, Arc::new(Hangs))
        .unwrap();
    let checking = json!({"status": "unavailable", "message": "Checking authentication"});
    wait_status(&host, "hangs", checking).await;
    let failed = json!({"status": "error", "message": "Unable to check authentication"});
    wait_status(&host, "hangs", failed).await;
}
