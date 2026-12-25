use crate::error::ProtocolError;
use crate::types::{
    CodeRefInput, MAX_CODE_REF_LINES, MAX_REPO_NAME_LEN, MAX_TAG_LEN, ParsedRefSpec, RefRange,
};

/// Trims, lowercases, and validates a single tag against `[a-z0-9-_]`.
pub fn normalize_tag(raw: &str) -> Result<String, ProtocolError> {
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return Err(ProtocolError::InvalidTag {
            input: raw.to_string(),
            reason: "tag cannot be empty",
        });
    }
    if normalized.len() > MAX_TAG_LEN {
        return Err(ProtocolError::InvalidTag {
            input: raw.to_string(),
            reason: "tag exceeds maximum length of 64 characters",
        });
    }
    if !normalized
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        return Err(ProtocolError::InvalidTag {
            input: raw.to_string(),
            reason: "tag may only contain ASCII letters, digits, '-', and '_'",
        });
    }
    Ok(normalized)
}

/// Normalizes a list of tags and deduplicates while preserving first-seen order.
pub fn normalize_tags<I, S>(tags: I) -> Result<Vec<String>, ProtocolError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut out = Vec::new();
    for tag in tags {
        let normalized = normalize_tag(tag.as_ref())?;
        if !out.contains(&normalized) {
            out.push(normalized);
        }
    }
    Ok(out)
}

/// Validates a repository name so it cannot escape `--repos-dir`.
pub fn validate_repo_name(raw: &str) -> Result<String, ProtocolError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ProtocolError::InvalidRepoName {
            input: raw.to_string(),
            reason: "repo name cannot be empty",
        });
    }
    if trimmed == "." || trimmed == ".." {
        return Err(ProtocolError::InvalidRepoName {
            input: raw.to_string(),
            reason: "repo name cannot be '.' or '..'",
        });
    }
    if trimmed.len() > MAX_REPO_NAME_LEN {
        return Err(ProtocolError::InvalidRepoName {
            input: raw.to_string(),
            reason: "repo name exceeds maximum length of 128 characters",
        });
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(ProtocolError::InvalidRepoName {
            input: raw.to_string(),
            reason: "repo name may only contain ASCII letters, digits, '.', '_', and '-'",
        });
    }
    Ok(trimmed.to_string())
}

/// Validates a repository-relative POSIX path (rejects absolute paths and traversal).
pub fn validate_repo_relative_path(raw: &str) -> Result<(), ProtocolError> {
    if raw.is_empty() {
        return Err(ProtocolError::InvalidRepoPath {
            input: raw.to_string(),
            reason: "path cannot be empty",
        });
    }
    if raw.starts_with('/') {
        return Err(ProtocolError::InvalidRepoPath {
            input: raw.to_string(),
            reason: "path must be relative and cannot start with '/'",
        });
    }
    if raw.ends_with('/') {
        return Err(ProtocolError::InvalidRepoPath {
            input: raw.to_string(),
            reason: "path cannot end with '/'",
        });
    }
    if raw.contains('\\') {
        return Err(ProtocolError::InvalidRepoPath {
            input: raw.to_string(),
            reason: "path must use POSIX '/' separators",
        });
    }
    if raw.contains('\0') {
        return Err(ProtocolError::InvalidRepoPath {
            input: raw.to_string(),
            reason: "path cannot contain NUL bytes",
        });
    }
    for segment in raw.split('/') {
        if segment.is_empty() {
            return Err(ProtocolError::InvalidRepoPath {
                input: raw.to_string(),
                reason: "path cannot contain empty segments",
            });
        }
        if segment == "." || segment == ".." {
            return Err(ProtocolError::InvalidRepoPath {
                input: raw.to_string(),
                reason: "path cannot contain '.' or '..' segments",
            });
        }
    }
    Ok(())
}

fn validate_commit_ref(spec: &str, original: &str) -> Result<(), ProtocolError> {
    if spec.is_empty() {
        return Err(ProtocolError::InvalidRefSpec {
            input: original.to_string(),
            reason: "commit spec cannot be empty",
        });
    }
    if spec.starts_with('-') {
        return Err(ProtocolError::InvalidRefSpec {
            input: original.to_string(),
            reason: "commit spec cannot start with '-'",
        });
    }
    if spec.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(ProtocolError::InvalidRefSpec {
            input: original.to_string(),
            reason: "commit spec cannot contain whitespace or control characters",
        });
    }
    Ok(())
}

