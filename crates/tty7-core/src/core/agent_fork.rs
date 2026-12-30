//! Fork coding-agent sessions that expose fork over a protocol instead of a CLI flag.
//!
//! Antigravity CLI (`agy`) has no `--fork` startup flag, so tty7 spawns
//! `agy acp`, performs the JSON-RPC `initialize` + `session/fork` handshake to
//! obtain the branched conversation ID, and then replaces itself with
//! `agy <extra_args...> --conversation <new_session_id>` on Unix (or runs it to
//! completion on other platforms).

use std::fmt;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Maximum time to wait for `agy acp` to complete the `initialize` and
/// `session/fork` JSON-RPC handshake.
const ACP_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum number of stderr bytes retained for diagnostic error messages.
const MAX_STDERR_BYTES: usize = 8 * 1024;

const ACP_INIT_ID: u64 = 1;
const ACP_FORK_ID: u64 = 2;

/// Errors returned while forking an agent session.
#[derive(Debug)]
#[non_exhaustive]
pub enum AgentForkError {
    /// The requested agent slug is not handled by `agent-fork`.
    UnsupportedAgent(String),
    /// The session identifier is empty or starts with `-`.
    InvalidSessionId(String),
    /// Failed to resolve the current working directory.
    CurrentDir(io::Error),
    /// The current working directory is not valid UTF-8.
    NonUtf8Cwd(String),
    /// Failed to spawn `agy acp`.
    SpawnAcp(io::Error),
    /// An I/O error occurred while talking to `agy acp`.
    AcpIo(io::Error),
    /// Failed to serialize a JSON-RPC request for `agy acp`.
    AcpSerialize(String),
    /// `agy acp` emitted a line that could not be parsed as JSON.
    AcpParse(String),
    /// `agy acp` closed stdout before answering a request.
    AcpEof {
        /// Name of the pending RPC method.
        method: &'static str,
        /// Captured stderr output from `agy acp`, if any.
        stderr: String,
    },
    /// `agy acp` returned a JSON-RPC error object.
    AcpRpc {
        /// Name of the RPC method that failed.
        method: &'static str,
        /// Human-readable error message from the server.
        message: String,
    },
    /// `session/fork` succeeded without returning a non-empty `result.sessionId`.
    MissingSessionId,
    /// `agy acp` did not finish the handshake within [`ACP_TIMEOUT`].
    Timeout {
        /// Configured handshake timeout.
        timeout: Duration,
        /// Captured stderr output from `agy acp`, if any.
        stderr: String,
    },
    /// Failed to launch `agy` for the forked conversation.
    LaunchAgent(io::Error),
}

impl fmt::Display for AgentForkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedAgent(agent) => {
                write!(f, "unsupported agent for agent-fork: {agent}")
            }
            Self::InvalidSessionId(id) => {
                write!(f, "invalid session id for agent-fork: {id:?}")
            }
            Self::CurrentDir(err) => {
                write!(f, "failed to determine current working directory: {err}")
            }
            Self::NonUtf8Cwd(path) => {
                write!(f, "current working directory is not valid UTF-8: {path}")
            }
            Self::SpawnAcp(err) => write!(f, "failed to spawn `agy acp`: {err}"),
            Self::AcpIo(err) => write!(f, "ACP I/O error: {err}"),
            Self::AcpSerialize(err) => {
                write!(f, "failed to serialize JSON-RPC request: {err}")
            }
            Self::AcpParse(err) => {
                write!(f, "invalid JSON from `agy acp`: {err}")
            }
            Self::AcpEof { method, stderr } => {
                if stderr.is_empty() {
                    write!(f, "`agy acp` closed stdout while waiting for `{method}`")
                } else {
                    write!(
                        f,
                        "`agy acp` closed stdout while waiting for `{method}`: {stderr}"
                    )
                }
            }
            Self::AcpRpc { method, message } => {
                write!(f, "`agy acp` `{method}` failed: {message}")
            }
            Self::MissingSessionId => {
                write!(
                    f,
                    "`agy acp` `session/fork` response did not contain a non-empty sessionId"
                )
            }
            Self::Timeout { timeout, stderr } => {
                if stderr.is_empty() {
                    write!(f, "`agy acp` timed out after {}s", timeout.as_secs())
                } else {
                    write!(
                        f,
                        "`agy acp` timed out after {}s: {stderr}",
                        timeout.as_secs()
                    )
                }
            }
            Self::LaunchAgent(err) => write!(f, "failed to launch `agy`: {err}"),
        }
    }
}

