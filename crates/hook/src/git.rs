use std::collections::HashSet;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use lore_protocol::{
    HOOK_PROTOCOL_VERSION, HookCommit, HookPushRequest, MAX_HOOK_AUTHOR_BYTES,
    MAX_HOOK_COMMITS_PER_BATCH, MAX_HOOK_MESSAGE_BYTES, MAX_HOOK_SUMMARY_BYTES, RefUpdate,
    encode_ndjson_line, is_zero_oid, truncate_utf8_bytes,
};

/// Target encoded NDJSON byte budget per batch sent by `lore-hook`.
///
/// Kept well below `lore_protocol::MAX_HOOK_LINE_BYTES` (1 MiB) to account for JSON escaping
/// and envelope overhead.
pub const TARGET_BATCH_JSON_BYTES: usize = 512 * 1024;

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

fn sanitize_single_line(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\0' => {}
            '\r' | '\n' => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

fn sanitize_commit(
    sha: String,
    raw_author: &str,
    raw_summary: &str,
    raw_message: &str,
    warnings: &mut Vec<String>,
) -> HookCommit {
    let short = &sha[..sha.len().min(12)];

    let author_clean = sanitize_single_line(raw_author);
    let (author_slice, author_cut) = truncate_utf8_bytes(&author_clean, MAX_HOOK_AUTHOR_BYTES);
    if author_cut {
        warnings.push(format!(
            "commit {short}: author truncated to {MAX_HOOK_AUTHOR_BYTES} bytes"
        ));
    }

    let summary_clean = sanitize_single_line(raw_summary);
    let (summary_slice, summary_cut) = truncate_utf8_bytes(&summary_clean, MAX_HOOK_SUMMARY_BYTES);
    if summary_cut {
        warnings.push(format!(
            "commit {short}: summary truncated to {MAX_HOOK_SUMMARY_BYTES} bytes"
        ));
    }

    let message_clean = raw_message.replace('\0', "");
    let (message_slice, message_cut) = truncate_utf8_bytes(&message_clean, MAX_HOOK_MESSAGE_BYTES);
    if message_cut {
        warnings.push(format!(
            "commit {short}: message truncated to {MAX_HOOK_MESSAGE_BYTES} bytes"
        ));
    }

    HookCommit {
        sha,
        author: author_slice.to_string(),
        summary: summary_slice.to_string(),
        message: message_slice.to_string(),
    }
}

fn git_log_commits(
    git_dir: &Path,
    stdin_payload: &str,
    warnings: &mut Vec<String>,
) -> Result<Vec<HookCommit>, String> {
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
        commits.push(sanitize_commit(
            sha.to_string(),
            author,
            summary,
            message,
            warnings,
        ));
    }

    Ok(commits)
}

/// Walks newly received commits across all `updates` in a bare Git repo, deduplicating by SHA,
/// sanitizing/truncating fields, and capping the total at `max_commits`.
pub fn collect_commits_for_updates(
    git_dir: &Path,
    updates: &[RefUpdate],
    max_commits: usize,
) -> (Vec<HookCommit>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut commits = Vec::new();
    let mut seen_shas = HashSet::new();
    let mut truncated_total = false;

    let batch_refs: HashSet<&str> = updates.iter().map(|u| u.refname.as_str()).collect();
    let mut other_refs_cache: Option<Vec<String>> = None;

    'updates: for update in updates {
        if is_zero_oid(&update.newrev) || update.oldrev == update.newrev {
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

        match git_log_commits(git_dir, &payload, &mut warnings) {
            Ok(found) => {
                for commit in found {
                    if !seen_shas.insert(commit.sha.clone()) {
                        continue;
                    }
                    if commits.len() >= max_commits {
                        truncated_total = true;
                        break 'updates;
                    }
                    commits.push(commit);
                }
            }
            Err(err) => {
                warnings.push(format!("ref '{}': {err}", update.refname));
            }
        }
    }

    if truncated_total {
        warnings.push(format!(
            "push exceeded --max-commits ({max_commits}); remaining commits were skipped"
        ));
    }

    (commits, warnings)
}