fn validate_span(start_line: u32, end_line: u32) -> Result<(), ProtocolError> {
    if start_line == 0 || end_line == 0 {
        return Err(ProtocolError::InvalidCodeRef {
            reason: "line numbers must be >= 1",
        });
    }
    if end_line < start_line {
        return Err(ProtocolError::InvalidCodeRef {
            reason: "end_line must be >= start_line",
        });
    }
    let count = (u64::from(end_line) - u64::from(start_line)) + 1;
    if count > MAX_CODE_REF_LINES as u64 {
        return Err(ProtocolError::RefTooLarge {
            count: usize::try_from(count).unwrap_or(usize::MAX),
            max: MAX_CODE_REF_LINES,
        });
    }
    Ok(())
}

/// Parses `<path>:<line>`, `<path>:<start>-<end>`, or `<commit>:<path>:<line|start-end>`.
pub fn parse_ref_spec(raw: &str) -> Result<ParsedRefSpec, ProtocolError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ProtocolError::InvalidRefSpec {
            input: raw.to_string(),
            reason: "ref spec cannot be empty",
        });
    }

    let (target, line_spec) =
        trimmed
            .rsplit_once(':')
            .ok_or_else(|| ProtocolError::InvalidRefSpec {
                input: raw.to_string(),
                reason: "expected '<path>:<line>' or '<path>:<start>-<end>'",
            })?;

    let (commit_spec, path) = match target.split_once(':') {
        Some((commit, path)) => {
            validate_commit_ref(commit, raw)?;
            (Some(commit.to_string()), path)
        }
        None => (None, target),
    };

    validate_repo_relative_path(path)?;

    let range = if let Some((start_str, end_str)) = line_spec.split_once('-') {
        if end_str.contains('-') {
            return Err(ProtocolError::InvalidRefSpec {
                input: raw.to_string(),
                reason: "expected '<start>-<end>' with a single '-'",
            });
        }
        let start_line: u32 = start_str
            .parse()
            .map_err(|_| ProtocolError::InvalidRefSpec {
                input: raw.to_string(),
                reason: "invalid start line number",
            })?;
        let end_line: u32 = end_str.parse().map_err(|_| ProtocolError::InvalidRefSpec {
            input: raw.to_string(),
            reason: "invalid end line number",
        })?;
        if start_line == 0 || end_line == 0 {
            return Err(ProtocolError::InvalidRefSpec {
                input: raw.to_string(),
                reason: "line numbers must be >= 1",
            });
        }
        if end_line < start_line {
            return Err(ProtocolError::InvalidRefSpec {
                input: raw.to_string(),
                reason: "end line must be >= start line",
            });
        }
        let count = (u64::from(end_line) - u64::from(start_line)) + 1;
        if count > MAX_CODE_REF_LINES as u64 {
            return Err(ProtocolError::RefTooLarge {
                count: usize::try_from(count).unwrap_or(usize::MAX),
                max: MAX_CODE_REF_LINES,
            });
        }
        RefRange::Range {
            start_line,
            end_line,
        }
    } else {
        let line: u32 = line_spec
            .parse()
            .map_err(|_| ProtocolError::InvalidRefSpec {
                input: raw.to_string(),
                reason: "invalid line number",
            })?;
        if line == 0 {
            return Err(ProtocolError::InvalidRefSpec {
                input: raw.to_string(),
                reason: "line number must be >= 1",
            });
        }
        RefRange::SingleLine { line }
    };

    Ok(ParsedRefSpec {
        ref_key: trimmed.to_string(),
        commit_spec,
        path: path.to_string(),
        range,
    })
}

