use super::*;
use paseo_plugin_runtime::{
    LifecycleCapabilities, LifecycleReply, WorktreeManagerMethod as Method,
};

const BEFORE: &str = "worktree.create.before";
const AFTER: &str = "worktree.create.after";
const WAIT: Duration = Duration::from_secs(3);
const SOURCE: &str = r#"
export default server => {
  let path;
  const first = server.addHook("worktree.create.before", async ({request}, {paseo, signal}) => {
    signal.throwIfAborted();
    if (!paseo.agents || signal.aborted) throw Error("context");
    if (request.fail) throw Error("before failed");
    if (request.wait) return new Promise(resolve => { signal.onabort = () => resolve(); });
    if (request.hang) return new Promise(() => {});
    if (request.path) return {...request, path: request.path + "1"};
  });
  const second = server.addHook("worktree.create.before", ({request}) => {
    if (request.path) return {...request, path: request.path + "2"};
  });
  const after = server.addHook("worktree.create.after", async ({worktree}) => {
    path = worktree.path;
    first(); second(); after();
  });
  const unregister = server.registerWorktreeManager({
    async create(request, {signal}) {
      signal.throwIfAborted();
      if (request.claim) return {type:"created", path};
    },
    remove(input, {signal}) {
      if (input.wait) return new Promise(resolve => { signal.onabort = () => resolve({type:"removed"}); });
      unregister(); return {type:"removed"}; },
    restore({path}) { return {type:"restored", path}; }
  });
  return () => {};
};
"#;

#[test]
fn lifecycle_callbacks() {
    let runtime = PluginRuntime::start_bundle(manual_bundle(SOURCE)).unwrap();
    let caps = runtime.lifecycle_capabilities();
    assert_eq!(caps.hooks, [BEFORE, AFTER]);
    let manager = caps.worktree_manager.unwrap();
    assert!(manager.create && manager.remove && manager.restore);
    let before = |payload| runtime.invoke_hook(BEFORE, payload, WAIT);
    assert_eq!(
        before(json!({"path":"p"})).unwrap(),
        Some(json!({"path":"p12"}))
    );
    assert_eq!(before(json!({})).unwrap(), None);
    assert!(
        before(json!({"fail":true}))
            .unwrap_err()
            .to_string()
            .contains("before failed")
    );
    assert_eq!(
        runtime
            .invoke_hook(AFTER, json!({"worktree":{"path":"/new"}}), WAIT)
            .unwrap(),
        None
    );
    assert!(runtime.lifecycle_capabilities().hooks.is_empty());
    let call = |method, payload| {
        runtime
            .invoke_worktree_manager(method, payload, WAIT)
            .unwrap()
    };
    assert_eq!(call(Method::Create, json!({})), None);
    assert_eq!(
        call(Method::Create, json!({"claim":true})),
        Some(json!({"type":"created","path":"/new"}))
    );
    assert_eq!(
        call(Method::Restore, json!({"path":"/old"})),
        Some(json!({"type":"restored","path":"/old"}))
    );
    assert_eq!(
        call(Method::Remove, json!({})),
        Some(json!({"type":"removed"}))
    );
    assert_eq!(
        runtime.lifecycle_capabilities(),
        LifecycleCapabilities::default()
    );
}

#[test]
fn access_authenticators() {
    let runtime = PluginRuntime::start_bundle(manual_bundle(
        r#"
export default server => {
  const known = [];
  for (const value of [{}, { id: " ", authenticate() {} }, { id: "b" }]) {
    try { server.registerAccessAuthenticator(value); } catch (error) { known.push(error.message); }
  }
  server.registerAccessAuthenticator({ id: "b", authenticate() { throw new Error("down"); } });
  const remove = server.registerAccessAuthenticator({ id: " a ", authenticate(connection) {
    remove();
    return { type: "rejected", message: connection.host, known, expiresAt: undefined };
  } });
  try { server.registerAccessAuthenticator({ id: "a", authenticate() {} }); }
  catch (error) { known.push(error.message); }
  return () => {};
};
"#,
    ))
    .unwrap();
    let ids = || runtime.lifecycle_capabilities().access_authenticators;
    assert_eq!(ids(), ["a", "b"]);
    let ask = |id: &str| {
        let payload = json!({"authenticatorId": id, "connection": {"host": "h"}});
        runtime.invoke_hook("access.authenticate", payload, WAIT)
    };
    let incomplete = "Access authenticator must define an id and authenticate()";
    assert_eq!(
        ask("a").unwrap(),
        Some(json!({"type": "rejected", "message": "h", "known":
            [incomplete, incomplete, incomplete, "Duplicate access authenticator: a"]}))
    );
    assert_eq!(ids(), ["b"]);
    for (id, message) in [("a", "Unknown access authenticator: a"), ("b", "down")] {
        let error = ask(id).unwrap_err().to_string();
        assert!(error.contains(message), "{error}");
    }
}

#[test]
fn lifecycle_errors() {
    let runtime = PluginRuntime::start_bundle(manual_bundle(SOURCE)).unwrap();
    assert!(
        runtime
            .invoke_hook(BEFORE, json!({"hang":true}), Duration::from_millis(50))
            .unwrap_err()
            .to_string()
            .contains("timed out")
    );
    let unsupported = PluginRuntime::start_bundle(manual_bundle(
        r#"export default server => { server.addHook("unknown.hook", () => {}); return () => {}; }"#,
    )).unwrap_err();
    assert!(
        unsupported.to_string().contains("Unknown lifecycle hook"),
        "{unsupported}"
    );
    let error = PluginRuntime::start_bundle(manual_bundle(
        r#"
        export default server => {
            server.registerWorktreeManager({create() {}});
            server.registerWorktreeManager({create() {}});
            return () => {};
        };
    "#,
    ))
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Plugin already registered a worktree manager"),
        "{error}"
    );
}

