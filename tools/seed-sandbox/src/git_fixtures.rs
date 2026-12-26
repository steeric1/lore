//! Offline/online Git repository setup, inspection, and `@ref` resolution using `lore-protocol`.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use lore_protocol::{CodeRefInput, MAX_CODE_REF_LINES, RefRange, slice_code_ref_lines};

use crate::cmd::{
    CmdOptions, git_commit, git_lines, git_text, run_cmd, split_lines_normalized, try_read_git_file,
};
use crate::paths::repo_name_from_slug;

pub const OFFLINE_SNIPPET_NEEDLE: &str = "ZEPHYR_SNIPPET_NEEDLE_909";

#[derive(Debug, Clone)]
pub struct RepoPair {
    pub primary_name: String,
    pub primary_dir: PathBuf,
    pub secondary_name: String,
    pub secondary_dir: PathBuf,
}

#[derive(Debug, Clone)]
pub struct PrimaryRepoInspection {
    pub branch: String,
    pub short_sha: String,
    pub rs_single_ref: CodeRefInput,
    pub toml_range_ref: CodeRefInput,
    pub md_range_ref: CodeRefInput,
    pub long_line_ref: CodeRefInput,
    pub stale_ref: CodeRefInput,
    pub snippet_search_token: String,
    pub deep_body_ref: CodeRefInput,
    pub deep_comment_ref: CodeRefInput,
}

pub fn ref_key_of(input: &CodeRefInput) -> &str {
    match input {
        CodeRefInput::Resolved { ref_key, .. } | CodeRefInput::Unresolved { ref_key, .. } => {
            ref_key
        }
    }
}

pub fn commit_sha_of(input: &CodeRefInput) -> &str {
    match input {
        CodeRefInput::Resolved { commit_sha, .. } => commit_sha,
        CodeRefInput::Unresolved { .. } => "",
    }
}

pub fn content_of(input: &CodeRefInput) -> &str {
    match input {
        CodeRefInput::Resolved { content, .. } => content,
        CodeRefInput::Unresolved { .. } => "",
    }
}

