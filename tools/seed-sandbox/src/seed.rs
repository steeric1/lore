//! Sandbox fixture seeding, `ingest-hook` execution, verification, and cheat sheet printing.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use lore_protocol::{CodeRefInput, CommitAction, ItemKind, ItemStatus, ListItemsFilter, RefRange};

use crate::cmd::{CmdOptions, git_commit, git_lines, git_text, run_cmd};
use crate::git_fixtures::{
    PrimaryRepoInspection, commit_sha_of, ref_key_of, resolve_code_ref, short_prefix,
};
use crate::github::{fetch_github_issues, sanitize_tags};
use crate::lored_client::{CreateItemArgs, LoredClient};
use crate::paths::{SandboxPaths, shell_single_quote};

const PERSONAS: [&str; 4] = ["alice", "bob", "matti", "sara"];
pub const DEEP_COMMENT_NEEDLE: &str = "KINETIC_WAL_SENTINEL_742";

#[derive(Debug, Clone)]
pub struct NotableIds {
    pub deep_id: i64,
    pub refs_id: i64,
    pub unicode_id: i64,
    pub hook_closed_id: i64,
    pub empty_body_id: i64,
    pub backlog_count: usize,
    pub secondary_count: usize,
    pub total_count: usize,
}

struct SyntheticItem {
    kind: ItemKind,
    status: ItemStatus,
    title: &'static str,
    body: &'static str,
    tags: &'static [&'static str],
    comments: &'static [&'static str],
}

fn synthetic_primary_backlog() -> Vec<SyntheticItem> {
    vec![
        SyntheticItem {
            kind: ItemKind::Issue,
            status: ItemStatus::Open,
            title: "Intermittent SQLITE_BUSY under parallel ingest-hook invocations",
            body: "Observed when two branches push simultaneously:\n\n```text\nlored ingest-hook: warning: database is locked\n```\n\n- [x] Confirm `WAL` mode is enabled\n- [ ] Verify `busy_timeout = 5000` handles 8 concurrent writers\n- [ ] Add regression stress test",
            tags: &["sqlite", "concurrency", "hook"],
            comments: &[
                "Reproduced on tmpfs with 4 parallel `git push` loops.",
                "Retry backoff with jitter dropped failure rate from 12% to 0%.",
            ],
        },
        SyntheticItem {
            kind: ItemKind::Discussion,
            status: ItemStatus::Open,
            title: "Should digest --format slack-mrkdwn group closed items separately?",
            body: "Right now everything is grouped by repo. On busy weeks, closed chores bury open discussions.\n\n> Proposal: keep repo groups, put open threads first and closed threads under a subtle divider.",
            tags: &["digest", "ux", "slack"],
            comments: &[
                "Prefer sorting open first inside each repo group rather than adding extra nesting.",
                "+1, keeps Slack messages compact.",
                "Let's also omit empty repos cleanly.",
            ],
        },
        SyntheticItem {
            kind: ItemKind::Issue,
            status: ItemStatus::Closed,
            title: "Header status pill clips on 60-column tmux splits",
            body: "When the terminal width drops below 64 cols, `● alice` collides with the filter badges.\n\nSteps to reproduce:\n1. Open `lore` in a narrow pane\n2. Enable both `tag:` and `/search` filters",
            tags: &["tui", "layout", "narrow"],
            comments: &["Fixed by reserving right-side width before padding left spans."],
        },
        SyntheticItem {
            kind: ItemKind::Issue,
            status: ItemStatus::Open,
            title: "OSC 52 clipboard copy fails silently inside nested screen sessions",
            body: "Using `y` inside GNU `screen` inside `tmux` doesn't update the host clipboard.\n\nEnvironment:\n- `TERM=screen-256color`\n- `wl-copy` not present on headless SSH jump host",
            tags: &["clipboard", "osc52", "ssh"],
            comments: &[
                "We could detect `TERM=screen*` and wrap the sequence with DCS passthrough.",
            ],
        },
        SyntheticItem {
            kind: ItemKind::Discussion,
            status: ItemStatus::Open,
            title: "Conventions for tagging architectural decisions vs bug reports",
            body: "Currently people mix `adr`, `architecture`, and `decision`.\n\n| Tag | Suggested Use |\n| :--- | :--- |\n| `adr` | Long-lived design choice |\n| `perf` | Latency / throughput investigations |\n| `bug` | Confirmed defect |",
            tags: &["process", "tags"],
            comments: &["Keep it minimal—three core tags are plenty.", "Agreed."],
        },
        SyntheticItem {
            kind: ItemKind::Issue,
            status: ItemStatus::Open,
            title: "Draft recovery modal should show line number when YAML frontmatter fails",
            body: "Leaving a stray colon inside `title:` produces a generic parse error.\n\n```yaml\n---\ntitle: fix: broken quote\nkind: issue\n---\n```",
            tags: &["editor", "frontmatter", "dx"],
            comments: &[
                "Also make sure we never delete the temp `.md` file on parse failure.",
                "Confirmed draft preservation works; just need a clearer hint.",
            ],
        },
        SyntheticItem {
            kind: ItemKind::Issue,
            status: ItemStatus::Closed,
            title: "FTS5 search crashes on unbalanced double quote queries",
            body: "Typing `/\"unclosed` returned an `internal_error` from SQLite FTS5.",
            tags: &["fts5", "search", "bug"],
            comments: &[
                "Added tokenizer sanitization to ignore unbalanced quotes.",
                "Verified against punctuation-only queries too (`!!!`, `---`).",
            ],
        },
        SyntheticItem {
            kind: ItemKind::Discussion,
            status: ItemStatus::Open,
            title: "Idea: lightweight keyboard jump to first/last item in List View (g / G)",
            body: "After seeding 50+ items, holding `j` takes a moment. `gg` / `G` or `Home` / `End` would feel natural.",
            tags: &["keybindings", "tui"],
            comments: &["`Home`/`End` is easy without introducing multi-key chord state."],
        },
        SyntheticItem {
            kind: ItemKind::Issue,
            status: ItemStatus::Open,
            title: "Backtick-wrapped @ref inside Markdown fence should stay literal text",
            body: "Make sure documentation snippets showing how to write `@ref` do not trigger resolution errors:\n\n```markdown\n@ref src/does_not_exist.rs:10-20\n```",
            tags: &["code-refs", "markdown"],
            comments: &["Fence tracker handles both triple-backtick and triple-tilde blocks."],
        },
        SyntheticItem {
            kind: ItemKind::Issue,
            status: ItemStatus::Open,
            title: "Relative timestamp wraps awkwardly when reply count hits 3 digits",
            body: "Threads with `120r` shift the title column by one character compared to `9r`.",
            tags: &["ui-layout", "polish"],
            comments: &[],
        },
        SyntheticItem {
            kind: ItemKind::Discussion,
            status: ItemStatus::Closed,
            title: "Do we need per-repo color coding in ALL REPOS mode?",
            body: "When pressing `a` to view all repos together, distinguishing `sandbox-core` from `sandbox-ui` at a glance helps.",
            tags: &["tui", "multi-repo"],
            comments: &["Simple cyan repo label is readable enough for now; closing."],
        },
        SyntheticItem {
            kind: ItemKind::Issue,
            status: ItemStatus::Open,
            title: "Check syntect highlighting fallback for files without extensions (Makefile, Dockerfile)",
            body: "Files like `Makefile` or `justfile` fall back to plain text because extension lookup returns empty.",
            tags: &["syntax", "syntect"],
            comments: &["Could fall back to `find_syntax_for_file` or filename table later."],
        },
        SyntheticItem {
            kind: ItemKind::Issue,
            status: ItemStatus::Open,
            title: "Handle CRLF line endings identically across local and bare-repo @ref snapshots",
            body: "Windows contributors occasionally commit CRLF files; staleness check must normalize `\\r\\n` -> `\\n` so badges don't false-positive.",
            tags: &["code-refs", "crlf", "cross-platform"],
            comments: &["Verified normalization in shared `slice_code_ref_lines` helper."],
        },
        SyntheticItem {
            kind: ItemKind::Discussion,
            status: ItemStatus::Open,
            title: "Notes on keeping SSH BatchMode errors actionable for first-time users",
            body: "When `ssh -T -o BatchMode=yes` fails due to missing key or unknown host, capturing bounded `stderr` (8 KiB) gives immediate feedback.",
            tags: &["ssh", "errors", "onboarding"],
            comments: &["Yes! Never hang waiting for a password prompt."],
        },
        SyntheticItem {
            kind: ItemKind::Issue,
            status: ItemStatus::Closed,
            title: "Avoid panicking on zero-width control chars inside pasted stack traces",
            body: "Pasting raw terminal logs occasionally includes escape sequences or BEL characters.",
            tags: &["unicode", "resilience"],
            comments: &["Covered by width calculation guards in render layer."],
        },
    ]
}

