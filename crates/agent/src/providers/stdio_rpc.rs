//! Shared line-delimited JSON-RPC 2.0 and JSONL RPC child-process transports.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot};

use super::manifest::apply_merged_env;

const STDERR_TAIL_LIMIT: usize = 8192;
const MAX_LINE_BYTES: usize = 64 * 1024 * 1024;
const CLOSE_GRACE: Duration = Duration::from_secs(2);

/// Incoming message from a JSON-RPC 2.0 peer.
#[derive(Clone, Debug)]
pub enum JsonRpcIncoming {
    Notification {
        method: String,
        params: Value,
    },
    ServerRequest {
        id: Value,
        method: String,
        params: Value,
    },
    Exited {
        exit_code: Option<i32>,
        stderr: String,
    },
}

/// Outbound JSON-RPC 2.0 error returned by a peer or transport.
#[derive(Clone, Debug)]
pub struct JsonRpcError {
    pub code: Option<i64>,
    pub message: String,
    pub data: Option<Value>,
}

impl std::fmt::Display for JsonRpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for JsonRpcError {}

struct PendingMap<T> {
    map: Mutex<HashMap<String, oneshot::Sender<Result<T, JsonRpcError>>>>,
}

impl<T> Default for PendingMap<T> {
    fn default() -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
        }
    }
}

impl<T> PendingMap<T> {
    fn insert(&self, key: String, tx: oneshot::Sender<Result<T, JsonRpcError>>) {
        self.map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, tx);
    }

    fn take(&self, key: &str) -> Option<oneshot::Sender<Result<T, JsonRpcError>>> {
        self.map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key)
    }

    fn fail_all(&self, message: String) {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        for (_, tx) in map.drain() {
            let _ = tx.send(Err(JsonRpcError {
                code: None,
                message: message.clone(),
                data: None,
            }));
        }
    }
}

/// Bidirectional JSON-RPC 2.0 connection over a spawned child process's stdio.
pub struct JsonRpcProcess {
    stdin: Arc<tokio::sync::Mutex<Option<ChildStdin>>>,
    child: Mutex<Option<Child>>,
    next_id: AtomicU64,
    pending: Arc<PendingMap<Value>>,
    stderr_tail: Arc<Mutex<String>>,
    reader_task: Option<tokio::task::JoinHandle<()>>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    name: String,
}

