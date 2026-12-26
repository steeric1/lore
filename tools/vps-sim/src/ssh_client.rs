//! Synchronous OpenSSH NDJSON client speaking typed `lore-protocol` messages.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result, bail};
use lore_protocol::{
    PROTOCOL_VERSION, Request, RequestEnvelope, Response, ResponseEnvelope, decode_ndjson_line,
    encode_ndjson_line,
};

pub fn build_ssh_ndjson_command(ssh_config: &Path, host_alias: &str, remote_cmd: &str) -> Command {
    let mut cmd = Command::new("ssh");
    cmd.args(["-T", "-o", "BatchMode=yes", "-F"])
        .arg(ssh_config)
        .arg(host_alias)
        .arg(remote_cmd);
    cmd
}

pub struct SshNdjsonClient {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    stderr_thread: Option<JoinHandle<String>>,
    next_req_id: u64,
    closed: bool,
}

impl SshNdjsonClient {
    pub fn spawn(ssh_config: &Path, host_alias: &str, remote_cmd: &str) -> Result<Self> {
        let mut cmd = build_ssh_ndjson_command(ssh_config, host_alias, remote_cmd);
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("failed to spawn ssh NDJSON session to {host_alias}"))?;

        let stdin = child.stdin.take().context("ssh child stdin not piped")?;
        let stdout = BufReader::new(child.stdout.take().context("ssh child stdout not piped")?);
        let mut stderr = child.stderr.take().context("ssh child stderr not piped")?;
        let stderr_thread = thread::spawn(move || {
            let mut buf = String::new();
            let _ = stderr.read_to_string(&mut buf);
            buf
        });

        Ok(Self {
            child,
            stdin: Some(stdin),
            stdout,
            stderr_thread: Some(stderr_thread),
            next_req_id: 1,
            closed: false,
        })
    }

    pub fn raw_request(&mut self, payload: Request) -> Result<Response> {
        if self.closed {
            bail!("SshNdjsonClient is already closed");
        }
        let req_id = self.next_req_id;
        self.next_req_id += 1;

        let wire_line = encode_ndjson_line(&RequestEnvelope::new(req_id, payload))
            .context("encode NDJSON request")?;
        let stdin = self
            .stdin
            .as_mut()
            .context("SshNdjsonClient stdin already closed")?;
        stdin
            .write_all(wire_line.as_bytes())
            .and_then(|()| stdin.flush())
            .context("write/flush NDJSON request to ssh stdin")?;

        let mut raw_line = String::new();
        let bytes = self
            .stdout
            .read_line(&mut raw_line)
            .context("read NDJSON response line from ssh stdout")?;
        if bytes == 0 {
            let stderr = self.take_stderr();
            bail!(
                "SSH NDJSON session closed stdout unexpectedly. stderr: {}",
                stderr.trim()
            );
        }

        let resp: ResponseEnvelope = decode_ndjson_line(&raw_line)
            .with_context(|| format!("Invalid NDJSON line from server ({raw_line:?})"))?;
        if resp.req_id != req_id {
            bail!("req_id mismatch: expected {req_id}, got {}", resp.req_id);
        }
        Ok(resp.payload)
    }

    pub fn request_ok(&mut self, payload: Request) -> Result<Response> {
        let resp = self.raw_request(payload)?;
        if let Response::Error { code, message } = resp {
            bail!("lored error [{}]: {message}", code.as_str());
        }
        Ok(resp)
    }

    pub fn connect(&mut self) -> Result<String> {
        let resp = self.request_ok(Request::Hello {
            protocol_version: PROTOCOL_VERSION,
        })?;
        match resp {
            Response::HelloOk { user, .. } if !user.is_empty() => Ok(user),
            other => bail!("expected hello_ok with user, got {other:?}"),
        }
    }

    pub fn close(mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        drop(self.stdin.take());
        let status = self.child.wait().context("wait for ssh NDJSON session")?;
        let stderr = self.take_stderr();
        if !status.success() {
            bail!(
                "SSH NDJSON session exited with status {status}. stderr: {}",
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

impl Drop for SshNdjsonClient {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_ssh_ndjson_command_enforces_batch_mode_and_no_pty() {
        let cmd = build_ssh_ndjson_command(
            Path::new("/tmp/lore-vps-sim/ssh_config"),
            "lore-sim-bob",
            "ignored-by-forced-cmd",
        );
        assert_eq!(cmd.get_program(), "ssh");
        let args: Vec<&str> = cmd
            .get_args()
            .map(|a| a.to_str().expect("utf8 arg"))
            .collect();
        assert_eq!(
            args,
            [
                "-T",
                "-o",
                "BatchMode=yes",
                "-F",
                "/tmp/lore-vps-sim/ssh_config",
                "lore-sim-bob",
                "ignored-by-forced-cmd",
            ]
        );
    }
}
