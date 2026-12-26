//! Bare-repo `post-receive` Git hook ingestion (`lored ingest-hook`).
//!
//! # Hard Invariant #8
//! Parsing, missing `#ID`s, branch deletions, and non-fatal Git errors must never block
//! `git push`. This module collects non-fatal diagnostics as warnings, writes nothing to
//! `stdout`, and relies on `main.rs` to log warnings to `stderr` and exit `0`.

use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use lore_protocol::{
    CommitAction, ErrorCode, HOOK_PROTOCOL_VERSION, HookCommit, HookIngestStats, HookPushRequest,
    HookPushResponse, MAX_HOOK_LINE_BYTES, decode_ndjson_line, encode_ndjson_line,
    validate_hook_push_request, validate_repo_name,
};
pub use lore_protocol::{RefUpdate, is_zero_oid, parse_post_receive_lines};
use regex::Regex;

use crate::db::{CommitLinkIngest, IngestStats, Store};
use crate::error::ServerError;

/// Maximum number of NDJSON push batches accepted in a single `lored ingest-push` session.
pub const MAX_HOOK_BATCHES_PER_SESSION: usize = 500;

/// Configuration for a restricted `lored ingest-push` session.
#[derive(Debug, Clone, Default)]
pub struct IngestPushConfig {
    /// Optional repository name allow-list; when set, pushes for any other repo fail with `forbidden`.
    pub allowed_repo: Option<String>,
}

/// Commit metadata extracted from `git log` (aliased to [`HookCommit`] for wire compatibility).
pub type GitCommit = HookCommit;

/// Outcome of running `lored ingest-hook` over a batch of ref updates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookReport {
    pub stats: IngestStats,
    pub warnings: Vec<String>,
}

fn refs_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:refs?|see|relates?\s+to)\s+#(\d+)\b").expect("valid refs regex")
    })
}

fn fixes_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:fix(?:es|ed)?|close[sd]?|resolve[sd]?)\s+#(\d+)\b")
            .expect("valid fixes regex")
    })
}

/// Extracts deduplicated `(item_id, action)` directives from a commit message.
///
/// If a commit mentions the same `#ID` with both `refs` and `fixes` keywords,
/// `CommitAction::Fixes` takes precedence. `#0` and overflowing IDs are ignored.
pub fn parse_commit_directives(message: &str) -> Vec<(i64, CommitAction)> {
    let mut actions: BTreeMap<i64, CommitAction> = BTreeMap::new();

    for cap in refs_regex().captures_iter(message) {
        if let Ok(id) = cap[1].parse::<i64>()
            && id > 0
        {
            actions.entry(id).or_insert(CommitAction::Refs);
        }
    }

    for cap in fixes_regex().captures_iter(message) {
        if let Ok(id) = cap[1].parse::<i64>()
            && id > 0
        {
            actions.insert(id, CommitAction::Fixes);
        }
    }

    actions.into_iter().collect()
}

fn list_other_refs(git_dir: &Path, excluded: &HashSet<&str>) -> Result<Vec<String>, String> {
    let output = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["for-each-ref", "--format=%(refname)"])
        .output()
        .map_err(|err| format!("failed to run git for-each-ref: {err}"))?;

    if !output.status.success() {
        return Err(format!(
            "git for-each-ref failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|r| !r.is_empty() && !excluded.contains(*r))
        .map(str::to_string)
        .collect())
}

fn verify_commit_oid(git_dir: &Path, oid: &str) -> Option<String> {
    let rev_arg = format!("{oid}^{{commit}}");
    let output = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["rev-parse", "--verify", &rev_arg])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if sha.is_empty() { None } else { Some(sha) }
}

