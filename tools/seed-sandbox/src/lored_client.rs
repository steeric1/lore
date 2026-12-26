//! Synchronous NDJSON client speaking typed `lore-protocol` messages to a local `lored` process.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result, bail};
use lore_protocol::{
    CodeRefInput, ItemKind, ItemStatus, ItemSummary, ListItemsFilter, PROTOCOL_VERSION, Request,
    RequestEnvelope, Response, ResponseEnvelope, ThreadDetail, decode_ndjson_line,
    encode_ndjson_line,
};

pub struct CreateItemArgs {
    pub repo: String,
    pub kind: ItemKind,
    pub title: String,
    pub body: String,
    pub branch: Option<String>,
    pub commit_sha: Option<String>,
    pub tags: Vec<String>,
    pub code_refs: Vec<CodeRefInput>,
}

pub struct LoredClient {
    user: String,
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    stderr_thread: Option<JoinHandle<String>>,
    next_req_id: u64,
    closed: bool,
}

impl LoredClient {
    pub fn spawn_and_connect(lored_bin: &Path, db_path: &Path, user: &str) -> Result<Self> {
        let mut child = Command::new(lored_bin)
            .arg("--db")
            .arg(db_path)
            .args(["--user", user])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("failed to spawn lored ({user})"))?;

        let stdin = child.stdin.take().context("lored stdin not piped")?;
        let stdout = BufReader::new(child.stdout.take().context("lored stdout not piped")?);
        let mut stderr = child.stderr.take().context("lored stderr not piped")?;
        let stderr_thread = thread::spawn(move || {
            let mut buf = String::new();
            let _ = stderr.read_to_string(&mut buf);
            buf
        });

        let mut client = Self {
            user: user.to_string(),
            child,
            stdin: Some(stdin),
            stdout,
            stderr_thread: Some(stderr_thread),
            next_req_id: 1,
            closed: false,
        };

        let resp = client.request_ok(Request::Hello {
            protocol_version: PROTOCOL_VERSION,
        })?;
        match resp {
            Response::HelloOk { .. } => Ok(client),
            other => bail!("lored ({user}) expected hello_ok, got {other:?}"),
        }
    }

    fn request_ok(&mut self, payload: Request) -> Result<Response> {
        if self.closed {
            bail!("LoredClient ({}) is already closed", self.user);
        }
        let req_id = self.next_req_id;
        self.next_req_id += 1;

        let wire_line = encode_ndjson_line(&RequestEnvelope::new(req_id, payload))
            .context("encode NDJSON request")?;
        let stdin = self
            .stdin
            .as_mut()
            .context("LoredClient stdin already closed")?;
        stdin
            .write_all(wire_line.as_bytes())
            .and_then(|()| stdin.flush())
            .with_context(|| format!("write/flush NDJSON request to lored ({})", self.user))?;

        let mut raw_line = String::new();
        let bytes = self
            .stdout
            .read_line(&mut raw_line)
            .with_context(|| format!("read NDJSON response from lored ({})", self.user))?;
        if bytes == 0 {
            let stderr = self.take_stderr();
            bail!(
                "lored ({}) closed stdout unexpectedly. stderr: {}",
                self.user,
                stderr.trim()
            );
        }

        let resp: ResponseEnvelope = decode_ndjson_line(&raw_line).with_context(|| {
            format!(
                "invalid NDJSON line from lored ({}): {raw_line:?}",
                self.user
            )
        })?;
        if resp.req_id != req_id {
            bail!(
                "lored ({}) req_id mismatch: expected {req_id}, got {}",
                self.user,
                resp.req_id
            );
        }
        if let Response::Error { code, message } = resp.payload {
            bail!("lored ({}) error [{}]: {message}", self.user, code.as_str());
        }
        Ok(resp.payload)
    }

    pub fn list_repos(&mut self) -> Result<Vec<String>> {
        match self.request_ok(Request::ListRepos {})? {
            Response::Repos { repos } => Ok(repos),
            other => bail!("expected repos response, got {other:?}"),
        }
    }

    pub fn list_items(&mut self, filter: ListItemsFilter) -> Result<Vec<ItemSummary>> {
        match self.request_ok(Request::ListItems { filter })? {
            Response::Items { items } => Ok(items),
            other => bail!("expected items response, got {other:?}"),
        }
    }

    pub fn get_item(&mut self, id: i64) -> Result<ThreadDetail> {
        match self.request_ok(Request::GetItem { id })? {
            Response::ItemDetail { detail } => Ok(detail),
            other => bail!("expected item_detail response for #{id}, got {other:?}"),
        }
    }

    pub fn create_item(&mut self, args: CreateItemArgs) -> Result<ThreadDetail> {
        match self.request_ok(Request::CreateItem {
            repo: args.repo,
            kind: args.kind,
            title: args.title,
            body: args.body,
            branch: args.branch,
            commit_sha: args.commit_sha,
            tags: args.tags,
            code_refs: args.code_refs,
        })? {
            Response::ItemDetail { detail } => Ok(detail),
            other => bail!("expected item_detail response from create_item, got {other:?}"),
        }
    }

    pub fn add_comment(
        &mut self,
        item_id: i64,
        body: String,
        code_refs: Vec<CodeRefInput>,
    ) -> Result<()> {
        match self.request_ok(Request::AddComment {
            item_id,
            body,
            code_refs,
        })? {
            Response::CommentDetail { .. } => Ok(()),
            other => bail!("expected comment_detail response, got {other:?}"),
        }
    }

    pub fn set_item_pinned(&mut self, id: i64, pinned: bool) -> Result<ThreadDetail> {
        match self.request_ok(Request::SetItemPinned { id, pinned })? {
            Response::ItemDetail { detail } => Ok(detail),
            other => bail!("expected item_detail response from set_item_pinned, got {other:?}"),
        }
    }

    pub fn set_item_status(&mut self, id: i64, status: ItemStatus) -> Result<ThreadDetail> {
        match self.request_ok(Request::SetItemStatus { id, status })? {
            Response::ItemDetail { detail } => Ok(detail),
            other => bail!("expected item_detail response from set_item_status, got {other:?}"),
        }
    }

    pub fn close(mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        drop(self.stdin.take());
        let status = self
            .child
            .wait()
            .with_context(|| format!("wait for lored ({})", self.user))?;
        let stderr = self.take_stderr();
        if !status.success() {
            bail!(
                "lored ({}) exited with status {status}. stderr: {}",
                self.user,
                stderr.trim()
            );
        }
        Ok(())
    }

    fn take_stderr(&mut self) -> String {
        self.stderr_thread
            .take()
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default()
    }
}

impl Drop for LoredClient {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        drop(self.stdin.take());
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
        let _ = self.take_stderr();
    }
}
