use std::path::Path;
use std::process::Command;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use lore_protocol::{CommitAction, ItemKind, ItemStatus};
use lore_server::db::{CommitLinkIngest, Store};
use lore_server::git_ref::ResolvedCodeRef;
use lore_web::{AppState, CSP_HEADER_VALUE, build_router};
use tempfile::TempDir;
use tower::ServiceExt;

async fn send(
    app: axum::Router,
    method: Method,
    uri: &str,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("build request");
    let resp: Response = app.oneshot(req).await.expect("oneshot");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("collect")
        .to_bytes();
    let body = String::from_utf8(bytes.to_vec()).expect("utf8 body");
    (status, headers, body)
}

fn assert_security_headers(headers: &axum::http::HeaderMap) {
    assert_eq!(
        headers
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        headers.get("referrer-policy").and_then(|v| v.to_str().ok()),
        Some("no-referrer")
    );
    assert_eq!(
        headers
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok()),
        Some(CSP_HEADER_VALUE)
    );
}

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

fn new_db() -> (TempDir, std::path::PathBuf, Store) {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("lore.db");
    let store = Store::open(&db_path).expect("open store");
    (dir, db_path, store)
}

#[tokio::test]
async fn list_view_filtering_search_malformed_fts_and_pagination() {
    let (_dir, db_path, mut store) = new_db();

    let open_issue = store
        .create_item(
            "alice",
            "billing",
            ItemKind::Issue,
            "Retry backoff loop",
            "Details about exponential retry",
            Some("feat/retry"),
            Some("111111122222"),
            &["bug".to_string(), "backend".to_string()],
            &[ResolvedCodeRef {
                ref_key: "src/sync.rs:10-12".to_string(),
                commit_sha: "abcdef1234567890".to_string(),
                path: "src/sync.rs".to_string(),
                start_line: 10,
                end_line: 12,
                highlight_line: None,
                content: "fn unique_snippet_needle() {}".to_string(),
            }],
        )
        .expect("open issue");

    let open_disc = store
        .create_item(
            "bob",
            "core",
            ItemKind::Discussion,
            "Cache design notes",
            "Should we use LRU?",
            None,
            None,
            &["design".to_string()],
            &[],
        )
        .expect("open disc");

    let closed_issue = store
        .create_item(
            "carol",
            "billing",
            ItemKind::Issue,
            "Resolved typo",
            "Old typo fixed",
            None,
            None,
            &["docs".to_string()],
            &[],
        )
        .expect("closed issue");
    store
        .set_item_status(closed_issue.item.id, ItemStatus::Closed)
        .expect("close item");

    let app = build_router(AppState::new(db_path.clone(), None));

    // Default status=open excludes closed items.
    let (status, headers, body) = send(app.clone(), Method::GET, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers);
    assert!(body.contains("Retry backoff loop"));
    assert!(body.contains("Cache design notes"));
    assert!(!body.contains("Resolved typo"));

    // status=closed shows only closed items.
    let (status, _, body) = send(app.clone(), Method::GET, "/?status=closed").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Resolved typo"));
    assert!(!body.contains("Retry backoff loop"));

    // status=all shows everything.
    let (status, _, body) = send(app.clone(), Method::GET, "/?status=all").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Retry backoff loop"));
    assert!(body.contains("Cache design notes"));
    assert!(body.contains("Resolved typo"));
    assert!(body.contains("is-closed"));

    // Combined repo + kind + tag filter preserves active filters in hidden inputs and links.
    let (status, _, body) = send(
        app.clone(),
        Method::GET,
        "/?repo=billing&kind=issue&tag=bug&status=all",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Retry backoff loop"));
    assert!(!body.contains("Cache design notes"));
    assert!(!body.contains("Resolved typo"));
    assert!(body.contains("name=\"repo\" value=\"billing\""));
    assert!(body.contains("name=\"kind\" value=\"issue\""));
    assert!(body.contains("name=\"tag\" value=\"bug\""));
    assert!(body.contains("name=\"status\" value=\"all\""));
    assert!(body.contains(&format!("href=\"/items/{}?back=", open_issue.item.id)));

    // FTS5 search matches @ref snippet text.
    let (status, _, body) = send(app.clone(), Method::GET, "/?q=unique_snippet_needle").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Retry backoff loop"));
    assert!(!body.contains("Cache design notes"));

    // Malformed FTS5 queries never return 500.
    for bad_q in [
        "%22unclosed",
        "AND",
        "OR%20NOT",
        "---",
        "foo%3Abar",
        "%22%22%20!!!",
    ] {
        let uri = format!("/?q={bad_q}");
        let (status, _, _) = send(app.clone(), Method::GET, &uri).await;
        assert_eq!(status, StatusCode::OK, "query {uri} should not 500");
    }

    // Invalid repo/tag query values return 200 empty state, not 500.
    let (status, _, body) = send(app.clone(), Method::GET, "/?repo=bad%2Fname&tag=a%20b").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("No items match the current filters."));

    // Seed enough open items to test pagination (> 25).
    for i in 0..26 {
        store
            .create_item(
                "alice",
                "core",
                ItemKind::Issue,
                &format!("Bulk item {i:02}"),
                "pagination test",
                None,
                None,
                &[],
                &[],
            )
            .expect("bulk item");
    }
    let _ = open_disc;

    let (status, _, body_p1) = send(app.clone(), Method::GET, "/?repo=core&page=1").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body_p1.contains("Page 1 of 2"));
    assert!(body_p1.contains("href=\"/?repo=core&amp;page=2\""));
    assert!(body_p1.contains("Next →"));

    let (status, _, body_p2) = send(app.clone(), Method::GET, "/?repo=core&page=2").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body_p2.contains("Page 2 of 2"));
    assert!(body_p2.contains("href=\"/?repo=core\""));
    assert!(body_p2.contains("← Previous"));
}

