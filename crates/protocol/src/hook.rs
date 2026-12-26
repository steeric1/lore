//! Remote Git `post-receive` hook wire contract and pure parsing/validation helpers.
//!
//! Kept intentionally independent of the developer `PROTOCOL_VERSION` and `Request`/`Response`
//! enums so `lored ingest-push` exposes a minimal, least-privilege ingestion surface and
//! `lore-hook` shares compile-time-checked types without pulling in SQLite or `lore-server`.

use std::io::BufRead;

use serde::{Deserialize, Serialize};

use crate::error::ProtocolError;
use crate::types::ErrorCode;
use crate::validation::validate_repo_name;

/// Wire protocol version for remote `post-receive` hook ingestion (`lore-hook` <-> `lored ingest-push`).
pub const HOOK_PROTOCOL_VERSION: u32 = 1;

/// Maximum number of commits allowed in a single `HookPushRequest` NDJSON line.
pub const MAX_HOOK_COMMITS_PER_BATCH: usize = 200;

/// Maximum size in bytes of a single NDJSON line accepted by `lored ingest-push`.
pub const MAX_HOOK_LINE_BYTES: usize = 1024 * 1024;

/// Maximum byte length of `HookCommit::author`.
pub const MAX_HOOK_AUTHOR_BYTES: usize = 256;

/// Maximum byte length of `HookCommit::summary`.
pub const MAX_HOOK_SUMMARY_BYTES: usize = 1024;

/// Maximum byte length of `HookCommit::message`.
pub const MAX_HOOK_MESSAGE_BYTES: usize = 65_536;

/// One `<oldrev> <newrev> <refname>` line received from Git's `post-receive` hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefUpdate {
    pub oldrev: String,
    pub newrev: String,
    pub refname: String,
}

/// Commit metadata transferred from `lore-hook` to `lored ingest-push`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HookCommit {
    pub sha: String,
    pub author: String,
    pub summary: String,
    pub message: String,
}

/// One bounded NDJSON batch sent by `lore-hook` to `lored ingest-push`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HookPushRequest {
    pub protocol_version: u32,
    pub repo: String,
    #[serde(default)]
    pub commits: Vec<HookCommit>,
}

/// Ingestion outcome counters returned by `lored ingest-push`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct HookIngestStats {
    pub inserted_links: u64,
    pub duplicate_links: u64,
    pub closed_items: u64,
    pub skipped_missing_items: u64,
}

impl HookIngestStats {
    /// Accumulates counters from another batch using saturating arithmetic.
    pub fn add_assign(&mut self, other: &Self) {
        self.inserted_links = self.inserted_links.saturating_add(other.inserted_links);
        self.duplicate_links = self.duplicate_links.saturating_add(other.duplicate_links);
        self.closed_items = self.closed_items.saturating_add(other.closed_items);
        self.skipped_missing_items = self
            .skipped_missing_items
            .saturating_add(other.skipped_missing_items);
    }
}

/// NDJSON response emitted by `lored ingest-push` for each `HookPushRequest`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HookPushResponse {
    IngestOk {
        server_version: u32,
        stats: HookIngestStats,
    },
    Error {
        code: ErrorCode,
        message: String,
    },
}

impl HookPushResponse {
    pub fn error(code: ErrorCode, message: impl Into<String>) -> Self {
        Self::Error {
            code,
            message: message.into(),
        }
    }
}

/// Returns `true` for all-zero Git OIDs (supports both SHA-1 and SHA-256).
pub fn is_zero_oid(oid: &str) -> bool {
    !oid.is_empty() && oid.bytes().all(|b| b == b'0')
}