impl JsonRpcProcess {
    pub fn spawn(
        name: impl Into<String>,
        executable: &Path,
        args: &[String],
        cwd: &Path,
        env: &BTreeMap<String, String>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<JsonRpcIncoming>), String> {
        let name = name.into();
        let mut cmd = Command::new(executable);
        crate::process::configure_background_command(&mut cmd);
        cmd.args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        apply_merged_env(&mut cmd, env);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn {name} ({}): {e}", executable.display()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| format!("{name} child did not expose stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("{name} child did not expose stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| format!("{name} child did not expose stderr"))?;

        let stderr_tail = Arc::new(Mutex::new(String::new()));
        let stderr_clone = stderr_tail.clone();
        let stderr_task = tokio::spawn(async move {
            let mut reader = stderr;
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let chunk = String::from_utf8_lossy(&buf[..n]);
                        let mut tail = stderr_clone.lock().unwrap_or_else(|e| e.into_inner());
                        tail.push_str(&chunk);
                        if tail.len() > STDERR_TAIL_LIMIT {
                            let drop_to = tail.len() - STDERR_TAIL_LIMIT;
                            let mut idx = drop_to;
                            while !tail.is_char_boundary(idx) && idx < tail.len() {
                                idx += 1;
                            }
                            tail.drain(..idx);
                        }
                    }
                }
            }
        });

        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel();
        let pending = Arc::new(PendingMap::default());
        let pending_clone = pending.clone();
        let stderr_for_exit = stderr_tail.clone();
        let name_for_reader = name.clone();
        let reader_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut line_buf = Vec::new();
            loop {
                line_buf.clear();
                match read_bounded_line(&mut reader, &mut line_buf, MAX_LINE_BYTES).await {
                    Ok(0) => break,
                    Ok(_) => {
                        let text = String::from_utf8_lossy(&line_buf);
                        let trimmed = text.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(frame) = serde_json::from_str::<Value>(trimmed) else {
                            continue;
                        };
                        if let Some(method) = frame.get("method").and_then(Value::as_str) {
                            let params = frame.get("params").cloned().unwrap_or(Value::Null);
                            if let Some(id) = frame.get("id").filter(|v| !v.is_null()) {
                                let _ = incoming_tx.send(JsonRpcIncoming::ServerRequest {
                                    id: id.clone(),
                                    method: method.to_owned(),
                                    params,
                                });
                            } else {
                                let _ = incoming_tx.send(JsonRpcIncoming::Notification {
                                    method: method.to_owned(),
                                    params,
                                });
                            }
                        } else if let Some(id) = frame.get("id") {
                            let key = id_key(id);
                            if let Some(tx) = pending_clone.take(&key) {
                                if let Some(err) = frame.get("error").filter(|v| !v.is_null()) {
                                    let message = err
                                        .get("message")
                                        .and_then(Value::as_str)
                                        .unwrap_or("RPC error")
                                        .to_owned();
                                    let code = err.get("code").and_then(Value::as_i64);
                                    let data = err.get("data").cloned();
                                    let _ = tx.send(Err(JsonRpcError {
                                        code,
                                        message,
                                        data,
                                    }));
                                } else {
                                    let result =
                                        frame.get("result").cloned().unwrap_or(Value::Null);
                                    let _ = tx.send(Ok(result));
                                }
                            }
                        }
                    }
                    Err(e) => {
                        let msg = format!("{name_for_reader} stdout error: {e}");
                        pending_clone.fail_all(msg.clone());
                        let _ = incoming_tx.send(JsonRpcIncoming::Exited {
                            exit_code: None,
                            stderr: msg,
                        });
                        return;
                    }
                }
            }
            let stderr = stderr_for_exit
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .trim()
                .to_owned();
            let msg = if stderr.is_empty() {
                format!("{name_for_reader} process exited")
            } else {
                format!("{name_for_reader} process exited: {stderr}")
            };
            pending_clone.fail_all(msg);
            let _ = incoming_tx.send(JsonRpcIncoming::Exited {
                exit_code: None,
                stderr,
            });
        });

        Ok((
            Self {
                stdin: Arc::new(tokio::sync::Mutex::new(Some(stdin))),
                child: Mutex::new(Some(child)),
                next_id: AtomicU64::new(1),
                pending,
                stderr_tail,
                reader_task: Some(reader_task),
                stderr_task: Some(stderr_task),
                name,
            },
            incoming_rx,
        ))
    }

    pub fn stderr_tail(&self) -> String {
        self.stderr_tail
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .trim()
            .to_owned()
    }

    async fn write_frame(&self, frame: &Value) -> Result<(), JsonRpcError> {
        let mut line = serde_json::to_vec(frame).map_err(|e| JsonRpcError {
            code: None,
            message: format!("Failed to encode {} frame: {e}", self.name),
            data: None,
        })?;
        line.push(b'\n');
        let mut guard = self.stdin.lock().await;
        let stdin = guard.as_mut().ok_or_else(|| JsonRpcError {
            code: None,
            message: format!("{} stdin is closed", self.name),
            data: None,
        })?;
        stdin.write_all(&line).await.map_err(|e| JsonRpcError {
            code: None,
            message: format!("Failed to write to {}: {e}", self.name),
            data: None,
        })?;
        stdin.flush().await.map_err(|e| JsonRpcError {
            code: None,
            message: format!("Failed to flush {}: {e}", self.name),
            data: None,
        })
    }

    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, JsonRpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let key = id.to_string();
        let (tx, rx) = oneshot::channel();
        self.pending.insert(key.clone(), tx);
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(err) = self.write_frame(&frame).await {
            self.pending.take(&key);
            return Err(err);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(JsonRpcError {
                code: None,
                message: format!("{} closed while waiting for {method}", self.name),
                data: None,
            }),
            Err(_) => {
                self.pending.take(&key);
                Err(JsonRpcError {
                    code: None,
                    message: format!("{} request `{method}` timed out", self.name),
                    data: None,
                })
            }
        }
    }

    pub async fn request_unbounded(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Value, JsonRpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let key = id.to_string();
        let (tx, rx) = oneshot::channel();
        self.pending.insert(key.clone(), tx);
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(err) = self.write_frame(&frame).await {
            self.pending.take(&key);
            return Err(err);
        }
        rx.await.map_err(|_| JsonRpcError {
            code: None,
            message: format!("{} closed while waiting for {method}", self.name),
            data: None,
        })?
    }

    /// Waits for the answer until `stop` resolves with a reason, which an MCP server is told.
    pub(super) async fn request_until(
        &self,
        method: &str,
        params: Value,
        stop: impl Future<Output = String>,
    ) -> Result<Value, JsonRpcError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let key = id.to_string();
        let (tx, rx) = oneshot::channel();
        self.pending.insert(key.clone(), tx);
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(err) = self.write_frame(&frame).await {
            self.pending.take(&key);
            return Err(err);
        }
        let error = |message| JsonRpcError {
            code: None,
            message,
            data: None,
        };
        tokio::select! {
            answer = rx => answer.unwrap_or_else(|_| {
                let name = &self.name;
                Err(error(format!("{name} closed while waiting for {method}")))
            }),
            reason = stop => {
                self.pending.take(&key);
                let params = json!({"requestId": id, "reason": reason});
                let _ = self.notify("notifications/cancelled", params).await;
                Err(error(reason))
            }
        }
    }

    pub(super) async fn send(&self, message: &Value) -> Result<(), JsonRpcError> {
        self.write_frame(message).await
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<(), JsonRpcError> {
        let frame = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.write_frame(&frame).await
    }

    pub async fn respond(&self, id: Value, result: Value) -> Result<(), JsonRpcError> {
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        });
        self.write_frame(&frame).await
    }

    pub async fn respond_error(
        &self,
        id: Value,
        code: i64,
        message: &str,
    ) -> Result<(), JsonRpcError> {
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message,
            },
        });
        self.write_frame(&frame).await
    }

    pub fn try_wait_exit(&self) -> Option<Option<i32>> {
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        child
            .as_mut()
            .and_then(|c| c.try_wait().ok().flatten())
            .map(|status| status.code())
    }

    pub async fn close(&self) {
        self.stdin.lock().await.take();
        let child = self.child.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut child) = child {
            match tokio::time::timeout(CLOSE_GRACE, child.wait()).await {
                Ok(_) => {}
                Err(_) => {
                    let _ = child.kill().await;
                    let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
                }
            }
        }
        if let Some(task) = &self.reader_task {
            task.abort();
        }
        if let Some(task) = &self.stderr_task {
            task.abort();
        }
    }
}

