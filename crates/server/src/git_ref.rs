use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

use lore_protocol::{
    CodeRef, CodeRefInput, ProtocolError, RefRange, slice_code_ref_lines, validate_code_ref_input,
    validate_repo_name, validate_repo_relative_path,
};

use crate::error::ServerError;

/// Validated, immutable `@ref` snapshot ready to be stored in `code_refs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedCodeRef {
    pub ref_key: String,
    pub commit_sha: String,
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub highlight_line: Option<u32>,
    pub content: String,
}

/// Validates all incoming code refs and resolves any `Unresolved` entries
/// against `<repos_dir>/<repo>.git`.
pub fn resolve_code_refs(
    repos_dir: Option<&Path>,
    repo: &str,
    inputs: &[CodeRefInput],
) -> Result<Vec<ResolvedCodeRef>, ServerError> {
    let mut resolved = Vec::with_capacity(inputs.len());
    for input in inputs {
        validate_code_ref_input(input)?;
        match input {
            CodeRefInput::Resolved {
                ref_key,
                commit_sha,
                path,
                start_line,
                end_line,
                highlight_line,
                content,
            } => {
                resolved.push(ResolvedCodeRef {
                    ref_key: ref_key.clone(),
                    commit_sha: commit_sha.clone(),
                    path: path.clone(),
                    start_line: *start_line,
                    end_line: *end_line,
                    highlight_line: *highlight_line,
                    content: content.replace("\r\n", "\n"),
                });
            }
            CodeRefInput::Unresolved {
                ref_key,
                commit_spec,
                path,
                range,
            } => {
                let dir = repos_dir.ok_or_else(|| {
                    ServerError::RefResolutionFailed(
                        "server --repos-dir is not configured".to_string(),
                    )
                })?;
                let safe_repo = validate_repo_name(repo)?;
                resolved.push(resolve_from_bare_repo(
                    dir,
                    &safe_repo,
                    ref_key,
                    commit_spec.as_deref(),
                    path,
                    *range,
                )?);
            }
        }
    }
    Ok(resolved)
}

fn resolve_from_bare_repo(
    repos_dir: &Path,
    repo: &str,
    ref_key: &str,
    commit_spec: Option<&str>,
    path: &str,
    range: RefRange,
) -> Result<ResolvedCodeRef, ServerError> {
    let bare_repo = repos_dir.join(format!("{repo}.git"));
    if !bare_repo.is_dir() {
        return Err(ServerError::RefResolutionFailed(format!(
            "bare repository not found for '{repo}'"
        )));
    }

    let spec = commit_spec.unwrap_or("HEAD");
    let rev_arg = format!("{spec}^{{commit}}");
    let rev_output = Command::new("git")
        .arg("--git-dir")
        .arg(&bare_repo)
        .args(["rev-parse", "--verify", &rev_arg])
        .output()
        .map_err(|err| ServerError::RefResolutionFailed(format!("failed to invoke git: {err}")))?;

    if !rev_output.status.success() {
        return Err(ServerError::RefResolutionFailed(format!(
            "could not resolve commit '{spec}' in repo '{repo}'"
        )));
    }

    let commit_sha = String::from_utf8(rev_output.stdout)
        .map_err(|_| {
            ServerError::RefResolutionFailed(format!(
                "git returned non-UTF-8 commit SHA for '{spec}'"
            ))
        })?
        .trim()
        .to_string();

    if commit_sha.is_empty() {
        return Err(ServerError::RefResolutionFailed(format!(
            "empty commit SHA resolved for '{spec}' in repo '{repo}'"
        )));
    }

    let show_spec = format!("{commit_sha}:{path}");
    let show_output = Command::new("git")
        .arg("--git-dir")
        .arg(&bare_repo)
        .args(["show", &show_spec])
        .output()
        .map_err(|err| ServerError::RefResolutionFailed(format!("failed to invoke git: {err}")))?;

    if !show_output.status.success() {
        return Err(ServerError::RefResolutionFailed(format!(
            "file '{path}' not found at commit '{spec}' in repo '{repo}'"
        )));
    }

    let text = String::from_utf8(show_output.stdout).map_err(|_| {
        ServerError::RefResolutionFailed(format!("file '{path}' is not valid UTF-8"))
    })?;

    let sliced = slice_code_ref_lines(&text, path, range).map_err(|err| match err {
        ProtocolError::RefTooLarge { .. } => ServerError::RefTooLarge(err.to_string()),
        ProtocolError::CodeRefOutOfRange { .. } => {
            ServerError::RefResolutionFailed(err.to_string())
        }
        other => ServerError::InvalidRequest(other.to_string()),
    })?;

    Ok(ResolvedCodeRef {
        ref_key: ref_key.to_string(),
        commit_sha,
        path: path.to_string(),
        start_line: sliced.start_line,
        end_line: sliced.end_line,
        highlight_line: sliced.highlight_line,
        content: sliced.content,
    })
}