/// Returns `true` for valid 40..=64 character ASCII hexadecimal Git OIDs (SHA-1 and SHA-256).
pub fn is_valid_hex_oid(oid: &str) -> bool {
    (40..=64).contains(&oid.len()) && oid.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Parses Git `post-receive` lines (`<oldrev> <newrev> <refname>`) from `reader`.
///
/// Blank lines are ignored; malformed lines or invalid OIDs are skipped and recorded as warnings.
pub fn parse_post_receive_lines<R: BufRead>(
    mut reader: R,
) -> std::io::Result<(Vec<RefUpdate>, Vec<String>)> {
    let mut updates = Vec::new();
    let mut warnings = Vec::new();
    let mut line = String::new();
    let mut line_no = 0usize;

    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        line_no += 1;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.len() != 3 {
            warnings.push(format!(
                "line {line_no}: expected '<oldrev> <newrev> <refname>', got '{trimmed}'"
            ));
            continue;
        }

        let (oldrev, newrev, refname) = (parts[0], parts[1], parts[2]);
        if !is_valid_hex_oid(oldrev) || !is_valid_hex_oid(newrev) {
            warnings.push(format!(
                "line {line_no}: invalid object ID in ref update '{trimmed}'"
            ));
            continue;
        }

        updates.push(RefUpdate {
            oldrev: oldrev.to_string(),
            newrev: newrev.to_string(),
            refname: refname.to_string(),
        });
    }

    Ok((updates, warnings))
}

/// Validates a [`HookPushRequest`] against repository naming rules, OID format, control-byte
/// constraints, and per-batch / per-field byte limits. Returns the validated repo name.
pub fn validate_hook_push_request(req: &HookPushRequest) -> Result<String, ProtocolError> {
    let safe_repo = validate_repo_name(&req.repo)?;

    if req.commits.len() > MAX_HOOK_COMMITS_PER_BATCH {
        return Err(ProtocolError::InvalidHookPush {
            reason: format!(
                "batch contains {} commits, exceeding maximum of {MAX_HOOK_COMMITS_PER_BATCH}",
                req.commits.len()
            ),
        });
    }

    for (idx, commit) in req.commits.iter().enumerate() {
        if !is_valid_hex_oid(&commit.sha) {
            return Err(ProtocolError::InvalidHookPush {
                reason: format!("commit[{idx}]: invalid hex SHA '{}'", commit.sha),
            });
        }
        if commit.author.len() > MAX_HOOK_AUTHOR_BYTES {
            return Err(ProtocolError::InvalidHookPush {
                reason: format!(
                    "commit[{idx}]: author exceeds maximum of {MAX_HOOK_AUTHOR_BYTES} bytes"
                ),
            });
        }
        if commit
            .author
            .bytes()
            .any(|b| matches!(b, b'\0' | b'\r' | b'\n'))
        {
            return Err(ProtocolError::InvalidHookPush {
                reason: format!("commit[{idx}]: author cannot contain NUL, CR, or LF"),
            });
        }
        if commit.summary.len() > MAX_HOOK_SUMMARY_BYTES {
            return Err(ProtocolError::InvalidHookPush {
                reason: format!(
                    "commit[{idx}]: summary exceeds maximum of {MAX_HOOK_SUMMARY_BYTES} bytes"
                ),
            });
        }
        if commit
            .summary
            .bytes()
            .any(|b| matches!(b, b'\0' | b'\r' | b'\n'))
        {
            return Err(ProtocolError::InvalidHookPush {
                reason: format!("commit[{idx}]: summary cannot contain NUL, CR, or LF"),
            });
        }
        if commit.message.len() > MAX_HOOK_MESSAGE_BYTES {
            return Err(ProtocolError::InvalidHookPush {
                reason: format!(
                    "commit[{idx}]: message exceeds maximum of {MAX_HOOK_MESSAGE_BYTES} bytes"
                ),
            });
        }
        if commit.message.contains('\0') {
            return Err(ProtocolError::InvalidHookPush {
                reason: format!("commit[{idx}]: message cannot contain NUL bytes"),
            });
        }
    }

    Ok(safe_repo)
}

