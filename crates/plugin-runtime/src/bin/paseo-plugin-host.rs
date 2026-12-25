use base64::{engine::general_purpose::STANDARD, write::EncoderWriter};
use paseo_plugin_runtime::{
    LifecycleReply, LifecycleTarget, PLUGIN_HOST_PROTOCOL, PluginError, PluginHostCommand,
    PluginHostEvent, PluginHostEventSink, PluginLogSink, PluginLogStore, PluginOutput,
    PluginRuntime, WorktreeManagerMethod,
};
use std::io::{self, BufRead, BufWriter, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    let stdout = io::stdout();
    let writer = Arc::new(Mutex::new(stdout));
    // Keep reading even while JS blocks initialization, dispatch, or shutdown.
    // An abruptly terminated parent cannot run the supervisor's kill-on-drop.
    let (sender, lines) = mpsc::channel();
    thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            let failed = line.is_err();
            if sender.send(line).is_err() || failed {
                break;
            }
        }
        drop(sender);
        // Allow pipelined commands (including Shutdown) to drain on clean EOF,
        // but bound the lifetime of an orphan even if JS never returns.
        thread::sleep(Duration::from_secs(2));
        std::process::exit(1);
    });

    let Ok(first_line) = lines.recv() else {
        write_event(
            &writer,
            &PluginHostEvent::Error {
                request_id: None,
                error: PluginError::transport("plugin host stdin closed before initialize"),
            },
        );
        return 2;
    };
    let first_line = match first_line {
        Ok(line) => line,
        Err(error) => {
            write_event(
                &writer,
                &PluginHostEvent::Error {
                    request_id: None,
                    error: PluginError::transport(format!(
                        "failed to read initialize command: {error}"
                    )),
                },
            );
            return 2;
        }
    };
    let initialize = match serde_json::from_str::<PluginHostCommand>(&first_line) {
        Ok(command @ PluginHostCommand::Initialize { .. }) => command,
        Ok(_) => {
            write_protocol_error(&writer, "the first plugin-host command must be initialize");
            return 2;
        }
        Err(error) => {
            write_protocol_error(&writer, &format!("invalid initialize JSON: {error}"));
            return 2;
        }
    };

    let PluginHostCommand::Initialize {
        protocol,
        plugin_id,
        bundle,
        settings_directory,
        server_id,
    } = initialize
    else {
        unreachable!()
    };
    if bundle.requires_node {
        return run_node_host(&first_line, lines);
    }
    if protocol != PLUGIN_HOST_PROTOCOL {
        write_protocol_error(
            &writer,
            &format!(
                "unsupported plugin-host protocol {protocol:?}; expected {PLUGIN_HOST_PROTOCOL:?}"
            ),
        );
        return 2;
    }
    if plugin_id != bundle.plugin_id {
        write_protocol_error(
            &writer,
            &format!(
                "initialize plugin id {plugin_id:?} does not match bundle plugin id {:?}",
                bundle.plugin_id
            ),
        );
        return 2;
    }

    let log_writer = Arc::clone(&writer);
    let log_sink = PluginLogSink::from_handler(move |entry| {
        write_event(&log_writer, &PluginHostEvent::Log { entry });
    });
    let runtime = match PluginRuntime::start_bundle_with_settings(
        bundle,
        log_sink,
        PluginLogStore::default(),
        settings_directory,
    ) {
        Ok(runtime) => Arc::new(runtime),
        Err(error) => {
            write_event(
                &writer,
                &PluginHostEvent::Error {
                    request_id: None,
                    error,
                },
            );
            return 1;
        }
    };
    if let Some(server_id) = server_id
        && let Err(error) = runtime.set_server_id(server_id)
    {
        write_protocol_error(&writer, &error.to_string());
        return 1;
    }
    let timeline_writer = Arc::clone(&writer);
    if let Err(error) = runtime.set_timeline_sink(Arc::new(move |event| {
        write_event(&timeline_writer, event);
    })) {
        write_protocol_error(&writer, &error.to_string());
        return 1;
    }
    let lifecycle_writer = writer.clone();
    if let Err(error) =
        runtime.announce_lifecycle(Arc::new(move |event| write_event(&lifecycle_writer, event)))
    {
        write_protocol_error(&writer, &error.to_string());
        return 1;
    }

    let daemon_writer = Arc::clone(&writer);
    if let Err(error) = runtime.set_daemon_sink(Arc::new(move |event| {
        write_event(&daemon_writer, event);
    })) {
        write_protocol_error(&writer, &error.to_string());
        return 1;
    }

    let mut shutdown_request = None;
    for line in lines {
        let line = match line {
            Ok(line) => line,
            Err(error) => {
                write_protocol_error(&writer, &format!("failed to read command: {error}"));
                break;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let command = match serde_json::from_str::<PluginHostCommand>(&line) {
            Ok(command) => command,
            Err(error) => {
                write_event(
                    &writer,
                    &PluginHostEvent::Error {
                        request_id: None,
                        error: PluginError::transport(format!("invalid command JSON: {error}")),
                    },
                );
                continue;
            }
        };
        let invoke = |request_id, target, payload| {
            let output = writer.clone();
            let reply = move |result| {
                let reply = match result {
                    Ok(value) => LifecycleReply::Ok(value),
                    Err(PluginError::RpcHandler { message, .. }) => LifecycleReply::Error(message),
                    Err(error) => LifecycleReply::Error(error.to_string()),
                };
                write_event(
                    &output,
                    &PluginHostEvent::LifecycleResult { request_id, reply },
                );
            };
            if let Err(error) =
                runtime.enqueue_lifecycle(request_id, target, payload, reply.clone())
            {
                reply(Err(error));
            }
        };
        match command {
            PluginHostCommand::HookCancel { request_id }
            | PluginHostCommand::WorktreeCancel { request_id } => {
                let _ = runtime.cancel_lifecycle(request_id);
            }
            PluginHostCommand::Caller { caller } => {
                let _ = runtime.set_caller(caller);
            }
            PluginHostCommand::Hook {
                request_id,
                name,
                payload,
            } => invoke(request_id, LifecycleTarget::Hook(name), payload),
            PluginHostCommand::AgentOpen {
                request_id,
                payload,
            } => invoke(request_id, LifecycleTarget::AgentOpen, payload),
            PluginHostCommand::AgentToolCall {
                request_id,
                payload,
            } => invoke(request_id, LifecycleTarget::AgentToolCall, payload),
            PluginHostCommand::AgentToolDetach {
                request_id,
                payload,
            } => invoke(request_id, LifecycleTarget::AgentToolDetach, payload),
            PluginHostCommand::WorktreeCreate {
                request_id,
                payload,
            } => invoke(
                request_id,
                LifecycleTarget::Manager(WorktreeManagerMethod::Create),
                payload,
            ),
            PluginHostCommand::WorktreeRemove {
                request_id,
                payload,
            } => invoke(
                request_id,
                LifecycleTarget::Manager(WorktreeManagerMethod::Remove),
                payload,
            ),
            PluginHostCommand::WorktreeRestore {
                request_id,
                payload,
            } => invoke(
                request_id,
                LifecycleTarget::Manager(WorktreeManagerMethod::Restore),
                payload,
            ),

            PluginHostCommand::Initialize { .. } => write_event(
                &writer,
                &PluginHostEvent::Error {
                    request_id: None,
                    error: PluginError::transport("duplicate initialize command"),
                },
            ),
            PluginHostCommand::Invoke {
                request_id,
                method,
                input,
            } => {
                let output_writer = Arc::clone(&writer);
                if let Err(error) = runtime.enqueue_invocation(method, input, move |result| {
                    write_event(
                        &output_writer,
                        &PluginHostEvent::invocation(request_id, result),
                    );
                }) {
                    write_event(
                        &writer,
                        &PluginHostEvent::invocation(request_id, Err(error)),
                    );
                }
            }
            PluginHostCommand::Subscribe {
                request_id,
                method,
                input,
            } => subscribe(&runtime, &writer, request_id, &method, input),
            PluginHostCommand::NotificationSendResult { request_id, result } => {
                if let Err(error) = runtime.notification_send_result(request_id, result) {
                    write_protocol_error(&writer, &error.to_string());
                    break;
                }
            }
            PluginHostCommand::TimelineAppendResult { request_id, result } => {
                if let Err(error) = runtime.timeline_append_result(request_id, result) {
                    write_protocol_error(&writer, &error.to_string());
                    break;
                }
            }
            PluginHostCommand::TimelineRefetchResult { request_id, result } => {
                if let Err(error) = runtime.timeline_refetch_result(request_id, result) {
                    write_protocol_error(&writer, &error.to_string());
                    break;
                }
            }
            PluginHostCommand::AgentSendResult { request_id, result } => {
                if let Err(error) = runtime.agent_send_result(request_id, result) {
                    write_protocol_error(&writer, &error.to_string());
                    break;
                }
            }
            PluginHostCommand::RespondPermissionResult { request_id, result } => {
                if let Err(error) = runtime.respond_to_permission_result(request_id, result) {
                    write_protocol_error(&writer, &error.to_string());
                    break;
                }
            }
            PluginHostCommand::PaseoCallResult { request_id, result } => {
                if let Err(error) = runtime.paseo_call_result(request_id, result) {
                    write_protocol_error(&writer, &error.to_string());
                    break;
                }
            }
            PluginHostCommand::PaseoSubscribeResult {
                subscription_id,
                result,
            } => {
                if let Err(error) = runtime.paseo_subscribe_result(subscription_id, result) {
                    write_protocol_error(&writer, &error.to_string());
                    break;
                }
            }
            PluginHostCommand::PaseoEvent {
                subscription_id,
                event,
            } => {
                if let Err(error) = runtime.paseo_event(subscription_id, event) {
                    write_protocol_error(&writer, &error.to_string());
                    break;
                }
            }
            PluginHostCommand::PaseoSubscriptionClosed {
                subscription_id,
                error,
            } => {
                if let Err(error) = runtime.paseo_subscription_closed(subscription_id, error) {
                    write_protocol_error(&writer, &error.to_string());
                    break;
                }
            }
            PluginHostCommand::Release { subscription_id } => {
                if let Err(error) = runtime.release(subscription_id) {
                    write_event(
                        &writer,
                        &PluginHostEvent::Error {
                            request_id: None,
                            error,
                        },
                    );
                }
            }
            PluginHostCommand::Shutdown { request_id } => {
                shutdown_request = Some(request_id);
                break;
            }
            _ => {}
        }
    }

    let report = runtime.shutdown();

    if let Some(request_id) = shutdown_request {
        match report {
            Ok(report) => write_event(
                &writer,
                &PluginHostEvent::ShutdownComplete {
                    request_id,
                    cleanup_error: report.cleanup_error,
                },
            ),
            Err(error) => write_event(
                &writer,
                &PluginHostEvent::Error {
                    request_id: Some(request_id),
                    error,
                },
            ),
        }
    }
    0
}

/// Delegate a plugin that needs Node.js built-ins or the Node-side SDK to a
/// small embedded Node host. The host speaks the same JSON-lines protocol, so
/// the supervisor cannot tell the difference.
fn run_node_host(initialize_line: &str, lines: mpsc::Receiver<io::Result<String>>) -> i32 {
    let node = std::env::var_os("PASEO_NODE_BIN")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "node".into());
    let mut script = include_str!("../node_host.mjs").to_owned();
    script = script.replace(
        "/*__PASEO_FACTORY__*/",
        paseo_plugin_runtime::SERVER_PASEO_JS,
    );
    let script_path =
        std::env::temp_dir().join(format!("paseo-node-plugin-host-{}.mjs", std::process::id()));
    // `node_host.mjs` imports the ACP client from beside itself.
    let acp_path = initialize_line
        .contains("@getpaseo/plugin/server/acp")
        .then(|| {
            script_path.with_file_name(format!(
                "paseo-node-plugin-host-{}-acp.mjs",
                std::process::id()
            ))
        });
    let remove_scripts = || {
        let _ = std::fs::remove_file(&script_path);
        if let Some(path) = &acp_path {
            let _ = std::fs::remove_file(path);
        }
    };
    let written = std::fs::write(&script_path, script).and_then(|()| match &acp_path {
        Some(path) => std::fs::write(path, include_str!("../runtime/acp.mjs")),
        None => Ok(()),
    });
    if let Err(error) = written {
        remove_scripts();
        write_event(
            &Arc::new(Mutex::new(io::stdout())),
            &PluginHostEvent::Error {
                request_id: None,
                error: PluginError::transport(format!(
                    "failed to write Node plugin host script {}: {error}",
                    script_path.display()
                )),
            },
        );
        return 2;
    }
    let mut child = match std::process::Command::new(&node)
        .arg("--experimental-vm-modules")
        .arg("--no-warnings")
        .arg(&script_path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            remove_scripts();
            write_event(
                &Arc::new(Mutex::new(io::stdout())),
                &PluginHostEvent::Error {
                    request_id: None,
                    error: PluginError::transport(format!(
                        "failed to start Node plugin host with {}: {error}",
                        PathBuf::from(&node).display()
                    )),
                },
            );
            return 2;
        }
    };
    let stdout = child.stdout.take().expect("node stdout is piped");
    let copy_out = thread::spawn(move || {
        let mut stdout = stdout;
        let mut out = io::stdout();
        let _ = io::copy(&mut stdout, &mut out);
        let _ = out.flush();
    });
    let mut stdin = child.stdin.take().expect("node stdin is piped");
    if stdin
        .write_all(initialize_line.as_bytes())
        .and_then(|_| stdin.write_all(b"\n"))
        .and_then(|_| stdin.flush())
        .is_err()
    {
        let _ = child.kill();
        let _ = child.wait();
        let _ = copy_out.join();
        remove_scripts();
        return 1;
    }
    let writer = thread::spawn(move || {
        for line in lines {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            if stdin
                .write_all(line.as_bytes())
                .and_then(|_| stdin.write_all(b"\n"))
                .and_then(|_| stdin.flush())
                .is_err()
            {
                break;
            }
        }
    });
    let status = child.wait();
    drop(writer);
    let _ = copy_out.join();
    remove_scripts();
    match status {
        Ok(status) => status.code().unwrap_or(1),
        Err(_) => 1,
    }
}