fn truncate_chars(s: &str, max_chars: usize) -> (&str, bool) {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => (&s[..idx], true),
        None => (s, false),
    }
}

pub struct SeedArgs<'a> {
    pub lored_bin: &'a Path,
    pub db_path: &'a Path,
    pub primary_repo_name: &'a str,
    pub secondary_repo_name: &'a str,
    pub secondary_repo_dir: &'a Path,
    pub primary_slug: &'a str,
    pub is_offline: bool,
    pub inspection: &'a PrimaryRepoInspection,
}

pub fn seed_database(args: &SeedArgs<'_>) -> Result<NotableIds> {
    let mut clients: BTreeMap<&'static str, LoredClient> = BTreeMap::new();
    for persona in PERSONAS {
        let client = LoredClient::spawn_and_connect(args.lored_bin, args.db_path, persona)?;
        clients.insert(persona, client);
    }

    let mut persona_idx = 0usize;
    let mut pick_persona = || {
        let p = PERSONAS[persona_idx % PERSONAS.len()];
        persona_idx += 1;
        p
    };

    let result = (|| -> Result<NotableIds> {
        let mut total_count = 0usize;

        // 1. Deep Thread (pinned, open, 14 replies total: 13 now + 1 after hook reopen)
        let deep_body = format!(
            r#"## Summary

During burst imports of issues with multiple `@ref` snapshots, reader threads occasionally observe latency spikes while passive checkpoints run.

> **Note:** This thread stays open as the main stress fixture for scrolling, tables, fenced code blocks, inline `@ref` cards, and `commit_links`.

### Observed Latency

| Mode | Writers | p50 (ms) | p95 (ms) | p99 (ms) | Busy Retries |
| :--- | ---: | ---: | ---: | ---: | ---: |
| Passive | 4 | 1.8 | 4.9 | 6.4 | 0 |
| Full | 8 | 5.1 | 14.3 | 22.8 | 3 |
| Restart | 8 | 9.6 | 24.0 | 41.2 | 7 |

### Snapshot Reference

@ref {}

### Diagnostic Query

```sql
SELECT repo, count(*) AS items, sum(pinned) AS pinned_count
FROM items
GROUP BY repo
ORDER BY items DESC;
```

### Proposed Patch Sketch

```rust
pub fn should_retry_busy(attempt: u32) -> bool {{
    attempt < 6
}}
```

```diff
- const CHECKPOINT_THRESHOLD: u64 = 1_000;
+ const CHECKPOINT_THRESHOLD: u64 = 4_096;
```"#,
            ref_key_of(&args.inspection.deep_body_ref)
        );
        let deep_detail = clients
            .get_mut("alice")
            .unwrap()
            .create_item(CreateItemArgs {
                repo: args.primary_repo_name.to_string(),
                kind: ItemKind::Issue,
                title: "WAL checkpoint stalls burst writers under heavy @ref snapshot ingestion"
                    .to_string(),
                body: deep_body,
                branch: Some(args.inspection.branch.clone()),
                commit_sha: Some(args.inspection.short_sha.clone()),
                tags: vec![
                    "architecture".into(),
                    "performance".into(),
                    "sqlite".into(),
                    "wal".into(),
                ],
                code_refs: vec![args.inspection.deep_body_ref.clone()],
            })?;
        let deep_id = deep_detail.item.id;
        clients
            .get_mut("alice")
            .unwrap()
            .set_item_pinned(deep_id, true)?;
        total_count += 1;

        let deep_replies: Vec<(&str, String, Vec<CodeRefInput>)> = vec![
            (
                "bob",
                "I can reproduce this when 6 clients write back-to-back on ext4.".to_string(),
                vec![],
            ),
            (
                "matti",
                format!(
                    "Also check whether this section contributes to extra fsync calls:\n\n@ref {}",
                    ref_key_of(&args.inspection.deep_comment_ref)
                ),
                vec![args.inspection.deep_comment_ref.clone()],
            ),
            (
                "sara",
                "Confirmed `busy_timeout = 5000` is set on every opened connection.".to_string(),
                vec![],
            ),
            (
                "alice",
                "Good—so it's likely `PRAGMA wal_autocheckpoint` triggering mid-batch.".to_string(),
                vec![],
            ),
            (
                "bob",
                "Tried batching 50 inserts inside a single transaction; p99 dropped by 4x."
                    .to_string(),
                vec![],
            ),
            (
                "matti",
                "Remember `ingest-hook` runs in a separate process, so cross-process locking still matters."
                    .to_string(),
                vec![],
            ),
            (
                "sara",
                "Added a quick histogram script locally: most stalls cluster around 12–18 ms."
                    .to_string(),
                vec![],
            ),
            (
                "alice",
                "Can we capture a clean trace with `Refs #` on the next benchmark commit?"
                    .to_string(),
                vec![],
            ),
            (
                "bob",
                "Yep, pushing a trace commit to the bare repo right after this review.".to_string(),
                vec![],
            ),
            (
                "matti",
                "One subtle thing: keep FTS5 sync inside the same write transaction so search never lags."
                    .to_string(),
                vec![],
            ),
            (
                "sara",
                format!(
                    "Deep comment FTS5 verification token: `{DEEP_COMMENT_NEEDLE}` — searching this with `/` should jump straight to #{deep_id}."
                ),
                vec![],
            ),
            (
                "alice",
                "Double-checking that scrolling past reply #11 keeps the scrollbar smooth."
                    .to_string(),
                vec![],
            ),
            (
                "bob",
                "Looks solid. Ready for the `Fixes` commit test through `lored ingest-hook`."
                    .to_string(),
                vec![],
            ),
        ];
        for (author, body, refs) in deep_replies {
            clients
                .get_mut(author)
                .unwrap()
                .add_comment(deep_id, body, refs)?;
        }

        // 2. Multi-Extension & Stale @ref Showcase (pinned, open)
        let stale_short = short_prefix(commit_sha_of(&args.inspection.stale_ref), 7);
        let refs_body = format!(
            "Use `[` and `]` to cycle focus across all 5 embedded snippet cards, and press `o` to jump into `$EDITOR +<line>`.\n\n\
             ### 1. Single-line ref (with highlight line)\n@ref {}\n\n\
             ### 2. Config range ref (`.toml` / config)\n@ref {}\n\n\
             ### 3. Docs range ref (`.md` / text)\n@ref {}\n\n\
             ### 4. Wide unwrapped line ref (horizontal clipping / wrapping check)\n@ref {}\n\n\
             ### 5. Stale commit ref (should display `[changed since {stale_short}]`)\n@ref {}",
            ref_key_of(&args.inspection.rs_single_ref),
            ref_key_of(&args.inspection.toml_range_ref),
            ref_key_of(&args.inspection.md_range_ref),
            ref_key_of(&args.inspection.long_line_ref),
            ref_key_of(&args.inspection.stale_ref),
        );
        let refs_detail = clients.get_mut("bob").unwrap().create_item(CreateItemArgs {
            repo: args.primary_repo_name.to_string(),
            kind: ItemKind::Issue,
            title: "Multi-extension @ref showcase: single-line highlight, TOML, Markdown, long line, and stale commit snapshot".to_string(),
            body: refs_body,
            branch: Some(args.inspection.branch.clone()),
            commit_sha: Some(args.inspection.short_sha.clone()),
            tags: vec!["code-refs".into(), "syntax".into(), "staleness".into()],
            code_refs: vec![
                args.inspection.rs_single_ref.clone(),
                args.inspection.toml_range_ref.clone(),
                args.inspection.md_range_ref.clone(),
                args.inspection.long_line_ref.clone(),
                args.inspection.stale_ref.clone(),
            ],
        })?;
        let refs_id = refs_detail.item.id;
        clients
            .get_mut("bob")
            .unwrap()
            .set_item_pinned(refs_id, true)?;
        total_count += 1;

        clients.get_mut("matti").unwrap().add_comment(
            refs_id,
            "Verify that the stale card clearly shows the `[changed since ...]` badge when launched inside the primary repo.".to_string(),
            vec![],
        )?;
        clients.get_mut("sara").unwrap().add_comment(
            refs_id,
            format!(
                "Also verify FTS5 search indexes snippet contents (try `/{}`).",
                args.inspection.snippet_search_token
            ),
            vec![],
        )?;

        // 3. Ultra-long 140+ char title, 6 tags, UTF-8 / Finnish / Emoji
        let long_title = "🐛 Pitkä otsikko — ääkkösten (ÅÄÖ/åäö), leveiden emojien 🚀🦀🇫🇮 ja 6 tagin katkaisu kapeassa sekä leveässä Ratatui-näkymässä pitää testata huolellisesti";
        let unicode_detail = clients.get_mut("matti").unwrap().create_item(CreateItemArgs {
            repo: args.primary_repo_name.to_string(),
            kind: ItemKind::Issue,
            title: long_title.to_string(),
            body: "Tässä ketjussa testataan **UTF-8**-merkkien, suomalaisten ääkkösten (*hyvä sää, yöllinen työ, jäätävä räntä*), sekä monisolmuisten emojien (👨‍👩‍👧‍👦, 🇫🇮, 🦀, ⚡️) leveyksien laskentaa.\n\n\
                   Long unbroken URL for wrapping stress test:\n\
                   https://example.invalid/lore/visual-stress-test/very/long/path/without/any/spaces/segment-alpha-beta-gamma-delta-epsilon-zeta-eta-theta?filter=open&tags=unicode,finnish,ratatui,truncation\n\n\
                   - [ ] Tarkista listan rivin tasaus 80 ja 120 sarakkeen leveyksillä\n\
                   - [ ] Tarkista otsikon katkaisu `…`-merkillä ilman sarakkeiden siirtymistä\n\
                   - [ ] Tarkista tagilistan rivitys Thread View -yläpalkissa".to_string(),
            branch: Some(args.inspection.branch.clone()),
            commit_sha: Some(args.inspection.short_sha.clone()),
            tags: vec![
                "ui-layout".into(),
                "unicode".into(),
                "finnish".into(),
                "truncation".into(),
                "ratatui".into(),
                "wide-chars".into(),
            ],
            code_refs: vec![],
        })?;
        let unicode_id = unicode_detail.item.id;
        total_count += 1;

        clients.get_mut("alice").unwrap().add_comment(
            unicode_id,
            "Hyvä testi! Varsinkin 🇫🇮 lippu ja ZWJ-emoji 👨‍👩‍👧‍👦 rikkovat helposti naive `.len()` -leikkaukset.".to_string(),
            vec![],
        )?;
        clients.get_mut("bob").unwrap().add_comment(
            unicode_id,
            format!(
                "Confirmed title length is {} code points.",
                long_title.chars().count()
            ),
            vec![],
        )?;

        // 4. Hook Auto-Closed Discussion
        let hook_closed_detail = clients.get_mut("sara").unwrap().create_item(CreateItemArgs {
            repo: args.primary_repo_name.to_string(),
            kind: ItemKind::Discussion,
            title: "RFC: Retain commit_links history even when a branch is force-pushed".to_string(),
            body: "Should `lored ingest-hook` leave previously ingested `commit_links` intact on force-push?\n\n\
                   Consensus: yes — `UNIQUE(item_id, repo, commit_sha)` keeps ingestion idempotent and preserves historical context.\n\n\
                   *This discussion is closed automatically by a `Fixes #ID` commit pushed to the sandbox bare repo.*".to_string(),
            branch: Some(args.inspection.branch.clone()),
            commit_sha: Some(args.inspection.short_sha.clone()),
            tags: vec!["rfc".into(), "decisions".into()],
            code_refs: vec![],
        })?;
        let hook_closed_id = hook_closed_detail.item.id;
        total_count += 1;

        clients.get_mut("alice").unwrap().add_comment(
            hook_closed_id,
            "Agreed — immutable history matches our `@ref` design principle.".to_string(),
            vec![],
        )?;
        clients.get_mut("matti").unwrap().add_comment(
            hook_closed_id,
            "Closing via commit trailer so we can test `s` -> Closed filter in the TUI."
                .to_string(),
            vec![],
        )?;

        // 5. Minimal / Empty-body Discussion
        let empty_body_detail = clients
            .get_mut("alice")
            .unwrap()
            .create_item(CreateItemArgs {
                repo: args.primary_repo_name.to_string(),
                kind: ItemKind::Discussion,
                title: "Quick triage: empty body discussion rendering check".to_string(),
                body: String::new(),
                branch: Some(args.inspection.branch.clone()),
                commit_sha: Some(args.inspection.short_sha.clone()),
                tags: vec!["triage".into()],
                code_refs: vec![],
            })?;
        let empty_body_id = empty_body_detail.item.id;
        total_count += 1;

        clients.get_mut("bob").unwrap().add_comment(
            empty_body_id,
            "Rendering looks clean with zero body text.".to_string(),
            vec![],
        )?;

        // 6. Real GitHub issues (online) or synthetic backlog (offline / fallback)
        let mut backlog_count = 0usize;
        let gh_items = if args.is_offline {
            None
        } else {
            fetch_github_issues(args.primary_slug)
        };

        if let Some(items) = gh_items
            && !items.is_empty()
        {
            for (idx, fetched) in items.into_iter().enumerate() {
                let author = pick_persona();
                let raw_labels: Vec<String> = fetched
                    .issue
                    .labels
                    .iter()
                    .filter_map(|l| l.name.clone())
                    .filter(|n| !n.is_empty())
                    .collect();
                let mut tags = sanitize_tags(&raw_labels);
                tags.truncate(6);

                let is_discussion = tags.iter().any(|t| {
                    ["question", "rfc", "discussion", "design", "help"]
                        .iter()
                        .any(|kw| t.contains(kw))
                }) || idx % 4 == 3;

                let header = match fetched.issue.user.as_ref().and_then(|u| u.login.as_deref()) {
                    Some(login) => format!(
                        "> Imported from `{}#{}` (original author: `@{login}`)\n\n",
                        args.primary_slug, fetched.issue.number
                    ),
                    None => String::new(),
                };
                let raw_body = fetched.issue.body.as_deref().unwrap_or("").trim();
                let (sliced_body, body_truncated) = truncate_chars(raw_body, 4000);
                let body = if body_truncated {
                    format!("{header}{sliced_body}\n\n…(truncated for sandbox)")
                } else {
                    format!("{header}{sliced_body}")
                };

                let title = {
                    let trimmed = fetched.issue.title.trim();
                    if trimmed.is_empty() {
                        format!("GitHub issue #{}", fetched.issue.number)
                    } else {
                        trimmed.to_string()
                    }
                };

                let created = clients
                    .get_mut(author)
                    .unwrap()
                    .create_item(CreateItemArgs {
                        repo: args.primary_repo_name.to_string(),
                        kind: if is_discussion {
                            ItemKind::Discussion
                        } else {
                            ItemKind::Issue
                        },
                        title,
                        body,
                        branch: Some(args.inspection.branch.clone()),
                        commit_sha: Some(args.inspection.short_sha.clone()),
                        tags,
                        code_refs: vec![],
                    })?;
                total_count += 1;
                backlog_count += 1;

                for c in fetched.comments {
                    let c_author = pick_persona();
                    let raw_c = c.body.as_deref().unwrap_or("").trim();
                    if raw_c.is_empty() {
                        continue;
                    }
                    let prefix = match c.user.as_ref().and_then(|u| u.login.as_deref()) {
                        Some(login) => format!("> Reply by `@{login}`\n\n"),
                        None => String::new(),
                    };
                    let (sliced_c, c_truncated) = truncate_chars(raw_c, 1600);
                    let c_body = if c_truncated {
                        format!("{prefix}{sliced_c}\n\n…(truncated)")
                    } else {
                        format!("{prefix}{sliced_c}")
                    };
                    clients.get_mut(c_author).unwrap().add_comment(
                        created.item.id,
                        c_body,
                        vec![],
                    )?;
                }

                if fetched.issue.state == "closed" {
                    clients
                        .get_mut(author)
                        .unwrap()
                        .set_item_status(created.item.id, ItemStatus::Closed)?;
                }
            }
        } else {
            for item in synthetic_primary_backlog() {
                let author = pick_persona();
                let created = clients
                    .get_mut(author)
                    .unwrap()
                    .create_item(CreateItemArgs {
                        repo: args.primary_repo_name.to_string(),
                        kind: item.kind,
                        title: item.title.to_string(),
                        body: item.body.to_string(),
                        branch: Some(args.inspection.branch.clone()),
                        commit_sha: Some(args.inspection.short_sha.clone()),
                        tags: item.tags.iter().map(|t| (*t).to_string()).collect(),
                        code_refs: vec![],
                    })?;
                total_count += 1;
                backlog_count += 1;

                for reply in item.comments {
                    let r_author = pick_persona();
                    clients.get_mut(r_author).unwrap().add_comment(
                        created.item.id,
                        (*reply).to_string(),
                        vec![],
                    )?;
                }

                if item.status == ItemStatus::Closed {
                    clients
                        .get_mut(author)
                        .unwrap()
                        .set_item_status(created.item.id, ItemStatus::Closed)?;
                }
            }
        }

        // 7. Secondary repo items for `a` (Current Repo vs. All Repos) testing
        let secondary_branch_raw = git_text(
            args.secondary_repo_dir,
            ["rev-parse", "--abbrev-ref", "HEAD"],
        )?;
        let secondary_branch = if secondary_branch_raw == "HEAD" {
            "main".to_string()
        } else {
            secondary_branch_raw
        };
        let secondary_full_sha = git_text(
            args.secondary_repo_dir,
            ["rev-parse", "--verify", "HEAD^{commit}"],
        )?;
        let secondary_sha = short_prefix(&secondary_full_sha, 12).to_string();
        let secondary_files = git_lines(args.secondary_repo_dir, ["ls-files"])?;
        let secondary_ref_path = secondary_files
            .iter()
            .find(|f| f.as_str() == "src/layout.rs")
            .or_else(|| secondary_files.iter().find(|f| f.ends_with(".rs")))
            .or_else(|| secondary_files.iter().find(|f| f.ends_with(".md")))
            .or_else(|| secondary_files.first())
            .context("secondary repository has no tracked files")?;
        let secondary_ref = resolve_code_ref(
            args.secondary_repo_dir,
            None,
            secondary_ref_path,
            RefRange::Range {
                start_line: 1,
                end_line: 8,
            },
        )?;

        struct SecondaryFixture {
            kind: ItemKind,
            status: ItemStatus,
            pinned: bool,
            title: &'static str,
            body: String,
            tags: &'static [&'static str],
            code_refs: Vec<CodeRefInput>,
            comments: &'static [&'static str],
        }

        let secondary_fixtures = vec![
            SecondaryFixture {
                kind: ItemKind::Issue,
                status: ItemStatus::Open,
                pinned: true,
                title: "Verify split-pane threshold behaves cleanly on ultrawide monitors",
                body: format!(
                    "Inspecting the layout helper in `{}`:\n\n@ref {}",
                    args.secondary_repo_name,
                    ref_key_of(&secondary_ref)
                ),
                tags: &["layout", "split-pane"],
                code_refs: vec![secondary_ref],
                comments: &["Looks crisp at 120, 140, and 220 columns."],
            },
            SecondaryFixture {
                kind: ItemKind::Discussion,
                status: ItemStatus::Open,
                pinned: false,
                title: "Should focus border stay cyan when a modal overlay is open?",
                body: "Dimming background panes while keeping the active modal border bright makes focus obvious.".to_string(),
                tags: &["theme", "a11y"],
                code_refs: vec![],
                comments: &["Yes, muted background borders read much better.", "Agreed."],
            },
            SecondaryFixture {
                kind: ItemKind::Issue,
                status: ItemStatus::Open,
                pinned: false,
                title: "Keyboard shortcut hint bar truncates `? help` on 70-col terminals",
                body: "Ensure global hints stay visible even when view-specific hints are dropped.".to_string(),
                tags: &["footer", "narrow"],
                code_refs: vec![],
                comments: &["Keep `q` and `?` high priority when trimming hints."],
            },
            SecondaryFixture {
                kind: ItemKind::Discussion,
                status: ItemStatus::Open,
                pinned: false,
                title: "Color palette contrast check on light vs dark terminal backgrounds",
                body: "Verify ANSI yellow and light blue tags remain legible against both dark and solarized backgrounds.".to_string(),
                tags: &["colors", "ux"],
                code_refs: vec![],
                comments: &[],
            },
            SecondaryFixture {
                kind: ItemKind::Issue,
                status: ItemStatus::Closed,
                pinned: false,
                title: "Fix off-by-one scrollbar thumb position on single-page threads",
                body: "No scrollbar should render when `total_lines <= viewport_height`.".to_string(),
                tags: &["scrollbar", "bug"],
                code_refs: vec![],
                comments: &["Fixed by guarding scrollbar draw on overflow."],
            },
            SecondaryFixture {
                kind: ItemKind::Discussion,
                status: ItemStatus::Closed,
                pinned: false,
                title: "Baseline benchmark: frame render time with 100 list items",
                body: "Average frame time stayed well below 1 ms in debug builds.".to_string(),
                tags: &["perf"],
                code_refs: vec![],
                comments: &["Closing as baseline recorded."],
            },
        ];

        let mut secondary_count = 0usize;
        for sf in secondary_fixtures {
            let author = pick_persona();
            let created = clients
                .get_mut(author)
                .unwrap()
                .create_item(CreateItemArgs {
                    repo: args.secondary_repo_name.to_string(),
                    kind: sf.kind,
                    title: sf.title.to_string(),
                    body: sf.body,
                    branch: Some(secondary_branch.clone()),
                    commit_sha: Some(secondary_sha.clone()),
                    tags: sf.tags.iter().map(|t| (*t).to_string()).collect(),
                    code_refs: sf.code_refs,
                })?;
            total_count += 1;
            secondary_count += 1;

            if sf.pinned {
                clients
                    .get_mut(author)
                    .unwrap()
                    .set_item_pinned(created.item.id, true)?;
            }
            for c in sf.comments {
                let c_author = pick_persona();
                clients.get_mut(c_author).unwrap().add_comment(
                    created.item.id,
                    (*c).to_string(),
                    vec![],
                )?;
            }
            if sf.status == ItemStatus::Closed {
                clients
                    .get_mut(author)
                    .unwrap()
                    .set_item_status(created.item.id, ItemStatus::Closed)?;
            }
        }

        Ok(NotableIds {
            deep_id,
            refs_id,
            unicode_id,
            hook_closed_id,
            empty_body_id,
            backlog_count,
            secondary_count,
            total_count,
        })
    })();

    let mut close_err = None;
    for (_, client) in clients {
        if let Err(err) = client.close()
            && close_err.is_none()
        {
            close_err = Some(err);
        }
    }

    let ids = result?;
    if let Some(err) = close_err {
        return Err(err);
    }
    Ok(ids)
}