fn git_log_commits(git_dir: &Path, stdin_payload: &str) -> Result<Vec<GitCommit>, String> {
    let mut child = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args([
            "log",
            "--reverse",
            "--format=%H%x1f%an%x1f%s%x1f%B%x1e",
            "--stdin",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to spawn git log: {err}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(stdin_payload.as_bytes())
            .map_err(|err| format!("failed to write to git log stdin: {err}"))?;
    }

    let output = child
        .wait_with_output()
        .map_err(|err| format!("failed to wait on git log: {err}"))?;

    if !output.status.success() {
        return Err(format!(
            "git log failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut commits = Vec::new();
    for raw_record in text.split('\x1e') {
        let record = raw_record.trim_matches(['\r', '\n']);
        if record.is_empty() {
            continue;
        }
        let mut fields = record.splitn(4, '\x1f');
        let (Some(sha), Some(author), Some(summary), Some(message)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let sha = sha.trim();
        if sha.is_empty() {
            continue;
        }
        commits.push(GitCommit {
            sha: sha.to_string(),
            author: author.to_string(),
            summary: summary.to_string(),
            message: message.to_string(),
        });
    }

    Ok(commits)
}

/// Walks newly received commits across all `updates` in a bare Git repo, deduplicating by SHA.
pub fn collect_commits_for_updates(
    git_dir: &Path,
    updates: &[RefUpdate],
) -> (Vec<GitCommit>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut commits = Vec::new();
    let mut seen_shas = HashSet::new();

    let batch_refs: HashSet<&str> = updates.iter().map(|u| u.refname.as_str()).collect();
    let mut other_refs_cache: Option<Vec<String>> = None;

    for update in updates {
        if is_zero_oid(&update.newrev) {
            continue;
        }

        let Some(new_commit) = verify_commit_oid(git_dir, &update.newrev) else {
            // Non-commit object (e.g. lightweight/annotated tag pointing to a blob/tree).
            continue;
        };

        let mut payload = format!("{new_commit}\n");
        if is_zero_oid(&update.oldrev) {
            if other_refs_cache.is_none() {
                match list_other_refs(git_dir, &batch_refs) {
                    Ok(refs) => other_refs_cache = Some(refs),
                    Err(err) => {
                        warnings.push(format!("ref '{}': {err}", update.refname));
                        other_refs_cache = Some(Vec::new());
                    }
                }
            }
            if let Some(other_refs) = &other_refs_cache {
                for r in other_refs {
                    payload.push('^');
                    payload.push_str(r);
                    payload.push('\n');
                }
            }
        } else {
            payload.push('^');
            payload.push_str(&update.oldrev);
            payload.push('\n');
        }

        match git_log_commits(git_dir, &payload) {
            Ok(found) => {
                for commit in found {
                    if seen_shas.insert(commit.sha.clone()) {
                        commits.push(commit);
                    }
                }
            }
            Err(err) => {
                warnings.push(format!("ref '{}': {err}", update.refname));
            }
        }
    }

    (commits, warnings)
}

/// Parses `Refs #ID` / `Fixes #ID` directives from `commits` and idempotently persists them.
///
/// Shared by both local `lored ingest-hook` and remote `lored ingest-push`.
pub fn ingest_hook_commits(
    store: &mut Store,
    repo: &str,
    commits: &[HookCommit],
) -> Result<IngestStats, ServerError> {
    let safe_repo = validate_repo_name(repo)?;
    let mut links = Vec::new();
    for commit in commits {
        for (item_id, action) in parse_commit_directives(&commit.message) {
            links.push(CommitLinkIngest {
                item_id,
                commit_sha: commit.sha.clone(),
                author: commit.author.clone(),
                summary: commit.summary.clone(),
                action,
            });
        }
    }
    store.ingest_commit_links(&safe_repo, &links)
}

/// Executes full `post-receive` ingestion against `store`.
pub fn run_ingest_hook<R: BufRead>(
    store: &mut Store,
    repo: &str,
    git_dir: &Path,
    stdin: R,
) -> Result<HookReport, ServerError> {
    let safe_repo = validate_repo_name(repo)?;
    if !git_dir.exists() {
        return Err(ServerError::InvalidRequest(format!(
            "git directory '{}' does not exist",
            git_dir.display()
        )));
    }

    let (updates, mut warnings) = parse_post_receive_lines(stdin)?;
    let (commits, walk_warnings) = collect_commits_for_updates(git_dir, &updates);
    warnings.extend(walk_warnings);

    let stats = ingest_hook_commits(store, &safe_repo, &commits)?;
    Ok(HookReport { stats, warnings })
}

fn ingest_stats_to_wire(stats: IngestStats) -> HookIngestStats {
    HookIngestStats {
        inserted_links: u64::try_from(stats.inserted_links).unwrap_or(u64::MAX),
        duplicate_links: u64::try_from(stats.duplicate_links).unwrap_or(u64::MAX),
        closed_items: u64::try_from(stats.closed_items).unwrap_or(u64::MAX),
        skipped_missing_items: u64::try_from(stats.skipped_missing_items).unwrap_or(u64::MAX),
    }
}

enum BoundedLine {
    Eof,
    Line,
    TooLong,
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<BoundedLine> {
    buf.clear();
    let mut too_long = false;
    let mut saw_any = false;

    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return if !saw_any {
                Ok(BoundedLine::Eof)
            } else if too_long {
                Ok(BoundedLine::TooLong)
            } else {
                Ok(BoundedLine::Line)
            };
        }
        saw_any = true;

        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let chunk = &available[..=pos];
            if !too_long {
                if buf.len().saturating_add(chunk.len()) > max_bytes {
                    too_long = true;
                    buf.clear();
                } else {
                    buf.extend_from_slice(chunk);
                }
            }
            reader.consume(pos + 1);
            return if too_long {
                Ok(BoundedLine::TooLong)
            } else {
                Ok(BoundedLine::Line)
            };
        }

        let len = available.len();
        if !too_long {
            if buf.len().saturating_add(len) > max_bytes {
                too_long = true;
                buf.clear();
            } else {
                buf.extend_from_slice(available);
            }
        }
        reader.consume(len);
    }
}

fn write_hook_response<W: Write>(writer: &mut W, resp: &HookPushResponse) -> std::io::Result<()> {
    let encoded = match encode_ndjson_line(resp) {
        Ok(line) => line,
        Err(err) => {
            eprintln!("lored ingest-push: failed to serialize response: {err}");
            let fallback =
                HookPushResponse::error(ErrorCode::InternalError, "internal server error");
            encode_ndjson_line(&fallback).unwrap_or_else(|_| {
                "{\"type\":\"error\",\"code\":\"internal_error\",\"message\":\"internal server error\"}\n"
                    .to_string()
            })
        }
    };
    writer.write_all(encoded.as_bytes())?;
    writer.flush()
}

fn handle_ingest_push_line(
    raw: &str,
    store: &mut Store,
    config: &IngestPushConfig,
) -> HookPushResponse {
    let req: HookPushRequest = match decode_ndjson_line(raw) {
        Ok(req) => req,
        Err(err) => {
            return HookPushResponse::error(
                ErrorCode::InvalidRequest,
                format!("invalid hook push JSON: {err}"),
            );
        }
    };

    if req.protocol_version != HOOK_PROTOCOL_VERSION {
        return HookPushResponse::error(
            ErrorCode::VersionMismatch,
            format!(
                "hook protocol version mismatch: client={}, server={HOOK_PROTOCOL_VERSION}",
                req.protocol_version
            ),
        );
    }

    let safe_repo = match validate_hook_push_request(&req) {
        Ok(repo) => repo,
        Err(err) => {
            return HookPushResponse::error(ErrorCode::InvalidRequest, err.to_string());
        }
    };

    if let Some(allowed) = &config.allowed_repo
        && safe_repo != *allowed
    {
        return HookPushResponse::error(
            ErrorCode::Forbidden,
            format!(
                "push for repo '{safe_repo}' is not permitted by this key (allowed: '{allowed}')"
            ),
        );
    }

    match ingest_hook_commits(store, &safe_repo, &req.commits) {
        Ok(stats) => HookPushResponse::IngestOk {
            server_version: HOOK_PROTOCOL_VERSION,
            stats: ingest_stats_to_wire(stats),
        },
        Err(err) => {
            if err.is_internal() {
                eprintln!("lored ingest-push: internal error: {err}");
            }
            HookPushResponse::error(err.error_code(), err.client_message())
        }
    }
}

/// Runs the restricted NDJSON `lored ingest-push` session until EOF on `reader`.
///
/// Guarantees that only compact `\n`-terminated `HookPushResponse` JSON lines are written
/// to `writer`, flushing immediately after every line.
pub fn run_ingest_push_session<R: BufRead, W: Write>(
    mut reader: R,
    mut writer: W,
    store: &mut Store,
    config: &IngestPushConfig,
) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let mut batches_processed = 0usize;

    loop {
        match read_bounded_line(&mut reader, &mut buf, MAX_HOOK_LINE_BYTES)? {
            BoundedLine::Eof => break,
            BoundedLine::TooLong => {
                let resp = HookPushResponse::error(
                    ErrorCode::InvalidRequest,
                    format!("request line exceeds maximum size of {MAX_HOOK_LINE_BYTES} bytes"),
                );
                write_hook_response(&mut writer, &resp)?;
                continue;
            }
            BoundedLine::Line => {}
        }

        let line = match String::from_utf8(std::mem::take(&mut buf)) {
            Ok(text) => text,
            Err(err) => {
                buf = err.into_bytes();
                let resp = HookPushResponse::error(
                    ErrorCode::InvalidRequest,
                    "request line is not valid UTF-8",
                );
                write_hook_response(&mut writer, &resp)?;
                continue;
            }
        };

        let trimmed = line.trim();
        if !trimmed.is_empty() {
            batches_processed += 1;
            if batches_processed > MAX_HOOK_BATCHES_PER_SESSION {
                let resp = HookPushResponse::error(
                    ErrorCode::InvalidRequest,
                    format!(
                        "maximum of {MAX_HOOK_BATCHES_PER_SESSION} batches per session exceeded"
                    ),
                );
                write_hook_response(&mut writer, &resp)?;
                break;
            }

            let resp = handle_ingest_push_line(trimmed, store, config);
            write_hook_response(&mut writer, &resp)?;
        }

        buf = line.into_bytes();
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use lore_protocol::{ItemKind, ItemStatus};
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn zero_oid_detection_sha1_and_sha256() {
        assert!(is_zero_oid(&"0".repeat(40)));
        assert!(is_zero_oid(&"0".repeat(64)));
        assert!(!is_zero_oid(""));
        assert!(!is_zero_oid(&format!("{}1", "0".repeat(39))));
    }

    #[test]
    fn parse_commit_directives_keywords_boundaries_and_precedence() {
        let msg = "\
Fix retry loop

Ref #1, refs #2, See #3, relate to #4, RELATES   TO #5
fix #10, Fixes #11, FIXED #12, close #13, closes #14, Closed #15
resolve #16, resolves #17, RESOLVED #18

False positives that must NOT match:
prefixes #20
discloses #21
oversee #22
Ref #0
";
        let got = parse_commit_directives(msg);
        assert_eq!(
            got,
            vec![
                (1, CommitAction::Refs),
                (2, CommitAction::Refs),
                (3, CommitAction::Refs),
                (4, CommitAction::Refs),
                (5, CommitAction::Refs),
                (10, CommitAction::Fixes),
                (11, CommitAction::Fixes),
                (12, CommitAction::Fixes),
                (13, CommitAction::Fixes),
                (14, CommitAction::Fixes),
                (15, CommitAction::Fixes),
                (16, CommitAction::Fixes),
                (17, CommitAction::Fixes),
                (18, CommitAction::Fixes),
            ]
        );

        // Fixes overrides Refs when both mention the same #ID in one commit.
        let both = parse_commit_directives("Refs #42\n\nActually closes #42");
        assert_eq!(both, vec![(42, CommitAction::Fixes)]);

        // Overflowing ID ignored safely.
        let overflow = parse_commit_directives("Fixes #999999999999999999999999999");
        assert!(overflow.is_empty());
    }

    #[test]
    fn parse_post_receive_lines_skips_blank_and_malformed() {
        let sha1 = "a".repeat(40);
        let sha2 = "b".repeat(40);
        let input = format!(
            "\n  \nbad line\n--bad {sha2} refs/heads/main\n{sha1} nothex refs/heads/main\n{sha1} {sha2} refs/heads/main\n"
        );
        let (updates, warnings) = parse_post_receive_lines(Cursor::new(input)).unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].oldrev, sha1);
        assert_eq!(updates[0].newrev, sha2);
        assert_eq!(updates[0].refname, "refs/heads/main");
        assert_eq!(warnings.len(), 3);
    }

    fn sha(ch: char) -> String {
        std::iter::repeat_n(ch, 40).collect()
    }

    #[test]
    fn ingest_push_session_handles_batches_errors_bounds_and_repo_allowlist() {
        let dir = TempDir::new().unwrap();
        let mut store = Store::open(&dir.path().join("lore.db")).unwrap();
        let i1 = store
            .create_item(
                "alice",
                "billing",
                ItemKind::Issue,
                "Item 1",
                "",
                None,
                None,
                &[],
                &[],
            )
            .unwrap()
            .item
            .id;
        let i2 = store
            .create_item(
                "alice",
                "billing",
                ItemKind::Issue,
                "Item 2",
                "",
                None,
                None,
                &[],
                &[],
            )
            .unwrap()
            .item
            .id;

        let batch1 = encode_ndjson_line(&HookPushRequest {
            protocol_version: HOOK_PROTOCOL_VERSION,
            repo: "billing".to_string(),
            commits: vec![HookCommit {
                sha: sha('1'),
                author: "Bob".to_string(),
                summary: "Refs #1".to_string(),
                message: format!("Refs #{i1}\n\nalso see #9999"),
            }],
        })
        .unwrap();
        let bad_version = encode_ndjson_line(&HookPushRequest {
            protocol_version: HOOK_PROTOCOL_VERSION + 1,
            repo: "billing".to_string(),
            commits: vec![],
        })
        .unwrap();
        let bad_json = "{not valid json\n".to_string();
        let oversized = format!("{}\n", "x".repeat(MAX_HOOK_LINE_BYTES + 16));
        let forbidden_repo = encode_ndjson_line(&HookPushRequest {
            protocol_version: HOOK_PROTOCOL_VERSION,
            repo: "other".to_string(),
            commits: vec![],
        })
        .unwrap();
        let batch2 = encode_ndjson_line(&HookPushRequest {
            protocol_version: HOOK_PROTOCOL_VERSION,
            repo: "billing".to_string(),
            commits: vec![HookCommit {
                sha: sha('2'),
                author: "Bob".to_string(),
                summary: "Fixes #2".to_string(),
                message: format!("Fixes #{i2}"),
            }],
        })
        .unwrap();

        let input = format!("{batch1}\n{bad_version}{bad_json}{oversized}{forbidden_repo}{batch2}");
        let mut out = Vec::new();
        let cfg = IngestPushConfig {
            allowed_repo: Some("billing".to_string()),
        };
        run_ingest_push_session(Cursor::new(input), &mut out, &mut store, &cfg).unwrap();

        let responses: Vec<HookPushResponse> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|line| decode_ndjson_line(line).unwrap())
            .collect();
        assert_eq!(responses.len(), 6);
        assert_eq!(
            responses[0],
            HookPushResponse::IngestOk {
                server_version: HOOK_PROTOCOL_VERSION,
                stats: HookIngestStats {
                    inserted_links: 1,
                    duplicate_links: 0,
                    closed_items: 0,
                    skipped_missing_items: 1,
                },
            }
        );
        assert!(matches!(
            responses[1],
            HookPushResponse::Error {
                code: ErrorCode::VersionMismatch,
                ..
            }
        ));
        assert!(matches!(
            responses[2],
            HookPushResponse::Error {
                code: ErrorCode::InvalidRequest,
                ..
            }
        ));
        assert!(matches!(
            responses[3],
            HookPushResponse::Error {
                code: ErrorCode::InvalidRequest,
                ..
            }
        ));
        assert!(matches!(
            responses[4],
            HookPushResponse::Error {
                code: ErrorCode::Forbidden,
                ..
            }
        ));
        assert_eq!(
            responses[5],
            HookPushResponse::IngestOk {
                server_version: HOOK_PROTOCOL_VERSION,
                stats: HookIngestStats {
                    inserted_links: 1,
                    duplicate_links: 0,
                    closed_items: 1,
                    skipped_missing_items: 0,
                },
            }
        );
        assert_eq!(store.get_item(i2).unwrap().item.status, ItemStatus::Closed);

        // Replay batch2 -> idempotent duplicate.
        let mut replay_out = Vec::new();
        run_ingest_push_session(Cursor::new(batch2), &mut replay_out, &mut store, &cfg).unwrap();
        let replay_resp: HookPushResponse =
            decode_ndjson_line(&String::from_utf8(replay_out).unwrap()).unwrap();
        assert_eq!(
            replay_resp,
            HookPushResponse::IngestOk {
                server_version: HOOK_PROTOCOL_VERSION,
                stats: HookIngestStats {
                    inserted_links: 0,
                    duplicate_links: 1,
                    closed_items: 0,
                    skipped_missing_items: 0,
                },
            }
        );

        // Exceeding MAX_HOOK_BATCHES_PER_SESSION stops cleanly with InvalidRequest.
        let empty_batch = encode_ndjson_line(&HookPushRequest {
            protocol_version: HOOK_PROTOCOL_VERSION,
            repo: "billing".to_string(),
            commits: vec![],
        })
        .unwrap();
        let too_many = empty_batch.repeat(MAX_HOOK_BATCHES_PER_SESSION + 2);
        let mut cap_out = Vec::new();
        run_ingest_push_session(Cursor::new(too_many), &mut cap_out, &mut store, &cfg).unwrap();
        let cap_resps: Vec<HookPushResponse> = String::from_utf8(cap_out)
            .unwrap()
            .lines()
            .map(|l| decode_ndjson_line(l).unwrap())
            .collect();
        assert_eq!(cap_resps.len(), MAX_HOOK_BATCHES_PER_SESSION + 1);
        assert!(matches!(
            cap_resps.last(),
            Some(HookPushResponse::Error {
                code: ErrorCode::InvalidRequest,
                ..
            })
        ));
    }
}