/// Truncates `s` to at most `max_bytes` bytes without splitting a UTF-8 code point.
///
/// Returns `(slice, truncated)`.
pub fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> (&str, bool) {
    if s.len() <= max_bytes {
        return (s, false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (&s[..end], true)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use serde_json::Value;

    use super::*;
    use crate::types::PROTOCOL_VERSION;
    use crate::wire::{decode_ndjson_line, encode_ndjson_line};

    fn sample_sha(fill: char) -> String {
        std::iter::repeat_n(fill, 40).collect()
    }

    fn sample_commit() -> HookCommit {
        HookCommit {
            sha: sample_sha('a'),
            author: "Alice Å".to_string(),
            summary: "Fix retry loop (Fixes #42)".to_string(),
            message: "Fix retry loop (Fixes #42)\n\nDetails with \"quotes\" and 🦀\n".to_string(),
        }
    }

    #[test]
    fn versions_and_ndjson_round_trip() {
        assert_eq!(PROTOCOL_VERSION, 1);
        assert_eq!(HOOK_PROTOCOL_VERSION, 1);

        let req = HookPushRequest {
            protocol_version: HOOK_PROTOCOL_VERSION,
            repo: "billing".to_string(),
            commits: vec![sample_commit()],
        };
        let encoded = encode_ndjson_line(&req).expect("encode HookPushRequest");
        assert!(encoded.ends_with('\n'));
        assert!(!encoded[..encoded.len() - 1].contains('\n'));
        let decoded: HookPushRequest = decode_ndjson_line(&encoded).expect("decode request");
        assert_eq!(decoded, req);

        // Omitted `commits` defaults to empty vec.
        let minimal = r#"{"protocol_version":1,"repo":"billing"}"#.to_string() + "\r\n";
        let minimal_decoded: HookPushRequest =
            decode_ndjson_line(&minimal).expect("decode minimal");
        assert!(minimal_decoded.commits.is_empty());

        let ok_resp = HookPushResponse::IngestOk {
            server_version: HOOK_PROTOCOL_VERSION,
            stats: HookIngestStats {
                inserted_links: 2,
                duplicate_links: 1,
                closed_items: 1,
                skipped_missing_items: 3,
            },
        };
        let ok_line = encode_ndjson_line(&ok_resp).expect("encode ok");
        let ok_json: Value = serde_json::from_str(ok_line.trim()).expect("json");
        assert_eq!(ok_json["type"], "ingest_ok");
        assert_eq!(
            decode_ndjson_line::<HookPushResponse>(&ok_line).unwrap(),
            ok_resp
        );

        let err_resp = HookPushResponse::error(ErrorCode::VersionMismatch, "mismatch");
        let err_line = encode_ndjson_line(&err_resp).expect("encode err");
        let err_json: Value = serde_json::from_str(err_line.trim()).expect("json");
        assert_eq!(err_json["type"], "error");
        assert_eq!(err_json["code"], "version_mismatch");
        assert_eq!(
            decode_ndjson_line::<HookPushResponse>(&err_line).unwrap(),
            err_resp
        );
    }

    #[test]
    fn stats_add_assign_saturates() {
        let mut a = HookIngestStats {
            inserted_links: u64::MAX,
            duplicate_links: 1,
            closed_items: 2,
            skipped_missing_items: 3,
        };
        let b = HookIngestStats {
            inserted_links: 5,
            duplicate_links: 4,
            closed_items: 3,
            skipped_missing_items: 2,
        };
        a.add_assign(&b);
        assert_eq!(a.inserted_links, u64::MAX);
        assert_eq!(a.duplicate_links, 5);
        assert_eq!(a.closed_items, 5);
        assert_eq!(a.skipped_missing_items, 5);
    }

    #[test]
    fn oid_helpers_sha1_and_sha256() {
        assert!(is_zero_oid(&"0".repeat(40)));
        assert!(is_zero_oid(&"0".repeat(64)));
        assert!(!is_zero_oid(""));
        assert!(!is_zero_oid(&format!("{}1", "0".repeat(39))));

        assert!(is_valid_hex_oid(&"a".repeat(40)));
        assert!(is_valid_hex_oid(&"0123456789abcdefABCDEF".repeat(2)));
        assert!(is_valid_hex_oid(&"f".repeat(64)));
        assert!(!is_valid_hex_oid(&"a".repeat(39)));
        assert!(!is_valid_hex_oid(&"a".repeat(65)));
        assert!(!is_valid_hex_oid(&format!("{}g", "a".repeat(39))));
    }

    #[test]
    fn parse_post_receive_lines_skips_blank_and_malformed() {
        let sha1 = "a".repeat(40);
        let sha2 = "b".repeat(40);
        let sha256_a = "c".repeat(64);
        let sha256_b = "d".repeat(64);
        let input = format!(
            "\n  \nbad line\n--bad {sha2} refs/heads/main\n{sha1} nothex refs/heads/main\n\
             {sha1} {sha2} refs/heads/main\n{sha256_a} {sha256_b} refs/tags/v1.0\n"
        );
        let (updates, warnings) = parse_post_receive_lines(Cursor::new(input)).unwrap();
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0].oldrev, sha1);
        assert_eq!(updates[0].newrev, sha2);
        assert_eq!(updates[0].refname, "refs/heads/main");
        assert_eq!(updates[1].oldrev, sha256_a);
        assert_eq!(updates[1].newrev, sha256_b);
        assert_eq!(updates[1].refname, "refs/tags/v1.0");
        assert_eq!(warnings.len(), 3);
    }

    #[test]
    fn validate_hook_push_request_checks_bounds_and_control_bytes() {
        let valid = HookPushRequest {
            protocol_version: HOOK_PROTOCOL_VERSION,
            repo: "billing".to_string(),
            commits: vec![sample_commit()],
        };
        assert_eq!(validate_hook_push_request(&valid).unwrap(), "billing");

        let empty = HookPushRequest {
            protocol_version: HOOK_PROTOCOL_VERSION,
            repo: "billing".to_string(),
            commits: vec![],
        };
        assert!(validate_hook_push_request(&empty).is_ok());

        let bad_repo = HookPushRequest {
            repo: "../escape".to_string(),
            ..valid.clone()
        };
        assert!(validate_hook_push_request(&bad_repo).is_err());

        let too_many = HookPushRequest {
            commits: vec![sample_commit(); MAX_HOOK_COMMITS_PER_BATCH + 1],
            ..valid.clone()
        };
        assert!(matches!(
            validate_hook_push_request(&too_many),
            Err(ProtocolError::InvalidHookPush { .. })
        ));

        let bad_sha = HookPushRequest {
            commits: vec![HookCommit {
                sha: "not-a-sha".to_string(),
                ..sample_commit()
            }],
            ..valid.clone()
        };
        assert!(validate_hook_push_request(&bad_sha).is_err());

        for bad_author in [
            "Alice\nBob".to_string(),
            "Alice\rBob".to_string(),
            "Alice\0Bob".to_string(),
            "a".repeat(MAX_HOOK_AUTHOR_BYTES + 1),
        ] {
            let req = HookPushRequest {
                commits: vec![HookCommit {
                    author: bad_author,
                    ..sample_commit()
                }],
                ..valid.clone()
            };
            assert!(validate_hook_push_request(&req).is_err());
        }

        for bad_summary in [
            "line1\nline2".to_string(),
            "line1\rline2".to_string(),
            "line1\0line2".to_string(),
            "s".repeat(MAX_HOOK_SUMMARY_BYTES + 1),
        ] {
            let req = HookPushRequest {
                commits: vec![HookCommit {
                    summary: bad_summary,
                    ..sample_commit()
                }],
                ..valid.clone()
            };
            assert!(validate_hook_push_request(&req).is_err());
        }

        for bad_message in [
            "msg\0nul".to_string(),
            "m".repeat(MAX_HOOK_MESSAGE_BYTES + 1),
        ] {
            let req = HookPushRequest {
                commits: vec![HookCommit {
                    message: bad_message,
                    ..sample_commit()
                }],
                ..valid.clone()
            };
            assert!(validate_hook_push_request(&req).is_err());
        }
    }

    #[test]
    fn truncate_utf8_bytes_respects_char_boundaries() {
        assert_eq!(truncate_utf8_bytes("hello", 5), ("hello", false));
        assert_eq!(truncate_utf8_bytes("hello", 10), ("hello", false));
        assert_eq!(truncate_utf8_bytes("hello", 3), ("hel", true));

        // Each Finnish char Å, Ä, Ö is 2 UTF-8 bytes.
        assert_eq!(truncate_utf8_bytes("ÅÄÖ", 3), ("Å", true));
        assert_eq!(truncate_utf8_bytes("ÅÄÖ", 4), ("ÅÄ", true));
        assert_eq!(truncate_utf8_bytes("ÅÄÖ", 6), ("ÅÄÖ", false));

        // Crab emoji 🦀 is 4 UTF-8 bytes.
        assert_eq!(truncate_utf8_bytes("a🦀b", 1), ("a", true));
        assert_eq!(truncate_utf8_bytes("a🦀b", 4), ("a", true));
        assert_eq!(truncate_utf8_bytes("a🦀b", 5), ("a🦀", true));
        assert_eq!(truncate_utf8_bytes("a🦀b", 6), ("a🦀b", false));
        assert_eq!(truncate_utf8_bytes("🦀", 2), ("", true));
    }
}