pub fn run_ingest_hook_flow(
    paths: &SandboxPaths,
    lored_bin: &Path,
    primary_repo_name: &str,
    primary_repo_dir: &Path,
    branch: &str,
    deep_id: i64,
    hook_closed_id: i64,
) -> Result<()> {
    let bare_repo_path = paths.bare_dir.join(format!("{primary_repo_name}.git"));
    run_cmd(
        "git",
        ["init", "--bare", &bare_repo_path.to_string_lossy()],
        CmdOptions::default(),
    )?;
    run_cmd(
        "git",
        [
            "--git-dir",
            &bare_repo_path.to_string_lossy(),
            "config",
            "receive.shallowUpdate",
            "true",
        ],
        CmdOptions::default(),
    )?;
    let refspec = format!("HEAD:refs/heads/{branch}");
    run_cmd(
        "git",
        [
            "-C",
            &primary_repo_dir.to_string_lossy(),
            "push",
            &bare_repo_path.to_string_lossy(),
            &refspec,
        ],
        CmdOptions::default(),
    )?;
    let symref_target = format!("refs/heads/{branch}");
    run_cmd(
        "git",
        [
            "--git-dir",
            &bare_repo_path.to_string_lossy(),
            "symbolic-ref",
            "HEAD",
            &symref_target,
        ],
        CmdOptions::default(),
    )?;
    run_cmd(
        "git",
        [
            "-c",
            "clone.rejectShallow=false",
            "clone",
            "-b",
            branch,
            &bare_repo_path.to_string_lossy(),
            &paths.push_worktree_dir.to_string_lossy(),
        ],
        CmdOptions::default(),
    )?;

    let old_rev = git_text(&paths.push_worktree_dir, ["rev-parse", "HEAD"])?;
    let trace_file = paths.push_worktree_dir.join(".lore-sandbox-hook-trace.log");

    fs::write(&trace_file, format!("step=1 ref=#{deep_id}\n"))?;
    run_cmd(
        "git",
        [
            "-C",
            &paths.push_worktree_dir.to_string_lossy(),
            "add",
            ".lore-sandbox-hook-trace.log",
        ],
        CmdOptions::default(),
    )?;
    git_commit(
        &paths.push_worktree_dir,
        "bob",
        "bob@sandbox.local",
        &format!("bench: capture WAL checkpoint latency trace\n\nRefs #{deep_id}"),
    )?;

    fs::write(
        &trace_file,
        format!("step=1 ref=#{deep_id}\nstep=2 fix=#{deep_id}\n"),
    )?;
    run_cmd(
        "git",
        [
            "-C",
            &paths.push_worktree_dir.to_string_lossy(),
            "add",
            ".lore-sandbox-hook-trace.log",
        ],
        CmdOptions::default(),
    )?;
    git_commit(
        &paths.push_worktree_dir,
        "matti",
        "matti@sandbox.local",
        &format!("fix: reduce burst write lock contention\n\nFixes #{deep_id}"),
    )?;

    fs::write(
        &trace_file,
        format!("step=1 ref=#{deep_id}\nstep=2 fix=#{deep_id}\nstep=3 close=#{hook_closed_id}\n"),
    )?;
    run_cmd(
        "git",
        [
            "-C",
            &paths.push_worktree_dir.to_string_lossy(),
            "add",
            ".lore-sandbox-hook-trace.log",
        ],
        CmdOptions::default(),
    )?;
    git_commit(
        &paths.push_worktree_dir,
        "sara",
        "sara@sandbox.local",
        &format!("docs: ratify storage retention policy\n\nFixes #{hook_closed_id}"),
    )?;

    run_cmd(
        "git",
        [
            "-C",
            &paths.push_worktree_dir.to_string_lossy(),
            "push",
            "origin",
            &refspec,
        ],
        CmdOptions::default(),
    )?;
    let new_rev = git_text(&paths.push_worktree_dir, ["rev-parse", "HEAD"])?;

    let hook_input = format!("{old_rev} {new_rev} refs/heads/{branch}\n");
    run_cmd(
        &lored_bin.to_string_lossy(),
        [
            "ingest-hook",
            "--db",
            &paths.db_path.to_string_lossy(),
            "--repo",
            primary_repo_name,
            "--git-dir",
            &bare_repo_path.to_string_lossy(),
        ],
        CmdOptions {
            stdin_text: Some(&hook_input),
            ..Default::default()
        },
    )?;
    Ok(())
}

