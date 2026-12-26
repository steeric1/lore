use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use lore_protocol::{
    HookIngestStats, HookPushRequest, HookPushResponse, MAX_HOOK_LINE_BYTES, decode_ndjson_line,
    encode_ndjson_line,
};

use crate::error::HookTransportError;

const MAX_STDERR_BYTES: usize = 8192;
const EXIT_GRACE: Duration = Duration::from_millis(500);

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

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<bool, HookTransportError> {
    buf.clear();
    let mut saw_any = false;

    loop {
        let available = reader.fill_buf().map_err(HookTransportError::Io)?;
        if available.is_empty() {
            return Ok(saw_any);
        }
        saw_any = true;

        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let chunk = &available[..=pos];
            if buf.len().saturating_add(chunk.len()) > max_bytes {
                reader.consume(pos + 1);
                return Err(HookTransportError::Decode(format!(
                    "server response exceeded maximum size of {max_bytes} bytes"
                )));
            }
            buf.extend_from_slice(chunk);
            reader.consume(pos + 1);
            return Ok(true);
        }

        let len = available.len();
        if buf.len().saturating_add(len) > max_bytes {
            reader.consume(len);
            return Err(HookTransportError::Decode(format!(
                "server response exceeded maximum size of {max_bytes} bytes"
            )));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
    }
}

fn captured_stderr(buf: &Arc<Mutex<String>>) -> String {
    buf.lock().map(|g| g.clone()).unwrap_or_default()
}

fn wait_for_exit(child: &mut Child, deadline: Instant) -> Option<i32> {
    let grace_deadline = deadline.min(Instant::now() + EXIT_GRACE);
    while Instant::now() < grace_deadline {
        match child.try_wait() {
            Ok(Some(status)) => return status.code(),
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(_) => return None,
        }
    }
    let _ = child.kill();
    child.wait().ok().and_then(|s| s.code())
}

/// Streams all `batches` over a single child process (`ssh` or `LORE_HOOK_LOCAL_CMD`),
/// enforcing an end-to-end wall-clock `timeout` and capturing bounded `stderr` diagnostics.
pub fn send_push_batches(
    cmd: Command,
    batches: &[HookPushRequest],
    timeout: Duration,
) -> Result<HookIngestStats, HookTransportError> {
    let (_server_version, stats) = send_batches_with_version(cmd, batches, timeout)?;
    Ok(stats)
}

/// Sends a single non-mutating `HookPushRequest` probe over `cmd` and returns the
/// server's reported `HOOK_PROTOCOL_VERSION`.
pub fn probe_ingest_push(
    cmd: Command,
    req: &HookPushRequest,
    timeout: Duration,
) -> Result<u32, HookTransportError> {
    let (server_version, _stats) =
        send_batches_with_version(cmd, std::slice::from_ref(req), timeout)?;
    server_version.ok_or_else(|| HookTransportError::Disconnected {
        stderr: String::new(),
    })
}

fn send_batches_with_version(
    mut cmd: Command,
    batches: &[HookPushRequest],
    timeout: Duration,
) -> Result<(Option<u32>, HookIngestStats), HookTransportError> {
    let timeout_secs = timeout.as_secs().max(1);
    let deadline = Instant::now() + timeout;

    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(HookTransportError::Spawn)?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| HookTransportError::Io(std::io::Error::other("child stdin not piped")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| HookTransportError::Io(std::io::Error::other("child stdout not piped")))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| HookTransportError::Io(std::io::Error::other("child stderr not piped")))?;

    let stderr_buf = Arc::new(Mutex::new(String::new()));
    let stderr_buf_clone = Arc::clone(&stderr_buf);
    let stderr_thread = thread::spawn(move || drain_stderr(stderr, stderr_buf_clone));

    let batches_owned = batches.to_vec();
    let (tx, rx) = mpsc::channel::<Result<(Option<u32>, HookIngestStats), HookTransportError>>();
    let io_thread = thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line_buf = Vec::new();
        let mut total = HookIngestStats::default();
        let mut last_server_version = None;

        for batch in &batches_owned {
            let encoded = match encode_ndjson_line(batch) {
                Ok(line) => line,
                Err(err) => {
                    let _ = tx.send(Err(HookTransportError::Encode(err.to_string())));
                    return;
                }
            };

            if let Err(err) = stdin
                .write_all(encoded.as_bytes())
                .and_then(|()| stdin.flush())
            {
                let res = if matches!(
                    err.kind(),
                    std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::UnexpectedEof
                ) {
                    Err(HookTransportError::Disconnected {
                        stderr: String::new(),
                    })
                } else {
                    Err(HookTransportError::Io(err))
                };
                let _ = tx.send(res);
                return;
            }

            let got_line = match read_bounded_line(&mut reader, &mut line_buf, MAX_HOOK_LINE_BYTES)
            {
                Ok(got) => got,
                Err(err) => {
                    let _ = tx.send(Err(err));
                    return;
                }
            };
            if !got_line {
                let _ = tx.send(Err(HookTransportError::Disconnected {
                    stderr: String::new(),
                }));
                return;
            }

            let line_str = match std::str::from_utf8(&line_buf) {
                Ok(s) => s,
                Err(err) => {
                    let _ = tx.send(Err(HookTransportError::Decode(format!(
                        "server response is not valid UTF-8: {err}"
                    ))));
                    return;
                }
            };

            let resp: HookPushResponse = match decode_ndjson_line(line_str) {
                Ok(resp) => resp,
                Err(err) => {
                    let _ = tx.send(Err(HookTransportError::Decode(err.to_string())));
                    return;
                }
            };

            match resp {
                HookPushResponse::IngestOk {
                    server_version,
                    stats,
                } => {
                    last_server_version = Some(server_version);
                    total.add_assign(&stats);
                }
                HookPushResponse::Error { code, message } => {
                    let _ = tx.send(Err(HookTransportError::ServerError { code, message }));
                    return;
                }
            }
        }

        // Drop stdin to signal EOF so the remote command exits cleanly.
        drop(stdin);
        let _ = tx.send(Ok((last_server_version, total)));
    });

    let remaining = deadline.saturating_duration_since(Instant::now());
    let io_result = match rx.recv_timeout(remaining) {
        Ok(res) => res,
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = io_thread.join();
            let _ = stderr_thread.join();
            return Err(HookTransportError::Timeout {
                timeout_secs,
                stderr: captured_stderr(&stderr_buf),
            });
        }
    };

    let exit_code = wait_for_exit(&mut child, deadline);
    let _ = io_thread.join();
    let _ = stderr_thread.join();
    let stderr_text = captured_stderr(&stderr_buf);

    match io_result {
        Ok(outcome) => match exit_code {
            Some(0) | None => Ok(outcome),
            Some(status) => Err(HookTransportError::NonZeroExit {
                status,
                stderr: stderr_text,
            }),
        },
        Err(HookTransportError::Disconnected { .. }) => Err(HookTransportError::Disconnected {
            stderr: stderr_text,
        }),
        Err(other) => Err(other),
    }
}

