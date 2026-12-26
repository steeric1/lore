//! Synchronous NDJSON client transport (`SshClient`).
//!
//! # Cross-Slice Contract (Slice 3 TUI)
//! `SshClient` owns one spawned child process (`ssh -T -o BatchMode=yes ...` or `LORE_LOCAL_CMD`),
//! performs the `hello` handshake on connect, and exposes synchronous, `Send` typed methods for
//! every protocol request. It is designed to be used directly by Slice 2 CLI commands and wrapped
//! inside a dedicated background `std::thread` communicating via `std::sync::mpsc` in the Slice 3
//! Ratatui TUI (never call it on the UI render thread).
//!
//! # Wire Invariant
//! Every request is serialized as a single compact `\n`-terminated JSON line and immediately
//! flushed to `ChildStdin`. Child `stderr` is drained on a dedicated background thread into a
//! bounded buffer (8 KiB) so pipe buffers never deadlock and diagnostics are surfaced on EOF.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use lore_protocol::{
    CodeRefInput, CommentDetail, DigestReport, ErrorCode, ItemKind, ItemStatus, ItemSummary,
    ListItemsFilter, PROTOCOL_VERSION, Request, RequestEnvelope, Response, ResponseEnvelope,
    ThreadDetail, decode_ndjson_line, encode_ndjson_line,
};

use crate::config::{DEFAULT_TIMEOUT, TransportTarget};
use crate::error::{TransportError, format_timeout_duration};
use crate::git::normalize_origin_hosts;
use crate::verbose::{LogKind, VerboseSink, emit_log, format_command_display};

const MAX_STDERR_BYTES: usize = 8192;
const MAX_STDERR_LINE_BYTES: usize = 4096;
const SHUTDOWN_GRACE: Duration = Duration::from_millis(200);
const CANCEL_CHECK_SLICE: Duration = Duration::from_millis(50);

enum StdoutMsg {
    Line(String),
    Eof,
    Err(std::io::Error),
}

enum RecvOutcome {
    Line(String),
    Eof,
    Err(std::io::Error),
    TimedOut,
    Cancelled,
}

/// Parameters for `SshClient::create_item`.
#[derive(Debug, Clone)]
pub struct CreateItemParams {
    pub repo: String,
    pub kind: ItemKind,
    pub title: String,
    pub body: String,
    pub branch: Option<String>,
    pub commit_sha: Option<String>,
    pub tags: Vec<String>,
    pub code_refs: Vec<CodeRefInput>,
}

/// Active NDJSON session over stdio pipes to `lored` (locally or via `ssh`).
pub struct SshClient {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout_rx: Receiver<StdoutMsg>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_buf: Arc<Mutex<String>>,
    stderr_thread: Option<JoinHandle<()>>,
    next_req_id: u64,
    server_version: u32,
    user: String,
    allowed_origin_hosts: Vec<String>,
    timeout: Duration,
    cancel: Option<Arc<AtomicBool>>,
    ssh_host: Option<String>,
    child_reaped: bool,
    disconnected: bool,
    verbose_sink: Option<VerboseSink>,
}

impl SshClient {
    /// Connects using a resolved `TransportTarget` (SSH or local command override).
    pub fn connect(target: &TransportTarget) -> Result<Self, TransportError> {
        Self::connect_with_options(target, DEFAULT_TIMEOUT, None, None)
    }

    /// Connects using a resolved `TransportTarget` and optional verbose diagnostic sink.
    pub fn connect_with_sink(
        target: &TransportTarget,
        sink: Option<VerboseSink>,
    ) -> Result<Self, TransportError> {
        Self::connect_with_options(target, DEFAULT_TIMEOUT, sink, None)
    }

    /// Connects using a resolved `TransportTarget`, explicit timeout, and optional verbose sink.
    pub fn connect_with_timeout_and_sink(
        target: &TransportTarget,
        timeout: Duration,
        sink: Option<VerboseSink>,
    ) -> Result<Self, TransportError> {
        Self::connect_with_options(target, timeout, sink, None)
    }

