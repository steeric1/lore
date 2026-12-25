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
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use lore_protocol::{
    CodeRefInput, CommentDetail, DigestReport, ErrorCode, ItemKind, ItemStatus, ItemSummary,
    ListItemsFilter, PROTOCOL_VERSION, Request, RequestEnvelope, Response, ResponseEnvelope,
    ThreadDetail, decode_ndjson_line, encode_ndjson_line,
};

use crate::config::TransportTarget;
use crate::error::TransportError;

const MAX_STDERR_BYTES: usize = 8192;
const SHUTDOWN_GRACE: Duration = Duration::from_millis(200);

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
    stdout: BufReader<ChildStdout>,
    stderr_buf: Arc<Mutex<String>>,
    stderr_thread: Option<JoinHandle<()>>,
    next_req_id: u64,
    server_version: u32,
    user: String,
    disconnected: bool,
}

impl SshClient {
    /// Connects using a resolved `TransportTarget` (SSH or local command override).
    pub fn connect(target: &TransportTarget) -> Result<Self, TransportError> {
        Self::connect_with_command(target.to_command())
    }

    /// Spawns an arbitrary `Command` speaking NDJSON over stdio and runs the `hello` handshake.
    ///
    /// Tests use this (or `LORE_LOCAL_CMD`) to talk to a local `lored` binary without invoking SSH.
    pub fn connect_with_command(mut cmd: Command) -> Result<Self, TransportError> {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(TransportError::Spawn)?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| TransportError::Io(std::io::Error::other("child stdin not piped")))?;
        let stdout =
            BufReader::new(child.stdout.take().ok_or_else(|| {
                TransportError::Io(std::io::Error::other("child stdout not piped"))
            })?);
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| TransportError::Io(std::io::Error::other("child stderr not piped")))?;

        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let stderr_buf_clone = Arc::clone(&stderr_buf);
        let stderr_thread = thread::spawn(move || {
            drain_stderr(stderr, stderr_buf_clone);
        });

        let mut client = Self {
            child,
            stdin: Some(stdin),
            stdout,
            stderr_buf,
            stderr_thread: Some(stderr_thread),
            next_req_id: 1,
            server_version: 0,
            user: String::new(),
            disconnected: false,
        };

        let resp = match client.call(Request::Hello {
            protocol_version: PROTOCOL_VERSION,
        }) {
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
            } => {
                client.server_version = server_version;
                client.user = user;
                Ok(client)
            }
            _ => Err(TransportError::UnexpectedResponse),
        }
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
        if self.disconnected {
            return Err(TransportError::Disconnected {
                stderr: self.captured_stderr(),
            });
        }

        let req_id = self.next_req_id;
        self.next_req_id = self.next_req_id.wrapping_add(1).max(1);

        let line = encode_ndjson_line(&RequestEnvelope::new(req_id, request))
            .map_err(TransportError::Encode)?;

        let Some(stdin) = self.stdin.as_mut() else {
            self.disconnected = true;
            return Err(TransportError::Disconnected {
                stderr: self.captured_stderr(),
            });
        };

        if let Err(err) = stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.flush())
        {
            self.disconnected = true;
            if matches!(
                err.kind(),
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::UnexpectedEof
            ) {
                self.wait_briefly_for_stderr();
                return Err(TransportError::Disconnected {
                    stderr: self.captured_stderr(),
                });
            }
            return Err(TransportError::Io(err));
        }

        let mut resp_line = String::new();
        let bytes = self
            .stdout
            .read_line(&mut resp_line)
            .map_err(TransportError::Io)?;
        if bytes == 0 {
            self.disconnected = true;
            self.wait_briefly_for_stderr();
            return Err(TransportError::Disconnected {
                stderr: self.captured_stderr(),
            });
        }

        let env: ResponseEnvelope =
            decode_ndjson_line(&resp_line).map_err(TransportError::Decode)?;
        if env.req_id != req_id {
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

    fn captured_stderr(&self) -> String {
        self.stderr_buf
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    fn wait_briefly_for_stderr(&mut self) {
        let deadline = Instant::now() + Duration::from_millis(50);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        if let Some(handle) = self.stderr_thread.take()
            && matches!(self.child.try_wait(), Ok(Some(_)))
        {
            let _ = handle.join();
        }
    }
}

impl Drop for SshClient {
    fn drop(&mut self) {
        // Closing stdin signals EOF to lored so it can exit cleanly.
        drop(self.stdin.take());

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

        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

fn drain_stderr<R: Read>(mut reader: R, buf: Arc<Mutex<String>>) {
    let mut chunk = [0u8; 1024];
    let mut captured = Vec::new();

    loop {
        match reader.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let remaining = MAX_STDERR_BYTES.saturating_sub(captured.len());
                if remaining > 0 {
                    let take = n.min(remaining);
                    captured.extend_from_slice(&chunk[..take]);
                    if let Ok(mut guard) = buf.lock() {
                        *guard = String::from_utf8_lossy(&captured).into_owned();
                    }
                }
            }
        }
    }
}
