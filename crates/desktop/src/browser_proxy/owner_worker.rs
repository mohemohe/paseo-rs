//! Whose a local connection is on Windows (upstream `socket-owner.ts`): one PowerShell stays
//! running, so that parallel connections do not each wait for it to start.
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

/// Answers each line `<client port> <server port>` with `1` when the client is a process of the
/// user, and `0` otherwise. A process is looked up again after 10 seconds.
#[cfg(windows)]
const SCRIPT: &str = r#"
$selfSid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value;
$cache = @{};
while (($line = [Console]::In.ReadLine()) -ne $null) {
  $parts = $line.Trim().Split(' ');
  if ($parts.Length -ne 2) { [Console]::Out.WriteLine('0'); continue }
  $cp = [int]$parts[0]; $sp = [int]$parts[1];
  $conn = Get-NetTCPConnection -LocalAddress 127.0.0.1 -LocalPort $cp -RemoteAddress 127.0.0.1 -RemotePort $sp -ErrorAction SilentlyContinue | Select-Object -First 1;
  if (-not $conn) { [Console]::Out.WriteLine('0'); continue }
  $pidKey = [int]$conn.OwningProcess;
  $now = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds();
  $entry = $cache[$pidKey];
  if ($entry -and ($now - $entry.ts) -lt 10000) {
    [Console]::Out.WriteLine($(if ($entry.ok) { '1' } else { '0' }));
    continue
  }
  $ok = $false;
  try {
    $proc = Get-CimInstance Win32_Process -Filter "ProcessId=$pidKey" -ErrorAction SilentlyContinue;
    if ($proc) {
      $sid = (Invoke-CimMethod -InputObject $proc -MethodName GetOwnerSid).Sid;
      $ok = ($sid -eq $selfSid);
    }
  } catch { $ok = $false }
  $cache[$pidKey] = @{ ok = $ok; ts = $now };
  [Console]::Out.WriteLine($(if ($ok) { '1' } else { '0' }));
}
"#;

#[cfg(windows)]
fn powershell() -> Command {
    let mut command = Command::new("powershell.exe");
    // One line, as upstream passes it.
    let script = SCRIPT.replace('\n', " ");
    command.args(["-NoProfile", "-NonInteractive", "-Command", script.trim()]);
    paseo_core::bounded_command::configure_background_command(command.as_std_mut());
    command
}

struct Running {
    child: Child,
    questions: ChildStdin,
    answers: Lines<BufReader<ChildStdout>>,
}

impl Running {
    fn start(mut command: Command) -> Option<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        let questions = child.stdin.take()?;
        let answers = BufReader::new(child.stdout.take()?).lines();
        Some(Self {
            child,
            questions,
            answers,
        })
    }

    async fn ask(&mut self, client_port: u16, server_port: u16) -> Option<bool> {
        let question = format!("{client_port} {server_port}\n");
        self.questions.write_all(question.as_bytes()).await.ok()?;
        self.questions.flush().await.ok()?;
        let answer = self.answers.next_line().await.ok()??;
        Some(answer.trim() == "1")
    }
}

/// Asks one question at a time.
pub(super) struct OwnerWorker {
    command: fn() -> Command,
    timeout: Duration,
    running: Mutex<Option<Running>>,
}

#[cfg(windows)]
impl Default for OwnerWorker {
    fn default() -> Self {
        Self::new(powershell, LOOKUP_TIMEOUT)
    }
}

impl OwnerWorker {
    fn new(command: fn() -> Command, timeout: Duration) -> Self {
        Self {
            command,
            timeout,
            running: Mutex::default(),
        }
    }

    /// Without an answer in time the connection is not the user's.
    pub(super) async fn owns(&self, client_port: u16, server_port: u16) -> bool {
        let mut slot = self.running.lock().await;
        // Until it answered it is out of the slot: a question given up on would leave its answer
        // to the next one.
        let idle = slot.take().and_then(|mut running| {
            let alive = matches!(running.child.try_wait(), Ok(None));
            alive.then_some(running)
        });
        let Some(mut running) = idle.or_else(|| Running::start((self.command)())) else {
            return false;
        };
        let answer = running.ask(client_port, server_port);
        let Ok(Some(owns)) = tokio::time::timeout(self.timeout, answer).await else {
            return false;
        };
        *slot = Some(running);
        owns
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]).env_remove("ENV");
        command
    }

    #[tokio::test]
    async fn one_process_answers_until_it_fails_or_stays_silent() {
        // Port 1 is the user's, port 2 is never answered, port 3 ends the process.
        let command = || {
            shell(
                "n=0; while read c s; do n=$((n+1)); case $c in \
                 1) [ $n = $s ] && echo 1 || echo 0;; 2) ;; 3) exit;; *) echo 0;; esac; done",
            )
        };
        let worker = OwnerWorker::new(command, Duration::from_millis(500));
        assert!(worker.owns(1, 1).await);
        assert!(!worker.owns(9, 1080).await);
        assert!(worker.owns(1, 3).await, "the same process answers");
        for lost in [2, 3] {
            assert!(!worker.owns(lost, 1080).await);
            assert!(worker.owns(1, 1).await, "another process answers");
        }
    }

    #[tokio::test]
    async fn a_missing_program_owns_nothing() {
        let missing = || Command::new("/nonexistent/powershell.exe");
        assert!(!OwnerWorker::new(missing, LOOKUP_TIMEOUT).owns(1, 1).await);
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_users_own_connection_is_found() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = listener.local_addr().unwrap();
        let client = tokio::net::TcpStream::connect(server).await.unwrap();
        let client = client.local_addr().unwrap().port();
        let worker = OwnerWorker::new(powershell, Duration::from_secs(60));
        assert!(worker.owns(client, server.port()).await);
        assert!(!worker.owns(1, server.port()).await);
    }
}