pub fn short_prefix(s: &str, max_chars: usize) -> &str {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

/// Resolves an `@ref` snapshot from `repo_dir`, clamping requested bounds to the file length
/// and `MAX_CODE_REF_LINES` before delegating line slicing/CRLF handling to `lore_protocol`.
pub fn resolve_code_ref(
    repo_dir: &Path,
    commit_spec: Option<&str>,
    rel_path: &str,
    range: RefRange,
) -> Result<CodeRefInput> {
    let spec = commit_spec.unwrap_or("HEAD");
    let rev_arg = format!("{spec}^{{commit}}");
    let full_sha = git_text(repo_dir, ["rev-parse", "--verify", &rev_arg])?;
    let show_spec = format!("{full_sha}:{rel_path}");
    let raw = run_cmd(
        "git",
        ["-C", &repo_dir.to_string_lossy(), "show", &show_spec],
        CmdOptions::default(),
    )?
    .stdout;

    let total_lines = split_lines_normalized(&raw).len();
    if total_lines == 0 {
        bail!("cannot resolve @ref for empty file: {rel_path}");
    }
    let max_line = u32::try_from(total_lines).unwrap_or(u32::MAX);

    let (clamped_range, ref_key) = match range {
        RefRange::SingleLine { line } => {
            let clamped = line.clamp(1, max_line);
            let key = match commit_spec {
                Some(c) => format!("{c}:{rel_path}:{clamped}"),
                None => format!("{rel_path}:{clamped}"),
            };
            (RefRange::SingleLine { line: clamped }, key)
        }
        RefRange::Range {
            start_line,
            end_line,
        } => {
            let start = start_line.clamp(1, max_line);
            let max_span_end = start.saturating_add(MAX_CODE_REF_LINES as u32 - 1);
            let end = end_line.max(start).min(max_line).min(max_span_end);
            let key = match commit_spec {
                Some(c) => format!("{c}:{rel_path}:{start}-{end}"),
                None => format!("{rel_path}:{start}-{end}"),
            };
            (
                RefRange::Range {
                    start_line: start,
                    end_line: end,
                },
                key,
            )
        }
    };

    let sliced = slice_code_ref_lines(&raw, rel_path, clamped_range)
        .with_context(|| format!("slice @ref '{ref_key}' from {rel_path}"))?;

    Ok(CodeRefInput::Resolved {
        ref_key,
        commit_sha: full_sha,
        path: rel_path.to_string(),
        start_line: sliced.start_line,
        end_line: sliced.end_line,
        highlight_line: sliced.highlight_line,
        content: sliced.content,
    })
}

pub fn create_offline_repos(repos_dir: &Path) -> Result<RepoPair> {
    let primary_name = "sandbox-core".to_string();
    let secondary_name = "sandbox-ui".to_string();
    let primary_dir = repos_dir.join(&primary_name);
    let secondary_dir = repos_dir.join(&secondary_name);

    if primary_dir.exists() {
        fs::remove_dir_all(&primary_dir)?;
    }
    if secondary_dir.exists() {
        fs::remove_dir_all(&secondary_dir)?;
    }
    fs::create_dir_all(primary_dir.join("src"))?;
    fs::create_dir_all(secondary_dir.join("src"))?;

    // --- sandbox-core (3 commits so HEAD~2 yields a deterministic stale @ref) ---
    run_cmd(
        "git",
        ["-C", &primary_dir.to_string_lossy(), "init", "-b", "main"],
        CmdOptions::default(),
    )?;

    fs::write(
        primary_dir.join("Cargo.toml"),
        r#"[package]
name = "sandbox-core"
version = "0.4.2"
edition = "2024"
description = "Synthetic storage engine fixture for lore visual stress tests"

[features]
default = ["wal", "metrics"]
wal = []
metrics = []

[dependencies]
serde = { version = "1", features = ["derive"] }
thiserror = "2"
"#,
    )?;

    fs::write(
        primary_dir.join("README.md"),
        r#"# sandbox-core

Synthetic core repository used by `seed-sandbox --offline`.

## Architecture Notes

- Append-only WAL segments rotate at 64 MiB.
- Readers run concurrently without blocking checkpoint flushes.
- Retry policy uses bounded exponential backoff with deterministic jitter.
"#,
    )?;

    fs::write(
        primary_dir.join("src/engine.rs"),
        r#"//! Core retry scheduler (v1 — replaced in commit 3 to trigger stale @ref badge).

pub const DEFAULT_BASE_DELAY_MS: u64 = 25;
pub const DEFAULT_MAX_DELAY_MS: u64 = 5_000;

/// Legacy linear backoff implementation prior to jitter refactor.
pub fn retry_backoff_ms(attempt: u32) -> u64 {
    let linear = DEFAULT_BASE_DELAY_MS.saturating_mul(u64::from(attempt + 1));
    if linear > DEFAULT_MAX_DELAY_MS {
        DEFAULT_MAX_DELAY_MS
    } else {
        linear
    }
}

pub fn should_retry(attempt: u32, max_attempts: u32) -> bool {
    attempt < max_attempts
}

pub fn clamp_timeout(ms: u64) -> u64 {
    ms.clamp(50, 30_000)
}
"#,
    )?;

    fs::write(
        primary_dir.join("src/long_lines.rs"),
        format!(
            r#"//! Fixtures containing wide unwrapped diagnostic lines and a unique FTS5 token.

/// Unique needle stored strictly inside a code_ref snapshot for FTS5 search verification.
pub const DIAGNOSTIC_SENTINEL: &str = "{OFFLINE_SNIPPET_NEEDLE}";

pub fn format_slow_query_banner(shard: &str, elapsed_ms: u64) -> String {{
    format!(
        "SLOW_QUERY_DIAGNOSTIC shard={{shard}} elapsed_ms={{elapsed_ms}} query=\"SELECT item_id, repo, title, updated_at, comment_count FROM items_summary_view WHERE status = 'open' AND pinned >= 0 ORDER BY pinned DESC, updated_at DESC LIMIT 200\" note=\"kept_intentionally_unwrapped_for_horizontal_overflow_testing\""
    )
}}

pub fn is_sentinel(value: &str) -> bool {{
    value == DIAGNOSTIC_SENTINEL
}}
"#
        ),
    )?;

    run_cmd(
        "git",
        ["-C", &primary_dir.to_string_lossy(), "add", "."],
        CmdOptions::default(),
    )?;
    git_commit(
        &primary_dir,
        "alice",
        "alice@sandbox.local",
        "feat: initial sandbox-core storage engine",
    )?;

    // Commit 2: add WAL module & update README
    fs::write(
        primary_dir.join("src/wal.rs"),
        r#"//! Write-ahead log checkpoint coordinator.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointMode {
    Passive,
    Full,
    Restart,
    Truncate,
}

pub struct WalStats {
    pub frames_written: u64,
    pub frames_checkpointed: u64,
    pub busy_retries: u32,
}

impl WalStats {
    pub fn backlog_frames(&self) -> u64 {
        self.frames_written.saturating_sub(self.frames_checkpointed)
    }

    pub fn needs_urgent_flush(&self, threshold: u64) -> bool {
        self.backlog_frames() >= threshold
    }
}

pub fn recommend_mode(stats: &WalStats) -> CheckpointMode {
    if stats.needs_urgent_flush(4_096) {
        CheckpointMode::Restart
    } else if stats.busy_retries > 5 {
        CheckpointMode::Full
    } else {
        CheckpointMode::Passive
    }
}
"#,
    )?;

    fs::write(
        primary_dir.join("README.md"),
        r#"# sandbox-core

Synthetic core repository used by `seed-sandbox --offline`.

## Architecture Notes

- Append-only WAL segments rotate at 64 MiB.
- Readers run concurrently without blocking checkpoint flushes.
- Retry policy uses bounded exponential backoff with deterministic jitter.

## Benchmarks

| Scenario | p50 (ms) | p99 (ms) | Throughput |
| :--- | ---: | ---: | ---: |
| Passive checkpoint | 1.8 | 6.4 | 14.2k ops/s |
| Burst writers (8x) | 4.2 | 19.7 | 9.8k ops/s |
"#,
    )?;

    run_cmd(
        "git",
        ["-C", &primary_dir.to_string_lossy(), "add", "."],
        CmdOptions::default(),
    )?;
    git_commit(
        &primary_dir,
        "bob",
        "bob@sandbox.local",
        "feat: add WAL checkpoint coordinator and benchmark notes",
    )?;

    // Commit 3: modify src/engine.rs lines 6-15 so Commit 1's @ref becomes stale
    fs::write(
        primary_dir.join("src/engine.rs"),
        r#"//! Core retry scheduler (v2 — jittered exponential backoff).

pub const DEFAULT_BASE_DELAY_MS: u64 = 25;
pub const DEFAULT_MAX_DELAY_MS: u64 = 5_000;

/// Exponential backoff with deterministic half-jitter to avoid thundering herds.
pub fn retry_backoff_ms(attempt: u32) -> u64 {
    let shift = attempt.min(10);
    let exp = DEFAULT_BASE_DELAY_MS.saturating_mul(1_u64 << shift);
    let capped = exp.min(DEFAULT_MAX_DELAY_MS);
    let jitter = (u64::from(attempt) * 17) % (capped / 2 + 1);
    (capped / 2).saturating_add(jitter)
}

pub fn should_retry(attempt: u32, max_attempts: u32) -> bool {
    attempt < max_attempts
}

pub fn clamp_timeout(ms: u64) -> u64 {
    ms.clamp(50, 30_000)
}
"#,
    )?;

    run_cmd(
        "git",
        ["-C", &primary_dir.to_string_lossy(), "add", "src/engine.rs"],
        CmdOptions::default(),
    )?;
    git_commit(
        &primary_dir,
        "matti",
        "matti@sandbox.local",
        "refactor: switch retry_backoff_ms to jittered exponential backoff",
    )?;

    // --- sandbox-ui ---
    run_cmd(
        "git",
        ["-C", &secondary_dir.to_string_lossy(), "init", "-b", "main"],
        CmdOptions::default(),
    )?;

    fs::write(
        secondary_dir.join("Cargo.toml"),
        r#"[package]
name = "sandbox-ui"
version = "0.2.0"
edition = "2024"
description = "Synthetic terminal UI fixture for multi-repo scope testing"
"#,
    )?;

    fs::write(
        secondary_dir.join("README.md"),
        r#"# sandbox-ui

Secondary synthetic repository for testing `a` (Current Repo vs. All Repos).
"#,
    )?;

    fs::write(
        secondary_dir.join("src/layout.rs"),
        r#"pub const SPLIT_THRESHOLD_COLS: u16 = 120;

pub fn should_split_panes(terminal_width: u16) -> bool {
    terminal_width >= SPLIT_THRESHOLD_COLS
}

pub fn compute_list_width(terminal_width: u16) -> u16 {
    if should_split_panes(terminal_width) {
        (u32::from(terminal_width) * 40 / 100) as u16
    } else {
        terminal_width
    }
}
"#,
    )?;

    fs::write(
        secondary_dir.join("src/theme.ts"),
        r##"export const palette = {
  accent: "#22d3ee",
  warn: "#facc15",
  danger: "#f87171",
  muted: "#6b7280",
} as const;
"##,
    )?;

    run_cmd(
        "git",
        ["-C", &secondary_dir.to_string_lossy(), "add", "."],
        CmdOptions::default(),
    )?;
    git_commit(
        &secondary_dir,
        "sara",
        "sara@sandbox.local",
        "feat: initial sandbox-ui layout and theme tokens",
    )?;

    Ok(RepoPair {
        primary_name,
        primary_dir,
        secondary_name,
        secondary_dir,
    })
}