#[cfg(test)]
mod tests {
    use lore_protocol::{ErrorCode, HOOK_PROTOCOL_VERSION, HookCommit};

    use super::*;

    fn sample_batch() -> HookPushRequest {
        HookPushRequest {
            protocol_version: HOOK_PROTOCOL_VERSION,
            repo: "billing".to_string(),
            commits: vec![HookCommit {
                sha: "a".repeat(40),
                author: "Alice".to_string(),
                summary: "Refs #1".to_string(),
                message: "Refs #1".to_string(),
            }],
        }
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_hung_child_promptly() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "exec sleep 30"]);
        let start = Instant::now();
        let err = send_push_batches(cmd, &[sample_batch()], Duration::from_millis(150))
            .expect_err("expected timeout");
        assert!(matches!(err, HookTransportError::Timeout { .. }));
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "timeout took too long: {:?}",
            start.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn captures_stderr_on_eof_and_reports_decode_error() {
        let mut eof_cmd = Command::new("sh");
        eof_cmd.args(["-c", "echo 'auth denied' >&2; exit 255"]);
        let err = send_push_batches(eof_cmd, &[sample_batch()], Duration::from_secs(5))
            .expect_err("expected disconnect");
        assert!(matches!(err, HookTransportError::Disconnected { .. }));
        assert!(err.to_string().contains("auth denied"), "err={err}");

        let mut bad_json_cmd = Command::new("sh");
        bad_json_cmd.args(["-c", "IFS= read -r _line; printf 'not-json\\n'"]);
        let err = send_push_batches(bad_json_cmd, &[sample_batch()], Duration::from_secs(5))
            .expect_err("expected decode error");
        assert!(matches!(err, HookTransportError::Decode(_)));
    }

    #[cfg(unix)]
    #[test]
    fn probe_ingest_push_returns_version_and_surfaces_mismatch() {
        let probe_req = HookPushRequest {
            protocol_version: HOOK_PROTOCOL_VERSION,
            repo: "billing".to_string(),
            commits: vec![],
        };

        let mut ok_cmd = Command::new("sh");
        ok_cmd.args([
            "-c",
            r#"read -r _ && printf '{"type":"ingest_ok","server_version":1,"stats":{"inserted_links":0,"duplicate_links":0,"closed_items":0,"skipped_missing_items":0}}\n'"#,
        ]);
        let version = probe_ingest_push(ok_cmd, &probe_req, Duration::from_secs(5))
            .expect("expected ingest_ok version");
        assert_eq!(version, 1);

        let mut mismatch_cmd = Command::new("sh");
        mismatch_cmd.args([
            "-c",
            r#"read -r _ && printf '{"type":"error","code":"version_mismatch","message":"client=1, server=2"}\n'"#,
        ]);
        let err = probe_ingest_push(mismatch_cmd, &probe_req, Duration::from_secs(5))
            .expect_err("expected version mismatch error");
        assert!(matches!(
            err,
            HookTransportError::ServerError {
                code: ErrorCode::VersionMismatch,
                ..
            }
        ));
    }
}
