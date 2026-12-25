//! Plain-text table and Markdown thread formatters for CLI output.
//!
//! # Invariant #6
//! `format_thread_markdown` renders `@ref` snippets strictly from the immutable snapshots
//! stored in `ThreadDetail` (`code_refs`) and never invokes `git`.

use std::collections::HashSet;
use std::fmt::Write as _;

use chrono::{DateTime, Utc};
use lore_protocol::{CodeRef, CommitAction, ItemKind, ItemSummary, ThreadDetail};

/// Formats an ISO-8601 UTC timestamp relative to `now`.
pub fn format_relative_time(iso_utc: &str, now: DateTime<Utc>) -> String {
    let Ok(parsed) = DateTime::parse_from_rfc3339(iso_utc) else {
        return iso_utc.to_string();
    };
    let ts = parsed.with_timezone(&Utc);
    let secs = (now - ts).num_seconds();
    if secs < 60 {
        "just now".to_string()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3600)
    } else if secs < 86_400 * 30 {
        format!("{}d ago", secs / 86_400)
    } else {
        ts.format("%Y-%m-%d").to_string()
    }
}

/// Relative creation/update labels for an item's metadata row (Preview Pane and Thread View).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemTimestampLabels {
    /// Always present, e.g. `created 2h ago`.
    pub created: String,
    /// e.g. `updated 14m ago`. `None` when the item was never updated after creation, or when
    /// the relative label would read identically to the `created` one.
    pub updated: Option<String>,
}

impl ItemTimestampLabels {
    /// Separator between the `created` and `updated` segments.
    pub const SEPARATOR: &'static str = " · ";

    /// `created 2h ago` or `created 2h ago · updated 14m ago`.
    pub fn joined(&self) -> String {
        match &self.updated {
            Some(u) => format!("{}{}{}", self.created, Self::SEPARATOR, u),
            None => self.created.clone(),
        }
    }
}

/// Builds the `created`/`updated` labels shown in the Preview Pane and Thread View metadata row.
///
/// Instants are compared (not raw strings) so equivalent RFC 3339 spellings count as equal and a
/// skewed `updated_at < created_at` counts as "not updated". If either value fails to parse, raw
/// strings are compared instead. The `updated` segment is also hidden when its relative label is
/// identical to the `created` label.
pub fn item_timestamp_labels(
    created_at: &str,
    updated_at: &str,
    now: DateTime<Utc>,
) -> ItemTimestampLabels {
    let created_rel = format_relative_time(created_at, now);
    let was_updated = match (
        DateTime::parse_from_rfc3339(created_at),
        DateTime::parse_from_rfc3339(updated_at),
    ) {
        (Ok(c), Ok(u)) => u > c,
        _ => updated_at != created_at,
    };
    let updated = was_updated
        .then(|| format_relative_time(updated_at, now))
        .filter(|u_rel| *u_rel != created_rel)
        .map(|u_rel| format!("updated {u_rel}"));
    ItemTimestampLabels {
        created: format!("created {created_rel}"),
        updated,
    }
}

fn kind_badge(kind: ItemKind) -> &'static str {
    match kind {
        ItemKind::Issue => "ISS",
        ItemKind::Discussion => "DISC",
    }
}

