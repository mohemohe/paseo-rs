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
    remove() { unregister(); return {type:"removed"}; },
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
        r#"export default server => { server.addHook("agent.open.before", () => {}); return () => {}; }"#,
    )).unwrap_err();
    assert!(
        unsupported
            .to_string()
            .contains("unsupported in the Boa server runtime")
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
