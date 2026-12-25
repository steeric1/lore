//! System clipboard copy via OSC 52 plus non-hanging native clipboard fallback.

use std::io::Write;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const NATIVE_WAIT_TIMEOUT: Duration = Duration::from_millis(300);
const POLL_STEP: Duration = Duration::from_millis(10);

/// Mechanism used to copy text to the clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyMethod {
    NativeAndOsc52,
    Osc52Only,
}

/// Encodes `input` using standard RFC 4648 base64 with `=` padding.
pub fn encode_base64(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;

        out.push(BASE64_ALPHABET[((n >> 18) & 0x3f) as usize] as char);
        out.push(BASE64_ALPHABET[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(BASE64_ALPHABET[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(BASE64_ALPHABET[(n & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// Formats an OSC 52 terminal clipboard escape sequence (BEL-terminated).
pub fn format_osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", encode_base64(text.as_bytes()))
}

/// Writes an OSC 52 sequence to `writer` and flushes immediately.
pub fn write_osc52<W: Write>(writer: &mut W, text: &str) -> std::io::Result<()> {
    writer.write_all(format_osc52(text).as_bytes())?;
    writer.flush()
}

/// Runs a native clipboard command, sending `text` on stdin without blocking on daemonized tools.
///
/// stdout/stderr are redirected to null and `stdin` is closed immediately after writing. If the
/// process stays alive past `NATIVE_WAIT_TIMEOUT` (common for X11/Wayland selection owners),
/// treats it as success without hanging or killing the helper.
pub fn run_clipboard_command(program: &str, args: &[&str], text: &str) -> bool {
    let mut child = match Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return false,
    };

    if let Some(mut stdin) = child.stdin.take()
        && (stdin.write_all(text.as_bytes()).is_err() || stdin.flush().is_err())
    {
        let _ = child.wait();
        return false;
    }

    let deadline = Instant::now() + NATIVE_WAIT_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    return true;
                }
                thread::sleep(POLL_STEP);
            }
            Err(_) => return false,
        }
    }
}

/// Best-effort native OS clipboard copy.
pub fn copy_native_clipboard(text: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        return run_clipboard_command("pbcopy", &[], text);
    }

    #[cfg(target_os = "windows")]
    {
        return run_clipboard_command("clip", &[], text);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
            && run_clipboard_command("wl-copy", &[], text)
        {
            return true;
        }
        if std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()) {
            if run_clipboard_command("xclip", &["-selection", "clipboard"], text) {
                return true;
            }
            if run_clipboard_command("xsel", &["--clipboard", "--input"], text) {
                return true;
            }
        }
        false
    }

    #[cfg(not(any(unix, target_os = "windows")))]
    {
        let _ = text;
        false
    }
}

/// Sends OSC 52 to `writer` and attempts a native clipboard fallback.
pub fn copy_to_clipboard<W: Write>(writer: &mut W, text: &str) -> std::io::Result<CopyMethod> {
    write_osc52(writer, text)?;
    if copy_native_clipboard(text) {
        Ok(CopyMethod::NativeAndOsc52)
    } else {
        Ok(CopyMethod::Osc52Only)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foob"), "Zm9vYg==");
        assert_eq!(encode_base64(b"fooba"), "Zm9vYmE=");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn osc52_formatting_and_write() {
        let mut buf = Vec::new();
        write_osc52(&mut buf, "Refs #42").unwrap();
        let seq = String::from_utf8(buf).unwrap();
        assert_eq!(seq, format!("\x1b]52;c;{}\x07", encode_base64(b"Refs #42")));
    }

    #[test]
    fn run_clipboard_command_pipes_stdin_and_handles_missing_binary() {
        assert!(!run_clipboard_command(
            "lore-definitely-missing-clipboard-bin",
            &[],
            "Refs #1"
        ));

        let dir = TempDir::new().unwrap();
        let out_file = dir.path().join("clip.txt");
        let script = dir.path().join("fake_clip.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\ncat > \"{}\"\n", out_file.display()),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        assert!(run_clipboard_command(
            script.to_str().unwrap(),
            &[],
            "Refs #42"
        ));
        assert_eq!(std::fs::read_to_string(&out_file).unwrap(), "Refs #42");
    }
}