    /// Connects using a resolved `TransportTarget`, explicit timeout, verbose sink, and optional
    /// cancellation flag for prompt shutdown during hung connects or RPCs.
    pub fn connect_with_options(
        target: &TransportTarget,
        timeout: Duration,
        sink: Option<VerboseSink>,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<Self, TransportError> {
        let ssh_host = match target {
            TransportTarget::Ssh { host, .. } => Some(host.clone()),
            TransportTarget::LocalCommand { .. } => None,
        };
        Self::connect_with_command_inner(target.to_command(), timeout, sink, cancel, ssh_host)
    }

    /// Spawns an arbitrary `Command` speaking NDJSON over stdio and runs the `hello` handshake.
    ///
    /// Tests use this (or `LORE_LOCAL_CMD`) to talk to a local `lored` binary without invoking SSH.
    pub fn connect_with_command(cmd: Command) -> Result<Self, TransportError> {
        Self::connect_with_command_and_options(cmd, DEFAULT_TIMEOUT, None, None)
    }

    /// Spawns an arbitrary `Command` speaking NDJSON over stdio with an optional verbose sink.
    pub fn connect_with_command_and_sink(
        cmd: Command,
        sink: Option<VerboseSink>,
    ) -> Result<Self, TransportError> {
        Self::connect_with_command_and_options(cmd, DEFAULT_TIMEOUT, sink, None)
    }

    /// Spawns an arbitrary `Command` speaking NDJSON over stdio with explicit timeout, verbose
    /// sink, and optional cancellation flag.
    pub fn connect_with_command_and_options(
        cmd: Command,
        timeout: Duration,
        sink: Option<VerboseSink>,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<Self, TransportError> {
        Self::connect_with_command_inner(cmd, timeout, sink, cancel, None)
    }

    fn connect_with_command_inner(
        mut cmd: Command,
        timeout: Duration,
        sink: Option<VerboseSink>,
        cancel: Option<Arc<AtomicBool>>,
        ssh_host: Option<String>,
    ) -> Result<Self, TransportError> {
        let connect_started = Instant::now();
        let connect_deadline = connect_started + timeout;

        emit_log(sink.as_ref(), LogKind::Info, || {
            format!("transport: spawning {}", format_command_display(&cmd))
        });

        let mut child = match cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(err) => {
                emit_log(sink.as_ref(), LogKind::Error, || {
                    format!("transport: spawn failed: {err}")
                });
                return Err(TransportError::Spawn(err));
            }
        };

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| TransportError::Io(std::io::Error::other("child stdin not piped")))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| TransportError::Io(std::io::Error::other("child stdout not piped")))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| TransportError::Io(std::io::Error::other("child stderr not piped")))?;

        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let stderr_buf_clone = Arc::clone(&stderr_buf);
        let stderr_sink = sink.clone();
        let stderr_thread = thread::spawn(move || {
            drain_stderr(stderr, stderr_buf_clone, stderr_sink);
        });

        let (stdout_tx, stdout_rx) = mpsc::channel();
        let stdout_thread = thread::spawn(move || {
            read_stdout_lines(stdout, stdout_tx);
        });

        let mut client = Self {
            child,
            stdin: Some(stdin),
            stdout_rx,
            stdout_thread: Some(stdout_thread),
            stderr_buf,
            stderr_thread: Some(stderr_thread),
            next_req_id: 1,
            server_version: 0,
            user: String::new(),
            allowed_origin_hosts: Vec::new(),
            timeout,
            cancel,
            ssh_host,
            child_reaped: false,
            disconnected: false,
            verbose_sink: sink,
        };

        let resp = match client.call_with_deadline(
            Request::Hello {
                protocol_version: PROTOCOL_VERSION,
            },
            connect_deadline,
        ) {
            Ok(resp) => resp,
            Err(TransportError::ServerError {
                code: ErrorCode::VersionMismatch,
                message,
            }) => return Err(TransportError::VersionMismatch(message)),
            Err(err) => return Err(err),
        };

        match resp {
            Response::HelloOk {
                server_version,
                user,
                allowed_origin_hosts,
            } => {
                client.server_version = server_version;
                client.user = user;
                client.allowed_origin_hosts = normalize_origin_hosts(allowed_origin_hosts);
                emit_log(client.verbose_sink.as_ref(), LogKind::Info, || {
                    format!(
                        "transport: connected as {} (protocol v{server_version})",
                        client.user
                    )
                });
                if !client.allowed_origin_hosts.is_empty() {
                    emit_log(client.verbose_sink.as_ref(), LogKind::Info, || {
                        format!(
                            "transport: server advertised allowed_origin_hosts: {}",
                            client.allowed_origin_hosts.join(", ")
                        )
                    });
                }
                Ok(client)
            }
            _ => Err(TransportError::UnexpectedResponse),
        }
    }

    /// Server-advertised allowed Git origin hosts reported by `hello_ok`.
    pub fn allowed_origin_hosts(&self) -> &[String] {
        &self.allowed_origin_hosts
    }

    /// Server-authenticated user identity reported by `hello_ok`.
    pub fn user(&self) -> &str {
        &self.user
    }

    /// Protocol version reported by `hello_ok`.
    pub fn server_version(&self) -> u32 {
        self.server_version
    }

    /// Sends one NDJSON request line, flushes immediately, and reads the matching response.
    pub fn call(&mut self, request: Request) -> Result<Response, TransportError> {
        self.call_with_deadline(request, Instant::now() + self.timeout)
    }

    fn call_with_deadline(
        &mut self,
        request: Request,
        deadline: Instant,
    ) -> Result<Response, TransportError> {
        if self.disconnected {
            return Err(TransportError::Disconnected {
                stderr: self.captured_stderr(),
            });
        }

        let req_id = self.next_req_id;
        self.next_req_id = self.next_req_id.wrapping_add(1).max(1);

        let line = encode_ndjson_line(&RequestEnvelope::new(req_id, request))
            .map_err(TransportError::Encode)?;
        emit_log(self.verbose_sink.as_ref(), LogKind::Request, || {
            line.trim_end_matches(['\r', '\n']).to_string()
        });
        let started = Instant::now();

        let Some(stdin) = self.stdin.as_mut() else {
            self.disconnected = true;
            emit_log(self.verbose_sink.as_ref(), LogKind::Error, || {
                "transport: disconnected (stdin closed)".to_string()
            });
            return Err(TransportError::Disconnected {
                stderr: self.captured_stderr(),
            });
        };

        if let Err(err) = stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.flush())
        {
            self.disconnected = true;
            emit_log(self.verbose_sink.as_ref(), LogKind::Error, || {
                format!("transport: write failed: {err}")
            });
            if matches!(
                err.kind(),
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::UnexpectedEof
            ) {
                self.wait_briefly_for_stderr();
                let exit_status = if self.child_reaped {
                    None
                } else {
                    self.child.try_wait().ok().flatten()
                };
                emit_log(
                    self.verbose_sink.as_ref(),
                    LogKind::Error,
                    || match exit_status {
                        Some(status) => {
                            format!("transport: disconnected (broken pipe, exit {status})")
                        }
                        None => "transport: disconnected (broken pipe)".to_string(),
                    },
                );
                return Err(TransportError::Disconnected {
                    stderr: self.captured_stderr(),
                });
            }
            return Err(TransportError::Io(err));
        }

        let resp_line = match self.recv_stdout_until(deadline) {
            RecvOutcome::Line(resp_line) => resp_line,
            RecvOutcome::Eof => {
                self.disconnected = true;
                self.wait_briefly_for_stderr();
                let exit_status = if self.child_reaped {
                    None
                } else {
                    self.child.try_wait().ok().flatten()
                };
                emit_log(
                    self.verbose_sink.as_ref(),
                    LogKind::Error,
                    || match exit_status {
                        Some(status) => format!("transport: disconnected (EOF, exit {status})"),
                        None => "transport: disconnected (EOF)".to_string(),
                    },
                );
                return Err(TransportError::Disconnected {
                    stderr: self.captured_stderr(),
                });
            }
            RecvOutcome::Err(err) => {
                self.disconnected = true;
                self.kill_and_reap();
                emit_log(self.verbose_sink.as_ref(), LogKind::Error, || {
                    format!("transport: read failed: {err}")
                });
                return Err(TransportError::Io(err));
            }
            RecvOutcome::TimedOut => {
                self.disconnected = true;
                self.kill_and_reap();
                let timeout = self.timeout;
                let timeout_str = format_timeout_duration(timeout);
                emit_log(self.verbose_sink.as_ref(), LogKind::Error, || {
                    format!("transport: timed out after {timeout_str} (killed child)")
                });
                if let Some(host) = self.ssh_host.clone() {
                    emit_log(self.verbose_sink.as_ref(), LogKind::Warning, || {
                        format!(
                            "transport: if using SSH ControlMaster without ServerAliveInterval, run 'ssh -O exit {host}' to clear a wedged master socket"
                        )
                    });
                }
                return Err(TransportError::TimedOut {
                    timeout,
                    stderr: self.captured_stderr(),
                });
            }
            RecvOutcome::Cancelled => {
                self.disconnected = true;
                self.kill_and_reap();
                emit_log(self.verbose_sink.as_ref(), LogKind::Info, || {
                    "transport: cancelled during shutdown (killed child)".to_string()
                });
                return Err(TransportError::Disconnected {
                    stderr: String::new(),
                });
            }
        };

        let elapsed_ms = started.elapsed().as_millis();
        emit_log(self.verbose_sink.as_ref(), LogKind::Response, || {
            format!(
                "({elapsed_ms}ms) {}",
                resp_line.trim_end_matches(['\r', '\n'])
            )
        });

        let env: ResponseEnvelope = match decode_ndjson_line(&resp_line) {
            Ok(env) => env,
            Err(err) => {
                emit_log(self.verbose_sink.as_ref(), LogKind::Error, || {
                    format!("transport: decode failed: {err}")
                });
                return Err(TransportError::Decode(err));
            }
        };
        if env.req_id != req_id {
            emit_log(self.verbose_sink.as_ref(), LogKind::Error, || {
                format!(
                    "transport: req_id mismatch (expected {req_id}, got {})",
                    env.req_id
                )
            });
            return Err(TransportError::ReqIdMismatch {
                expected: req_id,
                got: env.req_id,
            });
        }

        match env.payload {
            Response::Error { code, message } => Err(TransportError::ServerError { code, message }),
            other => Ok(other),
        }
    }

    pub fn list_repos(&mut self) -> Result<Vec<String>, TransportError> {
        match self.call(Request::ListRepos {})? {
            Response::Repos { repos } => Ok(repos),
            _ => Err(TransportError::UnexpectedResponse),
        }
    }

    pub fn list_items(
        &mut self,
        filter: ListItemsFilter,
    ) -> Result<Vec<ItemSummary>, TransportError> {
        match self.call(Request::ListItems { filter })? {
            Response::Items { items } => Ok(items),
            _ => Err(TransportError::UnexpectedResponse),
        }
    }

    pub fn get_item(&mut self, id: i64) -> Result<ThreadDetail, TransportError> {
        match self.call(Request::GetItem { id })? {
            Response::ItemDetail { detail } => Ok(detail),
            _ => Err(TransportError::UnexpectedResponse),
        }
    }

    pub fn create_item(
        &mut self,
        params: CreateItemParams,
    ) -> Result<ThreadDetail, TransportError> {
        match self.call(Request::CreateItem {
            repo: params.repo,
            kind: params.kind,
            title: params.title,
            body: params.body,
            branch: params.branch,
            commit_sha: params.commit_sha,
            tags: params.tags,
            code_refs: params.code_refs,
        })? {
            Response::ItemDetail { detail } => Ok(detail),
            _ => Err(TransportError::UnexpectedResponse),
        }
    }

    pub fn update_item(
        &mut self,
        id: i64,
        title: Option<String>,
        body: Option<String>,
        kind: Option<ItemKind>,
        code_refs: Option<Vec<CodeRefInput>>,
    ) -> Result<ThreadDetail, TransportError> {
        match self.call(Request::UpdateItem {
            id,
            title,
            body,
            kind,
            code_refs,
        })? {
            Response::ItemDetail { detail } => Ok(detail),
            _ => Err(TransportError::UnexpectedResponse),
        }
    }

    pub fn delete_item(&mut self, id: i64) -> Result<i64, TransportError> {
        match self.call(Request::DeleteItem { id })? {
            Response::Deleted { id } => Ok(id),
            _ => Err(TransportError::UnexpectedResponse),
        }
    }

    pub fn set_item_status(
        &mut self,
        id: i64,
        status: ItemStatus,
    ) -> Result<ThreadDetail, TransportError> {
        match self.call(Request::SetItemStatus { id, status })? {
            Response::ItemDetail { detail } => Ok(detail),
            _ => Err(TransportError::UnexpectedResponse),
        }
    }

    pub fn set_item_pinned(
        &mut self,
        id: i64,
        pinned: bool,
    ) -> Result<ThreadDetail, TransportError> {
        match self.call(Request::SetItemPinned { id, pinned })? {
            Response::ItemDetail { detail } => Ok(detail),
            _ => Err(TransportError::UnexpectedResponse),
        }
    }

    pub fn set_item_tags(
        &mut self,
        id: i64,
        tags: Vec<String>,
    ) -> Result<ThreadDetail, TransportError> {
        match self.call(Request::SetItemTags { id, tags })? {
            Response::ItemDetail { detail } => Ok(detail),
            _ => Err(TransportError::UnexpectedResponse),
        }
    }

    pub fn add_comment(
        &mut self,
        item_id: i64,
        body: String,
        code_refs: Vec<CodeRefInput>,
    ) -> Result<CommentDetail, TransportError> {
        match self.call(Request::AddComment {
            item_id,
            body,
            code_refs,
        })? {
            Response::CommentDetail { comment } => Ok(comment),
            _ => Err(TransportError::UnexpectedResponse),
        }
    }

    pub fn update_comment(
        &mut self,
        id: i64,
        body: String,
        code_refs: Option<Vec<CodeRefInput>>,
    ) -> Result<CommentDetail, TransportError> {
        match self.call(Request::UpdateComment {
            id,
            body,
            code_refs,
        })? {
            Response::CommentDetail { comment } => Ok(comment),
            _ => Err(TransportError::UnexpectedResponse),
        }
    }

    pub fn delete_comment(&mut self, id: i64) -> Result<i64, TransportError> {
        match self.call(Request::DeleteComment { id })? {
            Response::Deleted { id } => Ok(id),
            _ => Err(TransportError::UnexpectedResponse),
        }
    }

    pub fn digest(
        &mut self,
        since_secs: u64,
        repo: Option<String>,
    ) -> Result<DigestReport, TransportError> {
        match self.call(Request::Digest { since_secs, repo })? {
            Response::Digest { report } => Ok(report),
            _ => Err(TransportError::UnexpectedResponse),
        }
    }

    fn recv_stdout_until(&self, deadline: Instant) -> RecvOutcome {
        match &self.cancel {
            None => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                match self.stdout_rx.recv_timeout(remaining) {
                    Ok(StdoutMsg::Line(line)) => RecvOutcome::Line(line),
                    Ok(StdoutMsg::Eof) | Err(RecvTimeoutError::Disconnected) => RecvOutcome::Eof,
                    Ok(StdoutMsg::Err(err)) => RecvOutcome::Err(err),
                    Err(RecvTimeoutError::Timeout) => RecvOutcome::TimedOut,
                }
            }
            Some(flag) => loop {
                if flag.load(Ordering::Acquire) {
                    return RecvOutcome::Cancelled;
                }
                let now = Instant::now();
                if now >= deadline {
                    return RecvOutcome::TimedOut;
                }
                let slice = deadline
                    .saturating_duration_since(now)
                    .min(CANCEL_CHECK_SLICE);
                match self.stdout_rx.recv_timeout(slice) {
                    Ok(StdoutMsg::Line(line)) => return RecvOutcome::Line(line),
                    Ok(StdoutMsg::Eof) | Err(RecvTimeoutError::Disconnected) => {
                        return RecvOutcome::Eof;
                    }
                    Ok(StdoutMsg::Err(err)) => return RecvOutcome::Err(err),
                    Err(RecvTimeoutError::Timeout) => continue,
                }
            },
        }
    }

    fn kill_and_reap(&mut self) {
        drop(self.stdin.take());
        if !self.child_reaped {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.child_reaped = true;
        }
        if let Some(handle) = self.stdout_thread.take() {
            join_thread_bounded(handle, SHUTDOWN_GRACE);
        }
        if let Some(handle) = self.stderr_thread.take() {
            join_thread_bounded(handle, SHUTDOWN_GRACE);
        }
    }

    fn captured_stderr(&self) -> String {
        self.stderr_buf
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    fn wait_briefly_for_stderr(&mut self) {
        if self.child_reaped {
            return;
        }
        let deadline = Instant::now() + SHUTDOWN_GRACE;
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                self.child_reaped = true;
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        if self.child_reaped {
            if let Some(handle) = self.stdout_thread.take() {
                join_thread_bounded(handle, SHUTDOWN_GRACE);
            }
            if let Some(handle) = self.stderr_thread.take() {
                join_thread_bounded(handle, SHUTDOWN_GRACE);
            }
        }
    }
}

