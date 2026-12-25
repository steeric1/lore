//! Inline `@ref` extraction and local Git snippet snapshotting.
//!
//! # Resolution Order
//! 1. Standalone `@ref <spec>` lines are extracted from Markdown (skipping fenced code blocks).
//! 2. If the user is inside the matching local Git repo (`git_ctx.repo_name == target_repo`),
//!    resolve via `git show <commit>:<path>` and slice with `lore_protocol::slice_code_ref_lines`
//!    (emitting a non-fatal warning if the file has uncommitted changes when resolving `HEAD`).
//! 3. If outside the target repo, or if an explicit `<commit>` is missing locally, emit
//!    `CodeRefInput::Unresolved` so `lored` can attempt fallback resolution from `--repos-dir`.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

use lore_protocol::{
    CodeRef, CodeRefInput, parse_ref_spec, slice_code_ref_lines, validate_code_ref_input,
    validate_repo_relative_path,
};

use crate::error::RefError;
use crate::git::GitContext;
use crate::verbose::{LogKind, VerboseSink, emit_log};

/// Output of resolving all `@ref` directives in a body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefResolutionOutput {
    pub code_refs: Vec<CodeRefInput>,
    pub warnings: Vec<String>,
}

fn parse_fence_marker(trimmed: &str) -> Option<(char, usize)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    if count >= 3 {
        Some((first, count))
    } else {
        None
    }
}

/// Extracts unique standalone `@ref <spec>` directive strings from Markdown,
/// skipping lines inside fenced code blocks (```` ``` ```` and `~~~`).
pub fn extract_inline_ref_specs(body: &str) -> Vec<String> {
    let mut specs = Vec::new();
    let mut active_fence: Option<(char, usize)> = None;

    for line in body.lines() {
        let trimmed = line.trim();
        if let Some((fence_char, fence_len)) = active_fence {
            if let Some((ch, len)) = parse_fence_marker(trimmed)
                && ch == fence_char
                && len >= fence_len
                && trimmed[len..].trim().is_empty()
            {
                active_fence = None;
            }
            continue;
        }

        if let Some(fence) = parse_fence_marker(trimmed) {
            active_fence = Some(fence);
            continue;
        }

        let rest = trimmed
            .strip_prefix("@ref ")
            .or_else(|| trimmed.strip_prefix("@ref\t"));
        if let Some(raw_spec) = rest {
            let spec = raw_spec.trim();
            if !spec.is_empty() && !specs.iter().any(|s| s == spec) {
                specs.push(spec.to_string());
            }
        }
    }

    specs
}

/// Validates CLI `--ref` specs up front and appends any not already present inline to `body`.
pub fn append_cli_refs(body: &str, cli_refs: &[String]) -> Result<String, RefError> {
    let mut existing = extract_inline_ref_specs(body);
    let mut to_append = Vec::new();

    for raw in cli_refs {
        let parsed = parse_ref_spec(raw)?;
        if !existing.iter().any(|s| s == &parsed.ref_key) {
            existing.push(parsed.ref_key.clone());
            to_append.push(format!("@ref {}", parsed.ref_key));
        }
    }

    if to_append.is_empty() {
        return Ok(body.to_string());
    }

    let trimmed_end = body.trim_end_matches(['\r', '\n']);
    if trimmed_end.is_empty() {
        Ok(to_append.join("\n"))
    } else {
        Ok(format!("{trimmed_end}\n\n{}", to_append.join("\n")))
    }
}

/// Extracts, validates, and resolves all `@ref` directives in `body` against `target_repo`.
pub fn resolve_refs_for_body(
    body: &str,
    target_repo: &str,
    git_ctx: Option<&GitContext>,
) -> Result<RefResolutionOutput, RefError> {
    resolve_refs_for_body_with_log(body, target_repo, git_ctx, None)
}

