use super::*;

const ID: &str = "local-example";

fn controller() -> PluginRuntimeController {
    PluginRuntimeController {
        restart_backoff: Duration::from_millis(40),
        ..Default::default()
    }
}

fn process(controller: &PluginRuntimeController) -> Process {
    let states = controller.states.lock().unwrap();
    let Some(PluginRuntimeState::Running(RunningPlugin {
        runtime: Some(Worker::Process(process)),
        ..
    })) = states.get(ID)
    else {
        panic!("expected a supervised plugin host")
    };
    process.clone()
}

fn signal(pid: u32, signal: &str) -> bool {
    assert_ne!(pid, std::process::id());
    std::process::Command::new("kill")
        .args([signal, &pid.to_string()])
        .output()
        .unwrap()
        .status
        .success()
}

async fn wait_until(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("plugin supervisor did not reach the expected state");
}

async fn restarted(controller: &PluginRuntimeController, old: u32) -> u32 {
    let worker = process(controller);
    wait_until(|| worker.pid().is_some_and(|pid| pid != old)).await;
    assert!(!signal(old, "-0"), "old child must have been reaped");
    assert_eq!(controller.status(ID).status, PluginRuntimeStatus::Running);
    assert_eq!(controller.catalog().len(), 1);
    worker.pid().unwrap()
}

async fn start_busy(controller: &PluginRuntimeController) -> u32 {
    let plugin = tempfile::tempdir().unwrap();
    std::fs::write(
        plugin.path().join("paseo-plugin.json"),
        r#"{"id":"local-example","requirements":{"paseo":">=0.8.0"}}"#,
    )
    .unwrap();
    std::fs::write(
        plugin.path().join("index.server.ts"),
        r#"
        import { defineRpc } from "@getpaseo/plugin";
        import { z } from "zod";
        const increment = defineRpc({name: "increment", input: z.number(), output: z.number()});
        function slice(end) {
            for (let i = 0; i < 100000 && Date.now() < end; i++) {}
        }
        export default function contribute(server) {
            server.addHook("worktree.create.after", ({busy}, {signal}) => {
                if (busy) {
                    const end = Date.now() + 15000;
                    while (Date.now() < end) slice(end);
                }
                return new Promise(resolve => {
                    signal.onabort = () => { console.log(signal.reason.name); resolve(); };
                });
            });
            server.handle(increment, value => {
                if (value < 0) {
                    console.log("busy");
                    const end = Date.now() + 15000;
                    while (Date.now() < end) slice(end);
                }
                return value + 1;
            });
            return () => {};
        }
    "#,
    )
    .unwrap();
    controller.start(ID, plugin.path()).await.unwrap();
    // The temporary source directory disappears here. Restarts must reuse
    // the compiled bundle, including the original catalog and methods.
    process(controller).pid().unwrap()
}

async fn increment(controller: &PluginRuntimeController, value: i64) -> InvocationResult {
    controller.invoke(ID, "increment", Some(json!(value))).await
}

async fn busy(controller: &PluginRuntimeController) -> tokio::task::JoinHandle<InvocationResult> {
    let worker = controller.clone();
    let call = tokio::spawn(async move { increment(&worker, -1).await });
    wait_until(|| controller.logs(ID).iter().any(|e| e.message == "busy")).await;
    call
}

#[tokio::test]
async fn dropping_controller_reaps_busy_child_without_shutdown() {
    let controller = controller();
    let pid = start_busy(&controller).await;
    let call = busy(&controller).await;
    // Release the task's controller clone while JS is still executing.
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    assert!(signal(pid, "-0"));
    drop(controller);
    wait_until(|| !signal(pid, "-0")).await;
}

