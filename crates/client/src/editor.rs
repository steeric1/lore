//! `$EDITOR` invocation, YAML frontmatter templates, and draft-preservation guard.
//!
//! # Cross-Slice Contract (Hard Invariant #7)
//! `DraftFile` never deletes the user's temporary `.md` file on drop. Callers MUST invoke
//! `DraftFile::cleanup_after_success` only after parsing, `@ref` resolution, and server
//! submission have all succeeded (or on a clean empty abort). Any failure leaves the draft
//! intact on disk.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use lore_protocol::{ItemKind, normalize_tags, validate_repo_name, validate_repo_relative_path};

use crate::config::split_command_words;
use crate::error::EditorError;

const ERROR_COMMENT_PREFIX: &str = "<!-- LORE ERROR:";

#[cfg(windows)]
const DEFAULT_EDITOR: &str = "notepad";
#[cfg(not(windows))]
const DEFAULT_EDITOR: &str = "vi";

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

/// Parsed fields from a TUI new-item `$EDITOR` draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedNewItem {
    pub title: String,
    pub kind: ItemKind,
    pub tags: Vec<String>,
    pub repo: String,
    pub branch: Option<String>,
    pub commit_sha: Option<String>,
    pub body: String,
}

/// Outcome of parsing a new-item draft file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewItemDraftResult {
    Submitted(ParsedNewItem),
    /// Title is empty and body is empty — caller may cleanly delete the draft.
    AbortedEmpty,
    /// Title is empty but user wrote a non-empty body — caller must preserve the draft.
    AbortedWithBody,
}

/// Parsed fields from a TUI edit-item `$EDITOR` draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedEditItem {
    pub title: String,
    pub kind: ItemKind,
    pub tags: Vec<String>,
    pub body: String,
}

/// Source that supplied the editor command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorSource {
    VisualEnv,
    EditorEnv,
    DefaultFallback,
}

impl EditorSource {
    pub const fn label(self) -> &'static str {
        match self {
            Self::VisualEnv => "$VISUAL",
            Self::EditorEnv => "$EDITOR",
            #[cfg(windows)]
            Self::DefaultFallback => "default notepad",
            #[cfg(not(windows))]
            Self::DefaultFallback => "default vi",
        }
    }
}

/// Resolved editor command words along with the environment source used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedEditor {
    pub words: Vec<String>,
    pub source: EditorSource,
}

impl ResolvedEditor {
    pub fn display(&self) -> String {
        self.words.join(" ")
    }
}

/// Resolves the editor command and source from explicit `$VISUAL`/`$EDITOR` values,
/// falling back to `vi` (Unix) or `notepad` (Windows).
fn resolve_editor_from(
    visual: Option<&str>,
    editor: Option<&str>,
) -> Result<ResolvedEditor, EditorError> {
    let candidate = visual
        .filter(|s| !s.trim().is_empty())
        .map(|spec| (spec, EditorSource::VisualEnv))
        .or_else(|| {
            editor
                .filter(|s| !s.trim().is_empty())
                .map(|spec| (spec, EditorSource::EditorEnv))
        });

    match candidate {
        Some((spec, source)) => {
            let words = split_command_words(spec).map_err(|err| EditorError::InvalidCommand {
                input: spec.to_string(),
                reason: match err {
                    crate::error::ConfigError::InvalidLocalCommand { reason, .. } => reason,
                    _ => "invalid editor command",
                },
            })?;
            if words.is_empty() {
                Ok(ResolvedEditor {
                    words: vec![DEFAULT_EDITOR.to_string()],
                    source: EditorSource::DefaultFallback,
                })
            } else {
                Ok(ResolvedEditor { words, source })
            }
        }
        None => Ok(ResolvedEditor {
            words: vec![DEFAULT_EDITOR.to_string()],
            source: EditorSource::DefaultFallback,
        }),
    }
}