/// Checks stored `@ref` snapshots against current `HEAD` in `<repos_dir>/<repo>.git`.
///
/// Mirrors `lore-client`'s `check_code_refs_staleness` contract: returns a map from
/// `code_ref.id` to `"changed since <short7>"` for modified, deleted, or out-of-range
/// snapshots. Non-fatal by design—missing bare repos or git failures return an empty map.
pub fn check_code_refs_staleness_bare(
    repos_dir: &Path,
    repo: &str,
    code_refs: &[CodeRef],
) -> HashMap<i64, String> {
    let mut badges = HashMap::new();
    if code_refs.is_empty() {
        return badges;
    }
    let Ok(safe_repo) = validate_repo_name(repo) else {
        return badges;
    };
    let bare_repo = repos_dir.join(format!("{safe_repo}.git"));
    if !bare_repo.is_dir() {
        return badges;
    }

    let head_out = match Command::new("git")
        .arg("--git-dir")
        .arg(&bare_repo)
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
                .arg("--git-dir")
                .arg(&bare_repo)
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
    use tempfile::TempDir;

    use super::*;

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
    fn check_code_refs_staleness_bare_detects_changed_deleted_and_missing_repo() {
        let tmp = TempDir::new().unwrap();
        let repos_dir = tmp.path().join("repos");
        let bare_repo = repos_dir.join("billing.git");
        let work_dir = tmp.path().join("work");
        std::fs::create_dir_all(&bare_repo).unwrap();
        std::fs::create_dir_all(&work_dir).unwrap();

        git(&bare_repo, &["init", "--bare"]);
        git(&work_dir, &["init"]);
        git(
            &work_dir,
            &["remote", "add", "origin", bare_repo.to_str().unwrap()],
        );

        std::fs::write(work_dir.join("keep.rs"), "a\nb\nc\n").unwrap();
        std::fs::write(work_dir.join("mod.rs"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(work_dir.join("gone.rs"), "bye\n").unwrap();
        git(&work_dir, &["add", "."]);
        git(&work_dir, &["commit", "-m", "v1"]);
        git(&work_dir, &["push", "origin", "HEAD:main"]);
        git(&bare_repo, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        let v1 = git(&work_dir, &["rev-parse", "HEAD"]);
        let v1_short = &v1[..7];

        let refs = vec![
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

        assert!(check_code_refs_staleness_bare(&repos_dir, "billing", &refs).is_empty());
        assert!(check_code_refs_staleness_bare(&repos_dir, "missing", &refs).is_empty());

        std::fs::write(work_dir.join("mod.rs"), "ONE\ntwo\nthree\n").unwrap();
        std::fs::remove_file(work_dir.join("gone.rs")).unwrap();
        git(&work_dir, &["add", "-A"]);
        git(&work_dir, &["commit", "-m", "v2"]);
        git(&work_dir, &["push", "origin", "HEAD:main"]);

        let badges = check_code_refs_staleness_bare(&repos_dir, "billing", &refs);
        assert!(!badges.contains_key(&1));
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