fn subscribe(
    runtime: &PluginRuntime,
    writer: &Arc<Mutex<io::Stdout>>,
    request_id: u64,
    method: &str,
    input: Option<serde_json::Value>,
) {
    // The worker acknowledges successful setup before pumping push jobs.
    // Synchronous writes apply pipe backpressure to the producer itself.
    let sink: Arc<PluginHostEventSink> = {
        let writer = Arc::clone(writer);
        Arc::new(move |event| write_event(&writer, event))
    };
    let ack_writer = Arc::clone(writer);
    if let Err(error) = runtime.subscribe_with_ack(request_id, method, input, sink, move || {
        write_event(
            &ack_writer,
            &PluginHostEvent::Result {
                request_id,
                output: Some(serde_json::Value::Null),
            },
        );
    }) {
        write_event(
            writer,
            &PluginHostEvent::Error {
                request_id: Some(request_id),
                error,
            },
        );
    }
}

fn write_protocol_error(writer: &Arc<Mutex<io::Stdout>>, message: &str) {
    write_event(
        writer,
        &PluginHostEvent::Error {
            request_id: None,
            error: PluginError::transport(message),
        },
    );
}

fn write_event(writer: &Arc<Mutex<io::Stdout>>, event: &PluginHostEvent) {
    let mut writer = writer
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Err(error) = write_frame(&mut *writer, event) {
        // A truncated frame cannot be recovered on this JSON-lines pipe.
        // Exit so the supervisor closes all outstanding requests.
        eprintln!("failed to write plugin-host event: {error}");
        std::process::exit(1);
    }
}