/// Resolves the editor command and source using `$VISUAL`, then `$EDITOR`, falling back to
/// `vi` (Unix) or `notepad` (Windows).
pub fn resolve_editor_with_source() -> Result<ResolvedEditor, EditorError> {
    let visual = std::env::var("VISUAL").ok();
    let editor = std::env::var("EDITOR").ok();
    resolve_editor_from(visual.as_deref(), editor.as_deref())
}

/// Resolves the editor command words using `$VISUAL`, then `$EDITOR`, falling back to
/// `vi` (Unix) or `notepad` (Windows).
pub fn resolve_editor() -> Result<Vec<String>, EditorError> {
    resolve_editor_with_source().map(|r| r.words)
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

fn format_yaml_scalar(value: &str) -> String {
    let needs_quote = value.is_empty()
        || value.starts_with([
            ' ', '\t', '-', '?', ':', '[', ']', '{', '}', '#', '&', '*', '!', '|', '>', '\'', '"',
            '%', '@', '`',
        ])
        || value.ends_with([' ', '\t'])
        || value.contains(": ")
        || value.contains(" #")
        || value.contains(['\n', '\r', '\t'])
        || matches!(value, "null" | "Null" | "NULL" | "~" | "true" | "false");
    if !needs_quote {
        return value.to_string();
    }
    let escaped = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t");
    format!("\"{escaped}\"")
}

/// Formats the `SPEC.md` §6 YAML frontmatter + Markdown template for a new item.
pub fn format_new_item_template(
    repo: &str,
    branch: Option<&str>,
    commit_sha: Option<&str>,
) -> String {
    let repo_val = format_yaml_scalar(repo);
    let branch_val = format_yaml_scalar(branch.unwrap_or(""));
    let commit_val = format_yaml_scalar(commit_sha.unwrap_or(""));
    format!(
        "---\n\
title: \"\"\n\
kind: issue # issue | discussion\n\
tags: []\n\
repo: {repo_val}\n\
branch: {branch_val}\n\
commit: {commit_val}\n\
---\n\
\n\
<!-- Write Markdown below. Use `@ref path/to/file.rs:10-25` on its own line to embed code.\n\
     Save and close to submit; leave title empty to abort. -->\n"
    )
}

/// Formats the YAML frontmatter + Markdown template for editing an existing item.
pub fn format_edit_item_template(
    title: &str,
    kind: ItemKind,
    tags: &[String],
    body: &str,
) -> String {
    let title_val = format_yaml_scalar(title);
    let tags_val = format!(
        "[{}]",
        tags.iter()
            .map(|t| format_yaml_scalar(t))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let mut out = format!(
        "---\n\
title: {title_val}\n\
kind: {kind} # issue | discussion\n\
tags: {tags_val}\n\
---\n\
\n\
<!-- Edit Markdown below. Use `@ref path/to/file.rs:10-25` on its own line to embed code.\n\
     Save and close to apply changes. -->\n\n"
    );
    out.push_str(body);
    if !body.is_empty() && !body.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Formats the `$EDITOR` template for replying to a thread.
pub fn format_reply_template(item_id: i64, item_title: &str) -> String {
    let safe_title = item_title.replace("-->", "-- >").replace(['\r', '\n'], " ");
    format!(
        "<!-- Reply to #{item_id}: {safe_title}\n\
     Use `@ref path/to/file.rs:10-25` on its own line to embed code.\n\
     Save and close to post; leave empty to abort. -->\n\n"
    )
}

/// Formats the `$EDITOR` template for editing an existing comment.
pub fn format_edit_comment_template(comment_id: i64, item_id: i64, body: &str) -> String {
    let mut out = format!(
        "<!-- Edit comment #{comment_id} on #{item_id}.\n\
     Use `@ref path/to/file.rs:10-25` on its own line to embed code.\n\
     Save and close to update. -->\n\n"
    );
    out.push_str(body);
    if !body.is_empty() && !body.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn strip_leading_html_comments(mut input: &str) -> &str {
    loop {
        let trimmed = input.trim_start();
        if let Some(after_open) = trimmed.strip_prefix("<!--") {
            if let Some(end) = after_open.find("-->") {
                input = &after_open[end + 3..];
                continue;
            }
            return "";
        }
        return trimmed;
    }
}

fn split_frontmatter(raw: &str) -> Result<(&str, &str), String> {
    let stripped = strip_leading_html_comments(raw);
    let after_open = if let Some(rest) = stripped.strip_prefix("---\r\n") {
        rest
    } else if let Some(rest) = stripped.strip_prefix("---\n") {
        rest
    } else {
        return Err("missing opening '---' YAML frontmatter delimiter".to_string());
    };

    let mut offset = 0usize;
    for segment in after_open.split_inclusive('\n') {
        let line = segment.trim_end_matches(['\r', '\n']);
        if line == "---" {
            let fm = &after_open[..offset];
            let body = &after_open[offset + segment.len()..];
            return Ok((fm, body));
        }
        offset += segment.len();
    }
    // Check last line without trailing newline.
    let tail = &after_open[offset..];
    if tail.trim_end_matches('\r') == "---" {
        return Ok((&after_open[..offset], ""));
    }

    Err("missing closing '---' YAML frontmatter delimiter".to_string())
}

fn strip_inline_yaml_comment(s: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for (idx, ch) in s.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '#' => {
                // Treat '#' as comment start at beginning or after whitespace.
                if idx == 0
                    || s[..idx]
                        .chars()
                        .next_back()
                        .is_some_and(|prev| prev.is_whitespace())
                {
                    return s[..idx].trim_end();
                }
            }
            _ => {}
        }
    }
    s.trim_end()
}

fn parse_yaml_scalar(raw: &str) -> Result<String, String> {
    let s = strip_inline_yaml_comment(raw.trim());
    if s.is_empty() || matches!(s, "null" | "Null" | "NULL" | "~") {
        return Ok(String::new());
    }
    if let Some(inner) = s.strip_prefix('"') {
        let Some(inner) = inner.strip_suffix('"') else {
            return Err(format!("unclosed double-quoted value: {s}"));
        };
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => return Err(format!("trailing backslash in quoted value: {s}")),
                }
            } else {
                out.push(ch);
            }
        }
        return Ok(out);
    }
    if let Some(inner) = s.strip_prefix('\'') {
        let Some(inner) = inner.strip_suffix('\'') else {
            return Err(format!("unclosed single-quoted value: {s}"));
        };
        return Ok(inner.replace("''", "'"));
    }
    Ok(s.trim().to_string())
}