pub struct VerifyArgs<'a> {
    pub lored_bin: &'a Path,
    pub db_path: &'a Path,
    pub primary_repo_name: &'a str,
    pub secondary_repo_name: &'a str,
    pub ids: &'a NotableIds,
    pub snippet_search_token: &'a str,
}

pub fn finalize_and_verify(args: &VerifyArgs<'_>) -> Result<()> {
    let deep_id = args.ids.deep_id;
    let refs_id = args.ids.refs_id;
    let hook_closed_id = args.ids.hook_closed_id;
    let primary_repo_name = args.primary_repo_name;
    let secondary_repo_name = args.secondary_repo_name;
    let snippet_search_token = args.snippet_search_token;
    let mut alice = LoredClient::spawn_and_connect(args.lored_bin, args.db_path, "alice")?;

    let res = (|| -> Result<()> {
        let deep_before_reopen = alice.get_item(deep_id)?;
        if deep_before_reopen.item.status != ItemStatus::Closed {
            bail!(
                "expected ingest-hook to close #{deep_id}, got {}",
                deep_before_reopen.item.status
            );
        }
        let has_refs = deep_before_reopen
            .commit_links
            .iter()
            .any(|l| l.action == CommitAction::Refs);
        let has_fixes = deep_before_reopen
            .commit_links
            .iter()
            .any(|l| l.action == CommitAction::Fixes);
        if !has_refs || !has_fixes {
            bail!(
                "expected both 'refs' and 'fixes' commit_links on #{deep_id}, got {:?}",
                deep_before_reopen.commit_links
            );
        }

        let hook_closed = alice.get_item(hook_closed_id)?;
        if hook_closed.item.status != ItemStatus::Closed {
            bail!(
                "expected ingest-hook to close #{hook_closed_id}, got {}",
                hook_closed.item.status
            );
        }

        // Reopen deep thread so it stays visible in default `open` List View while retaining commit links.
        alice.set_item_status(deep_id, ItemStatus::Open)?;
        alice.add_comment(
            deep_id,
            "Reopened — still reproduces on cold cache after restart. Leaving both `Refs` and `Fixes` commit links visible for history.".to_string(),
            vec![],
        )?;

        let repos = alice.list_repos()?;
        if !repos.iter().any(|r| r == primary_repo_name)
            || !repos.iter().any(|r| r == secondary_repo_name)
        {
            bail!("expected repos [{primary_repo_name}, {secondary_repo_name}], got {repos:?}");
        }

        let comment_hits = alice.list_items(ListItemsFilter {
            search: Some(DEEP_COMMENT_NEEDLE.to_string()),
            ..Default::default()
        })?;
        if !comment_hits.iter().any(|item| item.id == deep_id) {
            bail!("FTS5 search for '{DEEP_COMMENT_NEEDLE}' did not match deep thread #{deep_id}");
        }

        let snippet_hits = alice.list_items(ListItemsFilter {
            search: Some(snippet_search_token.to_string()),
            ..Default::default()
        })?;
        if !snippet_hits.iter().any(|item| item.id == refs_id) {
            bail!(
                "FTS5 search for '{snippet_search_token}' did not match @ref showcase #{refs_id}"
            );
        }

        Ok(())
    })();

    let close_res = alice.close();
    res?;
    close_res?;
    Ok(())
}