// There is no pending push queue. Bound staging independently of stream and
// payload size, including binary events larger than the buffer.
const OUTPUT_BUFFER_BYTES: usize = 64 * 1024;

fn write_frame(writer: impl Write, event: &PluginHostEvent) -> io::Result<()> {
    let mut out = BufWriter::with_capacity(OUTPUT_BUFFER_BYTES, writer);
    if let PluginHostEvent::SubscriptionEvent {
        subscription_id,
        event: PluginOutput::Binary(bytes),
    } = event
    {
        // PluginOutput's ordinary serde implementation allocates the entire
        // base64 string. Stream the same JSON envelope in chunks instead.
        write!(
            out,
            r#"{{"type":"subscriptionEvent","subscription_id":{subscription_id},"bytes":""#
        )?;
        let mut encoder = EncoderWriter::new(&mut out, &STANDARD);
        encoder.write_all(bytes)?;
        encoder.finish()?.write_all(b"\"}")?;
    } else {
        serde_json::to_writer(&mut out, event)?;
    }
    out.write_all(b"\n")?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streamed_binary_frames_match_the_protocol() {
        for size in [0, 1, 2, 3, 256 * 1024] {
            let event = PluginHostEvent::SubscriptionEvent {
                subscription_id: u64::MAX,
                event: PluginOutput::Binary(vec![255; size]),
            };
            let mut frame = Vec::new();
            write_frame(&mut frame, &event).unwrap();
            assert_eq!(
                frame,
                format!("{}\n", serde_json::to_string(&event).unwrap()).as_bytes()
            );
        }
    }
}
