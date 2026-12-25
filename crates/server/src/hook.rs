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

use lore_protocol::{CommitAction, validate_repo_name};
use regex::Regex;

use crate::db::{CommitLinkIngest, IngestStats, Store};
use crate::error::ServerError;

/// One `<oldrev> <newrev> <refname>` line received from Git's `post-receive` hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefUpdate {
    pub oldrev: String,
    pub newrev: String,
    pub refname: String,
}

/// Commit metadata extracted from `git log`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitCommit {
    pub sha: String,
    pub author: String,
    pub summary: String,
    pub message: String,
}

/// Outcome of running `lored ingest-hook` over a batch of ref updates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookReport {
    pub stats: IngestStats,
    pub warnings: Vec<String>,
}

/// Returns `true` for all-zero Git OIDs (supports both SHA-1 and SHA-256).
pub fn is_zero_oid(oid: &str) -> bool {
    !oid.is_empty() && oid.bytes().all(|b| b == b'0')
}

fn is_valid_hex_oid(oid: &str) -> bool {
    (40..=64).contains(&oid.len()) && oid.bytes().all(|b| b.is_ascii_hexdigit())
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

    let stats = store.ingest_commit_links(&safe_repo, &links)?;
    Ok(HookReport { stats, warnings })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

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
}