#[tokio::test]
async fn killed_child_logs_before_rejecting_pending_then_serves_rpc_again() {
    let controller = controller();
    let pid = start_busy(&controller).await;
    assert_eq!(
        increment(&controller, 41).await.unwrap(),
        PluginOutput::Json(Some(json!(42)))
    );
    let call = busy(&controller).await;
    assert!(signal(pid, "-KILL"));
    assert_eq!(
        call.await.unwrap().unwrap_err(),
        "Plugin process exited: local-example"
    );
    let logs = controller.logs(ID);
    assert!(
        logs.iter().any(|e| e.stream == PluginLogStream::Stderr
            && e.message.contains("Plugin process exited: local-example")
            && e.message.contains("signal")
            && e.message.contains("stderr tail:")),
        "{logs:?}"
    );
    restarted(&controller, pid).await;
    let (a, b) = tokio::join!(increment(&controller, 6), increment(&controller, 11));
    assert_eq!(a.unwrap(), PluginOutput::Json(Some(json!(7))));
    assert_eq!(b.unwrap(), PluginOutput::Json(Some(json!(12))));
    controller.stop_all().await;
}

#[tokio::test]
async fn crash_closes_subscriptions_and_late_release_cannot_abort_a_replacement() {
    let controller = controller();
    let fixture = crate::test_paths::manifest_dir().join("tests/fixtures/subscriptions");
    controller.start(ID, &fixture).await.unwrap();
    let pid = process(&controller).pid().unwrap();
    let (sink, events) = Events::channel(1024);
    let old = controller.subscribe(ID, "watch", None, sink).await.unwrap();
    assert!(!events.is_closed());
    assert!(signal(pid, "-KILL"));
    restarted(&controller, pid).await;
    assert!(events.is_closed(), "crash must end the old event stream");

    // Both subscriptions are the first request on their respective children.
    // An id reused after restart would allow this release to abort the new one.
    let (sink, events) = Events::channel(1024);
    let new = controller.subscribe(ID, "watch", None, sink).await.unwrap();
    drop(old);
    let stats = || controller.invoke(ID, "stats", Some(json!({})));
    assert_eq!(
        stats().await.unwrap(),
        PluginOutput::Json(Some(json!({ "aborted": "", "cleaned": 0 })))
    );
    assert!(!events.is_closed());
    drop(new);
    assert_eq!(
        stats().await.unwrap(),
        PluginOutput::Json(Some(json!({ "aborted": "undefined", "cleaned": 1 })))
    );
    assert!(events.is_closed());
    controller.stop_all().await;
}

#[tokio::test]
async fn idle_crashes_exhaust_three_restarts() {
    let controller = controller();
    let mut pid = start_busy(&controller).await;
    for _ in 0..3 {
        assert!(signal(pid, "-KILL"));
        pid = restarted(&controller, pid).await;
    }
    assert!(signal(pid, "-KILL"));
    let worker = process(&controller);
    wait_until(|| worker.finished()).await;
    assert!(worker.pid().is_none());
    assert!(!signal(pid, "-0"));
    assert_eq!(
        controller.status(ID),
        PluginRuntimeStatusSnapshot {
            status: PluginRuntimeStatus::Failed,
            error: Some("Plugin process exited: local-example".into()),
        }
    );
    assert!(controller.catalog().is_empty());
    assert_eq!(
        controller
            .logs(ID)
            .iter()
            .filter(|e| e.message == "[paseo] Plugin restarted")
            .count(),
        3
    );
    controller.stop_all().await;
}

#[tokio::test]
async fn lifecycle_timeout_only_restarts_a_blocked_host() {
    let controller = controller();
    let pid = start_busy(&controller).await;
    for busy in [false, true] {
        let worker = process(&controller);
        let result = tokio::task::spawn_blocking(move || {
            worker.invoke_worktree(
                ID,
                WorktreeCall::Hook("worktree.create.after"),
                json!({"busy": busy}),
                Duration::from_millis(200),
            )
        })
        .await
        .unwrap();
        assert_eq!(
            result.unwrap_err(),
            "Plugin RPC timed out: local-example.hook"
        );
        if busy {
            restarted(&controller, pid).await;
        } else {
            wait_until(|| {
                controller
                    .logs(ID)
                    .iter()
                    .any(|e| e.message == "AbortError")
            })
            .await;
            assert_eq!(
                increment(&controller, 1).await.unwrap(),
                PluginOutput::Json(Some(json!(2)))
            );
            assert_eq!(process(&controller).pid(), Some(pid));
        }
    }
    controller.stop_all().await;
}