/// Variant of [`resolve_refs_for_body`] that emits per-`@ref` diagnostics to `sink`.
pub fn resolve_refs_for_body_with_log(
    body: &str,
    target_repo: &str,
    git_ctx: Option<&GitContext>,
    sink: Option<&VerboseSink>,
) -> Result<RefResolutionOutput, RefError> {
    let specs = extract_inline_ref_specs(body);
    let mut code_refs = Vec::with_capacity(specs.len());
    let mut warnings = Vec::new();

    let matching_ctx = git_ctx.filter(|ctx| ctx.repo_name == target_repo);

    for raw_spec in specs {
        let parsed = match parse_ref_spec(&raw_spec) {
            Ok(parsed) => parsed,
            Err(err) => {
                let ref_err = RefError::from(err);
                emit_log(sink, LogKind::Error, || {
                    format!("ref: @ref {raw_spec} -> {ref_err}")
                });
                return Err(ref_err);
            }
        };

        let Some(ctx) = matching_ctx else {
            let input = CodeRefInput::Unresolved {
                ref_key: parsed.ref_key.clone(),
                commit_spec: parsed.commit_spec.clone(),
                path: parsed.path.clone(),
                range: parsed.range,
            };
            if let Err(err) = validate_code_ref_input(&input) {
                let ref_err = RefError::from(err);
                emit_log(sink, LogKind::Error, || {
                    format!("ref: @ref {} -> {ref_err}", parsed.ref_key)
                });
                return Err(ref_err);
            }
            emit_log(sink, LogKind::Info, || {
                let reason = match git_ctx {
                    None => "outside Git repository".to_string(),
                    Some(ctx) => {
                        format!("local repo '{}' != target '{target_repo}'", ctx.repo_name)
                    }
                };
                format!(
                    "ref: @ref {} -> unresolved locally ({reason}), deferring to server",
                    parsed.ref_key
                )
            });
            code_refs.push(input);
            continue;
        };

        let commit_label = parsed.commit_spec.as_deref().unwrap_or("HEAD");
        let rev_arg = format!("{commit_label}^{{commit}}");
        let rev_output = match Command::new("git")
            .arg("-C")
            .arg(&ctx.repo_root)
            .args(["rev-parse", "--verify", &rev_arg])
            .output()
        {
            Ok(out) => out,
            Err(err) => {
                let ref_err = RefError::Git {
                    ref_key: parsed.ref_key.clone(),
                    detail: format!("failed to invoke git: {err}"),
                };
                emit_log(sink, LogKind::Error, || {
                    format!("ref: @ref {} -> {ref_err}", parsed.ref_key)
                });
                return Err(ref_err);
            }
        };

        if !rev_output.status.success() {
            if parsed.commit_spec.is_some() {
                // Explicit commit not available locally: defer to lored bare-repo fallback.
                let input = CodeRefInput::Unresolved {
                    ref_key: parsed.ref_key.clone(),
                    commit_spec: parsed.commit_spec.clone(),
                    path: parsed.path.clone(),
                    range: parsed.range,
                };
                if let Err(err) = validate_code_ref_input(&input) {
                    let ref_err = RefError::from(err);
                    emit_log(sink, LogKind::Error, || {
                        format!("ref: @ref {} -> {ref_err}", parsed.ref_key)
                    });
                    return Err(ref_err);
                }
                emit_log(sink, LogKind::Info, || {
                    format!(
                        "ref: @ref {} -> commit '{commit_label}' not found locally, deferring to server",
                        parsed.ref_key
                    )
                });
                code_refs.push(input);
                continue;
            }
            let ref_err = RefError::NoLocalHead {
                ref_key: parsed.ref_key.clone(),
            };
            emit_log(sink, LogKind::Error, || {
                format!("ref: @ref {} -> {ref_err}", parsed.ref_key)
            });
            return Err(ref_err);
        }

        let commit_sha = match String::from_utf8(rev_output.stdout) {
            Ok(s) => s.trim().to_string(),
            Err(_) => {
                let ref_err = RefError::Git {
                    ref_key: parsed.ref_key.clone(),
                    detail: "git returned non-UTF-8 commit SHA".to_string(),
                };
                emit_log(sink, LogKind::Error, || {
                    format!("ref: @ref {} -> {ref_err}", parsed.ref_key)
                });
                return Err(ref_err);
            }
        };

        if commit_sha.is_empty() {
            let ref_err = RefError::Git {
                ref_key: parsed.ref_key.clone(),
                detail: "empty commit SHA resolved".to_string(),
            };
            emit_log(sink, LogKind::Error, || {
                format!("ref: @ref {} -> {ref_err}", parsed.ref_key)
            });
            return Err(ref_err);
        }

        // Warn (non-fatal) when resolving from HEAD if the target file has uncommitted edits.
        if parsed.commit_spec.is_none()
            && let Ok(status_out) = Command::new("git")
                .arg("-C")
                .arg(&ctx.repo_root)
                .args(["status", "--porcelain", "--", &parsed.path])
                .output()
            && status_out.status.success()
            && !status_out.stdout.is_empty()
        {
            let short = &commit_sha[..commit_sha.len().min(12)];
            let warning = format!(
                "warning: '{}' has uncommitted local changes; @ref '{}' resolved from HEAD ({short})",
                parsed.path, parsed.ref_key
            );
            emit_log(sink, LogKind::Warning, || format!("ref: {warning}"));
            warnings.push(warning);
        }

        let show_spec = format!("{commit_sha}:{}", parsed.path);
        let show_output = match Command::new("git")
            .arg("-C")
            .arg(&ctx.repo_root)
            .args(["show", &show_spec])
            .output()
        {
            Ok(out) => out,
            Err(err) => {
                let ref_err = RefError::Git {
                    ref_key: parsed.ref_key.clone(),
                    detail: format!("failed to invoke git show: {err}"),
                };
                emit_log(sink, LogKind::Error, || {
                    format!("ref: @ref {} -> {ref_err}", parsed.ref_key)
                });
                return Err(ref_err);
            }
        };

        if !show_output.status.success() {
            let ref_err = RefError::FileNotFound {
                ref_key: parsed.ref_key.clone(),
                path: parsed.path.clone(),
                commit: commit_label.to_string(),
            };
            emit_log(sink, LogKind::Error, || {
                format!("ref: @ref {} -> {ref_err}", parsed.ref_key)
            });
            return Err(ref_err);
        }

        let file_text = match String::from_utf8(show_output.stdout) {
            Ok(text) => text,
            Err(_) => {
                let ref_err = RefError::NonUtf8 {
                    ref_key: parsed.ref_key.clone(),
                    path: parsed.path.clone(),
                };
                emit_log(sink, LogKind::Error, || {
                    format!("ref: @ref {} -> {ref_err}", parsed.ref_key)
                });
                return Err(ref_err);
            }
        };

        let sliced = match slice_code_ref_lines(&file_text, &parsed.path, parsed.range) {
            Ok(sliced) => sliced,
            Err(err) => {
                let ref_err = RefError::from(err);
                emit_log(sink, LogKind::Error, || {
                    format!("ref: @ref {} -> {ref_err}", parsed.ref_key)
                });
                return Err(ref_err);
            }
        };
        let line_count = sliced.end_line.saturating_sub(sliced.start_line) + 1;
        let short_sha = &commit_sha[..commit_sha.len().min(12)];
        let ref_key_for_log = parsed.ref_key.clone();
        let path_for_log = parsed.path.clone();
        let start_line = sliced.start_line;
        let end_line = sliced.end_line;
        let input = CodeRefInput::Resolved {
            ref_key: parsed.ref_key,
            commit_sha: commit_sha.clone(),
            path: parsed.path,
            start_line: sliced.start_line,
            end_line: sliced.end_line,
            highlight_line: sliced.highlight_line,
            content: sliced.content,
        };
        if let Err(err) = validate_code_ref_input(&input) {
            let ref_err = RefError::from(err);
            emit_log(sink, LogKind::Error, || {
                format!("ref: @ref {ref_key_for_log} -> {ref_err}")
            });
            return Err(ref_err);
        }
        emit_log(sink, LogKind::Info, || {
            format!(
                "ref: @ref {ref_key_for_log} -> resolved locally at {short_sha} ({path_for_log}:{start_line}-{end_line}, {line_count} lines)"
            )
        });
        code_refs.push(input);
    }

    Ok(RefResolutionOutput {
        code_refs,
        warnings,
    })
}