#[test]
fn lifecycle_jsonl() {
    let mut child = Command::new(plugin_host())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    write_host_command(
        &mut stdin,
        &PluginHostCommand::initialize("local-example", manual_bundle(SOURCE)),
    );
    let PluginHostEvent::Ready { lifecycle, .. } = read_host_event(&mut stdout) else {
        panic!()
    };
    assert_eq!(lifecycle.hooks, [BEFORE, AFTER]);
    for command in [
        PluginHostCommand::Hook {
            request_id: 8,
            name: BEFORE.into(),
            payload: json!({"wait":true}),
        },
        PluginHostCommand::HookCancel { request_id: 8 },
        PluginHostCommand::WorktreeRemove {
            request_id: 9,
            payload: json!({"wait":true}),
        },
        PluginHostCommand::WorktreeCancel { request_id: 9 },
    ] {
        write_host_command(&mut stdin, &command);
    }
    for request_id in [8, 9] {
        assert_eq!(
            read_host_event(&mut stdout),
            PluginHostEvent::LifecycleCanceled { request_id }
        );
    }
    // Neither canceled promise may produce a result before the next reply.
    write_host_command(
        &mut stdin,
        &PluginHostCommand::Hook {
            request_id: 4,
            name: BEFORE.into(),
            payload: json!({"fail":true}),
        },
    );
    // Handler errors are also logged through the existing invocation path.
    let mut event = read_host_event(&mut stdout);
    while matches!(event, PluginHostEvent::Log { .. }) {
        event = read_host_event(&mut stdout);
    }
    assert_eq!(
        event,
        PluginHostEvent::LifecycleResult {
            request_id: 4,
            reply: LifecycleReply::Error("before failed".into()),
        }
    );
    write_host_command(
        &mut stdin,
        &PluginHostCommand::Hook {
            request_id: 1,
            name: AFTER.into(),
            payload: json!({"worktree":{"path":"/a"}}),
        },
    );
    for count in [1, 0] {
        let PluginHostEvent::LifecycleChanged { lifecycle } = read_host_event(&mut stdout) else {
            panic!()
        };
        assert_eq!(lifecycle.hooks.len(), count);
    }
    assert_eq!(
        read_host_event(&mut stdout),
        PluginHostEvent::LifecycleResult {
            request_id: 1,
            reply: LifecycleReply::Ok(None)
        }
    );
    write_host_command(
        &mut stdin,
        &PluginHostCommand::WorktreeCreate {
            request_id: 2,
            payload: json!({"claim":true}),
        },
    );
    assert_eq!(
        read_host_event(&mut stdout),
        PluginHostEvent::LifecycleResult {
            request_id: 2,
            reply: LifecycleReply::Ok(Some(json!({"type":"created","path":"/a"})))
        }
    );
    write_host_command(&mut stdin, &PluginHostCommand::Shutdown { request_id: 3 });
    assert!(child.wait().unwrap().success());
}

const CANCEL_SOURCE: &str = r#"
export default server => {
  const seen = [];
  let completed;
  async function wait(_, {signal}) {
    const event = await new Promise(resolve => signal.addEventListener("abort", resolve));
    seen.push([event.target === signal, signal.aborted, signal.reason.name, signal.reason.message]);
  }
  server.addHook("worktree.create.after", wait);
  server.addHook("worktree.create.after", () => seen.push("unexpected"));
  server.registerWorktreeManager({
    create(_, {signal}) { completed = signal; },
    remove: wait,
    restore() { return [completed.aborted, seen]; }
  });
  return () => {
    if (seen.some(row => row[3] === "Plugin is stopping")) throw Error("shutdown observed");
  };
};
"#;

#[test]
fn lifecycle_timeout_aborts_only_pending_handlers() {
    let runtime = PluginRuntime::start_bundle(manual_bundle(CANCEL_SOURCE)).unwrap();
    let short = Duration::from_millis(40);
    runtime
        .invoke_worktree_manager(Method::Create, json!({}), WAIT)
        .unwrap();
    for result in [
        runtime.invoke_hook(AFTER, json!({}), short),
        runtime.invoke_worktree_manager(Method::Remove, json!({}), short),
    ] {
        assert!(result.unwrap_err().to_string().contains("timed out"));
    }
    assert_eq!(
        runtime
            .invoke_worktree_manager(Method::Restore, json!({}), WAIT)
            .unwrap(),
        Some(json!([
            false,
            [
                [true, true, "AbortError", "This operation was aborted"],
                [true, true, "Error", "Worktree request canceled"]
            ]
        ]))
    );
}

#[test]
fn lifecycle_shutdown_aborts_manager_before_cleanup() {
    use paseo_plugin_runtime::LifecycleTarget;
    let runtime = PluginRuntime::start_bundle(manual_bundle(CANCEL_SOURCE)).unwrap();
    runtime
        .enqueue_lifecycle(
            7,
            LifecycleTarget::Manager(Method::Remove),
            json!({}),
            |_| {},
        )
        .unwrap();
    let report = runtime.shutdown().unwrap();
    assert!(
        report
            .cleanup_error
            .unwrap()
            .to_string()
            .contains("shutdown observed")
    );
}