#[tokio::test]
async fn thread_view_timestamps_refs_staleness_commits_comments_and_404() {
    let (dir, db_path, mut store) = new_db();
    let repos_dir = dir.path().join("repos");
    let bare_repo = repos_dir.join("billing.git");
    let work_dir = dir.path().join("work");
    std::fs::create_dir_all(&bare_repo).unwrap();
    std::fs::create_dir_all(&work_dir).unwrap();

    git(&bare_repo, &["init", "--bare"]);
    git(&work_dir, &["init"]);
    git(
        &work_dir,
        &["remote", "add", "origin", bare_repo.to_str().unwrap()],
    );
    std::fs::create_dir_all(work_dir.join("src")).unwrap();
    std::fs::write(work_dir.join("src/sync.rs"), "let a = 1;\nlet b = 2;\n").unwrap();
    std::fs::write(work_dir.join("src/keep.rs"), "fn stable() {}\n").unwrap();
    git(&work_dir, &["add", "."]);
    git(&work_dir, &["commit", "-m", "v1"]);
    git(&work_dir, &["push", "origin", "HEAD:main"]);
    git(&bare_repo, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    let v1 = git(&work_dir, &["rev-parse", "HEAD"]);
    let v1_short = &v1[..7];

    // Modify src/sync.rs in v2 so only that ref is stale.
    std::fs::write(work_dir.join("src/sync.rs"), "let a = 99;\nlet b = 2;\n").unwrap();
    git(&work_dir, &["add", "src/sync.rs"]);
    git(&work_dir, &["commit", "-m", "v2"]);
    git(&work_dir, &["push", "origin", "HEAD:main"]);

    let unupdated = store
        .create_item(
            "alice",
            "billing",
            ItemKind::Issue,
            "Fresh item",
            "Body\n@ref src/sync.rs:1-2\n@ref src/keep.rs:1",
            Some("main"),
            Some(&v1),
            &["retry".to_string(), "ops".to_string()],
            &[
                ResolvedCodeRef {
                    ref_key: "src/sync.rs:1-2".to_string(),
                    commit_sha: v1.clone(),
                    path: "src/sync.rs".to_string(),
                    start_line: 1,
                    end_line: 2,
                    highlight_line: Some(2),
                    content: "let a = 1;\nlet b = 2;".to_string(),
                },
                ResolvedCodeRef {
                    ref_key: "src/keep.rs:1".to_string(),
                    commit_sha: v1.clone(),
                    path: "src/keep.rs".to_string(),
                    start_line: 1,
                    end_line: 1,
                    highlight_line: None,
                    content: "fn stable() {}".to_string(),
                },
            ],
        )
        .expect("create unupdated");

    // Set created_at == updated_at explicitly to test created-only rendering.
    let created_ts = "2020-01-01T10:00:00.000000Z";
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute(
        "UPDATE items SET created_at = ?1, updated_at = ?1 WHERE id = ?2",
        rusqlite::params![created_ts, unupdated.item.id],
    )
    .unwrap();

    // Created-only item with back param, stale & clean @ref cards, tag chips.
    let app_with_repos = build_router(AppState::new(db_path.clone(), Some(repos_dir)));
    let (status, headers, body) = send(
        app_with_repos.clone(),
        Method::GET,
        &format!(
            "/items/{}?back=%2F%3Fstatus%3Dall%26repo%3Dbilling",
            unupdated.item.id
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers);
    assert!(body.contains("href=\"/?status=all&amp;repo=billing\""));
    assert!(body.contains("← Back to list"));
    assert!(body.contains(&format!("title=\"{created_ts}\"")));
    assert!(body.contains("created 2020-01-01"));
    assert!(
        !body.contains("· updated "),
        "unupdated item must not show updated label: {body}"
    );
    assert!(body.contains("src/sync.rs:1-2"));
    assert!(body.contains(&format!("@{v1_short}")));
    assert!(body.contains(&format!("changed since {v1_short}")));
    assert!(body.contains("class=\"code-line is-highlight\""));
    assert!(body.contains("class=\"line-no\""));
    assert!(body.contains("<span style=\"color:#"));
    assert!(body.contains("href=\"/?tag=retry\""));
    assert!(body.contains("href=\"/?tag=ops\""));

    // Unsafe external back link falls back to "/".
    let (status, _, body_bad_back) = send(
        app_with_repos.clone(),
        Method::GET,
        &format!("/items/{}?back=https%3A%2F%2Fevil.com", unupdated.item.id),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body_bad_back.contains("class=\"back-link\" href=\"/\""));

    // Without --repos-dir, staleness badge is omitted.
    let app_no_repos = build_router(AppState::new(db_path.clone(), None));
    let (_, _, body_no_repos) = send(
        app_no_repos,
        Method::GET,
        &format!("/items/{}", unupdated.item.id),
    )
    .await;
    assert!(!body_no_repos.contains("changed since"));

    // Updated item with comment & commit links renders both timestamps and sections.
    let updated = store
        .create_item(
            "bob",
            "billing",
            ItemKind::Discussion,
            "Follow-up thread",
            "Initial post",
            None,
            None,
            &[],
            &[],
        )
        .expect("create updated");
    store
        .add_comment("carol", updated.item.id, "Looks good to me.", &[])
        .expect("add comment");
    store
        .ingest_commit_links(
            "billing",
            &[
                CommitLinkIngest {
                    item_id: updated.item.id,
                    commit_sha: "deadbeef1234567890".to_string(),
                    author: "dave".to_string(),
                    summary: "Refs #2 intermediate cleanup".to_string(),
                    action: CommitAction::Refs,
                },
                CommitLinkIngest {
                    item_id: updated.item.id,
                    commit_sha: "cafebabe9876543210".to_string(),
                    author: "eve".to_string(),
                    summary: "Fixes #2 complete fix".to_string(),
                    action: CommitAction::Fixes,
                },
            ],
        )
        .expect("ingest commits");
    let updated_ts = "2020-02-15T10:00:00.000000Z";
    conn.execute(
        "UPDATE items SET created_at = ?1, updated_at = ?2 WHERE id = ?3",
        rusqlite::params![created_ts, updated_ts, updated.item.id],
    )
    .unwrap();

    let (status, _, body_upd) = send(
        app_with_repos.clone(),
        Method::GET,
        &format!("/items/{}", updated.item.id),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body_upd.contains("created 2020-01-01"));
    assert!(body_upd.contains("updated 2020-02-15"));
    assert!(body_upd.contains(&format!("title=\"{updated_ts}\"")));
    assert!(body_upd.contains("Refs"));
    assert!(body_upd.contains("deadbee"));
    assert!(body_upd.contains("Fixes"));
    assert!(body_upd.contains("cafebab"));
    assert!(body_upd.contains("Looks good to me."));
    assert!(body_upd.contains("carol"));

    // Missing & non-numeric IDs return 404 HTML page with security headers.
    for missing in ["/items/99999", "/items/not-a-number"] {
        let (status, headers, body) = send(app_with_repos.clone(), Method::GET, missing).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_security_headers(&headers);
        assert!(body.contains("404 — Not Found"));
    }
}

#[tokio::test]
async fn xss_payloads_are_sanitized_and_escaped() {
    let (_dir, db_path, mut store) = new_db();
    let payload =
        "<script>alert(1)</script>\n\n<img src=x onerror=alert(1)>\n\n[click](javascript:alert(1))";

    let item = store
        .create_item(
            "mallory",
            "billing",
            ItemKind::Issue,
            "<script>alert('title')</script>",
            payload,
            None,
            None,
            &[],
            &[ResolvedCodeRef {
                ref_key: "src/xss.rs:1".to_string(),
                commit_sha: "abcdef123456".to_string(),
                path: "src/xss.rs".to_string(),
                start_line: 1,
                end_line: 1,
                highlight_line: Some(1),
                content: "let s = \"<script>alert(1)</script>\";".to_string(),
            }],
        )
        .expect("create xss item");
    store
        .add_comment("mallory", item.item.id, payload, &[])
        .expect("create xss comment");

    let app = build_router(AppState::new(db_path, None));

    let (status, _, list_html) = send(app.clone(), Method::GET, "/").await;
    assert_eq!(status, StatusCode::OK);
    let list_lower = list_html.to_ascii_lowercase();
    assert!(!list_lower.contains("<script"));
    assert!(!list_lower.contains("onerror="));

    let (status, _, thread_html) =
        send(app, Method::GET, &format!("/items/{}", item.item.id)).await;
    assert_eq!(status, StatusCode::OK);
    let lower = thread_html.to_ascii_lowercase();
    assert!(
        !lower.contains("<script"),
        "script tag leaked: {thread_html}"
    );
    assert!(!lower.contains("<img"), "img tag leaked: {thread_html}");
    assert!(!lower.contains("onerror="), "onerror leaked: {thread_html}");
    assert!(
        !lower.contains("javascript:"),
        "javascript: link leaked: {thread_html}"
    );
    assert!(thread_html.contains("click"));
}

#[tokio::test]
async fn methods_css_healthz_headers_and_concurrent_wal_writer() {
    let (_dir, db_path, mut store) = new_db();
    let app = build_router(AppState::new(db_path, None));

    // Mutating methods must be rejected with 405 Method Not Allowed.
    for method in [Method::POST, Method::PUT, Method::DELETE] {
        let (status, headers, _) = send(app.clone(), method.clone(), "/").await;
        assert_eq!(
            status,
            StatusCode::METHOD_NOT_ALLOWED,
            "{method} / must return 405"
        );
        assert_security_headers(&headers);
    }

    // HEAD / returns 200 OK.
    let (status, headers, body) = send(app.clone(), Method::HEAD, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers);
    assert!(body.is_empty());

    // GET /style.css serves embedded CSS with DESIGN.md tokens.
    let (status, headers, css) = send(app.clone(), Method::GET, "/style.css").await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers);
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ct.starts_with("text/css"), "unexpected content-type: {ct}");
    assert!(css.contains("--bg: #16181a"));
    assert!(css.contains("--accent: #4fd1c5"));
    assert!(css.contains("@media (prefers-color-scheme: light)"));
    assert!(css.contains("font-size: 16px"));
    assert!(css.contains("min-height: 44px"));

    // GET /healthz succeeds.
    let (status, headers, body) = send(app.clone(), Method::GET, "/healthz").await;
    assert_eq!(status, StatusCode::OK);
    assert_security_headers(&headers);
    assert_eq!(body, "ok\n");

    // Concurrent WAL writer keeps inserting while web app serves read-only.
    store
        .create_item(
            "alice",
            "billing",
            ItemKind::Issue,
            "Live WAL write visible",
            "written while writer stays open",
            None,
            None,
            &[],
            &[],
        )
        .expect("live insert");
    let (status, _, body) = send(app, Method::GET, "/").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("Live WAL write visible"));
}