/// Checks stored `@ref` snapshots against current local `HEAD` inside `repo_root`.
///
/// Returns a map from `code_ref.id` to staleness badge text (e.g. `"changed since 9f4a21c"`).
/// Designed to run on the background TUI worker thread so UI rendering never calls `git`.
pub fn check_code_refs_staleness(repo_root: &Path, code_refs: &[CodeRef]) -> HashMap<i64, String> {
    let mut badges = HashMap::new();
    if code_refs.is_empty() {
        return badges;
    }

    let head_out = match Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["rev-parse", "--verify", "HEAD^{commit}"])
        .output()
    {
        Ok(out) if out.status.success() => out,
        _ => return badges,
    };
    let head_sha = String::from_utf8_lossy(&head_out.stdout).trim().to_string();
    if head_sha.is_empty() {
        return badges;
    }

    let mut file_cache: HashMap<String, Option<Vec<String>>> = HashMap::new();

    for code_ref in code_refs {
        // Fast path: ref was snapshotted at exact current HEAD commit.
        if code_ref.commit_sha == head_sha {
            continue;
        }
        if validate_repo_relative_path(&code_ref.path).is_err() {
            continue;
        }

        let short_sha = &code_ref.commit_sha[..code_ref.commit_sha.len().min(7)];
        let lines_opt = file_cache.entry(code_ref.path.clone()).or_insert_with(|| {
            let show_spec = format!("{head_sha}:{}", code_ref.path);
            let out = Command::new("git")
                .arg("-C")
                .arg(repo_root)
                .args(["show", &show_spec])
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let text = String::from_utf8(out.stdout).ok()?;
            Some(text.lines().map(str::to_string).collect())
        });

        let is_stale = match lines_opt {
            None => true,
            Some(lines) => {
                let start = code_ref.start_line as usize;
                let end = code_ref.end_line as usize;
                if start == 0 || end < start || end > lines.len() {
                    true
                } else {
                    let current_slice = lines[start - 1..end].join("\n");
                    let snapshot = code_ref.content.replace("\r\n", "\n");
                    current_slice != snapshot
                }
            }
        };

        if is_stale {
            badges.insert(code_ref.id, format!("changed since {short_sha}"));
        }
    }

    badges
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use lore_protocol::{ProtocolError, RefRange};
    use tempfile::TempDir;

    use super::*;
    use crate::git::detect_git_context;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(dir)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[test]
    fn extract_inline_refs_skips_fences_and_dedups() {
        let body = "\
Check this out:
@ref src/a.rs:10
```markdown
@ref src/inside_backticks.rs:1
```
~~~
@ref src/inside_tildes.rs:2
~~~
  @ref\tsrc/b.rs:1-4
@ref src/a.rs:10
Inline mention `@ref src/not_standalone.rs:3` stays text.
";
        assert_eq!(
            extract_inline_ref_specs(body),
            vec!["src/a.rs:10", "src/b.rs:1-4"]
        );
    }

    #[test]
    fn append_cli_refs_validates_and_avoids_dups() {
        let body = "Intro\n@ref src/a.rs:1-2";
        let updated = append_cli_refs(
            body,
            &["src/a.rs:1-2".to_string(), "src/b.rs:5".to_string()],
        )
        .unwrap();
        assert_eq!(updated, "Intro\n@ref src/a.rs:1-2\n\n@ref src/b.rs:5");

        let from_empty = append_cli_refs("", &["src/b.rs:5".to_string()]).unwrap();
        assert_eq!(from_empty, "@ref src/b.rs:5");

        assert!(matches!(
            append_cli_refs("", &["src/a.rs:1-61".to_string()]),
            Err(RefError::Protocol(ProtocolError::RefTooLarge { .. }))
        ));
    }

    #[test]
    fn resolve_refs_local_dirty_warning_and_fallbacks() {
        let parent = TempDir::new().unwrap();
        let repo_dir = parent.path().join("billing");
        std::fs::create_dir(&repo_dir).unwrap();
        git(&repo_dir, &["init"]);

        // Unborn repo fails for default HEAD ref.
        let unborn_ctx = detect_git_context(&repo_dir).unwrap();
        assert!(matches!(
            resolve_refs_for_body("@ref src/lib.rs:1", "billing", Some(&unborn_ctx)),
            Err(RefError::NoLocalHead { .. })
        ));

        let src_dir = repo_dir.join("src");
        std::fs::create_dir(&src_dir).unwrap();
        let content = (1..=10)
            .map(|i| format!("line_{i}"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(src_dir.join("lib.rs"), &content).unwrap();
        git(&repo_dir, &["add", "src/lib.rs"]);
        git(&repo_dir, &["commit", "-m", "initial"]);

        let ctx = detect_git_context(&repo_dir).unwrap();

        // Dirty file produces warning while still resolving from HEAD.
        std::fs::write(src_dir.join("lib.rs"), "dirty modification\n").unwrap();
        let out = resolve_refs_for_body(
            "@ref src/lib.rs:5\n@ref deadbeef1234:src/lib.rs:2-3",
            "billing",
            Some(&ctx),
        )
        .unwrap();
        assert_eq!(out.warnings.len(), 1);
        assert!(out.warnings[0].contains("uncommitted local changes"));
        assert_eq!(out.code_refs.len(), 2);
        match &out.code_refs[0] {
            CodeRefInput::Resolved {
                start_line,
                end_line,
                highlight_line,
                content,
                ..
            } => {
                assert_eq!((*start_line, *end_line, *highlight_line), (2, 8, Some(5)));
                assert!(content.contains("line_5"));
                assert!(!content.contains("dirty modification"));
            }
            other => panic!("expected Resolved, got {other:?}"),
        }
        assert!(matches!(
            &out.code_refs[1],
            CodeRefInput::Unresolved {
                commit_spec: Some(c),
                range: RefRange::Range { start_line: 2, end_line: 3 },
                ..
            } if c == "deadbeef1234"
        ));

        // Cross-repo target emits Unresolved without warning.
        let cross = resolve_refs_for_body("@ref src/lib.rs:5", "other-repo", Some(&ctx)).unwrap();
        assert!(cross.warnings.is_empty());
        assert!(matches!(
            cross.code_refs[0],
            CodeRefInput::Unresolved { .. }
        ));

        // No git context emits Unresolved.
        let no_ctx = resolve_refs_for_body("@ref src/lib.rs:5", "billing", None).unwrap();
        assert!(matches!(
            no_ctx.code_refs[0],
            CodeRefInput::Unresolved { .. }
        ));
    }

    #[test]
    fn resolve_refs_with_log_emits_local_warning_and_fallback_entries() {
        use std::sync::{Arc, Mutex};

        let parent = TempDir::new().unwrap();
        let repo_dir = parent.path().join("billing");
        std::fs::create_dir(&repo_dir).unwrap();
        git(&repo_dir, &["init"]);
        let src_dir = repo_dir.join("src");
        std::fs::create_dir(&src_dir).unwrap();
        std::fs::write(src_dir.join("lib.rs"), "a\nb\nc\nd\ne\n").unwrap();
        git(&repo_dir, &["add", "src/lib.rs"]);
        git(&repo_dir, &["commit", "-m", "init"]);
        let ctx = detect_git_context(&repo_dir).unwrap();
        std::fs::write(src_dir.join("lib.rs"), "dirty\n").unwrap();

        let logs = Arc::new(Mutex::new(Vec::new()));
        let logs_clone = Arc::clone(&logs);
        let sink: VerboseSink = Arc::new(move |entry| {
            logs_clone.lock().unwrap().push(entry);
        });

        let _ = resolve_refs_for_body_with_log(
            "@ref src/lib.rs:2\n@ref deadbeef1234:src/lib.rs:1-2",
            "billing",
            Some(&ctx),
            Some(&sink),
        )
        .unwrap();

        let recorded = logs.lock().unwrap();
        assert!(
            recorded
                .iter()
                .any(|e| e.kind == LogKind::Warning
                    && e.message.contains("uncommitted local changes"))
        );
        assert!(
            recorded
                .iter()
                .any(|e| e.kind == LogKind::Info && e.message.contains("resolved locally"))
        );
        assert!(
            recorded
                .iter()
                .any(|e| e.kind == LogKind::Info && e.message.contains("deferring to server"))
        );
    }

    #[test]
    fn check_code_refs_staleness_detects_changed_deleted_and_unchanged() {
        let parent = TempDir::new().unwrap();
        let repo_dir = parent.path().join("billing");
        std::fs::create_dir(&repo_dir).unwrap();
        git(&repo_dir, &["init"]);

        std::fs::write(repo_dir.join("keep.rs"), "a\nb\nc\n").unwrap();
        std::fs::write(repo_dir.join("mod.rs"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(repo_dir.join("gone.rs"), "bye\n").unwrap();
        git(&repo_dir, &["add", "."]);
        git(&repo_dir, &["commit", "-m", "v1"]);
        let v1 = git(&repo_dir, &["rev-parse", "HEAD"]);
        let v1_short = &v1[..7];

        // Same commit fast path -> empty badges.
        let refs_v1 = vec![
            CodeRef {
                id: 1,
                item_id: 1,
                comment_id: None,
                ref_key: "keep.rs:1-2".into(),
                commit_sha: v1.clone(),
                path: "keep.rs".into(),
                start_line: 1,
                end_line: 2,
                highlight_line: None,
                content: "a\nb".into(),
            },
            CodeRef {
                id: 2,
                item_id: 1,
                comment_id: None,
                ref_key: "mod.rs:1-2".into(),
                commit_sha: v1.clone(),
                path: "mod.rs".into(),
                start_line: 1,
                end_line: 2,
                highlight_line: None,
                content: "one\ntwo".into(),
            },
            CodeRef {
                id: 3,
                item_id: 1,
                comment_id: None,
                ref_key: "gone.rs:1".into(),
                commit_sha: v1.clone(),
                path: "gone.rs".into(),
                start_line: 1,
                end_line: 1,
                highlight_line: Some(1),
                content: "bye".into(),
            },
        ];
        assert!(check_code_refs_staleness(&repo_dir, &refs_v1).is_empty());

        // Commit v2: keep.rs unchanged, mod.rs edited, gone.rs deleted.
        std::fs::write(repo_dir.join("mod.rs"), "ONE\ntwo\nthree\n").unwrap();
        std::fs::remove_file(repo_dir.join("gone.rs")).unwrap();
        git(&repo_dir, &["add", "-A"]);
        git(&repo_dir, &["commit", "-m", "v2"]);

        let badges = check_code_refs_staleness(&repo_dir, &refs_v1);
        assert!(!badges.contains_key(&1), "unchanged file must not be stale");
        assert_eq!(
            badges.get(&2).map(String::as_str),
            Some(format!("changed since {v1_short}").as_str())
        );
        assert_eq!(
            badges.get(&3).map(String::as_str),
            Some(format!("changed since {v1_short}").as_str())
        );
    }
}