impl std::error::Error for AgentForkError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::CurrentDir(err)
            | Self::SpawnAcp(err)
            | Self::AcpIo(err)
            | Self::LaunchAgent(err) => Some(err),
            Self::UnsupportedAgent(_)
            | Self::InvalidSessionId(_)
            | Self::NonUtf8Cwd(_)
            | Self::AcpSerialize(_)
            | Self::AcpParse(_)
            | Self::AcpEof { .. }
            | Self::AcpRpc { .. }
            | Self::MissingSessionId
            | Self::Timeout { .. } => None,
        }
    }
}

/// Drop guard that ensures a spawned `agy acp` child is terminated and reaped
/// on every exit path, avoiding zombie or orphaned background processes.
struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn kill_and_wait(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn try_wait_briefly_then_kill(&mut self, grace: Duration) {
        if let Some(mut child) = self.child.take() {
            let deadline = Instant::now() + grace;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(20));
                    }
                    Ok(None) | Err(_) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return;
                    }
                }
            }
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

/// Builds the argument list passed to `agy` when opening a forked conversation.
fn build_antigravity_resume_args(extra_args: &[String], new_session_id: &str) -> Vec<String> {
    let mut args = Vec::with_capacity(extra_args.len() + 2);
    args.extend(extra_args.iter().cloned());
    args.push("--conversation".to_string());
    args.push(new_session_id.to_string());
    args
}

/// Performs the `initialize` and `session/fork` JSON-RPC exchange over `reader`/`writer`.
fn fork_antigravity_acp_io<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    session_id: &str,
    cwd: &str,
) -> Result<String, AgentForkError> {
    let init = json!({
        "jsonrpc": "2.0",
        "id": ACP_INIT_ID,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": {},
        },
    });
    write_json_line(writer, &init)?;
    let _ = read_rpc_response(reader, ACP_INIT_ID, "initialize")?;

    let fork = json!({
        "jsonrpc": "2.0",
        "id": ACP_FORK_ID,
        "method": "session/fork",
        "params": {
            "sessionId": session_id,
            "cwd": cwd,
        },
    });
    write_json_line(writer, &fork)?;
    let result = read_rpc_response(reader, ACP_FORK_ID, "session/fork")?;

    result
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty() && !id.starts_with('-'))
        .map(str::to_string)
        .ok_or(AgentForkError::MissingSessionId)
}

fn write_json_line<W: Write>(writer: &mut W, value: &Value) -> Result<(), AgentForkError> {
    let mut buf =
        serde_json::to_vec(value).map_err(|err| AgentForkError::AcpSerialize(err.to_string()))?;
    buf.push(b'\n');
    writer.write_all(&buf).map_err(AgentForkError::AcpIo)?;
    writer.flush().map_err(AgentForkError::AcpIo)
}

fn read_rpc_response<R: BufRead>(
    reader: &mut R,
    expected_id: u64,
    method: &'static str,
) -> Result<Value, AgentForkError> {
    let mut line = String::new();
    loop {
        line.clear();
        let read = reader.read_line(&mut line).map_err(AgentForkError::AcpIo)?;
        if read == 0 {
            return Err(AgentForkError::AcpEof {
                method,
                stderr: String::new(),
            });
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = serde_json::from_str(trimmed)
            .map_err(|err| AgentForkError::AcpParse(err.to_string()))?;
        if msg.get("id").and_then(Value::as_u64) != Some(expected_id) {
            continue;
        }
        if let Some(err) = msg.get("error") {
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .map_or_else(|| err.to_string(), str::to_string);
            return Err(AgentForkError::AcpRpc { method, message });
        }
        return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
    }
}

/// Drains `stderr` incrementally into `collected` up to [`MAX_STDERR_BYTES`]
/// while continuing to read until EOF so the child never blocks on a full pipe.
fn drain_stderr<R: io::Read>(mut reader: R, collected: &Mutex<Vec<u8>>) {
    let mut buf = [0u8; 1024];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let mut out = collected.lock().expect("stderr buffer lock poisoned");
                let remaining = MAX_STDERR_BYTES.saturating_sub(out.len());
                if remaining > 0 {
                    let take = n.min(remaining);
                    out.extend_from_slice(&buf[..take]);
                }
            }
        }
    }
}

fn snapshot_stderr(collected: &Mutex<Vec<u8>>) -> String {
    let out = collected.lock().expect("stderr buffer lock poisoned");
    String::from_utf8_lossy(&out).trim().to_string()
}

