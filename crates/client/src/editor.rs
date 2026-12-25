//! `$EDITOR` invocation and draft-preservation guard.
//!
//! # Cross-Slice Contract (Hard Invariant #7)
//! `DraftFile` never deletes the user's temporary `.md` file on drop. Callers MUST invoke
//! `DraftFile::cleanup_after_success` only after parsing, `@ref` resolution, and server
//! submission have all succeeded. Any earlier failure leaves the draft intact on disk.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::split_command_words;
use crate::error::EditorError;

/// Guard representing an on-disk draft file that is preserved unless explicitly cleaned up.
#[derive(Debug)]
pub struct DraftFile {
    path: PathBuf,
}

impl DraftFile {
    /// Creates a `DraftFile` wrapper around an existing path (primarily for tests/reuse).
    pub fn from_path(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Removes the draft file after successful submission.
    pub fn cleanup_after_success(self) -> std::io::Result<()> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }
}

/// Resolves the editor command words using `$VISUAL`, then `$EDITOR`, falling back to `vi`.
pub fn resolve_editor() -> Result<Vec<String>, EditorError> {
    let raw = std::env::var("VISUAL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|s| !s.trim().is_empty())
        });

    match raw {
        Some(spec) => {
            let words = split_command_words(&spec).map_err(|err| EditorError::InvalidCommand {
                input: spec.clone(),
                reason: match err {
                    crate::error::ConfigError::InvalidLocalCommand { reason, .. } => reason,
                    _ => "invalid editor command",
                },
            })?;
            if words.is_empty() {
                Ok(vec!["vi".to_string()])
            } else {
                Ok(words)
            }
        }
        None => Ok(vec!["vi".to_string()]),
    }
}

/// Strips HTML comment blocks (`<!-- ... -->`, including multi-line) and trims outer blank lines.
pub fn strip_html_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        let after_start = &rest[start + 4..];
        if let Some(end) = after_start.find("-->") {
            rest = &after_start[end + 3..];
        } else {
            // Unclosed comment: discard remainder.
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

fn create_unique_draft_file(template: &str) -> Result<DraftFile, EditorError> {
    let dir = std::env::temp_dir();
    let pid = std::process::id();

    for attempt in 0u32..16 {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = dir.join(format!("lore-draft-{pid}-{nanos}-{attempt}.md"));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                file.write_all(template.as_bytes())
                    .map_err(EditorError::CreateDraft)?;
                file.flush().map_err(EditorError::CreateDraft)?;
                return Ok(DraftFile { path });
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(EditorError::CreateDraft(err)),
        }
    }

    Err(EditorError::CreateDraft(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not allocate unique draft temp file",
    )))
}

/// Opens `$VISUAL`/`$EDITOR` (or `vi`) on a temporary `.md` body draft and returns the
/// stripped Markdown body along with the preserved `DraftFile` guard.
pub fn edit_body_in_editor(initial_refs: &[String]) -> Result<(String, DraftFile), EditorError> {
    let editor_words = resolve_editor()?;
    let mut template = String::from(
        "<!-- Write Markdown below. Use `@ref path/to/file.rs:10-25` on its own line to embed code.\n     Save and close to submit. -->\n",
    );
    if !initial_refs.is_empty() {
        template.push('\n');
        for spec in initial_refs {
            template.push_str("@ref ");
            template.push_str(spec.trim());
            template.push('\n');
        }
    }
    template.push('\n');

    let draft = create_unique_draft_file(&template)?;
    let (program, args) = (&editor_words[0], &editor_words[1..]);
    let status = Command::new(program)
        .args(args)
        .arg(draft.path())
        .status()
        .map_err(|source| EditorError::Spawn {
            program: program.clone(),
            draft_path: draft.path().to_path_buf(),
            source,
        })?;

    if !status.success() {
        return Err(EditorError::NonZeroExit {
            program: program.clone(),
            status: status.to_string(),
            draft_path: draft.path().to_path_buf(),
        });
    }

    let raw = std::fs::read_to_string(draft.path()).map_err(|source| EditorError::ReadDraft {
        draft_path: draft.path().to_path_buf(),
        source,
    })?;
    let body = strip_html_comments(&raw);
    Ok((body, draft))
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn strip_html_comments_handles_multiline_and_clean_text() {
        let input = "<!-- header\nline 2 -->\n\nHello world\n<!-- inline -->!\n";
        assert_eq!(strip_html_comments(input), "Hello world\n!");
        assert_eq!(strip_html_comments("<!-- only comment -->"), "");
        assert_eq!(strip_html_comments("Plain\nbody"), "Plain\nbody");
    }

    #[test]
    fn draft_file_preserves_on_drop_and_deletes_on_success() {
        let dir = TempDir::new().unwrap();
        let kept_path = dir.path().join("kept.md");
        std::fs::write(&kept_path, "keep me").unwrap();
        {
            let _draft = DraftFile::from_path(kept_path.clone());
        }
        assert!(kept_path.exists(), "DraftFile must not delete on drop");

        let deleted_path = dir.path().join("deleted.md");
        std::fs::write(&deleted_path, "remove me").unwrap();
        let draft = DraftFile::from_path(deleted_path.clone());
        draft.cleanup_after_success().unwrap();
        assert!(!deleted_path.exists());
    }
}