pub fn clone_or_reuse_repo(repos_dir: &Path, slug: &str) -> Result<(String, PathBuf)> {
    let name = repo_name_from_slug(slug)?;
    let dir = repos_dir.join(&name);
    if dir.join(".git").join("HEAD").is_file() {
        println!("Reusing existing clone: {}", dir.display());
        return Ok((name, dir));
    }
    let url = format!("https://github.com/{slug}.git");
    println!("Shallow-cloning {url} -> {} ...", dir.display());
    run_cmd(
        "git",
        ["clone", "--depth", "30", &url, &dir.to_string_lossy()],
        CmdOptions::default(),
    )?;
    Ok((name, dir))
}

fn has_ext(path: &str, exts: &[&str]) -> bool {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| exts.iter().any(|cand| e.eq_ignore_ascii_case(cand)))
}

fn scan_identifier_tokens(text: &str, min_len: usize) -> Vec<String> {
    let mut tokens = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_ascii_alphabetic() || chars[i] == '_' {
            let start = i;
            i += 1;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            if i - start >= min_len {
                tokens.push(chars[start..i].iter().collect());
            }
        } else {
            i += 1;
        }
    }
    tokens
}

pub fn extract_distinctive_token(snippets: &[&str], forbidden_text: &str) -> String {
    let lower_forbidden = forbidden_text.to_lowercase();
    let mut counts: HashMap<String, usize> = HashMap::new();
    for snippet in snippets {
        for token in scan_identifier_tokens(snippet, 10) {
            if lower_forbidden.contains(&token.to_lowercase()) {
                continue;
            }
            if token.chars().all(|c| c.is_ascii_lowercase()) {
                continue;
            }
            *counts.entry(token).or_insert(0) += 1;
        }
    }
    let mut ranked: Vec<(String, usize)> = counts.into_iter().collect();
    ranked.sort_by(|a, b| {
        a.1.cmp(&b.1)
            .then_with(|| b.0.len().cmp(&a.0.len()))
            .then_with(|| a.0.cmp(&b.0))
    });
    if let Some((best, _)) = ranked.into_iter().next() {
        return best;
    }

    for snippet in snippets {
        for token in scan_identifier_tokens(snippet, 6) {
            if !lower_forbidden.contains(&token.to_lowercase()) {
                return token;
            }
        }
    }
    "version".to_string()
}