fn fork_antigravity_via_acp(session_id: &str, cwd: &Path) -> Result<String, AgentForkError> {
    let cwd_str = cwd
        .to_str()
        .ok_or_else(|| AgentForkError::NonUtf8Cwd(cwd.display().to_string()))?;

    let child = Command::new("agy")
        .arg("acp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(AgentForkError::SpawnAcp)?;

    let mut guard = ChildGuard::new(child);
    let child_ref = guard.child.as_mut().expect("child just stored in guard");
    let mut stdin = child_ref.stdin.take().ok_or_else(|| {
        AgentForkError::AcpIo(io::Error::new(io::ErrorKind::BrokenPipe, "missing stdin"))
    })?;
    let stdout = child_ref.stdout.take().ok_or_else(|| {
        AgentForkError::AcpIo(io::Error::new(io::ErrorKind::BrokenPipe, "missing stdout"))
    })?;
    let stderr = child_ref.stderr.take();

    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_handle = stderr.map(|err| {
        let buf = Arc::clone(&stderr_buf);
        thread::spawn(move || drain_stderr(err, &buf))
    });

    let (tx, rx) = mpsc::channel();
    let session_id_owned = session_id.to_string();
    let cwd_owned = cwd_str.to_string();
    let io_handle = thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let result =
            fork_antigravity_acp_io(&mut reader, &mut stdin, &session_id_owned, &cwd_owned);
        drop(stdin);
        let _ = tx.send(result);
    });

    match rx.recv_timeout(ACP_TIMEOUT) {
        Ok(Ok(new_session_id)) => {
            let _ = io_handle.join();
            guard.try_wait_briefly_then_kill(Duration::from_millis(500));
            drop(stderr_handle);
            Ok(new_session_id)
        }
        Ok(Err(AgentForkError::AcpEof { method, .. })) => {
            let _ = io_handle.join();
            guard.kill_and_wait();
            let stderr = snapshot_stderr(&stderr_buf);
            drop(stderr_handle);
            Err(AgentForkError::AcpEof { method, stderr })
        }
        Ok(Err(err)) => {
            let _ = io_handle.join();
            guard.kill_and_wait();
            drop(stderr_handle);
            Err(err)
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            guard.kill_and_wait();
            let stderr = snapshot_stderr(&stderr_buf);
            drop(io_handle);
            drop(stderr_handle);
            Err(AgentForkError::Timeout {
                timeout: ACP_TIMEOUT,
                stderr,
            })
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            guard.kill_and_wait();
            let stderr = snapshot_stderr(&stderr_buf);
            drop(io_handle);
            drop(stderr_handle);
            Err(AgentForkError::AcpEof {
                method: "session/fork",
                stderr,
            })
        }
    }
}

