use paseo_plugin_runtime::{
    InvocationDispatcher, PLUGIN_HOST_PROTOCOL, PluginError, PluginHostCommand, PluginHostEvent,
    PluginHostEventSink, PluginInvocationExecutor, PluginLogSink, PluginLogStore, PluginRuntime,
};
use std::io::{self, BufRead, Write};
use std::sync::{Arc, Mutex};

fn main() {
    std::process::exit(run());
}

fn run() -> i32 {
    let stdout = io::stdout();
    let writer = Arc::new(Mutex::new(stdout));
    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();

    let Some(first_line) = lines.next() else {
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
    } = initialize
    else {
        unreachable!()
    };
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
    let runtime = match PluginRuntime::start_bundle_with_log_sink(
        bundle,
        log_sink,
        PluginLogStore::default(),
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
    write_event(
        &writer,
        &PluginHostEvent::Ready {
            plugin_id: runtime.plugin_id().to_owned(),
            methods: runtime.methods(),
        },
    );

    let invocation_event_sink: Arc<PluginHostEventSink> = {
        let writer = Arc::clone(&writer);
        Arc::new(move |event: &PluginHostEvent| write_event(&writer, event))
    };
    let mut invocations = InvocationDispatcher::new(
        Arc::clone(&runtime) as Arc<dyn PluginInvocationExecutor>,
        invocation_event_sink,
    );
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
        match command {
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
            } => invocations.submit(request_id, method, input),
            PluginHostCommand::Shutdown { request_id } => {
                shutdown_request = Some(request_id);
                break;
            }
        }
    }

    invocations.drain();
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
    let line = match serde_json::to_string(event) {
        Ok(line) => line,
        Err(error) => {
            eprintln!("failed to serialize plugin-host event: {error}");
            return;
        }
    };
    let mut writer = writer
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Err(error) = writeln!(writer, "{line}").and_then(|_| writer.flush()) {
        eprintln!("failed to write plugin-host event: {error}");
    }
}