fn find_stale_ref(repo_dir: &Path, tracked_fallback: &str) -> Result<CodeRefInput> {
    let commits = git_lines(repo_dir, ["log", "-n", "25", "--format=%H"])?;
    let head_sha = commits.first().context("repository has no commits")?;
    let exts = ["rs", "toml", "md", "ts", "js", "py", "go", "txt"];

    for older_sha in commits.iter().skip(1) {
        let diff_files = git_lines(
            repo_dir,
            ["diff", "--name-only", older_sha.as_str(), head_sha.as_str()],
        )?;
        for file in diff_files {
            if !has_ext(&file, &exts) {
                continue;
            }
            let Some(old_text) = try_read_git_file(repo_dir, &format!("{older_sha}:{file}"))?
            else {
                continue;
            };
            let old_lines = split_lines_normalized(&old_text);
            if old_lines.len() < 3 {
                continue;
            }

            let head_lines = try_read_git_file(repo_dir, &format!("{head_sha}:{file}"))?
                .map(|t| split_lines_normalized(&t));

            let max_check = old_lines.len().min(400);
            let mut changed_idx = None;
            for line_idx in 0..max_check {
                let differs = match &head_lines {
                    None => true,
                    Some(hl) => line_idx >= hl.len() || old_lines[line_idx] != hl[line_idx],
                };
                if differs {
                    changed_idx = Some(line_idx);
                    break;
                }
            }
            let Some(idx) = changed_idx else {
                continue;
            };

            let start_line = (idx + 1).saturating_sub(2).max(1);
            let end_line = (start_line + 9).min(old_lines.len());
            let commit_spec = short_prefix(older_sha, 12);
            return resolve_code_ref(
                repo_dir,
                Some(commit_spec),
                &file,
                RefRange::Range {
                    start_line: start_line as u32,
                    end_line: end_line as u32,
                },
            );
        }
    }

    resolve_code_ref(
        repo_dir,
        None,
        tracked_fallback,
        RefRange::Range {
            start_line: 1,
            end_line: 6,
        },
    )
}