impl Drop for SshClient {
    fn drop(&mut self) {
        // Closing stdin signals EOF to lored so it can exit cleanly.
        drop(self.stdin.take());

        if !self.child_reaped {
            let deadline = Instant::now() + SHUTDOWN_GRACE;
            let mut exited = false;
            while Instant::now() < deadline {
                match self.child.try_wait() {
                    Ok(Some(_)) => {
                        exited = true;
                        break;
                    }
                    Ok(None) => thread::sleep(Duration::from_millis(5)),
                    Err(_) => {
                        exited = true;
                        break;
                    }
                }
            }

            if !exited {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
            self.child_reaped = true;
        }

        if let Some(handle) = self.stdout_thread.take() {
            join_thread_bounded(handle, SHUTDOWN_GRACE);
        }
        if let Some(handle) = self.stderr_thread.take() {
            join_thread_bounded(handle, SHUTDOWN_GRACE);
        }
    }
}

fn join_thread_bounded(handle: JoinHandle<()>, grace: Duration) {
    let deadline = Instant::now() + grace;
    while !handle.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    if handle.is_finished() {
        let _ = handle.join();
    }
}

fn read_stdout_lines<R: Read>(reader: R, tx: Sender<StdoutMsg>) {
    let mut buf_reader = BufReader::new(reader);
    loop {
        let mut line = String::new();
        match buf_reader.read_line(&mut line) {
            Ok(0) => {
                let _ = tx.send(StdoutMsg::Eof);
                break;
            }
            Ok(_) => {
                if tx.send(StdoutMsg::Line(line)).is_err() {
                    break;
                }
            }
            Err(err) => {
                let _ = tx.send(StdoutMsg::Err(err));
                break;
            }
        }
    }
}

fn emit_stderr_line(sink: Option<&VerboseSink>, line_acc: &mut Vec<u8>) {
    if line_acc.is_empty() {
        return;
    }
    let text = String::from_utf8_lossy(line_acc);
    let trimmed = text.trim_end_matches('\r');
    emit_log(sink, LogKind::Error, || format!("stderr: {trimmed}"));
    line_acc.clear();
}

fn drain_stderr<R: Read>(mut reader: R, buf: Arc<Mutex<String>>, sink: Option<VerboseSink>) {
    let mut chunk = [0u8; 1024];
    let mut captured = Vec::new();
    let mut line_acc = Vec::new();

    loop {
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let data = &chunk[..n];
                let remaining = MAX_STDERR_BYTES.saturating_sub(captured.len());
                if remaining > 0 {
                    let take = n.min(remaining);
                    captured.extend_from_slice(&data[..take]);
                    if let Ok(mut guard) = buf.lock() {
                        *guard = String::from_utf8_lossy(&captured).into_owned();
                    }
                }
                if sink.is_some() {
                    for &byte in data {
                        if byte == b'\n' {
                            emit_stderr_line(sink.as_ref(), &mut line_acc);
                        } else if line_acc.len() < MAX_STDERR_LINE_BYTES {
                            line_acc.push(byte);
                        }
                    }
                }
            }
        }
    }

    if sink.is_some() {
        emit_stderr_line(sink.as_ref(), &mut line_acc);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn connect_timeout_kills_and_reaps_hung_child() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exec sleep 30"]);
        let start = Instant::now();
        let err = match SshClient::connect_with_command_and_options(
            cmd,
            Duration::from_millis(150),
            None,
            None,
        ) {
            Ok(_) => panic!("expected TimedOut error"),
            Err(err) => err,
        };
        assert!(
            matches!(err, TransportError::TimedOut { timeout, .. } if timeout == Duration::from_millis(150)),
            "unexpected error: {err:?}"
        );
        assert!(
            err.to_string().contains("timed out after 150ms"),
            "err={err}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "timeout took too long: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn rpc_timeout_kills_and_marks_disconnected() {
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            r#"IFS= read -r _hello
printf '{"req_id":1,"type":"hello_ok","server_version":1,"user":"dev"}\n'
exec sleep 30"#,
        ]);
        let mut client = SshClient::connect_with_command_and_options(
            cmd,
            Duration::from_millis(150),
            None,
            None,
        )
        .expect("handshake should succeed");

        let start = Instant::now();
        let err = client
            .list_repos()
            .expect_err("expected RPC timeout on hung server");
        assert!(
            matches!(err, TransportError::TimedOut { .. }),
            "unexpected error: {err:?}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "timeout took too long: {:?}",
            start.elapsed()
        );

        // Subsequent calls fail immediately as Disconnected without blocking.
        let follow_up = client
            .list_repos()
            .expect_err("expected Disconnected after timeout");
        assert!(
            matches!(follow_up, TransportError::Disconnected { .. }),
            "unexpected follow-up error: {follow_up:?}"
        );
    }

    #[test]
    fn cancel_flag_aborts_hung_connect_promptly() {
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let trigger = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            cancel_bg.store(true, Ordering::Release);
        });

        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exec sleep 30"]);
        let start = Instant::now();
        let err = match SshClient::connect_with_command_and_options(
            cmd,
            Duration::from_secs(10),
            None,
            Some(cancel),
        ) {
            Ok(_) => panic!("expected cancellation disconnect"),
            Err(err) => err,
        };
        trigger.join().unwrap();
        assert!(
            matches!(err, TransportError::Disconnected { .. }),
            "unexpected error: {err:?}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "cancel took too long: {:?}",
            start.elapsed()
        );
    }
}