impl Drop for JsonRpcProcess {
    fn drop(&mut self) {
        if let Some(task) = self.reader_task.take() {
            task.abort();
        }
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}

/// Incoming event from a JSONL RPC peer (Pi / OMP).
#[derive(Clone, Debug)]
pub enum JsonlRpcIncoming {
    Event(Value),
    Exited {
        exit_code: Option<i32>,
        stderr: String,
    },
}

/// JSONL RPC connection used by Pi and OMP (`{ id: "req_N", type: "..." }`).
pub struct JsonlRpcProcess {
    stdin: Arc<tokio::sync::Mutex<Option<ChildStdin>>>,
    child: Mutex<Option<Child>>,
    next_id: AtomicU64,
    pending: Arc<PendingMap<Value>>,
    stderr_tail: Arc<Mutex<String>>,
    reader_task: Option<tokio::task::JoinHandle<()>>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    name: String,
}

impl JsonlRpcProcess {
    pub fn spawn(
        name: impl Into<String>,
        executable: &Path,
        args: &[String],
        cwd: &Path,
        env: &BTreeMap<String, String>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<JsonlRpcIncoming>), String> {
        let name = name.into();
        let mut cmd = Command::new(executable);
        crate::process::configure_background_command(&mut cmd);
        cmd.args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        apply_merged_env(&mut cmd, env);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn {name} ({}): {e}", executable.display()))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| format!("{name} child did not expose stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("{name} child did not expose stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| format!("{name} child did not expose stderr"))?;

        let stderr_tail = Arc::new(Mutex::new(String::new()));
        let stderr_clone = stderr_tail.clone();
        let stderr_task = tokio::spawn(async move {
            let mut reader = stderr;
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let chunk = String::from_utf8_lossy(&buf[..n]);
                        let mut tail = stderr_clone.lock().unwrap_or_else(|e| e.into_inner());
                        tail.push_str(&chunk);
                        if tail.len() > STDERR_TAIL_LIMIT {
                            let drop_to = tail.len() - STDERR_TAIL_LIMIT;
                            let mut idx = drop_to;
                            while !tail.is_char_boundary(idx) && idx < tail.len() {
                                idx += 1;
                            }
                            tail.drain(..idx);
                        }
                    }
                }
            }
        });