fn pick_file(
    repo_dir: &Path,
    tracked: &[String],
    preferred: &[&str],
    exts: &[&str],
    min_lines: usize,
) -> Result<Option<String>> {
    for exact in preferred {
        if tracked.iter().any(|t| t == exact)
            && let Some(text) = try_read_git_file(repo_dir, &format!("HEAD:{exact}"))?
            && split_lines_normalized(&text).len() >= min_lines
        {
            return Ok(Some((*exact).to_string()));
        }
    }
    for file in tracked {
        if !has_ext(file, exts) {
            continue;
        }
        if let Some(text) = try_read_git_file(repo_dir, &format!("HEAD:{file}"))?
            && split_lines_normalized(&text).len() >= min_lines
        {
            return Ok(Some(file.clone()));
        }
    }
    Ok(None)
}

pub fn inspect_primary_repo(repo_dir: &Path, is_offline: bool) -> Result<PrimaryRepoInspection> {
    let raw_branch = git_text(repo_dir, ["rev-parse", "--abbrev-ref", "HEAD"])?;
    let branch = if raw_branch == "HEAD" {
        "main".to_string()
    } else {
        raw_branch
    };
    let full_sha = git_text(repo_dir, ["rev-parse", "--verify", "HEAD^{commit}"])?;
    let short_sha = short_prefix(&full_sha, 12).to_string();
    let tracked = git_lines(repo_dir, ["ls-files"])?;

    if is_offline {
        let head2_sha = git_text(repo_dir, ["rev-parse", "--verify", "HEAD~2^{commit}"])?;
        let head2_short = short_prefix(&head2_sha, 12);
        return Ok(PrimaryRepoInspection {
            branch,
            short_sha,
            rs_single_ref: resolve_code_ref(
                repo_dir,
                None,
                "src/wal.rs",
                RefRange::SingleLine { line: 27 },
            )?,
            toml_range_ref: resolve_code_ref(
                repo_dir,
                None,
                "Cargo.toml",
                RefRange::Range {
                    start_line: 1,
                    end_line: 13,
                },
            )?,
            md_range_ref: resolve_code_ref(
                repo_dir,
                None,
                "README.md",
                RefRange::Range {
                    start_line: 1,
                    end_line: 15,
                },
            )?,
            long_line_ref: resolve_code_ref(
                repo_dir,
                None,
                "src/long_lines.rs",
                RefRange::Range {
                    start_line: 1,
                    end_line: 12,
                },
            )?,
            stale_ref: resolve_code_ref(
                repo_dir,
                Some(head2_short),
                "src/engine.rs",
                RefRange::Range {
                    start_line: 6,
                    end_line: 14,
                },
            )?,
            snippet_search_token: OFFLINE_SNIPPET_NEEDLE.to_string(),
            deep_body_ref: resolve_code_ref(
                repo_dir,
                None,
                "src/wal.rs",
                RefRange::Range {
                    start_line: 16,
                    end_line: 25,
                },
            )?,
            deep_comment_ref: resolve_code_ref(
                repo_dir,
                None,
                "src/engine.rs",
                RefRange::SingleLine { line: 9 },
            )?,
        });
    }

    let first_tracked = tracked
        .first()
        .cloned()
        .context("primary repository has no tracked files")?;

    let rs_path = match pick_file(
        repo_dir,
        &tracked,
        &["src/main.rs", "src/lib.rs"],
        &["rs"],
        12,
    )? {
        Some(p) => p,
        None => pick_file(
            repo_dir,
            &tracked,
            &[],
            &["rs", "ts", "js", "py", "go", "c", "h"],
            10,
        )?
        .unwrap_or(first_tracked),
    };
    let toml_path = match pick_file(repo_dir, &tracked, &["Cargo.toml"], &["toml"], 6)? {
        Some(p) => p,
        None => pick_file(repo_dir, &tracked, &[], &["toml", "yaml", "yml", "json"], 6)?
            .unwrap_or_else(|| rs_path.clone()),
    };
    let md_path = match pick_file(repo_dir, &tracked, &["README.md"], &["md"], 6)? {
        Some(p) => p,
        None => pick_file(repo_dir, &tracked, &[], &["md", "txt"], 6)?
            .unwrap_or_else(|| rs_path.clone()),
    };

    let rs_single_ref =
        resolve_code_ref(repo_dir, None, &rs_path, RefRange::SingleLine { line: 8 })?;
    let toml_range_ref = resolve_code_ref(
        repo_dir,
        None,
        &toml_path,
        RefRange::Range {
            start_line: 1,
            end_line: 14,
        },
    )?;
    let md_range_ref = resolve_code_ref(
        repo_dir,
        None,
        &md_path,
        RefRange::Range {
            start_line: 1,
            end_line: 14,
        },
    )?;

    let mut long_line_ref = None;
    let mut best_len = 0usize;
    let mut best_candidate: Option<(String, u32)> = None;
    let long_exts = ["rs", "toml", "md", "ts", "js", "py", "go"];
    for file in tracked.iter().filter(|f| has_ext(f, &long_exts)).take(60) {
        let Some(text) = try_read_git_file(repo_dir, &format!("HEAD:{file}"))? else {
            continue;
        };
        for (i, line) in split_lines_normalized(&text).iter().enumerate() {
            let len = line.len();
            if (110..=400).contains(&len) {
                long_line_ref = Some(resolve_code_ref(
                    repo_dir,
                    None,
                    file,
                    RefRange::SingleLine {
                        line: (i + 1) as u32,
                    },
                )?);
                break;
            }
            if len > best_len {
                best_len = len;
                best_candidate = Some((file.clone(), (i + 1) as u32));
            }
        }
        if long_line_ref.is_some() {
            break;
        }
    }
    let long_line_ref = match long_line_ref {
        Some(r) => r,
        None => {
            let (path, line) = best_candidate.unwrap_or_else(|| (rs_path.clone(), 1));
            resolve_code_ref(repo_dir, None, &path, RefRange::SingleLine { line })?
        }
    };

    let stale_ref = find_stale_ref(repo_dir, &rs_path)?;
    let deep_body_ref = resolve_code_ref(
        repo_dir,
        None,
        &rs_path,
        RefRange::Range {
            start_line: 1,
            end_line: 10,
        },
    )?;
    let deep_comment_ref =
        resolve_code_ref(repo_dir, None, &toml_path, RefRange::SingleLine { line: 4 })?;

    let showcase_text = "Multi-extension @ref showcase: single-line highlight, TOML, Markdown, long line, and stale commit snapshot";
    let snippet_search_token = extract_distinctive_token(
        &[
            content_of(&long_line_ref),
            content_of(&rs_single_ref),
            content_of(&toml_range_ref),
            content_of(&stale_ref),
            content_of(&md_range_ref),
        ],
        showcase_text,
    );

    Ok(PrimaryRepoInspection {
        branch,
        short_sha,
        rs_single_ref,
        toml_range_ref,
        md_range_ref,
        long_line_ref,
        stale_ref,
        snippet_search_token,
        deep_body_ref,
        deep_comment_ref,
    })
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn offline_repos_and_inspection_produce_stale_and_highlighted_refs() {
        let dir = TempDir::new().unwrap();
        let pair = create_offline_repos(dir.path()).unwrap();
        assert_eq!(pair.primary_name, "sandbox-core");
        assert_eq!(pair.secondary_name, "sandbox-ui");

        let insp = inspect_primary_repo(&pair.primary_dir, true).unwrap();
        assert_eq!(insp.branch, "main");
        assert_eq!(insp.snippet_search_token, OFFLINE_SNIPPET_NEEDLE);
        assert!(content_of(&insp.long_line_ref).contains(OFFLINE_SNIPPET_NEEDLE));

        match &insp.rs_single_ref {
            CodeRefInput::Resolved {
                start_line,
                end_line,
                highlight_line,
                ..
            } => {
                assert_eq!(*highlight_line, Some(27));
                assert_eq!(*start_line, 24);
                assert_eq!(*end_line, 30);
            }
            other => panic!("expected resolved ref, got {other:?}"),
        }

        let head_sha = git_text(
            &pair.primary_dir,
            ["rev-parse", "--verify", "HEAD^{commit}"],
        )
        .unwrap();
        assert_ne!(commit_sha_of(&insp.stale_ref), head_sha);
        assert!(content_of(&insp.stale_ref).contains("linear"));
    }

    #[test]
    fn extract_distinctive_token_skips_forbidden_and_lowercase() {
        let tok = extract_distinctive_token(
            &["fn retry_backoff_ms() { let showcase_word = 1; let CustomIdentifier = 2; }"],
            "showcase_word",
        );
        assert_eq!(tok, "CustomIdentifier");

        let fallback = extract_distinctive_token(&["plain words only"], "plain words");
        assert_eq!(fallback, "version");
    }
}