/// Validates a `CodeRefInput` (either already resolved or waiting for server fallback resolution).
pub fn validate_code_ref_input(input: &CodeRefInput) -> Result<(), ProtocolError> {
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
            if ref_key.trim().is_empty() {
                return Err(ProtocolError::InvalidCodeRef {
                    reason: "ref_key cannot be empty",
                });
            }
            if commit_sha.is_empty()
                || commit_sha.starts_with('-')
                || commit_sha
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control())
            {
                return Err(ProtocolError::InvalidCodeRef {
                    reason: "commit_sha is invalid",
                });
            }
            validate_repo_relative_path(path)?;
            validate_span(*start_line, *end_line)?;

            let line_count = content.lines().count();
            if line_count > MAX_CODE_REF_LINES {
                return Err(ProtocolError::RefTooLarge {
                    count: line_count,
                    max: MAX_CODE_REF_LINES,
                });
            }
            if let Some(h) = highlight_line
                && (*h < *start_line || *h > *end_line)
            {
                return Err(ProtocolError::InvalidCodeRef {
                    reason: "highlight_line must be within [start_line, end_line]",
                });
            }
            Ok(())
        }
        CodeRefInput::Unresolved {
            ref_key,
            commit_spec,
            path,
            range,
        } => {
            if ref_key.trim().is_empty() {
                return Err(ProtocolError::InvalidCodeRef {
                    reason: "ref_key cannot be empty",
                });
            }
            if let Some(spec) = commit_spec {
                validate_commit_ref(spec, ref_key)?;
            }
            validate_repo_relative_path(path)?;
            match *range {
                RefRange::SingleLine { line } => {
                    if line == 0 {
                        return Err(ProtocolError::InvalidCodeRef {
                            reason: "line number must be >= 1",
                        });
                    }
                }
                RefRange::Range {
                    start_line,
                    end_line,
                } => {
                    validate_span(start_line, end_line)?;
                }
            }
            Ok(())
        }
    }
}

/// Result of slicing a file's contents for an `@ref` snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlicedCodeRef {
    pub start_line: u32,
    pub end_line: u32,
    pub highlight_line: Option<u32>,
    pub content: String,
}

/// Slices a UTF-8 file's lines according to `range`, normalizing line endings to `\n`,
/// expanding single-line refs by ±3 lines clamped to file bounds, and enforcing `MAX_CODE_REF_LINES`.
///
/// Shared by both `lore-client` (local `git show`) and `lore-server` (bare-repo fallback)
/// so snapshotting behavior stays identical.
pub fn slice_code_ref_lines(
    file_text: &str,
    path: &str,
    range: RefRange,
) -> Result<SlicedCodeRef, ProtocolError> {
    let lines: Vec<&str> = file_text.lines().collect();
    if lines.is_empty() {
        return Err(ProtocolError::CodeRefOutOfRange {
            path: path.to_string(),
            detail: "file is empty".to_string(),
        });
    }

    let total = u32::try_from(lines.len()).map_err(|_| ProtocolError::CodeRefOutOfRange {
        path: path.to_string(),
        detail: "file has too many lines".to_string(),
    })?;

    let (start_line, end_line, highlight_line) = match range {
        RefRange::SingleLine { line } => {
            if line < 1 || line > total {
                return Err(ProtocolError::CodeRefOutOfRange {
                    path: path.to_string(),
                    detail: format!("line {line} is out of range (1..={total})"),
                });
            }
            let start = line.saturating_sub(3).max(1);
            let end = line.saturating_add(3).min(total);
            (start, end, Some(line))
        }
        RefRange::Range {
            start_line,
            end_line,
        } => {
            if start_line < 1 || end_line < start_line || end_line > total {
                return Err(ProtocolError::CodeRefOutOfRange {
                    path: path.to_string(),
                    detail: format!(
                        "line range {start_line}-{end_line} is out of range (1..={total})"
                    ),
                });
            }
            let count = (u64::from(end_line) - u64::from(start_line)) + 1;
            if count > MAX_CODE_REF_LINES as u64 {
                return Err(ProtocolError::RefTooLarge {
                    count: usize::try_from(count).unwrap_or(usize::MAX),
                    max: MAX_CODE_REF_LINES,
                });
            }
            (start_line, end_line, None)
        }
    };

    let content = lines[(start_line - 1) as usize..end_line as usize].join("\n");

    Ok(SlicedCodeRef {
        start_line,
        end_line,
        highlight_line,
        content,
    })
}