/// Formats a compact aligned table of items for `lore ls`.
pub fn format_items_table(items: &[ItemSummary], show_repo: bool, now: DateTime<Utc>) -> String {
    if items.is_empty() {
        return "No items found.\n".to_string();
    }

    struct Row {
        id: String,
        repo: String,
        kind: &'static str,
        status: &'static str,
        title: String,
        tags: String,
        author: String,
        replies: String,
        updated: String,
    }

    let rows: Vec<Row> = items
        .iter()
        .map(|it| {
            let pin = if it.pinned { '*' } else { ' ' };
            Row {
                id: format!("{pin}#{}", it.id),
                repo: it.repo.clone(),
                kind: kind_badge(it.kind),
                status: it.status.as_str(),
                title: it.title.clone(),
                tags: it.tags.join(","),
                author: it.author.clone(),
                replies: it.comment_count.to_string(),
                updated: format_relative_time(&it.updated_at, now),
            }
        })
        .collect();

    let id_w = rows.iter().map(|r| r.id.len()).max().unwrap_or(2).max(2);
    let repo_w = rows.iter().map(|r| r.repo.len()).max().unwrap_or(4).max(4);
    let kind_w = 4;
    let status_w = rows
        .iter()
        .map(|r| r.status.len())
        .max()
        .unwrap_or(6)
        .max(6);
    let title_w = rows.iter().map(|r| r.title.len()).max().unwrap_or(5).max(5);
    let tags_w = rows.iter().map(|r| r.tags.len()).max().unwrap_or(4).max(4);
    let author_w = rows
        .iter()
        .map(|r| r.author.len())
        .max()
        .unwrap_or(6)
        .max(6);
    let replies_w = rows
        .iter()
        .map(|r| r.replies.len())
        .max()
        .unwrap_or(1)
        .max(1);

    let mut out = String::new();
    if show_repo {
        let _ = writeln!(
            out,
            "{:<id_w$}  {:<repo_w$}  {:<kind_w$}  {:<status_w$}  {:<title_w$}  {:<tags_w$}  {:<author_w$}  {:>replies_w$}  UPDATED",
            "ID", "REPO", "KIND", "STATUS", "TITLE", "TAGS", "AUTHOR", "R",
        );
    } else {
        let _ = writeln!(
            out,
            "{:<id_w$}  {:<kind_w$}  {:<status_w$}  {:<title_w$}  {:<tags_w$}  {:<author_w$}  {:>replies_w$}  UPDATED",
            "ID", "KIND", "STATUS", "TITLE", "TAGS", "AUTHOR", "R",
        );
    }

    for r in &rows {
        if show_repo {
            let _ = writeln!(
                out,
                "{:<id_w$}  {:<repo_w$}  {:<kind_w$}  {:<status_w$}  {:<title_w$}  {:<tags_w$}  {:<author_w$}  {:>replies_w$}  {}",
                r.id, r.repo, r.kind, r.status, r.title, r.tags, r.author, r.replies, r.updated,
            );
        } else {
            let _ = writeln!(
                out,
                "{:<id_w$}  {:<kind_w$}  {:<status_w$}  {:<title_w$}  {:<tags_w$}  {:<author_w$}  {:>replies_w$}  {}",
                r.id, r.kind, r.status, r.title, r.tags, r.author, r.replies, r.updated,
            );
        }
    }

    out
}

fn lang_from_path(path: &str) -> &'static str {
    let ext = path
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "rs" => "rust",
        "py" => "python",
        "js" => "javascript",
        "ts" => "typescript",
        "tsx" => "tsx",
        "jsx" => "jsx",
        "go" => "go",
        "sh" | "bash" => "sh",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "json" => "json",
        "sql" => "sql",
        "md" => "markdown",
        "c" | "h" => "c",
        "cc" | "cpp" | "hpp" => "cpp",
        _ => "",
    }
}

fn render_code_ref_markdown(code_ref: &CodeRef) -> String {
    let short_sha = &code_ref.commit_sha[..code_ref.commit_sha.len().min(12)];
    let lang = lang_from_path(&code_ref.path);
    let num_width = code_ref.end_line.to_string().len();

    let mut out = String::new();
    let _ = writeln!(
        out,
        "> `{}:{}-{}` @ `{}`",
        code_ref.path, code_ref.start_line, code_ref.end_line, short_sha
    );
    let _ = writeln!(out, "```{lang}");
    for (idx, line) in code_ref.content.lines().enumerate() {
        let line_no = code_ref.start_line + idx as u32;
        let marker = if code_ref.highlight_line == Some(line_no) {
            '>'
        } else {
            '|'
        };
        let _ = writeln!(out, "{line_no:>num_width$} {marker} {line}");
    }
    out.push_str("```");
    out
}

fn expand_body_with_refs(body: &str, refs: &[CodeRef]) -> String {
    let mut out = Vec::new();
    let mut used = HashSet::new();

    for line in body.lines() {
        let trimmed = line.trim();
        let spec = trimmed
            .strip_prefix("@ref ")
            .or_else(|| trimmed.strip_prefix("@ref\t"))
            .map(str::trim);

        if let Some(target) = spec
            && let Some((idx, code_ref)) =
                refs.iter().enumerate().find(|(_, r)| r.ref_key == target)
        {
            used.insert(idx);
            out.push(render_code_ref_markdown(code_ref));
            continue;
        }
        out.push(line.to_string());
    }

    for (idx, code_ref) in refs.iter().enumerate() {
        if !used.contains(&idx) {
            if !out.is_empty() {
                out.push(String::new());
            }
            out.push(render_code_ref_markdown(code_ref));
        }
    }

    out.join("\n")
}

