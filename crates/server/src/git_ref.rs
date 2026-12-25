use std::path::Path;
use std::process::Command;

use lore_protocol::{
    CodeRefInput, ProtocolError, RefRange, slice_code_ref_lines, validate_code_ref_input,
    validate_repo_name,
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