        let (incoming_tx, incoming_rx) = mpsc::unbounded_channel();
        let pending = Arc::new(PendingMap::default());
        let pending_clone = pending.clone();
        let stderr_for_exit = stderr_tail.clone();
        let name_for_reader = name.clone();
        let reader_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut line_buf = Vec::new();
            loop {
                line_buf.clear();
                match read_bounded_line(&mut reader, &mut line_buf, MAX_LINE_BYTES).await {
                    Ok(0) => break,
                    Ok(_) => {
                        let text = String::from_utf8_lossy(&line_buf);
                        let trimmed = text.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(frame) = serde_json::from_str::<Value>(trimmed) else {
                            continue;
                        };
                        if frame.get("type").and_then(Value::as_str) == Some("response")
                            && let Some(id) = frame.get("id").and_then(Value::as_str)
                            && let Some(tx) = pending_clone.take(id)
                        {
                            if frame.get("success").and_then(Value::as_bool) == Some(false) {
                                let message = frame
                                    .get("error")
                                    .and_then(Value::as_str)
                                    .unwrap_or("Command failed")
                                    .to_owned();
                                let _ = tx.send(Err(JsonRpcError {
                                    code: None,
                                    message,
                                    data: None,
                                }));
                            } else {
                                let data = frame.get("data").cloned().unwrap_or(Value::Null);
                                let _ = tx.send(Ok(data));
                            }
                            continue;
                        }
                        let _ = incoming_tx.send(JsonlRpcIncoming::Event(frame));
                    }
                    Err(e) => {
                        let msg = format!("{name_for_reader} stdout error: {e}");
                        pending_clone.fail_all(msg.clone());
                        let _ = incoming_tx.send(JsonlRpcIncoming::Exited {
                            exit_code: None,
                            stderr: msg,
                        });
                        return;
                    }
                }
            }
            let stderr = stderr_for_exit
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .trim()
                .to_owned();
            let msg = if stderr.is_empty() {
                format!("{name_for_reader} process exited")
            } else {
                format!("{name_for_reader} process exited: {stderr}")
            };
            pending_clone.fail_all(msg);
            let _ = incoming_tx.send(JsonlRpcIncoming::Exited {
                exit_code: None,
                stderr,
            });
        });

        Ok((
            Self {
                stdin: Arc::new(tokio::sync::Mutex::new(Some(stdin))),
                child: Mutex::new(Some(child)),
                next_id: AtomicU64::new(1),
                pending,
                stderr_tail,
                reader_task: Some(reader_task),
                stderr_task: Some(stderr_task),
                name,
            },
            incoming_rx,
        ))
    }

    pub fn stderr_tail(&self) -> String {
        self.stderr_tail
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .trim()
            .to_owned()
    }

    pub async fn send_raw(&self, frame: &Value) -> Result<(), JsonRpcError> {
        let mut line = serde_json::to_vec(frame).map_err(|e| JsonRpcError {
            code: None,
            message: format!("Failed to encode {} frame: {e}", self.name),
            data: None,
        })?;
        line.push(b'\n');
        let mut guard = self.stdin.lock().await;
        let stdin = guard.as_mut().ok_or_else(|| JsonRpcError {
            code: None,
            message: format!("{} stdin is closed", self.name),
            data: None,
        })?;
        stdin.write_all(&line).await.map_err(|e| JsonRpcError {
            code: None,
            message: format!("Failed to write to {}: {e}", self.name),
            data: None,
        })?;
        stdin.flush().await.map_err(|e| JsonRpcError {
            code: None,
            message: format!("Failed to flush {}: {e}", self.name),
            data: None,
        })
    }

    pub(crate) fn next_request_id(&self) -> String {
        format!("req_{}", self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    /// Sends a command under an id from [`Self::next_request_id`] and returns where its answer
    /// arrives, which can take as long as the command runs.
    pub(crate) async fn start_request(
        &self,
        id: &str,
        mut command: Value,
    ) -> Result<oneshot::Receiver<Result<Value, JsonRpcError>>, JsonRpcError> {
        let (tx, rx) = oneshot::channel();
        self.pending.insert(id.to_owned(), tx);
        if let Some(obj) = command.as_object_mut() {
            obj.insert("id".to_owned(), Value::String(id.to_owned()));
        }
        if let Err(err) = self.send_raw(&command).await {
            self.pending.take(id);
            return Err(err);
        }
        Ok(rx)
    }

    pub async fn request(&self, command: Value, timeout: Duration) -> Result<Value, JsonRpcError> {
        let id = self.next_request_id();
        let rx = self.start_request(&id, command).await?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(JsonRpcError {
                code: None,
                message: format!("{} closed while waiting for response", self.name),
                data: None,
            }),
            Err(_) => {
                self.pending.take(&id);
                Err(JsonRpcError {
                    code: None,
                    message: format!("{} request timed out", self.name),
                    data: None,
                })
            }
        }
    }

    pub fn try_wait_exit(&self) -> Option<Option<i32>> {
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        child
            .as_mut()
            .and_then(|c| c.try_wait().ok().flatten())
            .map(|status| status.code())
    }

    pub async fn close(&self) {
        self.stdin.lock().await.take();
        let child = self.child.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut child) = child {
            match tokio::time::timeout(CLOSE_GRACE, child.wait()).await {
                Ok(_) => {}
                Err(_) => {
                    let _ = child.kill().await;
                    let _ = tokio::time::timeout(Duration::from_secs(1), child.wait()).await;
                }
            }
        }
        if let Some(task) = &self.reader_task {
            task.abort();
        }
        if let Some(task) = &self.stderr_task {
            task.abort();
        }
    }
}

impl Drop for JsonlRpcProcess {
    fn drop(&mut self) {
        if let Some(task) = self.reader_task.take() {
            task.abort();
        }
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}

fn id_key(id: &Value) -> String {
    match id {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

async fn read_bounded_line<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    limit: usize,
) -> std::io::Result<usize> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > limit {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "provider frame exceeded line limit",
                ));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(total + take);
        }
        let len = available.len();
        if total + len > limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "provider frame exceeded line limit",
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
        total += len;
    }
}
