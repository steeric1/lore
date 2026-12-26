//! Read-only HTTP route handlers for `lore-web`.

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use lore_protocol::{CodeRef, ListItemsFilter, normalize_tag, validate_repo_name};
use lore_server::db::{ItemPage, ReadOnlyStore};
use lore_server::error::ServerError;
use lore_server::git_ref::check_code_refs_staleness_bare;

use crate::AppState;
use crate::format::short_sha;
use crate::markdown::{
    BodySegment, highlight_code_ref_lines, render_markdown_safe, split_body_segments,
};
use crate::query::{ListParams, RawItemQuery, RawListQuery, sanitize_back_url};
use crate::templates::{self, RenderedComment, RenderedSegment};

/// Default number of items per page on the List View.
pub const PAGE_SIZE: u32 = 25;

const EMBEDDED_CSS: &str = include_str!("../static/style.css");

fn empty_page(page: u32) -> ItemPage {
    ItemPage {
        items: Vec::new(),
        total_count: 0,
        page: page.max(1),
        page_size: PAGE_SIZE,
    }
}

fn render_body_segments(
    body: &str,
    code_refs: &[CodeRef],
    stale_badges: &HashMap<i64, String>,
) -> Vec<RenderedSegment> {
    split_body_segments(body, code_refs)
        .into_iter()
        .filter_map(|seg| match seg {
            BodySegment::Markdown(md) => {
                let html = render_markdown_safe(&md);
                (!html.is_empty()).then_some(RenderedSegment::MarkdownHtml(html))
            }
            BodySegment::CodeRef(code_ref) => Some(RenderedSegment::CodeRef {
                path: code_ref.path.clone(),
                start_line: code_ref.start_line,
                end_line: code_ref.end_line,
                short_sha: short_sha(&code_ref.commit_sha, 7).to_string(),
                stale_badge: stale_badges.get(&code_ref.id).cloned(),
                lines: highlight_code_ref_lines(code_ref),
            }),
        })
        .collect()
}

/// `GET /` — Mobile-first filterable, searchable, paginated List View.
pub async fn list_items(
    State(state): State<AppState>,
    Query(raw): Query<RawListQuery>,
) -> Response {
    let params = ListParams::from_raw(raw);
    let params_for_query = params.clone();
    let db_path = state.db_path().to_path_buf();

    let result =
        tokio::task::spawn_blocking(move || -> Result<(Vec<String>, ItemPage), ServerError> {
            let store = ReadOnlyStore::open(&db_path)?;
            let repos = store.list_repos()?;

            let repo = match &params_for_query.repo {
                Some(r) => match validate_repo_name(r) {
                    Ok(valid) => Some(valid),
                    Err(_) => return Ok((repos, empty_page(params_for_query.page))),
                },
                None => None,
            };
            let tag = match &params_for_query.tag {
                Some(t) => match normalize_tag(t) {
                    Ok(valid) => Some(valid),
                    Err(_) => return Ok((repos, empty_page(params_for_query.page))),
                },
                None => None,
            };

            let filter = ListItemsFilter {
                repo,
                status: params_for_query.status.to_item_status(),
                kind: params_for_query.kind.to_item_kind(),
                tag,
                search: params_for_query.q.clone(),
                limit: None,
            };
            let page = store.list_items_page(&filter, params_for_query.page, PAGE_SIZE)?;
            Ok((repos, page))
        })
        .await;

    match result {
        Ok(Ok((repos, page))) => {
            templates::list_page(&params, &repos, &page, Utc::now()).into_response()
        }
        Ok(Err(err)) => {
            eprintln!("lore-web: list_items error: {err}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                templates::internal_error_page(),
            )
                .into_response()
        }
        Err(err) => {
            eprintln!("lore-web: list_items task panicked: {err}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                templates::internal_error_page(),
            )
                .into_response()
        }
    }
}

/// `GET /items/{id}` — Thread View with sanitized Markdown, `@ref` code cards, and commit links.
pub async fn get_item(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    Query(raw_query): Query<RawItemQuery>,
) -> Response {
    let Ok(id) = raw_id.parse::<i64>() else {
        return (
            StatusCode::NOT_FOUND,
            templates::not_found_page("Item not found."),
        )
            .into_response();
    };
    let back_url = sanitize_back_url(raw_query.back.as_deref());
    let db_path = state.db_path().to_path_buf();
    let repos_dir = state.repos_dir().map(std::path::Path::to_path_buf);

    let result = tokio::task::spawn_blocking(move || {
        let store = ReadOnlyStore::open(&db_path)?;
        let detail = store.get_item(id)?;

        let stale_badges = if let Some(dir) = &repos_dir {
            let mut all_refs = Vec::with_capacity(detail.code_refs.len());
            all_refs.extend(detail.code_refs.iter().cloned());
            for c in &detail.comments {
                all_refs.extend(c.code_refs.iter().cloned());
            }
            check_code_refs_staleness_bare(dir, &detail.item.repo, &all_refs)
        } else {
            HashMap::new()
        };

        let body_segments =
            render_body_segments(&detail.item.body, &detail.code_refs, &stale_badges);
        let comments: Vec<RenderedComment> = detail
            .comments
            .iter()
            .map(|c| RenderedComment {
                author: c.comment.author.clone(),
                created_at: c.comment.created_at.clone(),
                segments: render_body_segments(&c.comment.body, &c.code_refs, &stale_badges),
            })
            .collect();

        Ok::<_, ServerError>((detail, body_segments, comments))
    })
    .await;

    match result {
        Ok(Ok((detail, body_segments, comments))) => {
            templates::thread_page(&detail, &body_segments, &comments, &back_url, Utc::now())
                .into_response()
        }
        Ok(Err(ServerError::NotFound(_))) => (
            StatusCode::NOT_FOUND,
            templates::not_found_page(&format!("Item #{id} was not found.")),
        )
            .into_response(),
        Ok(Err(err)) => {
            eprintln!("lore-web: get_item #{id} error: {err}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                templates::internal_error_page(),
            )
                .into_response()
        }
        Err(err) => {
            eprintln!("lore-web: get_item #{id} task panicked: {err}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                templates::internal_error_page(),
            )
                .into_response()
        }
    }
}

/// `GET /style.css` — Single embedded stylesheet matching `DESIGN.md`.
pub async fn style_css() -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=300"),
        ],
        EMBEDDED_CSS,
    )
        .into_response()
}

/// `GET /healthz` — Lightweight read-only SQLite connectivity probe.
pub async fn healthz(State(state): State<AppState>) -> Response {
    let db_path = state.db_path().to_path_buf();
    let result = tokio::task::spawn_blocking(move || {
        let store = ReadOnlyStore::open(&db_path)?;
        store.check_health()
    })
    .await;

    match result {
        Ok(Ok(())) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "ok\n",
        )
            .into_response(),
        Ok(Err(err)) => {
            eprintln!("lore-web: healthz error: {err}");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                "unavailable\n",
            )
                .into_response()
        }
        Err(err) => {
            eprintln!("lore-web: healthz task panicked: {err}");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                "unavailable\n",
            )
                .into_response()
        }
    }
}

/// Fallback handler for unknown paths.
pub async fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        templates::not_found_page("Page not found."),
    )
        .into_response()
}
