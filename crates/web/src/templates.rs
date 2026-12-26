//! Compile-time HTML templates via `maud`, implementing `DESIGN.md`.

use chrono::{DateTime, Utc};
use lore_protocol::{CommitAction, ItemKind, ItemStatus, ThreadDetail};
use lore_server::db::ItemPage;
use maud::{DOCTYPE, Html, html};

use crate::format::{format_relative_time, item_timestamp_labels, short_sha};
use crate::markdown::RenderedCodeLine;
use crate::query::{KindFilter, ListParams, StatusFilter, encode_query_value};

/// A pre-rendered segment of an item or comment body.
pub enum RenderedSegment {
    MarkdownHtml(String),
    CodeRef {
        path: String,
        start_line: u32,
        end_line: u32,
        short_sha: String,
        stale_badge: Option<String>,
        lines: Vec<RenderedCodeLine>,
    },
}

/// A pre-rendered comment ready for template assembly.
pub struct RenderedComment {
    pub author: String,
    pub created_at: String,
    pub segments: Vec<RenderedSegment>,
}

fn kind_badge_info(kind: ItemKind) -> (&'static str, &'static str) {
    match kind {
        ItemKind::Issue => ("ISS", "kind-badge kind-issue"),
        ItemKind::Discussion => ("DISC", "kind-badge kind-discussion"),
    }
}

fn status_badge_class(status: ItemStatus) -> &'static str {
    match status {
        ItemStatus::Open => "status-badge status-open",
        ItemStatus::Closed => "status-badge status-closed",
    }
}

fn page_shell(title: &str, header_crumb: Option<&str>, content: Html) -> Html {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { (title) }
                link rel="stylesheet" href="/style.css";
            }
            body {
                header class="site-header" {
                    div class="header-inner" {
                        a class="brand-wrap" href="/" aria-label="lore home (reset filters)" {
                            span class="brand-pill" { "lore" }
                        }
                        div class="header-crumb" {
                            @if let Some(crumb) = header_crumb {
                                (crumb)
                            }
                        }
                        span class="header-readonly" { "read-only" }
                    }
                }
                main class="container" {
                    (content)
                }
            }
        }
    }
}