#[tokio::test]
async fn timeout_kills_child_and_rejects_its_other_invocation() {
    let mut controller = controller();
    controller.rpc_timeout = Duration::from_millis(400);
    let pid = start_busy(&controller).await;
    let call = busy(&controller).await;
    let (timeout, peer) = tokio::join!(call, increment(&controller, 11));
    assert_eq!(
        timeout.unwrap().unwrap_err(),
        "Plugin RPC timed out: local-example.increment"
    );
    assert_eq!(peer.unwrap_err(), "Plugin process exited: local-example");
    restarted(&controller, pid).await;
    assert_eq!(
        increment(&controller, 1).await.unwrap(),
        PluginOutput::Json(Some(json!(2)))
    );
    controller.stop_all().await;
}

#[tokio::test]
async fn stop_during_backoff_cancels_restart_and_reload_uses_a_new_supervisor() {
    let mut controller = controller();
    controller.restart_backoff = Duration::from_millis(200);
    let pid = start_busy(&controller).await;
    let previous = process(&controller);
    assert!(signal(pid, "-KILL"));
    wait_until(|| previous.failure().is_some()).await;
    controller.stop(ID).await.unwrap();
    assert!(previous.finished());
    let pid = start_busy(&controller).await;
    let next = process(&controller);
    controller.stop(ID).await.unwrap();
    assert!(next.finished());
    assert!(!signal(pid, "-0"));
    assert_eq!(controller.status(ID).status, PluginRuntimeStatus::Stopped);
    assert!(
        !controller
            .logs(ID)
            .iter()
            .any(|e| e.message.contains("restarted"))
    );
}

#[tokio::test]
async fn shutdown_kills_and_reaps_busy_process_before_replacement() {
    let mut controller = controller();
    controller.shutdown_timeout = Duration::from_millis(200);
    let pid = start_busy(&controller).await;
    let call = busy(&controller).await;
    let old = process(&controller);
    let error = controller.stop(ID).await.unwrap_err();
    assert!(error.contains("shutdown timed out"), "{error}");
    assert_eq!(
        call.await.unwrap().unwrap_err(),
        "Plugin stopped: local-example"
    );
    start_busy(&controller).await;
    assert!(old.finished());
    assert!(!signal(pid, "-0"));
    assert!(controller.draining.lock().unwrap().is_empty());
    controller.stop_all().await;
}

#[tokio::test]
async fn queue_overflow_releases_worker_before_session_drains_events() {
    let controller = controller();
    let fixture = crate::test_paths::manifest_dir().join("tests/fixtures/subscriptions");
    controller.start(ID, &fixture).await.unwrap();
    // "mixed" consumes seven JSON bytes, then the three binary bytes overflow.
    let (sink, mut events) = Events::channel(9);
    let _release = controller
        .subscribe(ID, "watch", Some(json!("mixed")), sink)
        .await
        .unwrap();
    // The host acknowledges setup before sending its early pushes.
    tokio::time::timeout(Duration::from_secs(5), async {
        while !events.is_closed() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("supervisor did not close the overflowing route");
    assert_eq!(
        controller
            .invoke(ID, "stats", Some(json!({})))
            .await
            .unwrap(),
        PluginOutput::Json(Some(json!({ "aborted": "mixed", "cleaned": 1 })))
    );
    assert!(matches!(
        events.try_recv().unwrap().0,
        PluginHostEvent::SubscriptionEvent {
            event: PluginOutput::Json(_),
            ..
        }
    ));
    let PluginHostEvent::SubscriptionClosed {
        error: Some(error), ..
    } = events.try_recv().unwrap().0
    else {
        panic!("missing overflow error");
    };
    assert!(error.contains("queue limit"));
    controller.stop_all().await;
}