/// Renders a full thread as plain Markdown using stored immutable `@ref` snapshots.
pub fn format_thread_markdown(detail: &ThreadDetail) -> String {
    let item = &detail.item;
    let mut out = String::new();

    let _ = writeln!(out, "# #{} {}", item.id, item.title);
    out.push('\n');
    let mut meta = vec![
        format!("repo: {}", item.repo),
        format!("kind: {}", item.kind),
        format!("status: {}", item.status),
    ];
    if item.pinned {
        meta.push("pinned: yes".to_string());
    }
    meta.push(format!("author: {}", item.author));
    let _ = writeln!(out, "- {}", meta.join(" | "));

    if !detail.tags.is_empty() {
        let _ = writeln!(out, "- tags: {}", detail.tags.join(", "));
    }
    if item.branch.is_some() || item.commit_sha.is_some() {
        let mut git_parts = Vec::new();
        if let Some(branch) = &item.branch {
            git_parts.push(format!("branch: `{branch}`"));
        }
        if let Some(sha) = &item.commit_sha {
            git_parts.push(format!("commit: `{sha}`"));
        }
        let _ = writeln!(out, "- {}", git_parts.join(" | "));
    }
    let _ = writeln!(
        out,
        "- created: {} | updated: {}",
        item.created_at, item.updated_at
    );

    let expanded_body = expand_body_with_refs(&item.body, &detail.code_refs);
    if !expanded_body.trim().is_empty() {
        out.push('\n');
        out.push_str(&expanded_body);
        out.push('\n');
    }

    enum Event<'a> {
        Comment(&'a lore_protocol::CommentDetail),
        Commit(&'a lore_protocol::CommitLink),
    }

    let mut events: Vec<(&str, u8, i64, Event<'_>)> = Vec::new();
    for c in &detail.comments {
        events.push((&c.comment.created_at, 0, c.comment.id, Event::Comment(c)));
    }
    for link in &detail.commit_links {
        events.push((&link.created_at, 1, link.id, Event::Commit(link)));
    }
    events.sort_by(|a, b| a.0.cmp(b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));

    if !events.is_empty() {
        out.push_str("\n---\n");
        for (_, _, _, event) in events {
            match event {
                Event::Comment(c) => {
                    let _ = writeln!(
                        out,
                        "\n### {} ({})\n",
                        c.comment.author, c.comment.created_at
                    );
                    out.push_str(&expand_body_with_refs(&c.comment.body, &c.code_refs));
                    out.push('\n');
                }
                Event::Commit(link) => {
                    let short = &link.commit_sha[..link.commit_sha.len().min(7)];
                    let action = match link.action {
                        CommitAction::Refs => "refs",
                        CommitAction::Fixes => "fixes",
                    };
                    let _ = writeln!(
                        out,
                        "\n- commit `{short}` by {} ({action}) — {}",
                        link.author, link.summary
                    );
                }
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use lore_protocol::{Comment, CommentDetail, CommitLink, Item, ItemStatus};

    use super::*;

    #[test]
    fn relative_time_buckets() {
        let now = DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            format_relative_time("2026-12-25T11:59:30Z", now),
            "just now"
        );
        assert_eq!(format_relative_time("2026-12-25T11:45:00Z", now), "15m ago");
        assert_eq!(format_relative_time("2026-12-25T09:00:00Z", now), "3h ago");
        assert_eq!(format_relative_time("2026-12-22T12:00:00Z", now), "3d ago");
        assert_eq!(
            format_relative_time("2026-10-01T12:00:00Z", now),
            "2026-10-01"
        );
    }

    fn ts_now(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn timestamp_labels_never_updated() {
        let now = ts_now("2026-12-25T12:00:00Z");
        let l = item_timestamp_labels(
            "2026-12-25T10:00:00.000000Z",
            "2026-12-25T10:00:00.000000Z",
            now,
        );
        assert_eq!(l.created, "created 2h ago");
        assert_eq!(l.updated, None);
        assert_eq!(l.joined(), "created 2h ago");
    }

    #[test]
    fn timestamp_labels_updated_later() {
        let now = ts_now("2026-12-25T12:00:00Z");
        let l = item_timestamp_labels("2026-12-25T10:00:00Z", "2026-12-25T11:46:00Z", now);
        assert_eq!(l.joined(), "created 2h ago · updated 14m ago");
    }

    #[test]
    fn timestamp_labels_same_instant_different_format_and_skew() {
        let now = ts_now("2026-12-25T12:00:00Z");
        let same =
            item_timestamp_labels("2026-12-25T10:00:00Z", "2026-12-25T10:00:00.000000Z", now);
        assert_eq!(same.updated, None);
        let skew = item_timestamp_labels("2026-12-25T10:00:00Z", "2026-12-25T09:00:00Z", now);
        assert_eq!(skew.updated, None);
    }

    #[test]
    fn timestamp_labels_hide_identical_relative_labels() {
        let l = item_timestamp_labels(
            "2026-12-25T11:55:10Z",
            "2026-12-25T11:55:50Z",
            ts_now("2026-12-25T12:00:00Z"),
        );
        assert_eq!(l.created, "created 4m ago");
        assert_eq!(l.updated, None);

        let l = item_timestamp_labels(
            "2026-12-25T11:59:40Z",
            "2026-12-25T11:59:50Z",
            ts_now("2026-12-25T12:00:00Z"),
        );
        assert_eq!(l.created, "created just now");
        assert_eq!(l.updated, None);
    }

    #[test]
    fn timestamp_labels_older_than_thirty_days_and_unparseable() {
        let now = ts_now("2026-12-25T12:00:00Z");
        let l = item_timestamp_labels("2026-10-01T12:00:00Z", "2026-11-15T12:00:00Z", now);
        assert_eq!(l.joined(), "created 2026-10-01 · updated 2026-11-15");

        let l = item_timestamp_labels("garbage", "garbage", now);
        assert_eq!(l.created, "created garbage");
        assert_eq!(l.updated, None);
        let l = item_timestamp_labels("garbage", "other", now);
        assert_eq!(l.updated, Some("updated other".to_string()));
    }

    #[test]
    fn items_table_single_and_all_repos() {
        let now = DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(format_items_table(&[], false, now), "No items found.\n");

        let items = vec![ItemSummary {
            id: 42,
            repo: "billing".to_string(),
            kind: ItemKind::Issue,
            status: ItemStatus::Open,
            pinned: true,
            title: "Retry loop".to_string(),
            author: "alice".to_string(),
            branch: Some("main".to_string()),
            commit_sha: Some("abcdef123456".to_string()),
            tags: vec!["bug".to_string(), "ops".to_string()],
            comment_count: 3,
            created_at: "2026-12-25T10:00:00Z".to_string(),
            updated_at: "2026-12-25T11:00:00Z".to_string(),
        }];

        let single = format_items_table(&items, false, now);
        assert!(!single.contains("REPO"));
        assert!(single.contains("*#42"));
        assert!(single.contains("ISS"));
        assert!(single.contains("bug,ops"));
        assert!(single.contains("1h ago"));

        let all = format_items_table(&items, true, now);
        assert!(all.contains("REPO"));
        assert!(all.contains("billing"));
    }

    #[test]
    fn thread_markdown_expands_refs_comments_and_commits() {
        let detail = ThreadDetail {
            item: Item {
                id: 7,
                repo: "billing".to_string(),
                kind: ItemKind::Issue,
                status: ItemStatus::Open,
                pinned: true,
                title: "Backoff bug".to_string(),
                body: "See:\n@ref src/sync.rs:10".to_string(),
                author: "alice".to_string(),
                branch: Some("feat/retry".to_string()),
                commit_sha: Some("9f4a21c00000".to_string()),
                created_at: "2026-12-25T10:00:00Z".to_string(),
                updated_at: "2026-12-25T10:10:00Z".to_string(),
            },
            tags: vec!["bug".to_string()],
            code_refs: vec![CodeRef {
                id: 1,
                item_id: 7,
                comment_id: None,
                ref_key: "src/sync.rs:10".to_string(),
                commit_sha: "9f4a21c00000111122223333".to_string(),
                path: "src/sync.rs".to_string(),
                start_line: 9,
                end_line: 11,
                highlight_line: Some(10),
                content: "let a = 1;\nlet b = 2;\nlet c = 3;".to_string(),
            }],
            comments: vec![CommentDetail {
                comment: Comment {
                    id: 1,
                    item_id: 7,
                    author: "bob".to_string(),
                    body: "Confirmed.".to_string(),
                    created_at: "2026-12-25T10:05:00Z".to_string(),
                    updated_at: "2026-12-25T10:05:00Z".to_string(),
                },
                code_refs: vec![],
            }],
            commit_links: vec![CommitLink {
                id: 1,
                item_id: 7,
                repo: "billing".to_string(),
                commit_sha: "1234567890abcdef".to_string(),
                author: "carol".to_string(),
                summary: "Fixes #7".to_string(),
                action: CommitAction::Fixes,
                created_at: "2026-12-25T10:09:00Z".to_string(),
            }],
        };

        let md = format_thread_markdown(&detail);
        assert!(md.contains("# #7 Backoff bug"));
        assert!(md.contains("pinned: yes"));
        assert!(md.contains("> `src/sync.rs:9-11` @ `9f4a21c00000`"));
        assert!(md.contains("```rust"));
        assert!(md.contains("10 > let b = 2;"));
        assert!(md.contains("### bob (2026-12-25T10:05:00Z)"));
        assert!(md.contains("commit `1234567` by carol (fixes) — Fixes #7"));
    }
}