fn render_segments(segments: &[RenderedSegment]) -> Html {
    html! {
        @for seg in segments {
            @match seg {
                RenderedSegment::MarkdownHtml(html_str) => {
                    @if !html_str.is_empty() {
                        div class="md-prose" {
                            // XSS-SAFETY: `html_str` is sanitized by `ammonia` with only `syntect`-escaped code blocks spliced in.
                            (Html::from_already_escaped(html_str.clone()))
                        }
                    }
                }
                RenderedSegment::CodeRef {
                    path,
                    start_line,
                    end_line,
                    short_sha,
                    stale_badge,
                    lines,
                } => {
                    div class="code-ref-card" {
                        div class="code-ref-header" {
                            span class="code-ref-path" { (path) ":" (start_line) "-" (end_line) }
                            span class="code-ref-sha" { "@" (short_sha) }
                            @if let Some(badge) = stale_badge {
                                span class="badge-stale" { (badge) }
                            }
                        }
                        div class="code-scroll" {
                            table class="code-table" {
                                tbody {
                                    @for line in lines {
                                        tr class=(if line.is_highlight { "code-line is-highlight" } else { "code-line" }) {
                                            td class="line-no" { (line.line_no) }
                                            td class="line-code" {
                                                // XSS-SAFETY: `line.html` is produced solely by `syntect`'s HTML escaper.
                                                code { (Html::from_already_escaped(line.html.clone())) }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

pub fn list_page(
    params: &ListParams,
    repos: &[String],
    page: &ItemPage,
    now: DateTime<Utc>,
) -> Html {
    let crumb = match &params.repo {
        Some(repo) => format!("repo: {repo}"),
        None => "all repos".to_string(),
    };
    let total_pages = if page.total_count == 0 {
        1
    } else {
        page.total_count.div_ceil(u64::from(page.page_size)).max(1)
    };
    let page_num = u64::from(page.page);
    let inline_repos = repos.len() <= 5;

    let count_label = match page.total_count {
        1 => "1 item".to_string(),
        n => format!("{n} items"),
    };

    let content = html! {
        form class="search-form" method="GET" action="/" role="search" {
            @if let Some(repo) = &params.repo {
                input type="hidden" name="repo" value=(repo);
            }
            @if params.status != StatusFilter::Open {
                input type="hidden" name="status" value=(params.status.as_param());
            }
            @if params.kind != KindFilter::All {
                input type="hidden" name="kind" value=(params.kind.as_param());
            }
            @if let Some(tag) = &params.tag {
                input type="hidden" name="tag" value=(tag);
            }
            input
                class="search-input"
                type="search"
                name="q"
                placeholder="Search items, comments, code…"
                aria-label="Search items"
                value=[params.q.as_deref()];
            button class="search-btn" type="submit" { "Search" }
            @if params.q.is_some() {
                a class="clear-link" href=(params.without_q().to_href()) { "Clear" }
            }
        }

        nav class="filter-strip" aria-label="Filters" {
            @for (status, label) in [
                (StatusFilter::Open, "Open"),
                (StatusFilter::Closed, "Closed"),
                (StatusFilter::All, "All"),
            ] {
                @let active = params.status == status;
                a
                    class=(if active { "filter-pill is-active" } else { "filter-pill" })
                    href=(params.with_status(status).to_href())
                    aria-current=[active.then_some("true")]
                { (label) }
            }

            span class="filter-sep" aria-hidden="true" {}

            @for (kind, label) in [
                (KindFilter::All, "All kinds"),
                (KindFilter::Issue, "Issues"),
                (KindFilter::Discussion, "Discussions"),
            ] {
                @let active = params.kind == kind;
                a
                    class=(if active { "filter-pill is-active" } else { "filter-pill" })
                    href=(params.with_kind(kind).to_href())
                    aria-current=[active.then_some("true")]
                { (label) }
            }

            @if inline_repos && !repos.is_empty() {
                span class="filter-sep" aria-hidden="true" {}
                a
                    class=(if params.repo.is_none() { "filter-pill is-active" } else { "filter-pill" })
                    href=(params.with_repo(None).to_href())
                    aria-current=[params.repo.is_none().then_some("true")]
                { "All repos" }
                @for repo in repos {
                    @let active = params.repo.as_deref() == Some(repo.as_str());
                    a
                        class=(if active { "filter-pill is-active" } else { "filter-pill" })
                        href=(params.with_repo(Some(repo.clone())).to_href())
                        aria-current=[active.then_some("true")]
                    { (repo) }
                }
            }

            @if let Some(tag) = &params.tag {
                span class="filter-sep" aria-hidden="true" {}
                a
                    class="filter-pill is-tag"
                    href=(params.without_tag().to_href())
                    aria-label=(format!("Remove tag filter {tag}"))
                { "#" (tag) " ×" }
            }
        }

        @if !inline_repos && !repos.is_empty() {
            nav class="filter-strip" aria-label="Repositories" {
                a
                    class=(if params.repo.is_none() { "filter-pill is-active" } else { "filter-pill" })
                    href=(params.with_repo(None).to_href())
                    aria-current=[params.repo.is_none().then_some("true")]
                { "All repos" }
                @for repo in repos {
                    @let active = params.repo.as_deref() == Some(repo.as_str());
                    a
                        class=(if active { "filter-pill is-active" } else { "filter-pill" })
                        href=(params.with_repo(Some(repo.clone())).to_href())
                        aria-current=[active.then_some("true")]
                    { (repo) }
                }
            }
        }

        p class="results-meta" { (count_label) }

        @if page.items.is_empty() {
            div class="empty-state" {
                p { "No items match the current filters." }
                @if params.has_active_filters() {
                    a class="reset-link" href="/" { "Reset filters" }
                }
            }
        } @else {
            div class="item-list" {
                @for item in &page.items {
                    @let (kind_label, kind_class) = kind_badge_info(item.kind);
                    @let rel_updated = format_relative_time(&item.updated_at, now);
                    @let card_class = if item.status == ItemStatus::Closed {
                        "item-card is-closed"
                    } else {
                        "item-card"
                    };
                    a class=(card_class) href=(params.item_href(item.id)) {
                        div class="item-row-top" {
                            @if item.pinned {
                                span class="pin-badge" title="Pinned" { "*" }
                            }
                            span class="item-id" { "#" (item.id) }
                            span class=(kind_class) { (kind_label) }
                            span class="item-title" { (item.title) }
                        }
                        div class="item-row-meta" {
                            @if item.status == ItemStatus::Closed {
                                span class="status-badge status-closed" { "closed" }
                            }
                            span class="meta-repo" { (item.repo) }
                            @for tag in &item.tags {
                                span class="tag-chip" { "#" (tag) }
                            }
                            span { (item.author) }
                            span class="meta-replies" { (item.comment_count) "r" }
                            span class="meta-time" title=(item.updated_at) { (rel_updated) }
                        }
                    }
                }
            }

            @if total_pages > 1 {
                nav class="pagination" aria-label="Pagination" {
                    @if page.page > 1 {
                        a class="page-link" href=(params.with_page(page.page - 1).to_href()) { "← Previous" }
                    } @else {
                        span class="page-link is-disabled" aria-disabled="true" { "← Previous" }
                    }
                    span class="page-info" { "Page " (page_num) " of " (total_pages) }
                    @if page_num < total_pages {
                        a class="page-link" href=(params.with_page(page.page + 1).to_href()) { "Next →" }
                    } @else {
                        span class="page-link is-disabled" aria-disabled="true" { "Next →" }
                    }
                }
            }
        }
    };

    page_shell("lore — Issues & Discussions", Some(&crumb), content)
}

pub fn thread_page(
    detail: &ThreadDetail,
    body_segments: &[RenderedSegment],
    comments: &[RenderedComment],
    back_url: &str,
    now: DateTime<Utc>,
) -> Html {
    let item = &detail.item;
    let (kind_label, kind_class) = kind_badge_info(item.kind);
    let ts_labels = item_timestamp_labels(&item.created_at, &item.updated_at, now);
    let crumb = format!("{} > #{}", item.repo, item.id);
    let title = format!("#{} {} — lore", item.id, item.title);

    let content = html! {
        a class="back-link" href=(back_url) { "← Back to list" }

        header class="thread-header" {
            h1 class="thread-title" {
                span class="item-id" { "#" (item.id) }
                (item.title)
            }
            div class="thread-meta" {
                span class=(kind_class) { "[" (kind_label) "]" }
                span class=(status_badge_class(item.status)) { "[" (item.status.as_str()) "]" }
                @if item.pinned {
                    span class="pin-badge" { "*pinned" }
                }
                span class="thread-meta-item" { "repo: " span class="meta-repo" { (item.repo) } }
                span class="thread-meta-item" { "by " span class="thread-meta-author" { (item.author) } }
                @if item.branch.is_some() || item.commit_sha.is_some() {
                    span class="thread-meta-item" {
                        @if let Some(branch) = &item.branch {
                            "branch: " (branch)
                        }
                        @if let Some(sha) = &item.commit_sha {
                            " @" (short_sha(sha, 7))
                        }
                    }
                }
            }
            div class="thread-timestamps" {
                span title=(item.created_at) { (ts_labels.created) }
                @if let Some(updated) = &ts_labels.updated {
                    " · "
                    span title=(item.updated_at) { (updated) }
                }
            }
            @if !detail.tags.is_empty() {
                div class="thread-tags" {
                    @for tag in &detail.tags {
                        a class="tag-chip" href=(format!("/?tag={}", encode_query_value(tag))) {
                            "#" (tag)
                        }
                    }
                }
            }
        }

        article class="thread-body" {
            @if body_segments.is_empty() {
                p class="thread-body-empty" { "No description provided." }
            } @else {
                (render_segments(body_segments))
            }
        }

        @if !detail.commit_links.is_empty() {
            section class="section-block" aria-labelledby="commits-heading" {
                h2 id="commits-heading" class="section-heading" { "Commit Links" }
                ul class="commit-list" {
                    @for link in &detail.commit_links {
                        @let (action_label, action_class) = match link.action {
                            CommitAction::Refs => ("Refs", "commit-badge commit-badge-refs"),
                            CommitAction::Fixes => ("Fixes", "commit-badge commit-badge-fixes"),
                        };
                        @let rel_date = format_relative_time(&link.created_at, now);
                        li class="commit-item" {
                            span class=(action_class) { (action_label) }
                            span class="commit-sha" { (short_sha(&link.commit_sha, 7)) }
                            span class="commit-summary" { (link.summary) }
                            span class="commit-meta" {
                                (link.author) " · " span title=(link.created_at) { (rel_date) }
                            }
                        }
                    }
                }
            }
        }

        @if !comments.is_empty() {
            section class="section-block" aria-labelledby="comments-heading" {
                h2 id="comments-heading" class="section-heading" {
                    @if comments.len() == 1 {
                        "1 Comment"
                    } @else {
                        (comments.len()) " Comments"
                    }
                }
                div class="comments-stream" {
                    @for comment in comments {
                        @let rel_time = format_relative_time(&comment.created_at, now);
                        article class="comment-card" {
                            header class="comment-header" {
                                span class="comment-author" { (comment.author) }
                                "·"
                                span title=(comment.created_at) { (rel_time) }
                            }
                            (render_segments(&comment.segments))
                        }
                    }
                }
            }
        }
    };

    page_shell(&title, Some(&crumb), content)
}

pub fn not_found_page(message: &str) -> Html {
    let content = html! {
        div class="empty-state" {
            h1 class="thread-title" { "404 — Not Found" }
            p { (message) }
            a class="reset-link" href="/" { "← Back to list" }
        }
    };
    page_shell("Not Found — lore", Some("404"), content)
}

pub fn internal_error_page() -> Html {
    let content = html! {
        div class="empty-state" {
            h1 class="thread-title" { "500 — Server Error" }
            p { "Unable to load data right now." }
            a class="reset-link" href="/" { "← Back to list" }
        }
    };
    page_shell("Server Error — lore", Some("error"), content)
}
