use super::*;

#[test]
fn host_exits_on_stdin_eof_while_js_is_busy() {
    let compiled = compile_source(
        r#"
        export default function contribute() {
          console.log("busy");
          const end = Date.now() + 15000;
          function slice() {
            for (let i = 0; i < 100000 && Date.now() < end; i++) {}
          }
          while (Date.now() < end) slice();
          return () => {};
        }
        "#,
    );
    let bundle = RuntimePluginBundle::from_compiled(&compiled).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_paseo-plugin-host"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    write_host_command(
        &mut stdin,
        &PluginHostCommand::initialize("local-example", bundle),
    );
    assert!(matches!(
        read_host_event(&mut stdout),
        PluginHostEvent::Log { entry } if entry.message == "busy"
    ));
    drop(stdin);
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("orphaned plugin host survived stdin EOF");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn host_streams_each_awaited_push_before_the_handler_resumes() {
    let compiled = compile_source(
        r#"
        import { defineSubscription } from "@getpaseo/plugin";
        import { z } from "zod";
        const stream = defineSubscription({
          name: "stream", input: z.object({}), event: z.instanceof(Uint8Array)
        });
        export default function contribute(server) {
          server.handle(stream, async (_, { push }) => {
            const bytes = new Uint8Array(256 * 1024);
            for (let i = 0; i < 3; i++) {
              bytes[0] = i;
              await push(bytes);
              console.info("sent " + i);
            }
          });
          return () => {};
        }
        "#,
    );
    let bundle = RuntimePluginBundle::from_compiled(&compiled).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_paseo-plugin-host"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    for command in [
        PluginHostCommand::initialize("local-example", bundle),
        PluginHostCommand::Subscribe {
            request_id: 1,
            method: "stream".into(),
            input: Some(json!({})),
        },
        PluginHostCommand::Shutdown { request_id: 2 },
    ] {
        write_host_command(&mut stdin, &command);
    }
    drop(stdin);
    assert!(matches!(
        read_host_event(&mut stdout),
        PluginHostEvent::Ready { .. }
    ));
    assert_eq!(
        read_host_event(&mut stdout),
        PluginHostEvent::Result {
            request_id: 1,
            output: Some(Value::Null)
        }
    );
    // Logs go straight to stdout. Buffering pushes until setup finishes
    // would let these logs overtake both the acknowledgement and events.
    for i in 0..3 {
        assert!(matches!(
            read_host_event(&mut stdout),
            PluginHostEvent::SubscriptionEvent {
                subscription_id: 1, event: PluginOutput::Binary(bytes)
            } if bytes.len() == 256 * 1024 && bytes[0] == i
        ));
        assert!(matches!(
            read_host_event(&mut stdout),
            PluginHostEvent::Log { entry } if entry.message == format!("sent {i}")
        ));
    }
    assert_eq!(
        read_host_event(&mut stdout),
        PluginHostEvent::SubscriptionClosed {
            subscription_id: 1,
            error: None
        }
    );
    assert!(matches!(
        read_host_event(&mut stdout),
        PluginHostEvent::ShutdownComplete {
            request_id: 2,
            cleanup_error: None
        }
    ));
    assert!(child.wait().unwrap().success());
}