/// Chunks `commits` into bounded [`HookPushRequest`] batches respecting both
/// [`MAX_HOOK_COMMITS_PER_BATCH`] and [`TARGET_BATCH_JSON_BYTES`].
pub fn batch_commits(repo: &str, commits: Vec<HookCommit>) -> Vec<HookPushRequest> {
    if commits.is_empty() {
        return Vec::new();
    }

    let mut batches = Vec::new();
    let mut current = Vec::new();
    // Conservative base envelope size estimate.
    let mut current_bytes = repo.len() + 64;

    for commit in commits {
        let est_bytes = encode_ndjson_line(&commit)
            .map(|s| s.len())
            .unwrap_or_else(|_| {
                commit.sha.len()
                    + commit.author.len()
                    + commit.summary.len()
                    + commit.message.len()
                    + 64
            });

        if !current.is_empty()
            && (current.len() >= MAX_HOOK_COMMITS_PER_BATCH
                || current_bytes.saturating_add(est_bytes) > TARGET_BATCH_JSON_BYTES)
        {
            batches.push(HookPushRequest {
                protocol_version: HOOK_PROTOCOL_VERSION,
                repo: repo.to_string(),
                commits: std::mem::take(&mut current),
            });
            current_bytes = repo.len() + 64;
        }

        current_bytes = current_bytes.saturating_add(est_bytes);
        current.push(commit);
    }

    if !current.is_empty() {
        batches.push(HookPushRequest {
            protocol_version: HOOK_PROTOCOL_VERSION,
            repo: repo.to_string(),
            commits: current,
        });
    }

    batches
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_commit(idx: usize, msg_len: usize) -> HookCommit {
        HookCommit {
            sha: format!("{idx:040x}"),
            author: "Alice".to_string(),
            summary: format!("commit {idx}"),
            message: "x".repeat(msg_len),
        }
    }

    #[test]
    fn sanitize_and_truncate_commit_fields() {
        let mut warnings = Vec::new();
        let long_author = "Å".repeat(MAX_HOOK_AUTHOR_BYTES);
        let long_summary = format!("line1\r\nline2 {}", "s".repeat(MAX_HOOK_SUMMARY_BYTES));
        let long_msg = format!("hello\0world {}", "🦀".repeat(MAX_HOOK_MESSAGE_BYTES / 3));

        let c = sanitize_commit(
            "a".repeat(40),
            &long_author,
            &long_summary,
            &long_msg,
            &mut warnings,
        );
        assert!(c.author.len() <= MAX_HOOK_AUTHOR_BYTES);
        assert!(!c.author.contains('\0'));
        assert!(c.summary.len() <= MAX_HOOK_SUMMARY_BYTES);
        assert!(!c.summary.contains('\r') && !c.summary.contains('\n'));
        assert!(c.summary.starts_with("line1  line2 "));
        assert!(c.message.len() <= MAX_HOOK_MESSAGE_BYTES);
        assert!(!c.message.contains('\0'));
        assert_eq!(warnings.len(), 3);
    }

    #[test]
    fn batch_commits_splits_by_count_and_byte_budget() {
        assert!(batch_commits("billing", vec![]).is_empty());

        // Split by commit count (205 commits -> 200 + 5).
        let many: Vec<HookCommit> = (0..205).map(|i| mk_commit(i, 10)).collect();
        let count_batches = batch_commits("billing", many);
        assert_eq!(count_batches.len(), 2);
        assert_eq!(count_batches[0].commits.len(), MAX_HOOK_COMMITS_PER_BATCH);
        assert_eq!(count_batches[1].commits.len(), 5);
        assert_eq!(count_batches[0].protocol_version, HOOK_PROTOCOL_VERSION);

        // Split by byte budget (12 commits of ~55 KiB each -> multiple batches).
        let large: Vec<HookCommit> = (0..12).map(|i| mk_commit(i, 55 * 1024)).collect();
        let byte_batches = batch_commits("billing", large);
        assert!(byte_batches.len() >= 2);
        let total: usize = byte_batches.iter().map(|b| b.commits.len()).sum();
        assert_eq!(total, 12);
        for batch in &byte_batches {
            let line_len = serde_json::to_string(batch).unwrap().len() + 1;
            assert!(line_len <= TARGET_BATCH_JSON_BYTES);
        }
    }
}