/// Forks an agent session and launches the agent against the forked session.
///
/// On Unix platforms this replaces the current process via `exec` so the PTY
/// foreground process is the agent itself (preserving detection, hooks, and
/// `launch_argv`). On non-Unix platforms it spawns the agent, waits for it to
/// exit, and returns its exit code.
///
/// # Errors
///
/// Returns an [`AgentForkError`] if `agent` is unsupported, `session_id` is
/// invalid, the current directory cannot be read, the ACP fork handshake fails
/// or times out, or launching the agent binary fails.
pub fn run_agent_fork(
    agent: &str,
    session_id: &str,
    extra_args: &[String],
) -> Result<i32, AgentForkError> {
    if agent != "antigravity" {
        return Err(AgentForkError::UnsupportedAgent(agent.to_string()));
    }
    if session_id.is_empty() || session_id.starts_with('-') {
        return Err(AgentForkError::InvalidSessionId(session_id.to_string()));
    }

    let cwd = std::env::current_dir().map_err(AgentForkError::CurrentDir)?;
    let new_session_id = fork_antigravity_via_acp(session_id, &cwd)?;
    let args = build_antigravity_resume_args(extra_args, &new_session_id);

    let mut cmd = Command::new("agy");
    cmd.args(&args);

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        Err(AgentForkError::LaunchAgent(err))
    }

    #[cfg(not(unix))]
    {
        let status = cmd.status().map_err(AgentForkError::LaunchAgent)?;
        Ok(status.code().unwrap_or(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn run_io(
        responses: &str,
        session_id: &str,
        cwd: &str,
    ) -> (Result<String, AgentForkError>, Vec<Value>) {
        let mut reader = Cursor::new(responses.as_bytes());
        let mut written = Vec::new();
        let result = fork_antigravity_acp_io(&mut reader, &mut written, session_id, cwd);
        let sent_text = String::from_utf8(written).expect("writer output is UTF-8");
        let sent: Vec<Value> = sent_text
            .lines()
            .map(|line| serde_json::from_str(line).expect("sent line is valid JSON"))
            .collect();
        (result, sent)
    }

    #[test]
    fn acp_fork_happy_path_sends_initialize_and_fork() {
        let responses = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":1}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"sessionId\":\"new-session-42\"}}\n",
        );
        let (res, sent) = run_io(responses, "orig-123", "/work/repo");
        assert_eq!(res.expect("fork should succeed"), "new-session-42");
        assert_eq!(
            sent.len(),
            2,
            "expected initialize and session/fork requests"
        );
        assert_eq!(sent[0]["method"], "initialize");
        assert_eq!(sent[0]["id"], 1);
        assert_eq!(sent[0]["params"]["protocolVersion"], 1);
        assert_eq!(sent[1]["method"], "session/fork");
        assert_eq!(sent[1]["id"], 2);
        assert_eq!(sent[1]["params"]["sessionId"], "orig-123");
        assert_eq!(sent[1]["params"]["cwd"], "/work/repo");
    }

    #[test]
    fn acp_fork_skips_notifications_and_blank_lines() {
        let responses = concat!(
            "\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"note\":\"hi\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n",
            "   \n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/log\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"sessionId\":\"branched-99\"}}\n",
        );
        let (res, _) = run_io(responses, "orig-123", "/work/repo");
        assert_eq!(
            res.expect("fork should ignore notifications"),
            "branched-99"
        );
    }

    #[test]
    fn acp_fork_reports_rpc_error() {
        let responses = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"error\":{\"code\":-32002,\"message\":\"Session not found: missing\"}}\n",
        );
        let (res, _) = run_io(responses, "missing", "/work/repo");
        let err = res.expect_err("missing session must fail");
        match err {
            AgentForkError::AcpRpc { method, message } => {
                assert_eq!(method, "session/fork");
                assert!(
                    message.contains("Session not found: missing"),
                    "unexpected error message: {message}"
                );
            }
            other => panic!("expected AcpRpc, got {other:?}"),
        }
    }

    #[test]
    fn acp_fork_rejects_missing_empty_or_flag_session_id() {
        for body in [
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"sessionId\":\"\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"sessionId\":\"--dangerously-skip-permissions\"}}\n",
        ] {
            let (res, _) = run_io(body, "orig", "/work");
            assert!(
                matches!(res, Err(AgentForkError::MissingSessionId)),
                "expected MissingSessionId for body {body:?}, got {res:?}"
            );
        }
    }

    #[test]
    fn acp_fork_reports_premature_eof() {
        let responses = "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n";
        let (res, _) = run_io(responses, "orig", "/work");
        assert!(
            matches!(
                res,
                Err(AgentForkError::AcpEof {
                    method: "session/fork",
                    ..
                })
            ),
            "expected AcpEof on session/fork, got {res:?}"
        );
    }

    #[test]
    fn build_resume_args_preserves_extra_args_before_conversation() {
        let extra = vec![
            "--model".to_string(),
            "pro".to_string(),
            "--sandbox".to_string(),
        ];
        let args = build_antigravity_resume_args(&extra, "forked-id");
        assert_eq!(
            args,
            vec!["--model", "pro", "--sandbox", "--conversation", "forked-id"]
        );
    }

    #[test]
    fn run_agent_fork_rejects_unknown_agent() {
        let err = run_agent_fork("unknown-agent", "abc", &[])
            .expect_err("unknown agent must be rejected");
        assert!(
            matches!(err, AgentForkError::UnsupportedAgent(ref name) if name == "unknown-agent"),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn run_agent_fork_rejects_empty_or_flag_session_id() {
        for bad in ["", "--conversation"] {
            let err = run_agent_fork("antigravity", bad, &[])
                .expect_err("invalid session id must be rejected");
            assert!(
                matches!(err, AgentForkError::InvalidSessionId(ref id) if id == bad),
                "{bad:?}: {err:?}"
            );
        }
    }

    #[test]
    fn acp_fork_reports_malformed_json() {
        let (res, _) = run_io("not json\n", "orig", "/work");
        assert!(
            matches!(res, Err(AgentForkError::AcpParse(_))),
            "expected AcpParse, got {res:?}"
        );
    }

    #[test]
    fn acp_fork_reports_initialize_rpc_error() {
        let responses =
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"error\":{\"code\":-32600,\"message\":\"bad init\"}}\n";
        let (res, _) = run_io(responses, "orig", "/work");
        match res {
            Err(AgentForkError::AcpRpc { method, message }) => {
                assert_eq!(method, "initialize");
                assert!(
                    message.contains("bad init"),
                    "unexpected message: {message}"
                );
            }
            other => panic!("expected initialize AcpRpc error, got {other:?}"),
        }
    }

    #[test]
    fn drain_stderr_truncates_at_max_stderr_bytes() {
        let input = vec![b'x'; MAX_STDERR_BYTES + 512];
        let buf = Mutex::new(Vec::new());
        drain_stderr(Cursor::new(input), &buf);
        let captured = snapshot_stderr(&buf);
        assert_eq!(
            captured.len(),
            MAX_STDERR_BYTES,
            "stderr capture must stop at MAX_STDERR_BYTES"
        );
    }
}
