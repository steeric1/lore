//! Shared timestamped verbose logging primitives for `lore` CLI and TUI.
//!
//! Both console `stderr` output and the TUI verbose log modal format entries through
//! [`VerboseLogEntry::format_line`] so the two views stay identical.

use std::io::Write;
use std::process::Command;
use std::sync::Arc;

use chrono::{DateTime, SecondsFormat, Utc};

/// Category tag for a verbose log entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogKind {
    Request,
    Response,
    Info,
    Warning,
    Error,
}

impl LogKind {
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Request => "-->",
            Self::Response => "<--",
            Self::Info => "INF",
            Self::Warning => "WRN",
            Self::Error => "ERR",
        }
    }
}

/// A single timestamped verbose log line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerboseLogEntry {
    pub timestamp: DateTime<Utc>,
    pub kind: LogKind,
    pub message: String,
}

impl VerboseLogEntry {
    pub fn now(kind: LogKind, message: impl Into<String>) -> Self {
        Self {
            timestamp: Utc::now(),
            kind,
            message: message.into(),
        }
    }

    pub fn timestamp_str(&self) -> String {
        self.timestamp.to_rfc3339_opts(SecondsFormat::Millis, true)
    }

    pub fn format_line(&self) -> String {
        format!(
            "[{}] {} {}",
            self.timestamp_str(),
            self.kind.tag(),
            self.message
        )
    }
}

/// Thread-safe callback receiving emitted verbose log entries.
pub type VerboseSink = Arc<dyn Fn(VerboseLogEntry) + Send + Sync>;

/// Emits a log entry only when `sink` is `Some`, avoiding timestamp and string formatting
/// overhead when `--verbose` is disabled.
pub fn emit_log(sink: Option<&VerboseSink>, kind: LogKind, make_msg: impl FnOnce() -> String) {
    if let Some(sink) = sink {
        sink(VerboseLogEntry::now(kind, make_msg()));
    }
}

/// Writes one formatted verbose log line to `stderr` and flushes immediately.
pub fn write_entry_to_stderr(entry: &VerboseLogEntry) {
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "{}", entry.format_line());
    let _ = stderr.flush();
}

/// Returns a [`VerboseSink`] that writes immediately to `stderr`.
pub fn stderr_sink() -> VerboseSink {
    Arc::new(|entry| write_entry_to_stderr(&entry))
}

fn format_arg_display(arg: &str) -> String {
    if arg.is_empty()
        || arg
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '\'' | '"' | '\\'))
    {
        let escaped = arg.replace('\'', "'\\''");
        format!("'{escaped}'")
    } else {
        arg.to_string()
    }
}

/// Formats a `std::process::Command` program and arguments into a readable command line.
pub fn format_command_display(cmd: &Command) -> String {
    let mut parts = Vec::new();
    parts.push(format_arg_display(&cmd.get_program().to_string_lossy()));
    for arg in cmd.get_args() {
        parts.push(format_arg_display(&arg.to_string_lossy()));
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[test]
    fn format_line_uses_utc_millis_and_tags() {
        let ts = DateTime::parse_from_rfc3339("2026-12-25T17:20:09.123456Z")
            .unwrap()
            .with_timezone(&Utc);
        let req = VerboseLogEntry {
            timestamp: ts,
            kind: LogKind::Request,
            message: r#"{"req_id":1,"type":"hello"}"#.to_string(),
        };
        assert_eq!(
            req.format_line(),
            r#"[2026-12-25T17:20:09.123Z] --> {"req_id":1,"type":"hello"}"#
        );

        let resp = VerboseLogEntry {
            timestamp: ts,
            kind: LogKind::Response,
            message: r#"(14ms) {"req_id":1,"type":"hello_ok"}"#.to_string(),
        };
        assert_eq!(
            resp.format_line(),
            r#"[2026-12-25T17:20:09.123Z] <-- (14ms) {"req_id":1,"type":"hello_ok"}"#
        );

        assert_eq!(LogKind::Info.tag(), "INF");
        assert_eq!(LogKind::Warning.tag(), "WRN");
        assert_eq!(LogKind::Error.tag(), "ERR");
    }

    #[test]
    fn emit_log_is_lazy_when_sink_is_none() {
        let mut called = false;
        emit_log(None, LogKind::Info, || {
            called = true;
            "should not run".to_string()
        });
        assert!(!called);

        let entries = Arc::new(Mutex::new(Vec::new()));
        let entries_clone = Arc::clone(&entries);
        let sink: VerboseSink = Arc::new(move |entry| {
            entries_clone.lock().unwrap().push(entry);
        });
        emit_log(Some(&sink), LogKind::Warning, || "disk full".to_string());
        let recorded = entries.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].kind, LogKind::Warning);
        assert_eq!(recorded[0].message, "disk full");
    }

    #[test]
    fn format_command_display_quotes_spaces_and_single_quotes() {
        let mut cmd = Command::new("ssh");
        cmd.args([
            "-T",
            "-o",
            "BatchMode=yes",
            "lore@vps.example.com",
            "lored --db '/tmp/my db/lore.db'",
        ]);
        assert_eq!(
            format_command_display(&cmd),
            "ssh -T -o BatchMode=yes lore@vps.example.com 'lored --db '\\''/tmp/my db/lore.db'\\'''"
        );

        let mut simple = Command::new("lored");
        simple.args(["--db", "/tmp/lore.db"]);
        assert_eq!(format_command_display(&simple), "lored --db /tmp/lore.db");
    }
}