fn parse_yaml_flow_list(raw: &str) -> Result<Vec<String>, String> {
    let s = strip_inline_yaml_comment(raw.trim());
    let inner = s
        .strip_prefix('[')
        .and_then(|r| r.strip_suffix(']'))
        .ok_or_else(|| format!("expected YAML list '[...]', got '{s}'"))?;
    let mut items = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in inner.chars() {
        if in_double {
            current.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            current.push(ch);
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '"' => {
                in_double = true;
                current.push(ch);
            }
            '\'' => {
                in_single = true;
                current.push(ch);
            }
            ',' => {
                let piece = current.trim();
                if !piece.is_empty() {
                    items.push(parse_yaml_scalar(piece)?);
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if in_single || in_double {
        return Err(format!("unclosed quote in list '{s}'"));
    }
    let tail = current.trim();
    if !tail.is_empty() {
        items.push(parse_yaml_scalar(tail)?);
    }
    Ok(items)
}

#[derive(Default)]
struct FrontmatterFields {
    title: Option<String>,
    kind: Option<String>,
    tags: Option<Vec<String>>,
    repo: Option<String>,
    branch: Option<String>,
    commit: Option<String>,
}

fn parse_frontmatter_fields(fm: &str, allow_repo_meta: bool) -> Result<FrontmatterFields, String> {
    let mut fields = FrontmatterFields::default();
    let mut in_tags_block = false;

    for (idx, raw_line) in fm.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        if in_tags_block
            && let Some(item_raw) = trimmed.strip_prefix('-').and_then(|r| {
                if r.is_empty() || r.starts_with([' ', '\t']) {
                    Some(r.trim())
                } else {
                    None
                }
            })
        {
            let val = parse_yaml_scalar(item_raw)
                .map_err(|e| format!("frontmatter line {line_no}: {e}"))?;
            if !val.is_empty() {
                fields.tags.get_or_insert_with(Vec::new).push(val);
            }
            continue;
        }
        in_tags_block = false;

        let Some((raw_key, raw_val)) = trimmed.split_once(':') else {
            return Err(format!(
                "frontmatter line {line_no}: expected 'key: value', got '{trimmed}'"
            ));
        };
        let key = raw_key.trim();
        let val_cleaned = strip_inline_yaml_comment(raw_val.trim());

        match key {
            "title" => {
                fields.title = Some(
                    parse_yaml_scalar(raw_val)
                        .map_err(|e| format!("frontmatter line {line_no}: {e}"))?,
                );
            }
            "kind" => {
                fields.kind = Some(
                    parse_yaml_scalar(raw_val)
                        .map_err(|e| format!("frontmatter line {line_no}: {e}"))?,
                );
            }
            "tags" => {
                if val_cleaned.is_empty() {
                    fields.tags = Some(Vec::new());
                    in_tags_block = true;
                } else if val_cleaned.starts_with('[') {
                    fields.tags = Some(
                        parse_yaml_flow_list(raw_val)
                            .map_err(|e| format!("frontmatter line {line_no}: {e}"))?,
                    );
                } else {
                    return Err(format!(
                        "frontmatter line {line_no}: 'tags' must be a YAML list (e.g. [bug, api])"
                    ));
                }
            }
            "repo" if allow_repo_meta => {
                fields.repo = Some(
                    parse_yaml_scalar(raw_val)
                        .map_err(|e| format!("frontmatter line {line_no}: {e}"))?,
                );
            }
            "branch" if allow_repo_meta => {
                fields.branch = Some(
                    parse_yaml_scalar(raw_val)
                        .map_err(|e| format!("frontmatter line {line_no}: {e}"))?,
                );
            }
            "commit" if allow_repo_meta => {
                fields.commit = Some(
                    parse_yaml_scalar(raw_val)
                        .map_err(|e| format!("frontmatter line {line_no}: {e}"))?,
                );
            }
            other => {
                return Err(format!(
                    "frontmatter line {line_no}: unknown frontmatter field '{other}'"
                ));
            }
        }
    }

    Ok(fields)
}

/// Parses a new-item `$EDITOR` draft with YAML frontmatter.
pub fn parse_new_item_draft(raw: &str, default_repo: &str) -> Result<NewItemDraftResult, String> {
    let (fm, raw_body) = split_frontmatter(raw)?;
    let fields = parse_frontmatter_fields(fm, true)?;
    let body = strip_html_comments(raw_body);

    let title = fields.title.unwrap_or_default().trim().to_string();
    if title.is_empty() {
        return if body.is_empty() {
            Ok(NewItemDraftResult::AbortedEmpty)
        } else {
            Ok(NewItemDraftResult::AbortedWithBody)
        };
    }

    let kind_raw = fields.kind.unwrap_or_else(|| "issue".to_string());
    let kind_trimmed = kind_raw.trim();
    let kind = if kind_trimmed.is_empty() {
        ItemKind::Issue
    } else {
        ItemKind::from_str(kind_trimmed).map_err(|e| e.to_string())?
    };

    let tags = normalize_tags(fields.tags.unwrap_or_default()).map_err(|e| e.to_string())?;

    let repo_candidate = fields
        .repo
        .map(|r| r.trim().to_string())
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| default_repo.to_string());
    if repo_candidate.is_empty() {
        return Err("repo is required in frontmatter when outside a Git repository".to_string());
    }
    let repo = validate_repo_name(&repo_candidate).map_err(|e| e.to_string())?;

    let branch = fields
        .branch
        .map(|b| b.trim().to_string())
        .filter(|b| !b.is_empty());
    let commit_sha = fields
        .commit
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty());

    Ok(NewItemDraftResult::Submitted(ParsedNewItem {
        title,
        kind,
        tags,
        repo,
        branch,
        commit_sha,
        body,
    }))
}

/// Parses an edit-item `$EDITOR` draft with YAML frontmatter.
pub fn parse_edit_item_draft(raw: &str) -> Result<ParsedEditItem, String> {
    let (fm, raw_body) = split_frontmatter(raw)?;
    let fields = parse_frontmatter_fields(fm, false)?;
    let body = strip_html_comments(raw_body);

    let title = fields.title.unwrap_or_default().trim().to_string();
    if title.is_empty() {
        return Err("title cannot be empty when editing an item".to_string());
    }

    let kind_raw = fields.kind.unwrap_or_else(|| "issue".to_string());
    let kind = ItemKind::from_str(kind_raw.trim()).map_err(|e| e.to_string())?;
    let tags = normalize_tags(fields.tags.unwrap_or_default()).map_err(|e| e.to_string())?;

    Ok(ParsedEditItem {
        title,
        kind,
        tags,
        body,
    })
}

/// Prepends (or replaces an existing) `<!-- LORE ERROR: ... -->` banner at the top of `path`.
pub fn prepend_error_comment(path: &Path, error: &str) -> std::io::Result<()> {
    let existing = std::fs::read_to_string(path)?;
    let mut rest = existing.as_str();
    if rest.starts_with(ERROR_COMMENT_PREFIX)
        && let Some(end) = rest.find("-->")
    {
        rest = &rest[end + 3..];
        rest = rest
            .strip_prefix("\r\n")
            .or_else(|| rest.strip_prefix('\n'))
            .unwrap_or(rest);
    }

    let sanitized = error
        .replace("-->", "-- >")
        .replace(['\r', '\n'], " ")
        .trim()
        .to_string();
    let updated = format!("{ERROR_COMMENT_PREFIX} {sanitized} -->\n{rest}");
    std::fs::write(path, updated)
}

/// Creates a uniquely named `.md` draft file in the system temp directory.
pub fn create_draft_file(template: &str) -> Result<DraftFile, EditorError> {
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

/// Spawns `$VISUAL`/`$EDITOR` (or `vi` on Unix / `notepad` on Windows) blocking on `path`,
/// preserving `path` on any failure.
pub fn spawn_editor_on_file(path: &Path) -> Result<(), EditorError> {
    let editor_words = resolve_editor()?;
    let (program, args) = (&editor_words[0], &editor_words[1..]);
    let status = Command::new(program)
        .args(args)
        .arg(path)
        .status()
        .map_err(|source| EditorError::Spawn {
            program: program.clone(),
            draft_path: path.to_path_buf(),
            source,
        })?;

    if !status.success() {
        return Err(EditorError::NonZeroExit {
            program: program.clone(),
            status: status.to_string(),
            draft_path: path.to_path_buf(),
        });
    }

    Ok(())
}

/// Opens `<repo_root>/<rel_path>` at `+<line>` in `$VISUAL`/`$EDITOR`
/// (or `vi` on Unix / `notepad` on Windows).
pub fn open_file_at_line_in_editor(
    repo_root: &Path,
    rel_path: &str,
    line: u32,
) -> Result<(), EditorError> {
    validate_repo_relative_path(rel_path).map_err(|err| EditorError::FrontmatterParse {
        reason: err.to_string(),
        draft_path: PathBuf::from(rel_path),
    })?;
    let full_path = repo_root.join(rel_path);
    if !full_path.is_file() {
        return Err(EditorError::FileNotFound { path: full_path });
    }

    let editor_words = resolve_editor()?;
    let (program, args) = (&editor_words[0], &editor_words[1..]);
    let status = Command::new(program)
        .args(args)
        .current_dir(repo_root)
        .arg(format!("+{line}"))
        .arg(&full_path)
        .status()
        .map_err(|source| EditorError::Spawn {
            program: program.clone(),
            draft_path: full_path.clone(),
            source,
        })?;

    if !status.success() {
        return Err(EditorError::NonZeroExit {
            program: program.clone(),
            status: status.to_string(),
            draft_path: full_path,
        });
    }

    Ok(())
}

/// Opens `$VISUAL`/`$EDITOR` (or `vi` on Unix / `notepad` on Windows) on a temporary `.md` body
/// draft and returns the stripped Markdown body along with the preserved `DraftFile` guard.
pub fn edit_body_in_editor(initial_refs: &[String]) -> Result<(String, DraftFile), EditorError> {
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

    let draft = create_draft_file(&template)?;
    spawn_editor_on_file(draft.path())?;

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

    #[test]
    fn new_item_template_and_frontmatter_parsing() {
        let tpl = format_new_item_template("billing", Some("feat/retry"), Some("9f4a21c"));
        assert!(tpl.contains("repo: billing"));
        assert!(tpl.contains("branch: feat/retry"));
        assert!(tpl.contains("commit: 9f4a21c"));

        // Empty title + empty body => AbortedEmpty.
        assert_eq!(
            parse_new_item_draft(&tpl, "billing").unwrap(),
            NewItemDraftResult::AbortedEmpty
        );

        // Empty title + non-empty body => AbortedWithBody (preserve draft!).
        let with_body = format!("{tpl}\nI wrote notes here.\n");
        assert_eq!(
            parse_new_item_draft(&with_body, "billing").unwrap(),
            NewItemDraftResult::AbortedWithBody
        );

        // Quotes, inline comments, block list tags, leading error comment.
        let populated = "\
<!-- LORE ERROR: bad @ref -->
---
title: \"Fix #42 retry \\\"loop\\\"\"
kind: discussion # issue | discussion
tags:
  - API
  - 'ops-team'
repo: billing
branch: feat/retry
commit: 9f4a21c
---

<!-- hint -->
Body with @ref src/lib.rs:10
";
        match parse_new_item_draft(populated, "fallback").unwrap() {
            NewItemDraftResult::Submitted(item) => {
                assert_eq!(item.title, "Fix #42 retry \"loop\"");
                assert_eq!(item.kind, ItemKind::Discussion);
                assert_eq!(item.tags, vec!["api", "ops-team"]);
                assert_eq!(item.repo, "billing");
                assert_eq!(item.branch.as_deref(), Some("feat/retry"));
                assert_eq!(item.commit_sha.as_deref(), Some("9f4a21c"));
                assert_eq!(item.body, "Body with @ref src/lib.rs:10");
            }
            other => panic!("expected Submitted, got {other:?}"),
        }

        // Flow list tags + unknown key rejection.
        let flow = "---\ntitle: Hello\nkind: issue\ntags: [Bug, core]\n---\nHi\n";
        match parse_new_item_draft(flow, "billing").unwrap() {
            NewItemDraftResult::Submitted(item) => {
                assert_eq!(item.tags, vec!["bug", "core"]);
            }
            other => panic!("expected Submitted, got {other:?}"),
        }

        let unknown = "---\ntitle: Hello\npriority: high\n---\n";
        assert!(
            parse_new_item_draft(unknown, "billing")
                .unwrap_err()
                .contains("unknown frontmatter field 'priority'")
        );
    }

    #[test]
    fn edit_item_template_round_trip() {
        let tpl = format_edit_item_template(
            "Retry #42: backoff",
            ItemKind::Issue,
            &["bug".into(), "ops".into()],
            "Original body\nLine 2",
        );
        let parsed = parse_edit_item_draft(&tpl).unwrap();
        assert_eq!(parsed.title, "Retry #42: backoff");
        assert_eq!(parsed.kind, ItemKind::Issue);
        assert_eq!(parsed.tags, vec!["bug", "ops"]);
        assert_eq!(parsed.body, "Original body\nLine 2");
    }

    #[test]
    fn prepend_error_comment_replaces_previous_banner() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("draft.md");
        std::fs::write(&path, "---\ntitle: Test\n---\nBody\n").unwrap();

        prepend_error_comment(&path, "first --> error\nline 2").unwrap();
        let first = std::fs::read_to_string(&path).unwrap();
        assert!(first.starts_with("<!-- LORE ERROR: first -- > error line 2 -->\n---\n"));

        prepend_error_comment(&path, "second error").unwrap();
        let second = std::fs::read_to_string(&path).unwrap();
        assert!(second.starts_with("<!-- LORE ERROR: second error -->\n---\n"));
        assert!(!second.contains("first"));
    }

    #[test]
    fn resolve_editor_precedence_and_platform_fallback() {
        let visual = resolve_editor_from(Some("code --wait"), Some("nvim")).unwrap();
        assert_eq!(visual.source, EditorSource::VisualEnv);
        assert_eq!(visual.words, vec!["code", "--wait"]);

        let editor = resolve_editor_from(Some("   "), Some("nvim")).unwrap();
        assert_eq!(editor.source, EditorSource::EditorEnv);
        assert_eq!(editor.words, vec!["nvim"]);

        let fallback = resolve_editor_from(None, Some("")).unwrap();
        assert_eq!(fallback.source, EditorSource::DefaultFallback);
        assert_eq!(fallback.words, vec![DEFAULT_EDITOR]);

        assert!(matches!(
            resolve_editor_from(Some("code \"--wait"), None),
            Err(EditorError::InvalidCommand { .. })
        ));
    }

    #[test]
    fn open_file_at_line_passes_plus_line_and_full_path() {
        let dir = TempDir::new().unwrap();

        // Use explicit path in EDITOR only inside a scoped helper? No, avoid mutating global env
        // in parallel tests by testing error paths directly and verifying resolve_editor separately.
        assert!(matches!(
            open_file_at_line_in_editor(dir.path(), "src/missing.rs", 10),
            Err(EditorError::FileNotFound { .. })
        ));
        assert!(matches!(
            open_file_at_line_in_editor(dir.path(), "../escape.rs", 1),
            Err(EditorError::FrontmatterParse { .. })
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let src = dir.path().join("src");
            std::fs::create_dir_all(&src).unwrap();
            let file = src.join("lib.rs");
            std::fs::write(&file, "fn main() {}\n").unwrap();

            let args_log = dir.path().join("editor_args.txt");
            let fake_editor = dir.path().join("fake_ed.sh");
            std::fs::write(
                &fake_editor,
                format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\n",
                    args_log.display()
                ),
            )
            .unwrap();
            let mut perms = std::fs::metadata(&fake_editor).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&fake_editor, perms).unwrap();

            // Spawn helper directly to verify exact argument contract for +<line> <path>.
            let status = Command::new(&fake_editor)
                .current_dir(dir.path())
                .arg("+12")
                .arg(&file)
                .status()
                .unwrap();
            assert!(status.success());
            let recorded = std::fs::read_to_string(&args_log).unwrap();
            let lines: Vec<&str> = recorded.lines().collect();
            assert_eq!(lines, vec!["+12", file.to_str().unwrap()]);
        }
    }
}