pub struct CheatSheetArgs<'a> {
    pub paths: &'a SandboxPaths,
    pub profile: &'a str,
    pub lore_bin: &'a Path,
    pub lored_bin: &'a Path,
    pub user: &'a str,
    pub primary_repo_name: &'a str,
    pub primary_repo_dir: &'a Path,
    pub secondary_repo_name: &'a str,
    pub secondary_repo_dir: &'a Path,
    pub snippet_search_token: &'a str,
    pub stale_sha_short: &'a str,
    pub ids: &'a NotableIds,
}

pub fn format_local_cmd(lored_bin: &Path, db_path: &Path, user: &str) -> String {
    format!(
        "{} --db {} --user {}",
        shell_single_quote(&lored_bin.to_string_lossy()),
        shell_single_quote(&db_path.to_string_lossy()),
        shell_single_quote(user),
    )
}

pub fn print_cheat_sheet(args: &CheatSheetArgs<'_>) {
    let local_cmd = format_local_cmd(args.lored_bin, &args.paths.db_path, args.user);
    let launch_cmd = format!(
        "cd {} && LORE_LOCAL_CMD={} LORE_CONFIG={} {}",
        shell_single_quote(&args.primary_repo_dir.to_string_lossy()),
        shell_single_quote(&local_cmd),
        shell_single_quote(&args.paths.config_path.to_string_lossy()),
        shell_single_quote(&args.lore_bin.to_string_lossy()),
    );
    let bare_path = args
        .paths
        .bare_dir
        .join(format!("{}.git", args.primary_repo_name));

    println!();
    println!("================================================================");
    println!(" lore visual stress-test sandbox ready");
    println!("================================================================");
    println!("Profile:        {}", args.profile);
    println!("DB:             {}", args.paths.db_path.display());
    println!(
        "Primary repo:   {} ({})",
        args.primary_repo_dir.display(),
        args.primary_repo_name
    );
    println!(
        "Secondary repo: {} ({})",
        args.secondary_repo_dir.display(),
        args.secondary_repo_name
    );
    println!("Bare hook repo: {}", bare_path.display());
    println!(
        "Total items:    {} ({} backlog + {} on {} + 5 targeted fixtures)",
        args.ids.total_count,
        args.ids.backlog_count,
        args.ids.secondary_count,
        args.secondary_repo_name
    );
    println!();
    println!("Notable #IDs:");
    println!(
        "  #{}  pinned, open   Deep thread (14 replies, table, fenced code, @refs, Refs + Fixes commit_links)",
        args.ids.deep_id
    );
    println!(
        "  #{}  pinned, open   Multi-ext @ref showcase (.rs/.toml/.md, long line, stale @ {})",
        args.ids.refs_id, args.stale_sha_short
    );
    println!(
        "  #{}  open           140+ char title, 6 tags, Finnish ÅÄÖ/åäö, wide emojis, long URL",
        args.ids.unicode_id
    );
    println!(
        "  #{}  closed         Auto-closed by 'Fixes #{}' via lored ingest-hook (press 's' -> Closed)",
        args.ids.hook_closed_id, args.ids.hook_closed_id
    );
    println!(
        "  #{}  open           Minimal / empty-body discussion",
        args.ids.empty_body_id
    );
    println!();
    println!("FTS5 '/' Search Tokens:");
    println!(
        "  {DEEP_COMMENT_NEEDLE}   -> deep comment inside #{}",
        args.ids.deep_id
    );
    println!(
        "  {}   -> @ref snippet inside #{}",
        args.snippet_search_token, args.ids.refs_id
    );
    println!();
    println!("Keybindings to try:");
    println!("  a (Current/All repos)  s (Open/Closed/All)  Tab (All/Issues/Discussions)");
    println!("  / (FTS5 search)        [/] (cycle @ref)     o (open @ref in $EDITOR)   ? (help)");
    println!();
    println!("Manual re-launch command:");
    println!("  {launch_cmd}");
    println!("================================================================");
}
