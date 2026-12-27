mod common;

use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use chrono::{DateTime, Utc};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use lore_client::config::TransportTarget;
use lore_client::git::GitContext;
use lore_client::transport::{CreateItemParams, SshClient};
use lore_client::tui::highlight::ThreadRenderCache;
use lore_client::tui::render::{draw, draw_at};
use lore_client::tui::state::{App, ConnectionState, DisconnectPhase, View};
use lore_client::tui::worker::{
    DisconnectSource, LoadTarget, MutationKind, TuiWorker, WorkerEvent, WorkerRequest,
};
use lore_protocol::{
    CodeRef, Comment, CommentDetail, CommitAction, CommitLink, Item, ItemKind, ItemStatus,
    ItemSummary, ListItemsFilter, ThreadDetail,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier};
use tempfile::TempDir;

fn fixed_now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn sample_git_ctx() -> GitContext {
    GitContext {
        repo_root: PathBuf::from("/tmp/fake-billing"),
        repo_name: "billing".to_string(),
        branch: Some("feat/retry".to_string()),
        short_sha: Some("9f4a21c01234".to_string()),
        full_sha: Some("9f4a21c01234567890abcdef1234567890abcdef".to_string()),
    }
}

fn sample_items() -> Vec<ItemSummary> {
    vec![
        ItemSummary {
            id: 42,
            repo: "billing".to_string(),
            kind: ItemKind::Issue,
            status: ItemStatus::Open,
            pinned: true,
            title: "Retry loop drops backoff".to_string(),
            author: "alice".to_string(),
            branch: Some("feat/retry".to_string()),
            commit_sha: Some("9f4a21c01234".to_string()),
            tags: vec!["bug".to_string(), "ops".to_string()],
            comment_count: 2,
            created_at: "2026-12-25T10:00:00Z".to_string(),
            updated_at: "2026-12-25T11:30:00Z".to_string(),
        },
        ItemSummary {
            id: 17,
            repo: "billing".to_string(),
            kind: ItemKind::Discussion,
            status: ItemStatus::Open,
            pinned: false,
            title: "Queue compaction strategy".to_string(),
            author: "bob".to_string(),
            branch: Some("main".to_string()),
            commit_sha: Some("1234567890ab".to_string()),
            tags: vec!["rfc".to_string()],
            comment_count: 0,
            created_at: "2026-12-25T09:00:00Z".to_string(),
            updated_at: "2026-12-25T10:00:00Z".to_string(),
        },
    ]
}

fn sample_thread_detail() -> ThreadDetail {
    ThreadDetail {
        item: Item {
            id: 42,
            repo: "billing".to_string(),
            kind: ItemKind::Issue,
            status: ItemStatus::Open,
            pinned: true,
            title: "Retry loop drops backoff".to_string(),
            body: "# Root cause\n\n- Backoff resets on timeout\n\n@ref src/sync.rs:11\n\nTrailing note."
                .to_string(),
            author: "alice".to_string(),
            branch: Some("feat/retry".to_string()),
            commit_sha: Some("9f4a21c01234".to_string()),
            created_at: "2026-12-25T10:00:00Z".to_string(),
            updated_at: "2026-12-25T11:30:00Z".to_string(),
        },
        tags: vec!["bug".to_string(), "ops".to_string()],
        code_refs: vec![CodeRef {
            id: 1,
            item_id: 42,
            comment_id: None,
            ref_key: "src/sync.rs:11".to_string(),
            commit_sha: "9f4a21c01234567890abcdef".to_string(),
            path: "src/sync.rs".to_string(),
            start_line: 10,
            end_line: 13,
            highlight_line: Some(11),
            content: "fn retry() {\n    backoff = 0;\n    sleep(backoff);\n}".to_string(),
        }],
        comments: vec![CommentDetail {
            comment: Comment {
                id: 10,
                item_id: 42,
                author: "bob".to_string(),
                body: "Good catch, reproducing now.".to_string(),
                created_at: "2026-12-25T11:00:00Z".to_string(),
                updated_at: "2026-12-25T11:00:00Z".to_string(),
            },
            code_refs: vec![],
        }],
        commit_links: vec![CommitLink {
            id: 20,
            item_id: 42,
            repo: "billing".to_string(),
            commit_sha: "deadbeef12345678".to_string(),
            author: "carol".to_string(),
            summary: "Fixes #42".to_string(),
            action: CommitAction::Fixes,
            created_at: "2026-12-25T11:20:00Z".to_string(),
        }],
    }
}

fn render_to_buffer_and_cursor(
    app: &mut App,
    cache: &mut ThreadRenderCache,
    width: u16,
    height: u16,
) -> (Buffer, ratatui::layout::Position) {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("create TestBackend terminal");
    terminal
        .draw(|frame| draw(frame, app, cache, fixed_now()))
        .expect("draw frame");
    let cursor = terminal.get_cursor_position().expect("cursor position");
    (terminal.backend().buffer().clone(), cursor)
}

fn render_to_buffer(
    app: &mut App,
    cache: &mut ThreadRenderCache,
    width: u16,
    height: u16,
) -> Buffer {
    render_to_buffer_and_cursor(app, cache, width, height).0
}

fn buffer_text(buf: &Buffer) -> String {
    let mut out = String::new();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[test]
fn list_view_narrow_and_wide_split_and_disconnected_banner() {
    let mut app = App::new(Some(sample_git_ctx()), None);
    let mut cache = ThreadRenderCache::default();

    let _ = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let list_seq = match app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    })[0]
    {
        WorkerRequest::ListItems { seq, .. } => seq,
        _ => unreachable!(),
    };
    let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
        seq: list_seq,
        items: sample_items(),
    });

    // Narrow 80x24: single pane, no preview.
    let narrow_buf = render_to_buffer(&mut app, &mut cache, 80, 24);
    let narrow_text = buffer_text(&narrow_buf);
    assert!(narrow_text.contains("repo: billing"));
    assert!(narrow_text.contains("open"));
    assert!(narrow_text.contains("2 items"));
    assert!(narrow_text.contains("alice"));
    assert!(narrow_text.contains("* #42"));
    assert!(narrow_text.contains("ISS"));
    assert!(narrow_text.contains("DISC"));
    assert!(narrow_text.contains("Retry loop drops backoff"));
    assert!(narrow_text.contains("30m ago"));
    assert!(narrow_text.contains("j/k:nav"));
    assert!(!narrow_text.contains("Preview — Enter to open"));

    // Wide 140x36: split pane with Thread Preview.
    let resize_reqs = app.on_resize(140);
    let preview_seq = match resize_reqs[0] {
        WorkerRequest::GetItem {
            seq,
            target: LoadTarget::PreviewPane,
            ..
        } => seq,
        ref other => panic!("expected preview fetch, got {other:?}"),
    };
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: preview_seq,
        target: LoadTarget::PreviewPane,
        detail: sample_thread_detail(),
    });

    let wide_buf = render_to_buffer(&mut app, &mut cache, 140, 36);
    let wide_text = buffer_text(&wide_buf);
    assert!(wide_text.contains("Preview — Enter to open"));
    assert!(!wide_text.contains("Preview #42"));
    assert!(wide_text.contains("src/sync.rs:10-13"));
    assert!(wide_text.contains("backoff = 0;"));

    // Disconnected state shows red backoff banner while keeping list items visible.
    let _ = app.handle_worker_event(WorkerEvent::Disconnected {
        message: "connection closed".into(),
        timed_out: false,
        source: DisconnectSource::Read,
    });
    let disc_buf = render_to_buffer(&mut app, &mut cache, 140, 36);
    let disc_text = buffer_text(&disc_buf);
    assert!(disc_text.contains("Disconnected — retry 1/5 in"));
    assert!(disc_text.contains("Retry loop drops backoff"));
}

#[test]
fn thread_view_markdown_code_ref_focus_and_overlays() {
    let mut app = App::new(Some(sample_git_ctx()), Some(42));
    let mut cache = ThreadRenderCache::default();

    let init_reqs = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let thread_seq = init_reqs
        .iter()
        .find_map(|r| match r {
            WorkerRequest::GetItem {
                seq,
                target: LoadTarget::ThreadView,
                ..
            } => Some(*seq),
            _ => None,
        })
        .expect("thread fetch");
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: thread_seq,
        target: LoadTarget::ThreadView,
        detail: sample_thread_detail(),
    });

    let buf = render_to_buffer(&mut app, &mut cache, 100, 36);
    let text = buffer_text(&buf);
    assert!(text.contains("#42 Retry loop drops backoff"));
    assert!(text.contains("*pinned"));
    assert!(text.contains("feat/retry"));
    assert!(text.contains("Root cause"));
    assert!(text.contains("src/sync.rs:10-13"));
    assert!(text.contains("11 >"));
    assert!(text.contains("Good catch, reproducing now."));
    assert!(text.contains("deadbee"));
    assert!(text.contains("Fixes #42"));

    // Cycle focus onto the @ref card with `]` and check yellow border marker appears.
    let _ = app.handle_key(key(KeyCode::Char(']')));
    let focused_buf = render_to_buffer(&mut app, &mut cache, 100, 36);
    let focused_text = buffer_text(&focused_buf);
    assert!(focused_text.contains("▶ src/sync.rs:10-13"));
    let has_yellow_border = (0..focused_buf.area.height).any(|y| {
        (0..focused_buf.area.width).any(|x| {
            let cell = &focused_buf[(x, y)];
            cell.symbol() == "┌" && cell.fg == Color::Yellow
        })
    });
    assert!(
        has_yellow_border,
        "focused @ref card should have yellow border"
    );

    // Help overlay renders and dismisses cleanly.
    let _ = app.handle_key(key(KeyCode::Char('?')));
    let help_buf = render_to_buffer(&mut app, &mut cache, 80, 24);
    let help_text = buffer_text(&help_buf);
    assert!(help_text.contains("Keybindings"));
    assert!(help_text.contains("Global"));
    assert!(help_text.contains("List View"));
    assert!(help_text.contains("Thread View"));
    let _ = app.handle_key(key(KeyCode::Esc));
    assert!(!app.show_help);

    // Search input bar from List View.
    let _ = app.handle_key(key(KeyCode::Char('q')));
    assert_eq!(app.view, View::List);
    let _ = app.handle_key(key(KeyCode::Char('/')));
    for ch in "backoff".chars() {
        let _ = app.handle_key(key(KeyCode::Char(ch)));
    }
    let search_buf = render_to_buffer(&mut app, &mut cache, 80, 24);
    assert!(buffer_text(&search_buf).contains("Search: backoff"));
    let reqs = app.handle_key(key(KeyCode::Enter));
    assert!(matches!(
        reqs.as_slice(),
        [WorkerRequest::ListItems { filter, .. }] if filter.search.as_deref() == Some("backoff")
    ));
}

#[test]
fn worker_round_trips_against_local_lored_and_reconnects() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("lore.db");
    let lored = common::lored_bin();
    assert!(
        lored.exists(),
        "lored binary not found at '{}'",
        lored.display()
    );

    // Seed one issue via SshClient.
    let mut seed_cmd = Command::new(lored);
    seed_cmd.arg("--db").arg(&db_path).args(["--user", "alice"]);
    let mut seeder = SshClient::connect_with_command(seed_cmd).expect("seed connect");
    let created = seeder
        .create_item(CreateItemParams {
            repo: "billing".into(),
            kind: ItemKind::Issue,
            title: "Worker FTS target".into(),
            body: "Unique token: zzyzx_backoff".into(),
            branch: Some("main".into()),
            commit_sha: Some("abcdef123456".into()),
            tags: vec!["api".into()],
            code_refs: vec![],
        })
        .expect("create item");
    drop(seeder);

    let target = TransportTarget::LocalCommand {
        program: lored.to_string_lossy().into_owned(),
        args: vec![
            "--db".into(),
            db_path.to_string_lossy().into_owned(),
            "--user".into(),
            "bob".into(),
        ],
    };

    let worker = TuiWorker::spawn(target);
    let timeout = Duration::from_secs(5);

    match worker.recv_timeout(timeout).expect("Connected event") {
        WorkerEvent::Connected { user, .. } => assert_eq!(user, "bob"),
        other => panic!("expected Connected, got {other:?}"),
    }

    // ListItems + FTS5 search.
    worker.send(WorkerRequest::ListItems {
        seq: 1,
        filter: ListItemsFilter {
            repo: Some("billing".into()),
            status: Some(ItemStatus::Open),
            search: Some("zzyzx_backoff".into()),
            ..ListItemsFilter::default()
        },
    });
    match worker.recv_timeout(timeout).expect("ItemsLoaded") {
        WorkerEvent::ItemsLoaded { seq: 1, items } => {
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].id, created.item.id);
        }
        other => panic!("expected ItemsLoaded, got {other:?}"),
    }

    // GetItem.
    worker.send(WorkerRequest::GetItem {
        seq: 2,
        id: created.item.id,
        target: LoadTarget::ThreadView,
    });
    match worker.recv_timeout(timeout).expect("ItemLoaded") {
        WorkerEvent::ItemLoaded { seq: 2, detail, .. } => {
            assert_eq!(detail.item.title, "Worker FTS target");
        }
        other => panic!("expected ItemLoaded, got {other:?}"),
    }

    // Mutations: pin, tag edit, close.
    worker.send(WorkerRequest::SetItemPinned {
        seq: 3,
        id: created.item.id,
        pinned: true,
    });
    match worker.recv_timeout(timeout).expect("ItemMutated pin") {
        WorkerEvent::ItemMutated {
            action: MutationKind::Pinned(true),
            detail,
            ..
        } => assert!(detail.item.pinned),
        other => panic!("expected pin mutation, got {other:?}"),
    }

    worker.send(WorkerRequest::SetItemTags {
        seq: 4,
        id: created.item.id,
        tags: vec!["ops".into(), "backend".into()],
    });
    match worker.recv_timeout(timeout).expect("ItemMutated tags") {
        WorkerEvent::ItemMutated {
            action: MutationKind::Tags,
            detail,
            ..
        } => assert_eq!(detail.tags, vec!["backend", "ops"]),
        other => panic!("expected tags mutation, got {other:?}"),
    }

    worker.send(WorkerRequest::SetItemStatus {
        seq: 5,
        id: created.item.id,
        status: ItemStatus::Closed,
    });
    match worker.recv_timeout(timeout).expect("ItemMutated status") {
        WorkerEvent::ItemMutated {
            action: MutationKind::Status(ItemStatus::Closed),
            detail,
            ..
        } => assert_eq!(detail.item.status, ItemStatus::Closed),
        other => panic!("expected status mutation, got {other:?}"),
    }

    // Server error keeps connection alive (RequestError, not Disconnected).
    worker.send(WorkerRequest::GetItem {
        seq: 6,
        id: 999_999,
        target: LoadTarget::ThreadView,
    });
    assert!(matches!(
        worker.recv_timeout(timeout).expect("RequestError"),
        WorkerEvent::RequestError { seq: 6, .. }
    ));

    worker.shutdown();

    // Disconnect + Reconnect test using a scripted local NDJSON responder.
    #[cfg(unix)]
    {
        let marker = dir.path().join("reconnect_ok");
        let script = format!(
            r#"read line; if [ -f '{m}' ]; then printf '{{"req_id":1,"type":"hello_ok","server_version":1,"user":"dev"}}\n'; sleep 1; else touch '{m}'; printf '{{"req_id":1,"type":"hello_ok","server_version":1,"user":"dev"}}\n'; exit 0; fi"#,
            m = marker.to_string_lossy()
        );
        let flakey_worker = TuiWorker::spawn(TransportTarget::LocalCommand {
            program: "sh".into(),
            args: vec!["-c".into(), script],
        });

        assert!(matches!(
            flakey_worker
                .recv_timeout(timeout)
                .expect("initial connect"),
            WorkerEvent::Connected { .. }
        ));
        flakey_worker.send(WorkerRequest::ListItems {
            seq: 1,
            filter: ListItemsFilter::default(),
        });
        assert!(matches!(
            flakey_worker
                .recv_timeout(timeout)
                .expect("disconnect on EOF"),
            WorkerEvent::Disconnected { .. }
        ));

        let mut app = App::new(None, None);
        let _ = app.handle_worker_event(WorkerEvent::Disconnected {
            message: "EOF".into(),
            timed_out: false,
            source: DisconnectSource::Read,
        });
        assert!(matches!(
            app.connection,
            ConnectionState::Disconnected { .. }
        ));

        flakey_worker.send(WorkerRequest::Reconnect);
        assert!(matches!(
            flakey_worker.recv_timeout(timeout).expect("reconnected"),
            WorkerEvent::Connected { .. }
        ));
        flakey_worker.shutdown();
    }
}

#[test]
fn render_staleness_badge_edit_picker_and_draft_recovery_narrow_and_wide() {
    use lore_client::tui::state::{DraftKind, EditPickerState, EditTarget, PendingDraft};

    let mut app = App::new(Some(sample_git_ctx()), Some(42));
    let mut cache = ThreadRenderCache::default();
    let _ = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let stale_reqs = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: 1,
        target: LoadTarget::ThreadView,
        detail: sample_thread_detail(),
    });
    let stale_seq = match stale_reqs.as_slice() {
        [WorkerRequest::CheckStaleness { seq, .. }] => *seq,
        other => panic!("expected CheckStaleness, got {other:?}"),
    };
    let mut badges = std::collections::HashMap::new();
    badges.insert(1, "changed since 9f4a21c".to_string());
    let _ = app.handle_worker_event(WorkerEvent::StalenessChecked {
        seq: stale_seq,
        item_id: 42,
        target: LoadTarget::ThreadView,
        badges,
    });

    // Staleness badge rendered on card header (narrow and wide).
    for (w, h) in [(80, 24), (140, 36)] {
        let buf = render_to_buffer(&mut app, &mut cache, w, h);
        let text = buffer_text(&buf);
        assert!(
            text.contains("changed since 9f4a21c"),
            "staleness badge missing at {w}x{h}: {text}"
        );
    }

    // Edit Picker modal rendered on narrow & wide.
    app.edit_picker = Some(EditPickerState {
        targets: vec![
            EditTarget {
                label: "Item #42: Retry loop drops backoff".into(),
                kind: DraftKind::EditItem {
                    item_id: 42,
                    repo: "billing".into(),
                    original_title: "Retry loop drops backoff".into(),
                    original_kind: ItemKind::Issue,
                    original_tags: vec!["bug".into()],
                    original_body: "body".into(),
                },
            },
            EditTarget {
                label: "Comment #10: Good catch".into(),
                kind: DraftKind::EditComment {
                    comment_id: 10,
                    item_id: 42,
                    repo: "billing".into(),
                    original_body: "Good catch".into(),
                },
            },
        ],
        selected: 1,
    });
    for (w, h) in [(80, 24), (140, 36)] {
        let buf = render_to_buffer(&mut app, &mut cache, w, h);
        let text = buffer_text(&buf);
        assert!(text.contains("Select target to edit"));
        assert!(text.contains("Comment #10"));
    }
    app.edit_picker = None;

    // Draft Recovery modal rendered on narrow & wide.
    app.draft_recovery = Some(PendingDraft {
        kind: DraftKind::Reply {
            item_id: 42,
            item_title: "Retry loop drops backoff".into(),
            repo: "billing".into(),
        },
        draft_path: PathBuf::from("/tmp/lore-draft-123.md"),
        error_message: "file not found".into(),
    });
    for (w, h) in [(80, 24), (140, 36)] {
        let buf = render_to_buffer(&mut app, &mut cache, w, h);
        let text = buffer_text(&buf);
        assert!(text.contains("Draft Preserved"));
        assert!(text.contains("/tmp/lore-draft-123.md"));
        assert!(text.contains("file not found"));
    }
}

#[test]
fn worker_slice4_create_update_comments_and_staleness() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("lore.db");
    let repo_dir = dir.path().join("billing");
    std::fs::create_dir_all(&repo_dir).unwrap();

    let run_git = |args: &[&str]| -> String {
        let out = Command::new("git")
            .current_dir(&repo_dir)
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
            .expect("git");
        assert!(out.status.success(), "git {:?} failed", args);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    run_git(&["init"]);
    std::fs::write(repo_dir.join("lib.rs"), "line1\nline2\n").unwrap();
    run_git(&["add", "lib.rs"]);
    run_git(&["commit", "-m", "v1"]);
    let sha1 = run_git(&["rev-parse", "HEAD"]);

    std::fs::write(repo_dir.join("lib.rs"), "CHANGED\nline2\n").unwrap();
    run_git(&["add", "lib.rs"]);
    run_git(&["commit", "-m", "v2"]);

    let lored = common::lored_bin();
    let target = TransportTarget::LocalCommand {
        program: lored.to_string_lossy().into_owned(),
        args: vec![
            "--db".into(),
            db_path.to_string_lossy().into_owned(),
            "--user".into(),
            "alice".into(),
        ],
    };
    let worker = TuiWorker::spawn(target);
    let timeout = Duration::from_secs(5);

    assert!(matches!(
        worker.recv_timeout(timeout).unwrap(),
        WorkerEvent::Connected { .. }
    ));

    // CreateItem.
    worker.send(WorkerRequest::CreateItem {
        seq: 1,
        params: CreateItemParams {
            repo: "billing".into(),
            kind: ItemKind::Issue,
            title: "Created via worker".into(),
            body: "Hello".into(),
            branch: Some("main".into()),
            commit_sha: Some(sha1.clone()),
            tags: vec!["bug".into()],
            code_refs: vec![],
        },
    });
    let item_id = match worker.recv_timeout(timeout).unwrap() {
        WorkerEvent::ItemMutated {
            seq: 1,
            action: MutationKind::Created,
            detail,
        } => detail.item.id,
        other => panic!("expected Created, got {other:?}"),
    };

    // UpdateItem + tags.
    worker.send(WorkerRequest::UpdateItem {
        seq: 2,
        id: item_id,
        title: Some("Edited title".into()),
        body: Some("Edited body".into()),
        kind: Some(ItemKind::Discussion),
        code_refs: None,
        tags: Some(vec!["rfc".into(), "ops".into()]),
    });
    match worker.recv_timeout(timeout).unwrap() {
        WorkerEvent::ItemMutated {
            seq: 2,
            action: MutationKind::EditedItem,
            detail,
        } => {
            assert_eq!(detail.item.title, "Edited title");
            assert_eq!(detail.item.kind, ItemKind::Discussion);
            assert_eq!(detail.tags, vec!["ops", "rfc"]);
        }
        other => panic!("expected EditedItem, got {other:?}"),
    }

    // AddComment.
    worker.send(WorkerRequest::AddComment {
        seq: 3,
        item_id,
        body: "First reply".into(),
        code_refs: vec![],
    });
    let comment_id = match worker.recv_timeout(timeout).unwrap() {
        WorkerEvent::CommentMutated {
            seq: 3,
            action: MutationKind::AddedComment,
            comment,
            ..
        } => comment.comment.id,
        other => panic!("expected AddedComment, got {other:?}"),
    };

    // UpdateComment.
    worker.send(WorkerRequest::UpdateComment {
        seq: 4,
        id: comment_id,
        item_id,
        body: "Updated reply".into(),
        code_refs: None,
    });
    match worker.recv_timeout(timeout).unwrap() {
        WorkerEvent::CommentMutated {
            seq: 4,
            action: MutationKind::EditedComment,
            comment,
            ..
        } => assert_eq!(comment.comment.body, "Updated reply"),
        other => panic!("expected EditedComment, got {other:?}"),
    }

    // CheckStaleness detects changed line against v2 HEAD.
    worker.send(WorkerRequest::CheckStaleness {
        seq: 5,
        item_id,
        target: LoadTarget::ThreadView,
        repo_root: repo_dir.clone(),
        code_refs: vec![CodeRef {
            id: 77,
            item_id,
            comment_id: None,
            ref_key: "lib.rs:1".into(),
            commit_sha: sha1.clone(),
            path: "lib.rs".into(),
            start_line: 1,
            end_line: 1,
            highlight_line: Some(1),
            content: "line1".into(),
        }],
    });
    match worker.recv_timeout(timeout).unwrap() {
        WorkerEvent::StalenessChecked { seq: 5, badges, .. } => {
            assert_eq!(
                badges.get(&77).map(String::as_str),
                Some(format!("changed since {}", &sha1[..7]).as_str())
            );
        }
        other => panic!("expected StalenessChecked, got {other:?}"),
    }

    worker.shutdown();
}

fn row_text(buf: &Buffer, y: u16) -> String {
    let mut out = String::new();
    for x in 0..buf.area.width {
        out.push_str(buf[(x, y)].symbol());
    }
    out
}

fn row_slice(buf: &Buffer, y: u16, x_start: u16, x_end: u16) -> String {
    let mut out = String::new();
    for x in x_start..x_end {
        out.push_str(buf[(x, y)].symbol());
    }
    out
}

fn assert_rounded_box_color(buf: &Buffer, rect: Rect, color: Color, label: &str) {
    let left = rect.x;
    let right = rect.x + rect.width - 1;
    let top = rect.y;
    let bottom = rect.y + rect.height - 1;
    for (x, y, expected) in [
        (left, top, "╭"),
        (right, top, "╮"),
        (left, bottom, "╰"),
        (right, bottom, "╯"),
    ] {
        let cell = &buf[(x, y)];
        assert_eq!(
            cell.symbol(),
            expected,
            "{label}: corner ({x},{y}) expected {expected}, got {:?}",
            cell.symbol()
        );
        assert_eq!(
            cell.fg, color,
            "{label}: corner ({x},{y}) expected fg {color:?}, got {:?}",
            cell.fg
        );
    }
}

fn assert_substr_style(
    buf: &Buffer,
    y: u16,
    needle: &str,
    expected_fg: Color,
    expected_bold: bool,
    label: &str,
) {
    let line = row_text(buf, y);
    let byte_idx = line
        .find(needle)
        .unwrap_or_else(|| panic!("{label}: '{needle}' not found in row {y}: {line:?}"));
    let start_col = u16::try_from(line[..byte_idx].chars().count()).unwrap();
    for (offset, ch) in needle.chars().enumerate() {
        let cell = &buf[(start_col + u16::try_from(offset).unwrap(), y)];
        assert_eq!(
            cell.fg, expected_fg,
            "{label}: char {ch:?} of {needle:?} expected fg {expected_fg:?}, got {:?}",
            cell.fg
        );
        assert_eq!(
            cell.modifier.contains(Modifier::BOLD),
            expected_bold,
            "{label}: char {ch:?} of {needle:?} expected bold={expected_bold}, got {:?}",
            cell.modifier
        );
    }
}

fn find_divider_row(buf: &Buffer, area: Rect) -> Option<(u16, usize)> {
    let x_start = area.x;
    let x_end = area.x + area.width;
    for y in area.y..area.y + area.height {
        let slice = row_slice(buf, y, x_start, x_end);
        let trimmed = slice.trim_end();
        if trimmed.len() >= 20 && trimmed.chars().all(|c| c == '─') {
            return Some((y, trimmed.chars().count()));
        }
    }
    None
}

#[test]
fn rounded_borders_and_focus_highlighting_across_views_and_widths() {
    use lore_client::tui::state::{DraftKind, EditPickerState, EditTarget, PendingDraft};

    let mut app = App::new(Some(sample_git_ctx()), None);
    let mut cache = ThreadRenderCache::default();

    let init_reqs = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let list_seq = match init_reqs[0] {
        WorkerRequest::ListItems { seq, .. } => seq,
        _ => unreachable!(),
    };
    let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
        seq: list_seq,
        items: sample_items(),
    });

    // Narrow single-pane List View (80x24): focused rounded Cyan border.
    let narrow_buf = render_to_buffer(&mut app, &mut cache, 80, 24);
    assert_rounded_box_color(
        &narrow_buf,
        Rect::new(0, 1, 80, 22),
        Color::Cyan,
        "narrow list",
    );
    assert_substr_style(
        &narrow_buf,
        1,
        "Issues & Discussions",
        Color::Cyan,
        true,
        "narrow list title",
    );

    // Wide split-pane List View (140x36): List focused (Cyan), Preview muted (DarkGray).
    let resize_reqs = app.on_resize(140);
    let preview_seq = match resize_reqs[0] {
        WorkerRequest::GetItem {
            seq,
            target: LoadTarget::PreviewPane,
            ..
        } => seq,
        _ => unreachable!(),
    };
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: preview_seq,
        target: LoadTarget::PreviewPane,
        detail: sample_thread_detail(),
    });
    let wide_buf = render_to_buffer(&mut app, &mut cache, 140, 36);
    let [list_rect, preview_rect] =
        Layout::horizontal([Constraint::Percentage(40), Constraint::Percentage(60)])
            .areas(Rect::new(0, 1, 140, 34));
    assert_rounded_box_color(&wide_buf, list_rect, Color::Cyan, "wide list");
    assert_substr_style(
        &wide_buf,
        list_rect.y,
        "Issues & Discussions",
        Color::Cyan,
        true,
        "wide list title",
    );
    assert_rounded_box_color(&wide_buf, preview_rect, Color::DarkGray, "wide preview");
    assert_substr_style(
        &wide_buf,
        preview_rect.y,
        "Preview — Enter to open",
        Color::Gray,
        false,
        "wide preview title",
    );
    assert!(!row_text(&wide_buf, preview_rect.y).contains("Preview #42"));

    // Help overlay dims background List pane to DarkGray and uses rounded Cyan modal border.
    app.show_help = true;
    let help_buf = render_to_buffer(&mut app, &mut cache, 140, 36);
    assert_rounded_box_color(
        &help_buf,
        list_rect,
        Color::DarkGray,
        "wide list behind help",
    );
    let help_modal = Rect::new((140 - 74) / 2, (36 - 28) / 2, 74, 28);
    assert_rounded_box_color(&help_buf, help_modal, Color::Cyan, "help modal");
    app.show_help = false;

    // Thread View loading fallback has muted rounded DarkGray border (no cyan highlight).
    let mut loading_app = App::new(Some(sample_git_ctx()), Some(99));
    let loading_buf = render_to_buffer(&mut loading_app, &mut cache, 80, 24);
    assert_rounded_box_color(
        &loading_buf,
        Rect::new(0, 1, 80, 22),
        Color::DarkGray,
        "loading thread",
    );

    // Loaded Thread View at 80x24 and 140x36: borderless metadata + DarkGray bottom separator,
    // muted rounded "Body" and "1 reply" cards, zero cyan borders, no "Discussion".
    let mut thread_app = App::new(Some(sample_git_ctx()), Some(42));
    let _ = thread_app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let _ = thread_app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: 1,
        target: LoadTarget::ThreadView,
        detail: sample_thread_detail(),
    });
    for (w, h) in [(80, 24), (140, 36)] {
        let buf = render_to_buffer(&mut thread_app, &mut cache, w, h);
        // Header is row 0, footer is row h-1. Metadata is 1 blank top row + title + info (+ own
        // timestamp line when it does not fit inline: 80 cols) + tags + 1 bottom separator
        // = 6 rows at 80, 5 at 140.
        let meta_h: u16 = if w < 100 { 6 } else { 5 };
        let sep_y = meta_h;
        let full_text = buffer_text(&buf);
        assert!(
            !full_text.contains("Discussion"),
            "Thread View must not contain 'Discussion' at {w}x{h}"
        );
        let row1 = row_text(&buf, 1);
        assert!(
            row1.trim().is_empty(),
            "expected 1 empty line above metadata at {w}x{h}, got {row1:?}"
        );
        let row2 = row_text(&buf, 2);
        assert!(
            !row2.contains('╭'),
            "metadata row 2 must not have a top border at {w}x{h}: {row2:?}"
        );
        assert!(
            row2.contains("#42 Retry loop drops backoff"),
            "metadata row 2 missing title at {w}x{h}: {row2:?}"
        );
        // Full-width DarkGray horizontal separator directly below metadata.
        for x in 0..w {
            let cell = &buf[(x, sep_y)];
            assert_eq!(
                cell.symbol(),
                "─",
                "separator ({x},{sep_y}) at {w}x{h} expected '─', got {:?}",
                cell.symbol()
            );
            assert_eq!(
                cell.fg,
                Color::DarkGray,
                "separator ({x},{sep_y}) at {w}x{h} expected DarkGray, got {:?}",
                cell.fg
            );
        }
        // Zero cyan borders anywhere in the Thread View body area (rows 1..h-1).
        for y in 1..h - 1 {
            for x in 0..w {
                let cell = &buf[(x, y)];
                if matches!(cell.symbol(), "╭" | "╮" | "╰" | "╯" | "│") {
                    assert_ne!(
                        cell.fg,
                        Color::Cyan,
                        "unexpected cyan border at ({x},{y}) in {w}x{h}"
                    );
                }
            }
        }
        // "Body" card top border sits directly below the separator; right corner shifts left 1 col
        // when the feed overflows and displays a vertical scrollbar at x = w - 1.
        let card_right = if thread_app
            .thread
            .as_ref()
            .is_some_and(|t| t.total_lines > t.viewport_height)
        {
            w - 2
        } else {
            w - 1
        };
        let body_y = sep_y + 1;
        assert!(
            !row_text(&buf, body_y).contains("Body"),
            "Body card top border must not contain a 'Body' heading at {w}x{h}: {:?}",
            row_text(&buf, body_y)
        );
        assert_eq!(buf[(0, body_y)].symbol(), "╭");
        assert_eq!(buf[(0, body_y)].fg, Color::DarkGray);
        for x in 1..card_right {
            assert_eq!(
                buf[(x, body_y)].symbol(),
                "─",
                "Body card top border ({x},{body_y}) at {w}x{h} expected '─', got {:?}",
                buf[(x, body_y)].symbol()
            );
            assert_eq!(buf[(x, body_y)].fg, Color::DarkGray);
        }
        assert_eq!(buf[(card_right, body_y)].symbol(), "╮");
        assert_eq!(buf[(card_right, body_y)].fg, Color::DarkGray);

        // "1 reply" card top border uses muted Gray title and DarkGray corners.
        let reply_y = (body_y + 1..h - 1)
            .find(|&y| row_text(&buf, y).contains("1 reply"))
            .unwrap_or_else(|| panic!("missing '1 reply' card at {w}x{h}:\n{full_text}"));
        assert_substr_style(
            &buf,
            reply_y,
            "1 reply",
            Color::Gray,
            false,
            &format!("thread replies title {w}x{h}"),
        );
        assert_eq!(buf[(0, reply_y)].symbol(), "╭");
        assert_eq!(buf[(0, reply_y)].fg, Color::DarkGray);
        assert_eq!(buf[(card_right, reply_y)].symbol(), "╮");
        assert_eq!(buf[(card_right, reply_y)].fg, Color::DarkGray);
    }

    // Edit Picker overlay: rounded Yellow border, background Thread separator/cards stay DarkGray.
    thread_app.edit_picker = Some(EditPickerState {
        targets: vec![EditTarget {
            label: "Item #42: Retry loop drops backoff".into(),
            kind: DraftKind::EditItem {
                item_id: 42,
                repo: "billing".into(),
                original_title: "Retry loop drops backoff".into(),
                original_kind: ItemKind::Issue,
                original_tags: vec!["bug".into()],
                original_body: "body".into(),
            },
        }],
        selected: 0,
    });
    let picker_buf = render_to_buffer(&mut thread_app, &mut cache, 80, 24);
    assert_eq!(picker_buf[(0, 6)].symbol(), "─");
    assert_eq!(picker_buf[(0, 6)].fg, Color::DarkGray);
    assert_eq!(picker_buf[(0, 7)].symbol(), "╭");
    assert_eq!(picker_buf[(0, 7)].fg, Color::DarkGray);
    let picker_modal = Rect::new((80 - 72) / 2, (24 - 6) / 2, 72, 6);
    assert_rounded_box_color(
        &picker_buf,
        picker_modal,
        Color::Yellow,
        "edit picker modal",
    );
    thread_app.edit_picker = None;

    // Draft Recovery overlay: rounded Red border, background Thread separator/cards stay DarkGray.
    thread_app.draft_recovery = Some(PendingDraft {
        kind: DraftKind::Reply {
            item_id: 42,
            item_title: "Retry loop drops backoff".into(),
            repo: "billing".into(),
        },
        draft_path: PathBuf::from("/tmp/lore-draft-123.md"),
        error_message: "file not found".into(),
    });
    let recovery_buf = render_to_buffer(&mut thread_app, &mut cache, 80, 24);
    assert_eq!(recovery_buf[(0, 6)].symbol(), "─");
    assert_eq!(recovery_buf[(0, 6)].fg, Color::DarkGray);
    assert_eq!(recovery_buf[(0, 7)].symbol(), "╭");
    assert_eq!(recovery_buf[(0, 7)].fg, Color::DarkGray);
    let recovery_modal = Rect::new((80 - 76) / 2, (24 - 12) / 2, 76, 12);
    assert_rounded_box_color(
        &recovery_buf,
        recovery_modal,
        Color::Red,
        "draft recovery modal",
    );
}

#[test]
fn comment_dividers_span_inner_width_and_recalculate_on_resize() {
    let mut cache = ThreadRenderCache::default();

    // Full Thread View with 2 replies: inter-reply divider spans exact card inner width
    // (card_w - 4) and recalculates cleanly on resize; no leading divider before first reply.
    let mut two_replies = sample_thread_detail();
    two_replies.commit_links.clear();
    two_replies.comments.push(CommentDetail {
        comment: Comment {
            id: 11,
            item_id: 42,
            author: "carol".to_string(),
            body: "Second reply.".to_string(),
            created_at: "2026-12-25T11:10:00Z".to_string(),
            updated_at: "2026-12-25T11:10:00Z".to_string(),
        },
        code_refs: vec![],
    });
    let mut thread_app = App::new(Some(sample_git_ctx()), Some(42));
    let _ = thread_app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let _ = thread_app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: 1,
        target: LoadTarget::ThreadView,
        detail: two_replies,
    });

    // At 80x36 (non-overflowing): card_w = 80, inner_w = 76 inside columns 2..78.
    let narrow_buf = render_to_buffer(&mut thread_app, &mut cache, 80, 36);
    let narrow_replies_y = (0..36u16)
        .find(|&y| row_text(&narrow_buf, y).contains("2 replies"))
        .expect("narrow 2 replies header");
    assert!(
        row_slice(&narrow_buf, narrow_replies_y + 1, 2, 78).contains("bob"),
        "first reply 'bob' should immediately follow '2 replies' top border without a divider"
    );
    let narrow_card_inner = Rect::new(2, narrow_replies_y + 1, 76, 35 - (narrow_replies_y + 1));
    let (narrow_y, narrow_run) =
        find_divider_row(&narrow_buf, narrow_card_inner).expect("narrow thread divider");
    assert_eq!(narrow_run, 76, "expected 76 '─' chars at 80 cols");
    assert!(
        row_slice(&narrow_buf, narrow_y + 1, 2, 78).contains("carol"),
        "second reply author 'carol' should immediately follow divider without wrapping"
    );

    // Resize to wide 140x36 reusing the same cache -> card_w = 140, inner_w = 136 inside 2..138.
    let wide_buf = render_to_buffer(&mut thread_app, &mut cache, 140, 36);
    let wide_replies_y = (0..36u16)
        .find(|&y| row_text(&wide_buf, y).contains("2 replies"))
        .expect("wide 2 replies header");
    assert!(
        row_slice(&wide_buf, wide_replies_y + 1, 2, 138).contains("bob"),
        "first reply 'bob' should immediately follow resized '2 replies' top border"
    );
    let wide_card_inner = Rect::new(2, wide_replies_y + 1, 136, 35 - (wide_replies_y + 1));
    let (wide_y, wide_run) =
        find_divider_row(&wide_buf, wide_card_inner).expect("wide thread divider");
    assert_eq!(wide_run, 136, "expected 136 '─' chars at 140 cols");
    assert!(
        row_slice(&wide_buf, wide_y + 1, 2, 138).contains("carol"),
        "second reply author 'carol' should immediately follow resized divider without wrapping"
    );

    // Wide split-pane Preview pane (140x36): reserves 1 column for scrollbar -> preview_rect.width - 3.
    let mut list_app = App::new(Some(sample_git_ctx()), None);
    let init_reqs = list_app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let list_seq = match init_reqs[0] {
        WorkerRequest::ListItems { seq, .. } => seq,
        _ => unreachable!(),
    };
    let _ = list_app.handle_worker_event(WorkerEvent::ItemsLoaded {
        seq: list_seq,
        items: sample_items(),
    });
    let resize_reqs = list_app.on_resize(140);
    let preview_seq = match resize_reqs[0] {
        WorkerRequest::GetItem {
            seq,
            target: LoadTarget::PreviewPane,
            ..
        } => seq,
        _ => unreachable!(),
    };
    let _ = list_app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: preview_seq,
        target: LoadTarget::PreviewPane,
        detail: sample_thread_detail(),
    });
    let split_buf = render_to_buffer(&mut list_app, &mut cache, 140, 36);
    let [_, preview_rect] =
        Layout::horizontal([Constraint::Percentage(40), Constraint::Percentage(60)])
            .areas(Rect::new(0, 1, 140, 34));
    let px_start = preview_rect.x + 1;
    let px_end = preview_rect.x + preview_rect.width - 1;
    let preview_inner = Rect::new(
        px_start,
        preview_rect.y + 1,
        preview_rect.width - 2,
        preview_rect.height - 2,
    );
    let expected_preview_w = usize::from(preview_rect.width - 3);
    let (prev_y, prev_run) =
        find_divider_row(&split_buf, preview_inner).expect("preview pane divider");
    assert_eq!(prev_run, expected_preview_w);
    assert!(
        row_slice(&split_buf, prev_y + 1, px_start, px_end).contains("bob"),
        "comment author 'bob' should immediately follow preview divider without wrapping"
    );
}

#[test]
fn footer_renders_styled_key_hints_across_modes_without_wrapping() {
    let mut app = App::new(Some(sample_git_ctx()), None);
    let mut cache = ThreadRenderCache::default();

    let init_reqs = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let list_seq = match init_reqs[0] {
        WorkerRequest::ListItems { seq, .. } => seq,
        _ => unreachable!(),
    };
    let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
        seq: list_seq,
        items: sample_items(),
    });

    // List View at 80 cols: bold Cyan keys, muted Gray labels, clean pair-boundary truncation.
    app.status = None;
    let list_80 = render_to_buffer(&mut app, &mut cache, 80, 24);
    assert_substr_style(&list_80, 23, "j/k", Color::Cyan, true, "list 80 key j/k");
    assert_substr_style(
        &list_80,
        23,
        ":nav",
        Color::Gray,
        false,
        "list 80 label :nav",
    );
    assert_substr_style(
        &list_80,
        23,
        "Enter",
        Color::Cyan,
        true,
        "list 80 key Enter",
    );
    assert_substr_style(
        &list_80,
        23,
        ":open",
        Color::Gray,
        false,
        "list 80 label :open",
    );
    let footer_80 = row_text(&list_80, 23);
    let trimmed_80 = footer_80.trim_end();
    assert!(
        trimmed_80.ends_with(" …"),
        "80-col list footer should truncate cleanly at pair boundary: {footer_80:?}"
    );
    assert!(
        !trimmed_80.contains("R:ref"),
        "80-col list footer must not slice hint mid-word: {footer_80:?}"
    );

    // List View at 140 cols: all hints including q:quit fit without ellipsis.
    let list_140 = render_to_buffer(&mut app, &mut cache, 140, 36);
    let footer_140 = row_text(&list_140, 35);
    assert!(footer_140.contains("q:quit"), "footer_140={footer_140:?}");
    assert!(!footer_140.contains('…'), "footer_140={footer_140:?}");
    assert_substr_style(&list_140, 35, "q", Color::Cyan, true, "list 140 key q");
    assert_substr_style(
        &list_140,
        35,
        ":quit",
        Color::Gray,
        false,
        "list 140 label :quit",
    );

    // Search input bar at 80 cols.
    let _ = app.handle_key(key(KeyCode::Char('/')));
    let search_buf = render_to_buffer(&mut app, &mut cache, 80, 24);
    assert_substr_style(&search_buf, 23, "Enter", Color::Cyan, true, "search Enter");
    assert_substr_style(
        &search_buf,
        23,
        ":search",
        Color::Gray,
        false,
        "search label",
    );
    assert_substr_style(&search_buf, 23, "Esc", Color::Cyan, true, "search Esc");
    assert_substr_style(
        &search_buf,
        23,
        ":cancel",
        Color::Gray,
        false,
        "search cancel",
    );
    let _ = app.handle_key(key(KeyCode::Esc));

    // TagFilter input bar at 80 cols.
    let _ = app.handle_key(key(KeyCode::Char('t')));
    let tag_buf = render_to_buffer(&mut app, &mut cache, 80, 24);
    assert_substr_style(&tag_buf, 23, "Enter", Color::Cyan, true, "tag Enter");
    assert_substr_style(&tag_buf, 23, ":apply tag", Color::Gray, false, "tag label");
    assert_substr_style(&tag_buf, 23, "Esc", Color::Cyan, true, "tag Esc");
    let _ = app.handle_key(key(KeyCode::Esc));

    // Disconnected List View at 80 cols (manual-only shows R:reconnect).
    let _ = app.handle_worker_event(WorkerEvent::Disconnected {
        message: "connection closed".into(),
        timed_out: false,
        source: DisconnectSource::Read,
    });
    app.connection = ConnectionState::Disconnected {
        reason: "connection closed".into(),
        phase: DisconnectPhase::ManualOnly,
    };
    app.status = None;
    let disc_buf = render_to_buffer(&mut app, &mut cache, 80, 24);
    assert_substr_style(&disc_buf, 23, "R", Color::Cyan, true, "disc R");
    assert_substr_style(
        &disc_buf,
        23,
        ":reconnect",
        Color::Gray,
        false,
        "disc reconnect",
    );
    assert_substr_style(&disc_buf, 23, "q", Color::Cyan, true, "disc q");
    assert_substr_style(&disc_buf, 23, ":quit", Color::Gray, false, "disc quit");

    // Thread View at 80 and 140 cols, plus EditTags input bar.
    let mut thread_app = App::new(Some(sample_git_ctx()), Some(42));
    let _ = thread_app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let _ = thread_app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: 1,
        target: LoadTarget::ThreadView,
        detail: sample_thread_detail(),
    });
    thread_app.status = None;
    let thread_80 = render_to_buffer(&mut thread_app, &mut cache, 80, 24);
    assert_substr_style(
        &thread_80,
        23,
        "j/k",
        Color::Cyan,
        true,
        "thread 80 key j/k",
    );
    assert_substr_style(
        &thread_80,
        23,
        ":scroll",
        Color::Gray,
        false,
        "thread 80 label :scroll",
    );
    assert!(row_text(&thread_80, 23).trim_end().ends_with(" …"));

    let thread_140 = render_to_buffer(&mut thread_app, &mut cache, 140, 36);
    assert!(row_text(&thread_140, 35).contains("q:back"));
    assert_substr_style(&thread_140, 35, "q", Color::Cyan, true, "thread 140 q");
    assert_substr_style(
        &thread_140,
        35,
        ":back",
        Color::Gray,
        false,
        "thread 140 :back",
    );

    let _ = thread_app.handle_key(key(KeyCode::Char('t')));
    let edit_tags_buf = render_to_buffer(&mut thread_app, &mut cache, 80, 24);
    assert_substr_style(
        &edit_tags_buf,
        23,
        "Enter",
        Color::Cyan,
        true,
        "edit tags Enter",
    );
    assert_substr_style(
        &edit_tags_buf,
        23,
        ":save tags",
        Color::Gray,
        false,
        "edit tags label",
    );
    assert_substr_style(
        &edit_tags_buf,
        23,
        "Esc",
        Color::Cyan,
        true,
        "edit tags Esc",
    );
}

#[test]
fn wide_preview_renders_new_and_edited_reply_after_returning_from_thread() {
    let mut app = App::new(Some(sample_git_ctx()), None);
    let mut cache = ThreadRenderCache::default();

    let init_reqs = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let list_seq = match init_reqs[0] {
        WorkerRequest::ListItems { seq, .. } => seq,
        ref other => panic!("expected ListItems, got {other:?}"),
    };
    let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
        seq: list_seq,
        items: sample_items(),
    });

    // Enter wide 140x36 split-pane mode and populate Preview #42.
    let resize_reqs = app.on_resize(140);
    let preview_seq = match resize_reqs[0] {
        WorkerRequest::GetItem {
            seq,
            id: 42,
            target: LoadTarget::PreviewPane,
        } => seq,
        ref other => panic!("expected PreviewPane fetch, got {other:?}"),
    };
    let base_detail = sample_thread_detail();
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: preview_seq,
        target: LoadTarget::PreviewPane,
        detail: base_detail.clone(),
    });
    let before = buffer_text(&render_to_buffer(&mut app, &mut cache, 140, 36));
    assert!(before.contains("Preview — Enter to open"));
    assert!(!before.contains("FRESH_REPLY_TOKEN"));

    // Open #42, add a reply, receive authoritative ItemLoaded(ThreadView), then press `q`.
    let open_reqs = app.handle_key(key(KeyCode::Enter));
    let open_seq = match open_reqs[0] {
        WorkerRequest::GetItem {
            seq,
            id: 42,
            target: LoadTarget::ThreadView,
        } => seq,
        ref other => panic!("expected ThreadView fetch, got {other:?}"),
    };
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: open_seq,
        target: LoadTarget::ThreadView,
        detail: base_detail.clone(),
    });
    let added = CommentDetail {
        comment: Comment {
            id: 99,
            item_id: 42,
            author: "alice".to_string(),
            body: "FRESH_REPLY_TOKEN".to_string(),
            created_at: "2026-12-25T11:40:00Z".to_string(),
            updated_at: "2026-12-25T11:40:00Z".to_string(),
        },
        code_refs: vec![],
    };
    let after_add = app.handle_worker_event(WorkerEvent::CommentMutated {
        seq: 50,
        item_id: 42,
        action: MutationKind::AddedComment,
        comment: added.clone(),
    });
    let reload_seq = match after_add[0] {
        WorkerRequest::GetItem {
            seq,
            id: 42,
            target: LoadTarget::ThreadView,
        } => seq,
        ref other => panic!("expected ThreadView reload, got {other:?}"),
    };
    let mut reloaded = base_detail;
    reloaded.item.updated_at = "2026-12-25T11:40:00Z".to_string();
    reloaded.comments.push(added);
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: reload_seq,
        target: LoadTarget::ThreadView,
        detail: reloaded,
    });
    let _ = app.handle_key(key(KeyCode::Char('q')));
    assert_eq!(app.view, View::List);

    let after_add_buf = buffer_text(&render_to_buffer(&mut app, &mut cache, 140, 36));
    assert!(
        after_add_buf.contains("FRESH_REPLY_TOKEN"),
        "new reply missing from wide preview after pressing q:\n{after_add_buf}"
    );

    // Re-open #42, edit the reply optimistically, and return with `q` without changing selection.
    let _ = app.handle_key(key(KeyCode::Enter));
    let _ = app.handle_worker_event(WorkerEvent::CommentMutated {
        seq: 90,
        item_id: 42,
        action: MutationKind::EditedComment,
        comment: CommentDetail {
            comment: Comment {
                id: 99,
                item_id: 42,
                author: "alice".to_string(),
                body: "EDITED_REPLY_TOKEN".to_string(),
                created_at: "2026-12-25T11:40:00Z".to_string(),
                updated_at: "2026-12-25T11:40:00Z".to_string(),
            },
            code_refs: vec![],
        },
    });
    let _ = app.handle_key(key(KeyCode::Char('q')));
    assert_eq!(app.view, View::List);

    let after_edit_buf = buffer_text(&render_to_buffer(&mut app, &mut cache, 140, 36));
    assert!(
        after_edit_buf.contains("EDITED_REPLY_TOKEN"),
        "edited reply missing from wide preview after pressing q:\n{after_edit_buf}"
    );
    assert!(
        !after_edit_buf.contains("FRESH_REPLY_TOKEN"),
        "stale reply text still present in wide preview:\n{after_edit_buf}"
    );
}

#[test]
fn thread_and_preview_highlight_fenced_code_blocks_alongside_code_refs() {
    let mut app = App::new(Some(sample_git_ctx()), Some(42));
    let mut cache = ThreadRenderCache::default();

    let mut detail = sample_thread_detail();
    detail.item.body = "\
Use `WAL` mode here.

```rust
fn compute_backoff(attempt: u32) -> u32 {
    attempt * 2
}
```

@ref src/sync.rs:11"
        .to_string();
    detail.comments[0].comment.body = "\
Comment sketch:

```rust
let retries = 3;
```"
    .to_string();

    let _ = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: 1,
        target: LoadTarget::ThreadView,
        detail: detail.clone(),
    });

    let has_rgb_on_row_containing = |buf: &Buffer, needle: &str| {
        (0..buf.area.height).any(|y| {
            let row = row_text(buf, y);
            row.contains(needle)
                && (0..buf.area.width).any(|x| matches!(buf[(x, y)].fg, Color::Rgb(_, _, _)))
        })
    };

    // Narrow Thread View (100x36).
    let thread_buf = render_to_buffer(&mut app, &mut cache, 100, 36);
    assert!(
        has_rgb_on_row_containing(&thread_buf, "compute_backoff"),
        "fenced rust block in body should be syntax-highlighted in Thread View"
    );
    assert!(
        has_rgb_on_row_containing(&thread_buf, "let retries = 3;"),
        "fenced rust block in comment should be syntax-highlighted in Thread View"
    );
    assert!(
        has_rgb_on_row_containing(&thread_buf, "backoff = 0;"),
        "@ref card should remain syntax-highlighted in Thread View"
    );

    // Inline code keeps its white-on-black badge styling.
    let wal_has_black_bg = (0..thread_buf.area.height).any(|y| {
        let row = row_text(&thread_buf, y);
        if let Some(byte_idx) = row.find("WAL") {
            let x = row[..byte_idx].chars().count() as u16;
            thread_buf[(x, y)].bg == Color::Black
        } else {
            false
        }
    });
    assert!(
        wal_has_black_bg,
        "inline `WAL` code span should retain Color::Black background"
    );

    // `]` still focuses the single @ref card cleanly without interference from Markdown fences.
    let _ = app.handle_key(key(KeyCode::Char(']')));
    assert_eq!(app.thread.as_ref().and_then(|t| t.focused_ref), Some(0));
    assert_eq!(app.thread.as_ref().map(|t| t.ref_count), Some(1));
    let focused_buf = render_to_buffer(&mut app, &mut cache, 100, 36);
    assert!(buffer_text(&focused_buf).contains("▶ src/sync.rs:10-13"));

    // Switch back to List View and verify wide split-pane Preview Pane (140x36).
    let back_reqs = app.handle_key(key(KeyCode::Char('q')));
    assert_eq!(app.view, View::List);
    let list_seq = back_reqs
        .iter()
        .find_map(|r| match r {
            WorkerRequest::ListItems { seq, .. } => Some(*seq),
            _ => None,
        })
        .expect("list fetch on returning to List View");
    let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
        seq: list_seq,
        items: sample_items(),
    });
    let resize_reqs = app.on_resize(140);
    let preview_seq = resize_reqs
        .iter()
        .find_map(|r| match r {
            WorkerRequest::GetItem {
                seq,
                target: LoadTarget::PreviewPane,
                ..
            } => Some(*seq),
            _ => None,
        })
        .expect("preview fetch");
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: preview_seq,
        target: LoadTarget::PreviewPane,
        detail,
    });

    let wide_buf = render_to_buffer(&mut app, &mut cache, 140, 36);
    assert!(
        has_rgb_on_row_containing(&wide_buf, "compute_backoff"),
        "fenced rust block in body should be syntax-highlighted in wide Preview Pane"
    );
    assert!(
        has_rgb_on_row_containing(&wide_buf, "backoff = 0;"),
        "@ref card should remain syntax-highlighted in wide Preview Pane"
    );
}

#[test]
fn mouse_wheel_scrolls_dual_pane_preview_list_and_thread_view() {
    use std::time::Instant;

    use crossterm::event::{MouseEvent, MouseEventKind};
    use lore_client::tui::state::MOUSE_SCROLL_COALESCE;

    let mouse_scroll = |kind: MouseEventKind, column: u16, row: u16| MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let mut now = Instant::now();
    let mut next_notch = || {
        now += MOUSE_SCROLL_COALESCE;
        now
    };

    let mut long_detail = sample_thread_detail();
    long_detail.item.body = (1..=50)
        .map(|i| format!("LINE_{i:02}"))
        .collect::<Vec<_>>()
        .join("\n\n");

    let mut second_detail = sample_thread_detail();
    second_detail.item.id = 17;
    second_detail.item.title = "Queue compaction strategy".into();
    second_detail.item.body = "SECOND_ITEM_TOP".into();

    let mut app = App::new(Some(sample_git_ctx()), None);
    let mut cache = ThreadRenderCache::default();

    let init_reqs = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let list_seq = match init_reqs[0] {
        WorkerRequest::ListItems { seq, .. } => seq,
        _ => unreachable!(),
    };
    let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
        seq: list_seq,
        items: sample_items(),
    });
    let resize_reqs = app.on_resize(140);
    let preview_seq = match resize_reqs[0] {
        WorkerRequest::GetItem {
            seq,
            target: LoadTarget::PreviewPane,
            ..
        } => seq,
        _ => unreachable!(),
    };
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: preview_seq,
        target: LoadTarget::PreviewPane,
        detail: long_detail.clone(),
    });

    // Initial wide render shows LINE_01 and populates hit-test rects.
    let initial_buf = render_to_buffer(&mut app, &mut cache, 140, 36);
    let initial_text = buffer_text(&initial_buf);
    assert!(initial_text.contains("LINE_01"));
    assert!(!initial_text.contains("LINE_50"));
    let preview_area = app.preview.area.expect("preview hit-test rect populated");
    let list_area = app.list_area.expect("list hit-test rect populated");

    // Scroll down in preview by 3 distinct ticks -> 9 lines.
    // A 3-event burst within 1 ms on the first tick collapses to 1 logical step.
    let px = preview_area.x + 2;
    let py = preview_area.y + 6;
    let burst_t = next_notch();
    for ms in [0, 0, 1] {
        let _ = app.handle_mouse(
            mouse_scroll(MouseEventKind::ScrollDown, px, py),
            burst_t + Duration::from_millis(ms),
        );
    }
    assert_eq!(app.preview.scroll, 3);
    for _ in 0..2 {
        let _ = app.handle_mouse(
            mouse_scroll(MouseEventKind::ScrollDown, px, py),
            next_notch(),
        );
    }
    assert_eq!(app.preview.scroll, 9);
    let scrolled_buf = render_to_buffer(&mut app, &mut cache, 140, 36);
    let scrolled_text = buffer_text(&scrolled_buf);
    assert!(!scrolled_text.contains("LINE_01"));
    assert!(scrolled_text.contains("LINE_06"));

    // Vertical scrollbar track/thumb renders on the rightmost inner column of Preview.
    let sb_x = preview_area.x + preview_area.width - 2;
    let has_scrollbar = (preview_area.y + 4..preview_area.y + preview_area.height - 1).any(|y| {
        let sym = scrolled_buf[(sb_x, y)].symbol();
        sym == "█" || sym == "│" || sym == "║"
    });
    assert!(
        has_scrollbar,
        "expected vertical scrollbar on overflowing preview pane"
    );

    // Scroll back up to top.
    for _ in 0..5 {
        let _ = app.handle_mouse(mouse_scroll(MouseEventKind::ScrollUp, px, py), next_notch());
    }
    assert_eq!(app.preview.scroll, 0);
    let top_buf = render_to_buffer(&mut app, &mut cache, 140, 36);
    assert!(buffer_text(&top_buf).contains("LINE_01"));

    // Scroll preview down again, then wheel down on List pane with a 3-event burst to verify
    // it switches by only 1 item and resets preview scroll.
    let _ = app.handle_mouse(
        mouse_scroll(MouseEventKind::ScrollDown, px, py),
        next_notch(),
    );
    assert_eq!(app.preview.scroll, 3);
    let list_burst_t = next_notch();
    let mut list_reqs = Vec::new();
    for ms in [0, 0, 1] {
        list_reqs.extend(app.handle_mouse(
            mouse_scroll(MouseEventKind::ScrollDown, list_area.x + 2, list_area.y + 2),
            list_burst_t + Duration::from_millis(ms),
        ));
    }
    assert_eq!(app.selected_idx, Some(1));
    let flush_reqs = if list_reqs.is_empty() {
        app.flush_preview_debounce()
    } else {
        list_reqs
    };
    let second_seq = match flush_reqs[0] {
        WorkerRequest::GetItem {
            seq,
            id: 17,
            target: LoadTarget::PreviewPane,
        } => seq,
        _ => unreachable!(),
    };
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: second_seq,
        target: LoadTarget::PreviewPane,
        detail: second_detail,
    });
    assert_eq!(app.preview.scroll, 0);
    let switched_buf = render_to_buffer(&mut app, &mut cache, 140, 36);
    assert!(buffer_text(&switched_buf).contains("SECOND_ITEM_TOP"));

    // Narrow terminal clears preview.area and ignores scroll at old preview coordinates.
    let _ = app.on_resize(80);
    let _ = render_to_buffer(&mut app, &mut cache, 80, 24);
    assert!(app.preview.area.is_none());
    let _ = app.handle_mouse(
        mouse_scroll(MouseEventKind::ScrollDown, px, py),
        next_notch(),
    );
    assert_eq!(app.preview.scroll, 0);

    // Open Thread View on item #42 (re-seeded via ItemLoaded) and wheel scroll feed.
    let _ = app.handle_key(key(KeyCode::Char('k')));
    let open_reqs = app.handle_key(key(KeyCode::Enter));
    let open_seq = match open_reqs[0] {
        WorkerRequest::GetItem {
            seq,
            target: LoadTarget::ThreadView,
            ..
        } => seq,
        _ => unreachable!(),
    };
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: open_seq,
        target: LoadTarget::ThreadView,
        detail: long_detail,
    });
    let thread_top_buf = render_to_buffer(&mut app, &mut cache, 100, 36);
    assert!(buffer_text(&thread_top_buf).contains("LINE_01"));
    let feed_area = app
        .thread
        .as_ref()
        .and_then(|t| t.feed_area)
        .expect("thread feed hit-test rect populated");
    let _ = app.handle_mouse(
        mouse_scroll(MouseEventKind::ScrollDown, feed_area.x + 2, feed_area.y + 4),
        next_notch(),
    );
    assert_eq!(app.thread.as_ref().unwrap().scroll, 3);
    let thread_scrolled_buf = render_to_buffer(&mut app, &mut cache, 100, 36);
    assert!(!buffer_text(&thread_scrolled_buf).contains("LINE_01"));
}

#[test]
fn wide_preview_leaves_blank_line_between_metadata_and_content() {
    let mut app = App::new(Some(sample_git_ctx()), None);
    let mut cache = ThreadRenderCache::default();

    let init_reqs = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let list_seq = match init_reqs[0] {
        WorkerRequest::ListItems { seq, .. } => seq,
        _ => unreachable!(),
    };
    let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
        seq: list_seq,
        items: sample_items(),
    });
    let resize_reqs = app.on_resize(140);
    let preview_seq = match resize_reqs[0] {
        WorkerRequest::GetItem {
            seq,
            target: LoadTarget::PreviewPane,
            ..
        } => seq,
        _ => unreachable!(),
    };
    let [_, preview_rect] =
        Layout::horizontal([Constraint::Percentage(40), Constraint::Percentage(60)])
            .areas(Rect::new(0, 1, 140, 34));
    let px_start = preview_rect.x + 1;
    let px_end = preview_rect.x + preview_rect.width - 1;

    // 1. Tagged item: info y+2, timestamps y+3, tags y+4, blank line y+5, content y+6.
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: preview_seq,
        target: LoadTarget::PreviewPane,
        detail: sample_thread_detail(),
    });
    let tagged_buf = render_to_buffer(&mut app, &mut cache, 140, 36);
    assert!(
        row_slice(&tagged_buf, preview_rect.y + 3, px_start, px_end)
            .contains("created 2h ago · updated 30m ago"),
        "expected timestamps line at preview y+3"
    );
    assert!(
        row_slice(&tagged_buf, preview_rect.y + 4, px_start, px_end).contains("tags: bug, ops"),
        "expected tags line at preview y+4"
    );
    assert!(
        row_slice(&tagged_buf, preview_rect.y + 5, px_start, px_end)
            .trim()
            .is_empty(),
        "expected blank separator line at preview y+5 below tags, got {:?}",
        row_slice(&tagged_buf, preview_rect.y + 5, px_start, px_end)
    );
    assert!(
        row_slice(&tagged_buf, preview_rect.y + 6, px_start, px_end).contains("Root cause"),
        "expected thread content to begin at preview y+6"
    );

    // 2. Scrolled overflowing tagged item: blank separator remains intact including scrollbar col.
    let mut long_detail = sample_thread_detail();
    long_detail.item.body = (1..=50)
        .map(|i| format!("LINE_{i:02}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: preview_seq,
        target: LoadTarget::PreviewPane,
        detail: long_detail,
    });
    let _ = render_to_buffer(&mut app, &mut cache, 140, 36);
    app.preview.scroll = 3;
    let scrolled_buf = render_to_buffer(&mut app, &mut cache, 140, 36);
    let sep_row = row_slice(&scrolled_buf, preview_rect.y + 5, px_start, px_end);
    assert!(
        sep_row.trim().is_empty(),
        "expected blank separator line at preview y+5 while scrolled (including scrollbar col), got {sep_row:?}"
    );
    let sb_x = preview_rect.x + preview_rect.width - 2;
    let has_scrollbar = (preview_rect.y + 6..preview_rect.y + preview_rect.height - 1).any(|y| {
        let sym = scrolled_buf[(sb_x, y)].symbol();
        sym == "█" || sym == "│" || sym == "║"
    });
    assert!(
        has_scrollbar,
        "expected vertical scrollbar starting at preview y+6"
    );

    // 3. Untagged item: info y+2, timestamps y+3, single blank line y+4, content y+5.
    let mut untagged_detail = sample_thread_detail();
    untagged_detail.tags.clear();
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: preview_seq,
        target: LoadTarget::PreviewPane,
        detail: untagged_detail,
    });
    let untagged_buf = render_to_buffer(&mut app, &mut cache, 140, 36);
    assert!(
        row_slice(&untagged_buf, preview_rect.y + 2, px_start, px_end).contains("[ISS]"),
        "expected metadata info line at preview y+2"
    );
    assert!(
        row_slice(&untagged_buf, preview_rect.y + 3, px_start, px_end)
            .contains("created 2h ago · updated 30m ago"),
        "expected timestamps line at preview y+3 for untagged item"
    );
    assert!(
        row_slice(&untagged_buf, preview_rect.y + 4, px_start, px_end)
            .trim()
            .is_empty(),
        "expected single blank separator line at preview y+4 below timestamps, got {:?}",
        row_slice(&untagged_buf, preview_rect.y + 4, px_start, px_end)
    );
    assert!(
        row_slice(&untagged_buf, preview_rect.y + 5, px_start, px_end).contains("Root cause"),
        "expected thread content to begin at preview y+5 for untagged item"
    );
}

#[test]
fn search_highlights_list_preview_thread_auto_jump_and_exit() {
    let mut app = App::new(Some(sample_git_ctx()), None);
    let mut cache = ThreadRenderCache::default();
    let conn_reqs = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let list_seq = conn_reqs
        .iter()
        .find_map(|r| match r {
            WorkerRequest::ListItems { seq, .. } => Some(*seq),
            _ => None,
        })
        .expect("list request");
    let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
        seq: list_seq,
        items: sample_items(),
    });

    // Submit search for "backoff" (matches #42 title, body, and @ref code line).
    let _ = app.handle_key(key(KeyCode::Char('/')));
    for ch in "backoff".chars() {
        let _ = app.handle_key(key(KeyCode::Char(ch)));
    }
    let _ = app.handle_key(key(KeyCode::Enter));
    app.status = None;

    // Load wide preview for #42.
    let preview_reqs = app.on_resize(140);
    let preview_seq = preview_reqs
        .iter()
        .chain(app.flush_preview_debounce().iter())
        .find_map(|r| match r {
            WorkerRequest::GetItem {
                seq,
                target: LoadTarget::PreviewPane,
                ..
            } => Some(*seq),
            _ => None,
        })
        .expect("preview request");
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: preview_seq,
        target: LoadTarget::PreviewPane,
        detail: sample_thread_detail(),
    });

    let wide_buf = render_to_buffer(&mut app, &mut cache, 140, 30);
    let wide_text = buffer_text(&wide_buf);
    // Preview header displays match count (body line + 2 @ref lines = 3 matches).
    assert!(
        wide_text.contains("Preview (3 matches) — Enter to open"),
        "expected match count in preview title, got:\n{wide_text}"
    );
    assert!(!wide_text.contains("Preview #42"));
    // List footer displays q/Esc:clear search.
    assert!(
        row_text(&wide_buf, 29).contains("q/Esc:clear search"),
        "expected clear search footer hint: {:?}",
        row_text(&wide_buf, 29)
    );
    // Selected list row highlights matched "backoff" in yellow bg + black fg.
    let narrow_buf = render_to_buffer(&mut app, &mut cache, 100, 30);
    let list_row = (0..narrow_buf.area.height)
        .find(|&y| row_text(&narrow_buf, y).contains("Retry loop drops backoff"))
        .expect("selected list row present");
    let list_row_str = row_text(&narrow_buf, list_row);
    let match_col = list_row_str.find("backoff").expect("backoff in list row") as u16;
    assert_eq!(narrow_buf[(match_col, list_row)].bg, Color::Yellow);
    assert_eq!(narrow_buf[(match_col, list_row)].fg, Color::Black);

    // Open Thread View with tall filler so Match 1 is below the initial viewport.
    let mut tall = sample_thread_detail();
    let filler = (1..=35)
        .map(|i| format!("Filler line {i:02}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    tall.item.body =
        format!("{filler}\n\nFirst backoff hit.\n\nSecond backoff hit.\n\n@ref src/sync.rs:11");
    let open_reqs = app.handle_key(key(KeyCode::Enter));
    let thread_seq = open_reqs
        .iter()
        .find_map(|r| match r {
            WorkerRequest::GetItem {
                seq,
                target: LoadTarget::ThreadView,
                ..
            } => Some(*seq),
            _ => None,
        })
        .expect("thread request");
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: thread_seq,
        target: LoadTarget::ThreadView,
        detail: tall,
    });

    // First frame auto-jumps straight to Match 1 with orange active highlight and (1/4)
    // pinned on the metadata bottom separator.
    let thread_buf = render_to_buffer(&mut app, &mut cache, 100, 20);
    let thread_text = buffer_text(&thread_buf);
    assert!(
        !thread_text.contains("Discussion"),
        "Thread View must not contain 'Discussion', got:\n{thread_text}"
    );
    assert!(
        thread_text.contains("/backoff (1/4)"),
        "expected active match counter on separator badge, got:\n{thread_text}"
    );
    assert!(
        app.thread.as_ref().unwrap().scroll > 0,
        "expected auto-jump to scroll down to first match"
    );
    let has_active_orange = (0..thread_buf.area.height).any(|y| {
        (0..thread_buf.area.width).any(|x| {
            let cell = &thread_buf[(x, y)];
            cell.bg == Color::Rgb(255, 150, 50)
                && cell.fg == Color::Black
                && cell.modifier.contains(Modifier::UNDERLINED)
        })
    });
    assert!(
        has_active_orange,
        "expected active match with orange bg and underline"
    );
    let has_passive_yellow = (0..thread_buf.area.height).any(|y| {
        (0..thread_buf.area.width).any(|x| {
            let cell = &thread_buf[(x, y)];
            cell.bg == Color::Yellow && cell.fg == Color::Black
        })
    });
    assert!(
        has_passive_yellow,
        "expected passive matches with yellow bg"
    );

    // Step forward with `n` -> (2/4).
    let _ = app.handle_key(key(KeyCode::Char('n')));
    let step_buf = render_to_buffer(&mut app, &mut cache, 100, 20);
    assert!(buffer_text(&step_buf).contains("/backoff (2/4)"));

    // Local `/` find sets Find: prompt and `q` clears local find before leaving thread.
    let _ = app.handle_key(key(KeyCode::Char('/')));
    let prompt_buf = render_to_buffer(&mut app, &mut cache, 100, 20);
    assert!(buffer_text(&prompt_buf).contains("Find: backoff"));
    let _ = app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    for ch in "\"Filler line 01\"".chars() {
        let _ = app.handle_key(key(KeyCode::Char(ch)));
    }
    let _ = app.handle_key(key(KeyCode::Enter));
    app.status = None;
    let local_buf = render_to_buffer(&mut app, &mut cache, 140, 20);
    let local_text = buffer_text(&local_buf);
    assert!(local_text.contains("/\"Filler line 01\" (1/1)"));
    assert!(local_text.contains("q/Esc:clear find"));

    // `q` clears local find without leaving Thread View.
    let _ = app.handle_key(key(KeyCode::Char('q')));
    assert_eq!(app.view, View::Thread);
    let cleared_local_buf = render_to_buffer(&mut app, &mut cache, 100, 20);
    assert!(!buffer_text(&cleared_local_buf).contains("Filler line 01 ("));

    // Second `q` returns to List View keeping `/backoff` search active.
    let _ = app.handle_key(key(KeyCode::Char('q')));
    assert_eq!(app.view, View::List);
    assert_eq!(app.filter.search.as_deref(), Some("backoff"));

    // `q` in List View clears search instead of quitting.
    let _ = app.handle_key(key(KeyCode::Char('q')));
    assert!(!app.should_quit);
    assert_eq!(app.filter.search, None);
}

#[test]
fn thread_view_highlights_wrapped_quoted_phrase_as_single_match() {
    let mut app = App::new(Some(sample_git_ctx()), Some(42));
    let mut cache = ThreadRenderCache::default();
    let mut detail = sample_thread_detail();
    detail.code_refs.clear();
    detail.comments.clear();
    detail.commit_links.clear();
    // Place "alpha beta" right across the wrap boundary of width 46 (50 cols - 4 card padding/border).
    detail.item.body = "0123456789 0123456789 0123456789 012345 alpha beta end".into();

    let conn_reqs = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let thread_seq = conn_reqs
        .iter()
        .find_map(|r| match r {
            WorkerRequest::GetItem {
                seq,
                target: LoadTarget::ThreadView,
                ..
            } => Some(*seq),
            _ => None,
        })
        .expect("thread request");
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: thread_seq,
        target: LoadTarget::ThreadView,
        detail,
    });

    let _ = app.handle_key(key(KeyCode::Char('/')));
    for ch in "\"alpha beta\"".chars() {
        let _ = app.handle_key(key(KeyCode::Char(ch)));
    }
    let _ = app.handle_key(key(KeyCode::Enter));

    let buf = render_to_buffer(&mut app, &mut cache, 50, 18);
    let text = buffer_text(&buf);
    assert!(
        text.contains("(1/1)"),
        "wrapped quoted phrase should count as a single match, got:\n{text}"
    );
    let thread = app.thread.as_ref().unwrap();
    assert_eq!(thread.match_spans.len(), 1);
    let (start_row, end_row) = thread.match_spans[0];
    assert!(
        end_row > start_row,
        "expected match span to cross wrapped lines: {:?}",
        thread.match_spans
    );
}

/// Opens the Thread View for `detail` and returns the text rows of the metadata block
/// (everything between the header row and the horizontal separator).
fn thread_meta_rows(detail: ThreadDetail, width: u16, height: u16) -> Vec<String> {
    let mut app = App::new(Some(sample_git_ctx()), Some(42));
    let mut cache = ThreadRenderCache::default();
    let _ = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: 1,
        target: LoadTarget::ThreadView,
        detail,
    });
    let buf = render_to_buffer(&mut app, &mut cache, width, height);
    let rows: Vec<String> = (0..buf.area.height).map(|y| row_text(&buf, y)).collect();
    let sep_y = (1..rows.len())
        .find(|&y| !rows[y].is_empty() && rows[y].chars().all(|c| c == '─'))
        .expect("metadata bottom separator row");
    rows[1..sep_y].to_vec()
}

#[test]
fn preview_and_thread_show_created_and_updated_timestamps_narrow_and_wide() {
    // Wide split: preview shows the full timestamps; the list row stays unlabeled.
    let mut app = App::new(Some(sample_git_ctx()), None);
    let mut cache = ThreadRenderCache::default();
    let init_reqs = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let list_seq = match init_reqs[0] {
        WorkerRequest::ListItems { seq, .. } => seq,
        _ => unreachable!(),
    };
    let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
        seq: list_seq,
        items: sample_items(),
    });
    let resize_reqs = app.on_resize(140);
    let preview_seq = match resize_reqs[0] {
        WorkerRequest::GetItem {
            seq,
            target: LoadTarget::PreviewPane,
            ..
        } => seq,
        _ => unreachable!(),
    };
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: preview_seq,
        target: LoadTarget::PreviewPane,
        detail: sample_thread_detail(),
    });
    let buf = render_to_buffer(&mut app, &mut cache, 140, 36);
    let [list_rect, preview_rect] =
        Layout::horizontal([Constraint::Percentage(40), Constraint::Percentage(60)])
            .areas(Rect::new(0, 1, 140, 34));
    let preview_rows: Vec<String> = (0..buf.area.height)
        .map(|y| {
            row_slice(
                &buf,
                y,
                preview_rect.x + 1,
                preview_rect.x + preview_rect.width - 1,
            )
        })
        .collect();
    assert!(
        preview_rows
            .iter()
            .any(|r| r.contains("created 2h ago · updated 30m ago")),
        "wide preview must show the full timestamps within its borders"
    );
    let list_row = (0..buf.area.height)
        .map(|y| row_slice(&buf, y, list_rect.x, list_rect.x + list_rect.width))
        .find(|r| r.contains("* #42"))
        .expect("list row for #42");
    assert!(list_row.contains("30m ago"), "list row: {list_row:?}");
    assert!(
        !list_row.contains("created") && !list_row.contains("updated"),
        "list row must stay unlabeled: {list_row:?}"
    );

    // Thread View at 80 cols: timestamps on their own line.
    let rows = thread_meta_rows(sample_thread_detail(), 80, 24);
    assert!(
        rows.iter()
            .any(|r| r.contains("created 2h ago · updated 30m ago")),
        "{rows:#?}"
    );

    // Thread View at 200 cols: inline on the info row.
    let rows = thread_meta_rows(sample_thread_detail(), 200, 40);
    assert!(
        rows.iter()
            .any(|r| r.contains("by alice  ·  created 2h ago")),
        "{rows:#?}"
    );

    // Never updated: `created` only, no `updated` anywhere in the meta block (all widths).
    let mut never = sample_thread_detail();
    never.item.updated_at = never.item.created_at.clone();
    for (w, h) in [(80, 24), (200, 40), (36, 20)] {
        let rows = thread_meta_rows(never.clone(), w, h);
        assert!(
            rows.iter().any(|r| r.contains("created 2h ago")),
            "{w}: {rows:#?}"
        );
        assert!(
            rows.iter().all(|r| !r.contains("updated")),
            "{w}: {rows:#?}"
        );
    }

    // Very narrow Thread View with old dates: created/updated stacked on separate rows.
    let mut old = sample_thread_detail();
    old.item.created_at = "2026-10-01T12:00:00Z".to_string();
    old.item.updated_at = "2026-11-15T12:00:00Z".to_string();
    let rows = thread_meta_rows(old, 36, 20);
    let c = rows.iter().position(|r| r.contains("created 2026-10-01"));
    let u = rows.iter().position(|r| r.contains("updated 2026-11-15"));
    assert!(c.is_some() && u.is_some(), "{rows:#?}");
    assert_ne!(c, u, "{rows:#?}");
}

#[test]
fn footer_notices_expire_and_refresh_shows_outcome() {
    use std::time::Instant;

    let mut app = App::new(Some(sample_git_ctx()), None);
    let mut cache = ThreadRenderCache::default();

    let init_reqs = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let list_seq = match init_reqs[0] {
        WorkerRequest::ListItems { seq, .. } => seq,
        _ => unreachable!(),
    };
    let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
        seq: list_seq,
        items: sample_items(),
    });

    // Tab shows "Kind: issues", then reverts to keybind hints after TTL.
    let _ = app.handle_key(key(KeyCode::Tab));
    let buf = render_to_buffer(&mut app, &mut cache, 80, 24);
    assert!(row_text(&buf, 23).contains("Kind: issues"));
    let exp = app.status.as_ref().unwrap().expires_at.unwrap();
    let _ = app.tick(exp);
    let buf = render_to_buffer(&mut app, &mut cache, 80, 24);
    let footer = row_text(&buf, 23);
    assert!(footer.contains("j/k:nav"), "footer={footer:?}");
    assert!(footer.contains("Enter:open"), "footer={footer:?}");

    // R shows persistent "Refreshing…", then "Refreshed", then keybind hints.
    let refresh_reqs = app.handle_key(key(KeyCode::Char('R')));
    let refresh_seq = match refresh_reqs[0] {
        WorkerRequest::ListItems { seq, .. } => seq,
        _ => unreachable!(),
    };
    let _ = app.tick(Instant::now() + Duration::from_secs(10));
    let buf = render_to_buffer(&mut app, &mut cache, 80, 24);
    assert!(row_text(&buf, 23).contains("Refreshing…"));

    let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
        seq: refresh_seq,
        items: sample_items(),
    });
    let buf = render_to_buffer(&mut app, &mut cache, 80, 24);
    assert!(row_text(&buf, 23).contains("Refreshed"));
    let exp = app.status.as_ref().unwrap().expires_at.unwrap();
    let _ = app.tick(exp);
    let buf = render_to_buffer(&mut app, &mut cache, 80, 24);
    assert!(row_text(&buf, 23).contains("j/k:nav"));

    // Failed R shows "Refresh failed: …" in Color::LightRed, then reverts to keybind hints.
    let fail_reqs = app.handle_key(key(KeyCode::Char('R')));
    let fail_seq = match fail_reqs[0] {
        WorkerRequest::ListItems { seq, .. } => seq,
        _ => unreachable!(),
    };
    let _ = app.handle_worker_event(WorkerEvent::RequestError {
        seq: fail_seq,
        message: "db locked".into(),
    });
    let buf = render_to_buffer(&mut app, &mut cache, 80, 24);
    let fail_footer = row_text(&buf, 23);
    assert!(
        fail_footer.contains("Refresh failed: db locked"),
        "fail_footer={fail_footer:?}"
    );
    assert_substr_style(
        &buf,
        23,
        "Refresh failed: db locked",
        Color::LightRed,
        true,
        "refresh failed footer",
    );
    let exp = app.status.as_ref().unwrap().expires_at.unwrap();
    let _ = app.tick(exp);
    let buf = render_to_buffer(&mut app, &mut cache, 80, 24);
    assert!(row_text(&buf, 23).contains("j/k:nav"));
}

#[test]
fn footer_dynamic_pin_status_and_conditional_ref_hints() {
    let mut cache = ThreadRenderCache::default();

    // 1. List View dynamic `p` label across 80 and 140 cols.
    let mut list_app = App::new(Some(sample_git_ctx()), None);
    let init_reqs = list_app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let list_seq = match init_reqs[0] {
        WorkerRequest::ListItems { seq, .. } => seq,
        _ => unreachable!(),
    };
    let _ = list_app.handle_worker_event(WorkerEvent::ItemsLoaded {
        seq: list_seq,
        items: sample_items(), // #42 pinned, #17 unpinned
    });
    list_app.status = None;

    for (w, h) in [(80, 24), (140, 36)] {
        let buf = render_to_buffer(&mut list_app, &mut cache, w, h);
        let footer = row_text(&buf, h - 1);
        assert!(
            footer.contains("p:unpin"),
            "pinned item at {w}x{h} should show p:unpin: {footer:?}"
        );
        assert!(
            !footer.contains("p:pin"),
            "pinned item at {w}x{h} should not show p:pin: {footer:?}"
        );
        let p_col = u16::try_from(
            footer[..footer.find("p:unpin").expect("p:unpin col")]
                .chars()
                .count(),
        )
        .unwrap();
        let p_cell = &buf[(p_col, h - 1)];
        assert_eq!(
            p_cell.fg,
            Color::Cyan,
            "list {w} key p expected fg Cyan, got {:?}",
            p_cell.fg
        );
        assert!(
            p_cell.modifier.contains(Modifier::BOLD),
            "list {w} key p expected bold, got {:?}",
            p_cell.modifier
        );
        assert_substr_style(
            &buf,
            h - 1,
            ":unpin",
            Color::Gray,
            false,
            &format!("list {w} label :unpin"),
        );
    }

    // Move selection to #17 (unpinned).
    let _ = list_app.handle_key(key(KeyCode::Char('j')));
    list_app.status = None;
    for (w, h) in [(80, 24), (140, 36)] {
        let buf = render_to_buffer(&mut list_app, &mut cache, w, h);
        let footer = row_text(&buf, h - 1);
        assert!(
            footer.contains("p:pin"),
            "unpinned item at {w}x{h} should show p:pin: {footer:?}"
        );
        assert!(
            !footer.contains("p:unpin"),
            "unpinned item at {w}x{h} should not show p:unpin: {footer:?}"
        );
    }

    // 2. Thread View dynamic `x`, `p`, and conditional `@ref` hints.
    let mut thread_app = App::new(Some(sample_git_ctx()), Some(42));
    let _ = thread_app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let _ = thread_app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: 1,
        target: LoadTarget::ThreadView,
        detail: sample_thread_detail(), // open, pinned, body @ref
    });
    thread_app.status = None;

    let buf = render_to_buffer(&mut thread_app, &mut cache, 140, 36);
    let footer = row_text(&buf, 35);
    assert!(footer.contains("x:close"), "footer={footer:?}");
    assert!(footer.contains("p:unpin"), "footer={footer:?}");
    assert!(footer.contains("[/]:refs"), "footer={footer:?}");
    assert!(footer.contains("o:open ref"), "footer={footer:?}");
    assert!(!footer.contains("close/reopen"), "footer={footer:?}");

    // Mutate to closed + unpinned via ItemMutated, clear transient status notice.
    let mut mutated = sample_thread_detail();
    mutated.item.status = ItemStatus::Closed;
    mutated.item.pinned = false;
    let _ = thread_app.handle_worker_event(WorkerEvent::ItemMutated {
        seq: 2,
        action: MutationKind::Status(ItemStatus::Closed),
        detail: mutated,
    });
    thread_app.status = None;

    let buf = render_to_buffer(&mut thread_app, &mut cache, 140, 36);
    let footer = row_text(&buf, 35);
    assert!(footer.contains("x:reopen"), "footer={footer:?}");
    assert!(footer.contains("p:pin"), "footer={footer:?}");
    assert!(!footer.contains("x:close"), "footer={footer:?}");
    assert!(!footer.contains("p:unpin"), "footer={footer:?}");

    // Thread with no @refs on item or comments omits [/]:refs and o:open ref.
    let mut no_refs = sample_thread_detail();
    no_refs.item.body = "Plain discussion without code refs.".to_string();
    no_refs.code_refs.clear();
    let _ = thread_app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: 3,
        target: LoadTarget::ThreadView,
        detail: no_refs,
    });
    thread_app.status = None;

    let buf = render_to_buffer(&mut thread_app, &mut cache, 140, 36);
    let footer = row_text(&buf, 35);
    assert!(!footer.contains("[/]:refs"), "footer={footer:?}");
    assert!(!footer.contains("o:open ref"), "footer={footer:?}");
    assert!(!footer.contains("o:open"), "footer={footer:?}");

    // Thread with empty item code_refs and a reply @ref renders [/]:refs and o:open ref.
    let mut reply_ref = sample_thread_detail();
    reply_ref.item.body = "No body refs here.".to_string();
    reply_ref.code_refs.clear();
    reply_ref.comments[0].comment.body = "See reply ref:\n\n@ref src/sync.rs:11".to_string();
    reply_ref.comments[0].code_refs = vec![CodeRef {
        id: 2,
        item_id: 42,
        comment_id: Some(10),
        ref_key: "src/sync.rs:11".to_string(),
        commit_sha: "9f4a21c01234567890abcdef".to_string(),
        path: "src/sync.rs".to_string(),
        start_line: 10,
        end_line: 13,
        highlight_line: Some(11),
        content: "fn retry() {}".to_string(),
    }];
    let _ = thread_app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: 4,
        target: LoadTarget::ThreadView,
        detail: reply_ref,
    });
    thread_app.status = None;

    let buf = render_to_buffer(&mut thread_app, &mut cache, 140, 36);
    let footer = row_text(&buf, 35);
    assert!(footer.contains("[/]:refs"), "footer={footer:?}");
    assert!(footer.contains("o:open ref"), "footer={footer:?}");
}

#[test]
fn thread_view_body_and_replies_cards_scroll_together_and_handle_overflow() {
    use crossterm::event::{MouseEvent, MouseEventKind};
    use std::time::Instant;

    let mut cache = ThreadRenderCache::default();
    let mut app = App::new(Some(sample_git_ctx()), Some(42));
    let _ = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });

    // 0 replies heading + "(no replies)" placeholder.
    let mut d0 = sample_thread_detail();
    d0.comments.clear();
    d0.commit_links.clear();
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: 1,
        target: LoadTarget::ThreadView,
        detail: d0,
    });
    let buf0 = render_to_buffer(&mut app, &mut cache, 90, 30);
    let t0 = buffer_text(&buf0);
    assert!(t0.contains("0 replies"), "missing '0 replies':\n{t0}");
    assert!(t0.contains("(no replies)"), "missing '(no replies)':\n{t0}");
    assert!(!t0.contains("Discussion"));

    // 1 reply heading.
    let d1 = sample_thread_detail();
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: 2,
        target: LoadTarget::ThreadView,
        detail: d1,
    });
    let buf1 = render_to_buffer(&mut app, &mut cache, 90, 30);
    assert!(buffer_text(&buf1).contains("1 reply"));

    // 2 replies heading.
    let mut d2 = sample_thread_detail();
    d2.comments.push(CommentDetail {
        comment: Comment {
            id: 11,
            item_id: 42,
            author: "carol".into(),
            body: "Second reply.".into(),
            created_at: "2026-12-25T11:15:00Z".into(),
            updated_at: "2026-12-25T11:15:00Z".into(),
        },
        code_refs: vec![],
    });
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: 3,
        target: LoadTarget::ThreadView,
        detail: d2,
    });
    let buf2 = render_to_buffer(&mut app, &mut cache, 90, 30);
    assert!(buffer_text(&buf2).contains("2 replies"));

    // Overflowing body + reply: scroll seamlessly from Body into Replies in one scroll buffer,
    // and confirm scrollbar occupies rightmost col (w-1) leaving card border '│' at w-2 intact.
    let mut long = sample_thread_detail();
    long.code_refs.clear();
    long.commit_links.clear();
    long.item.body = (1..=15)
        .map(|i| format!("BODY_LINE_{i:02}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    long.comments[0].comment.body = "REPLY_BOTTOM_MARKER".into();
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: 4,
        target: LoadTarget::ThreadView,
        detail: long,
    });
    let w = 90u16;
    let h = 20u16;
    let top_buf = render_to_buffer(&mut app, &mut cache, w, h);
    let top_text = buffer_text(&top_buf);
    let feed_area = app.thread.as_ref().unwrap().feed_area.unwrap();
    assert!(!top_text.contains("╭ Body "));
    assert!(
        row_text(&top_buf, feed_area.y).starts_with("╭───"),
        "expected plain Body card top border at row {}, got {:?}",
        feed_area.y,
        row_text(&top_buf, feed_area.y)
    );
    assert!(top_text.contains("BODY_LINE_01"));
    assert!(!top_text.contains("REPLY_BOTTOM_MARKER"));

    // Scrollbar in column w-1; card border '│' intact in column w-2.
    let has_scrollbar = (feed_area.y..feed_area.y + feed_area.height).any(|y| {
        let sym = top_buf[(w - 1, y)].symbol();
        sym == "█" || sym == "│" || sym == "║"
    });
    assert!(
        has_scrollbar,
        "expected vertical scrollbar at col {}",
        w - 1
    );
    let has_intact_card_border = (feed_area.y + 1..feed_area.y + feed_area.height)
        .any(|y| top_buf[(w - 2, y)].symbol() == "│" && top_buf[(w - 2, y)].fg == Color::DarkGray);
    assert!(
        has_intact_card_border,
        "expected intact DarkGray card right border at col {}",
        w - 2
    );

    // Scroll down via `j` and mouse wheel until reaching the reply card.
    for _ in 0..25 {
        let _ = app.handle_key(key(KeyCode::Char('j')));
    }
    let _ = app.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 10,
            row: feed_area.y + 2,
            modifiers: KeyModifiers::NONE,
        },
        Instant::now(),
    );
    let bottom_buf = render_to_buffer(&mut app, &mut cache, w, h);
    let bottom_text = buffer_text(&bottom_buf);
    assert!(
        !bottom_text.contains("BODY_LINE_01"),
        "expected top of Body card to scroll off-screen"
    );
    assert!(
        bottom_text.contains("1 reply"),
        "expected '1 reply' card to scroll into view:\n{bottom_text}"
    );
    assert!(
        bottom_text.contains("REPLY_BOTTOM_MARKER"),
        "expected reply body to scroll into view:\n{bottom_text}"
    );
}

#[test]
fn thread_view_header_shows_repo_and_id_breadcrumb() {
    use lore_client::tui::state::RepoScope;

    let mut cache = ThreadRenderCache::default();

    // 1. Loaded Thread View: shows `lore  repo: billing > #42` and omits List View clutter.
    let mut app = App::new(Some(sample_git_ctx()), Some(42));
    let _ = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: 1,
        target: LoadTarget::ThreadView,
        detail: sample_thread_detail(),
    });
    let buf = render_to_buffer(&mut app, &mut cache, 100, 24);
    let header = row_text(&buf, 0);
    assert!(header.contains("lore"), "header={header:?}");
    assert!(header.contains("repo: billing > #42"), "header={header:?}");
    assert!(header.contains("● alice"), "header={header:?}");
    assert!(!header.contains("all kinds"), "header={header:?}");
    assert!(!header.contains("items"), "header={header:?}");
    assert!(!header.contains("open"), "header={header:?}");
    assert_substr_style(&buf, 0, " > ", Color::DarkGray, false, "breadcrumb sep");
    assert_substr_style(&buf, 0, "#42", Color::Yellow, true, "breadcrumb id");
    assert_substr_style(
        &buf,
        0,
        "repo: billing",
        Color::Cyan,
        true,
        "breadcrumb repo",
    );

    // 2. Loaded Thread View under AllRepos scope still displays the thread's own repo.
    app.filter.scope = RepoScope::AllRepos;
    let all_scope_buf = render_to_buffer(&mut app, &mut cache, 100, 24);
    let all_scope_header = row_text(&all_scope_buf, 0);
    assert!(
        all_scope_header.contains("repo: billing > #42"),
        "header={all_scope_header:?}"
    );
    assert!(
        !all_scope_header.contains("ALL REPOS"),
        "header={all_scope_header:?}"
    );

    // 3. Loading Thread View fallbacks.
    // 3a. Matching item in app.items (even under AllRepos) uses item's repo.
    let mut loading_from_list = App::new(None, Some(42));
    loading_from_list.connection = ConnectionState::Connected {
        user: "alice".into(),
        server_version: 1,
    };
    loading_from_list.items = sample_items();
    let header_3a = row_text(
        &render_to_buffer(&mut loading_from_list, &mut cache, 100, 24),
        0,
    );
    assert!(
        header_3a.contains("repo: billing > #42"),
        "header={header_3a:?}"
    );

    // 3b. CurrentRepo with empty app.items uses local repo scope.
    let mut loading_local = App::new(Some(sample_git_ctx()), Some(99));
    loading_local.connection = ConnectionState::Connected {
        user: "alice".into(),
        server_version: 1,
    };
    let header_3b = row_text(
        &render_to_buffer(&mut loading_local, &mut cache, 100, 24),
        0,
    );
    assert!(
        header_3b.contains("repo: billing > #99"),
        "header={header_3b:?}"
    );

    // 3c. AllRepos with empty app.items omits `repo: ... > ` cleanly.
    let mut loading_outside = App::new(None, Some(99));
    loading_outside.connection = ConnectionState::Connected {
        user: "alice".into(),
        server_version: 1,
    };
    let header_3c = row_text(
        &render_to_buffer(&mut loading_outside, &mut cache, 100, 24),
        0,
    );
    assert!(header_3c.contains("lore  #99"), "header={header_3c:?}");
    assert!(!header_3c.contains("repo:"), "header={header_3c:?}");
    assert!(!header_3c.contains("ALL REPOS"), "header={header_3c:?}");

    // 4. Narrow terminal truncates long repo name while keeping #42 and connection indicator.
    let mut long_repo_detail = sample_thread_detail();
    long_repo_detail.item.repo = "very-long-monorepo-service-name".to_string();
    let mut narrow_app = App::new(Some(sample_git_ctx()), Some(42));
    let _ = narrow_app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let _ = narrow_app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: 1,
        target: LoadTarget::ThreadView,
        detail: long_repo_detail,
    });
    let narrow_header = row_text(&render_to_buffer(&mut narrow_app, &mut cache, 42, 24), 0);
    assert!(narrow_header.contains('…'), "header={narrow_header:?}");
    assert!(narrow_header.contains("#42"), "header={narrow_header:?}");
    assert!(
        narrow_header.contains("● alice"),
        "header={narrow_header:?}"
    );

    // 5. Returning to List View restores filter/count header on both narrow and wide terminals.
    let back_reqs = app.handle_key(key(KeyCode::Char('q')));
    app.filter.scope = RepoScope::CurrentRepo("billing".into());
    if let Some(WorkerRequest::ListItems { seq, .. }) = back_reqs.first() {
        let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: *seq,
            items: sample_items(),
        });
    }
    for (w, h) in [(80, 24), (140, 36)] {
        let list_header = row_text(&render_to_buffer(&mut app, &mut cache, w, h), 0);
        assert!(
            list_header.contains("repo: billing"),
            "{w}: header={list_header:?}"
        );
        assert!(list_header.contains("open"), "{w}: header={list_header:?}");
        assert!(
            list_header.contains("all kinds"),
            "{w}: header={list_header:?}"
        );
        assert!(
            list_header.contains("2 items"),
            "{w}: header={list_header:?}"
        );
        assert!(
            !list_header.contains(" > #42"),
            "{w}: header={list_header:?}"
        );
    }
}

#[test]
fn verbose_footer_hint_help_overlay_and_modal_rendering() {
    use lore_client::verbose::{LogKind, VerboseLogEntry};

    let mut cache = ThreadRenderCache::default();

    // Non-verbose omits L:logs from footer and L from help overlay.
    let mut quiet = App::new(Some(sample_git_ctx()), None);
    let _ = quiet.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let quiet_buf = render_to_buffer(&mut quiet, &mut cache, 140, 30);
    let quiet_text = buffer_text(&quiet_buf);
    assert!(!quiet_text.contains("L:logs"));

    let _ = quiet.handle_key(key(KeyCode::Char('?')));
    let quiet_help = buffer_text(&render_to_buffer(&mut quiet, &mut cache, 80, 28));
    assert!(!quiet_help.contains("Toggle verbose log modal"));

    // Verbose renders L:logs in footer and L in help overlay.
    let mut app = App::new(Some(sample_git_ctx()), None).with_verbose(true);
    let _ = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let wide_buf = render_to_buffer(&mut app, &mut cache, 140, 30);
    assert!(buffer_text(&wide_buf).contains("L:logs"));

    let _ = app.handle_key(key(KeyCode::Char('?')));
    let help_text = buffer_text(&render_to_buffer(&mut app, &mut cache, 80, 28));
    assert!(help_text.contains("Toggle verbose log modal"));
    let _ = app.handle_key(key(KeyCode::Esc));

    // Open empty verbose modal.
    let _ = app.handle_key(key(KeyCode::Char('L')));
    let empty_text = buffer_text(&render_to_buffer(&mut app, &mut cache, 90, 24));
    assert!(empty_text.contains("Verbose Log (0 entries)"));
    assert!(empty_text.contains("No verbose output recorded yet."));
    assert!(empty_text.contains("L/Esc:close"));

    // Populate with long entries and verify wrapping, timestamp formatting, and clear.
    app.seed_verbose_logs(vec![
        VerboseLogEntry::now(
            LogKind::Info,
            "config: LORE_LOCAL_CMD -> lored --db /tmp/lore.db --user alice",
        ),
        VerboseLogEntry::now(
            LogKind::Request,
            r#"{"req_id":1,"type":"list_items","filter":{"repo":"billing","status":"open","search":"very_long_search_query_wrapping_test"}}"#,
        ),
        VerboseLogEntry::now(
            LogKind::Response,
            r#"(12ms) {"req_id":1,"type":"items","items":[]}"#,
        ),
    ]);
    let populated_text = buffer_text(&render_to_buffer(&mut app, &mut cache, 80, 24));
    assert!(populated_text.contains("3 entries · following"));
    assert!(populated_text.contains("INF config:"));
    assert!(populated_text.contains("-->"));
    assert!(populated_text.contains("<-- (12ms)"));
    assert!(populated_text.contains("very_long_search_query_wrapping_test"));
}

#[test]
fn worker_emits_verbose_events_only_when_enabled() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("lore.db");
    let lored = common::lored_bin();
    assert!(lored.exists(), "lored binary missing");

    let target = TransportTarget::LocalCommand {
        program: lored.to_string_lossy().into_owned(),
        args: vec![
            "--db".into(),
            db_path.to_string_lossy().into_owned(),
            "--user".into(),
            "alice".into(),
        ],
    };

    // Verbose disabled: no VerboseLog events emitted.
    let quiet_worker = TuiWorker::spawn_with_verbose(target.clone(), false, None);
    let timeout = Duration::from_secs(5);
    match quiet_worker.recv_timeout(timeout).expect("Connected") {
        WorkerEvent::Connected { .. } => {}
        other => panic!("expected Connected directly, got {other:?}"),
    }
    quiet_worker.shutdown();

    // Verbose enabled: emits spawning, hello, hello_ok, connected, and staleness timing.
    let verbose_worker = TuiWorker::spawn_with_verbose(target, true, None);
    let mut seen_logs = Vec::new();
    let mut connected = false;
    while !connected {
        match verbose_worker.recv_timeout(timeout).expect("event") {
            WorkerEvent::VerboseLog(entry) => seen_logs.push(entry),
            WorkerEvent::Connected { .. } => connected = true,
            other => panic!("unexpected event {other:?}"),
        }
    }
    assert!(
        seen_logs
            .iter()
            .any(|e| e.message.contains("transport: spawning")),
        "logs={seen_logs:?}"
    );
    assert!(
        seen_logs
            .iter()
            .any(|e| e.message.contains(r#""type":"hello""#)),
        "logs={seen_logs:?}"
    );
    assert!(
        seen_logs
            .iter()
            .any(|e| e.message.contains(r#""type":"hello_ok""#)),
        "logs={seen_logs:?}"
    );

    verbose_worker.send(WorkerRequest::CheckStaleness {
        seq: 1,
        item_id: 42,
        target: LoadTarget::ThreadView,
        repo_root: dir.path().to_path_buf(),
        code_refs: vec![],
    });
    let mut saw_staleness_log = false;
    loop {
        match verbose_worker.recv_timeout(timeout).expect("event") {
            WorkerEvent::VerboseLog(entry) => {
                if entry.message.contains("staleness: item #42") {
                    saw_staleness_log = true;
                }
            }
            WorkerEvent::StalenessChecked { .. } => break,
            other => panic!("unexpected event {other:?}"),
        }
    }
    assert!(saw_staleness_log);
    verbose_worker.shutdown();
}

#[cfg(unix)]
#[test]
fn worker_wakes_callback_and_coalesces_superseded_preview_fetches() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = TempDir::new().expect("tempdir");
    // Mock NDJSON server that sleeps briefly on `list_items` so the queued preview fetches
    // build up in the worker backlog, then records every `get_item` id it actually receives.
    let seen_file = dir.path().join("seen_get_item.txt");
    let script = dir.path().join("slow_mock_server.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\n\
             while IFS= read -r line; do\n\
               req_id=$(printf '%s' \"$line\" | sed -n 's/.*\"req_id\":\\([0-9]*\\).*/\\1/p')\n\
               case \"$line\" in\n\
                 *'\"type\":\"hello\"'*)\n\
                   printf '{{\"req_id\":%s,\"type\":\"hello_ok\",\"server_version\":1,\"user\":\"alice\"}}\\n' \"$req_id\"\n\
                   ;;\n\
                 *'\"type\":\"list_items\"'*)\n\
                   sleep 0.15\n\
                   printf '{{\"req_id\":%s,\"type\":\"items\",\"items\":[]}}\\n' \"$req_id\"\n\
                   ;;\n\
                 *'\"type\":\"get_item\"'*)\n\
                   item_id=$(printf '%s' \"$line\" | sed -n 's/.*\"id\":\\([0-9]*\\).*/\\1/p')\n\
                   printf '%s\\n' \"$item_id\" >> '{}'\n\
                   printf '{{\"req_id\":%s,\"type\":\"item_detail\",\"detail\":{{\"item\":{{\"id\":%s,\"repo\":\"billing\",\"kind\":\"issue\",\"status\":\"open\",\"pinned\":false,\"title\":\"T\",\"body\":\"B\",\"author\":\"alice\",\"branch\":null,\"commit_sha\":null,\"created_at\":\"2026-12-25T10:00:00Z\",\"updated_at\":\"2026-12-25T10:00:00Z\"}},\"tags\":[],\"code_refs\":[],\"comments\":[],\"commit_links\":[]}}}}\\n' \"$req_id\" \"$item_id\"\n\
                   ;;\n\
               esac\n\
             done\n",
            seen_file.display()
        ),
    )
    .expect("write mock server");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
    }

    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_clone = Arc::clone(&wake_count);
    let wake = Arc::new(move || {
        wake_clone.fetch_add(1, Ordering::Relaxed);
    });

    let target = TransportTarget::LocalCommand {
        program: script.to_string_lossy().into_owned(),
        args: vec![],
    };
    let worker = TuiWorker::spawn_with_options(
        target,
        lore_client::config::DEFAULT_TIMEOUT,
        true,
        None,
        Some(wake),
    );
    let timeout = Duration::from_secs(5);

    // Wait for Connected.
    loop {
        match worker.recv_timeout(timeout).expect("event") {
            WorkerEvent::Connected { .. } => break,
            WorkerEvent::VerboseLog(_) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(wake_count.load(Ordering::Relaxed) >= 1);

    // Enqueue a slow non-preview ListItems, then 3 back-to-back PreviewPane GetItems, then another
    // non-preview ListItems. While ListItems #1 blocks the worker, previews #1 and #2 must be
    // coalesced away, leaving only preview #3 and both ListItems responses.
    worker.send(WorkerRequest::ListItems {
        seq: 1,
        filter: ListItemsFilter::default(),
    });
    worker.send(WorkerRequest::GetItem {
        seq: 2,
        id: 101,
        target: LoadTarget::PreviewPane,
    });
    worker.send(WorkerRequest::GetItem {
        seq: 3,
        id: 102,
        target: LoadTarget::PreviewPane,
    });
    worker.send(WorkerRequest::GetItem {
        seq: 4,
        id: 103,
        target: LoadTarget::PreviewPane,
    });
    worker.send(WorkerRequest::ListItems {
        seq: 5,
        filter: ListItemsFilter::default(),
    });

    let mut list_seqs = Vec::new();
    let mut loaded_ids = Vec::new();
    let mut skipped_logs = 0usize;
    while list_seqs.len() < 2 {
        match worker.recv_timeout(timeout).expect("event") {
            WorkerEvent::ItemsLoaded { seq, .. } => list_seqs.push(seq),
            WorkerEvent::ItemLoaded { detail, .. } => loaded_ids.push(detail.item.id),
            WorkerEvent::VerboseLog(entry) => {
                if entry.message.contains("skipped superseded preview fetch") {
                    skipped_logs += 1;
                }
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    assert_eq!(list_seqs, vec![1, 5]);
    assert_eq!(loaded_ids, vec![103]);
    assert_eq!(skipped_logs, 2);
    let seen = std::fs::read_to_string(&seen_file).expect("read seen ids");
    assert_eq!(seen.trim(), "103");
    worker.shutdown();
}

#[test]
fn list_header_shows_loading_while_connecting_and_dash_if_initial_connect_fails() {
    let mut app = App::new(Some(sample_git_ctx()), None);
    let mut cache = ThreadRenderCache::default();

    // 1. Initial Connecting state (before Connected triggers ListItems): never flash "0 items".
    let conn_buf = render_to_buffer(&mut app, &mut cache, 100, 24);
    let conn_text = buffer_text(&conn_buf);
    assert!(conn_text.contains("loading…"), "{conn_text}");
    assert!(!conn_text.contains("0 items"), "{conn_text}");
    assert!(conn_text.contains("Loading items…"), "{conn_text}");

    // 2. Connected with initial ListItems in flight: still shows "loading…".
    let reqs = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".to_string(),
        server_version: 1,
    });
    let seq1 = match reqs.as_slice() {
        [WorkerRequest::ListItems { seq, .. }] => *seq,
        other => panic!("expected ListItems, got {other:?}"),
    };
    let inflight_buf = render_to_buffer(&mut app, &mut cache, 100, 24);
    let inflight_text = buffer_text(&inflight_buf);
    assert!(inflight_text.contains("loading…"), "{inflight_text}");
    assert!(!inflight_text.contains("0 items"), "{inflight_text}");

    // 3. Disconnected before any ItemsLoaded: show "—" and "Unable to load items.".
    let _ = app.handle_worker_event(WorkerEvent::Disconnected {
        message: "connection refused".to_string(),
        timed_out: false,
        source: DisconnectSource::Connect,
    });
    let disc_buf = render_to_buffer(&mut app, &mut cache, 100, 24);
    let disc_text = buffer_text(&disc_buf);
    assert!(disc_text.contains("│ —"), "{disc_text}");
    assert!(!disc_text.contains("0 items"), "{disc_text}");
    assert!(!disc_text.contains("loading…"), "{disc_text}");
    assert!(disc_text.contains("Unable to load items."), "{disc_text}");
    assert!(!disc_text.contains("No items match"), "{disc_text}");

    // 4. After reconnect + ItemsLoaded(empty): show "0 items" and empty-filter message.
    let reqs2 = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".to_string(),
        server_version: 1,
    });
    let seq2 = match reqs2.as_slice() {
        [WorkerRequest::ListItems { seq, .. }] => *seq,
        other => panic!("expected ListItems, got {other:?}"),
    };
    assert_ne!(seq1, seq2);
    let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
        seq: seq2,
        items: vec![],
    });
    let empty_buf = render_to_buffer(&mut app, &mut cache, 100, 24);
    let empty_text = buffer_text(&empty_buf);
    assert!(empty_text.contains("0 items"), "{empty_text}");
    assert!(
        empty_text.contains("No items match the current filters."),
        "{empty_text}"
    );

    // 5. After loading 1 item: show "1 item".
    let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
        seq: seq2,
        items: vec![sample_items().remove(0)],
    });
    let one_buf = render_to_buffer(&mut app, &mut cache, 100, 24);
    let one_text = buffer_text(&one_buf);
    assert!(one_text.contains("1 item"), "{one_text}");
    assert!(!one_text.contains("1 items"), "{one_text}");
}

#[test]
fn connection_badges_backoff_double_r_and_no_inline_refreshing() {
    use std::time::Instant;

    let render_at = |app: &mut App, cache: &mut ThreadRenderCache, now: Instant| -> Buffer {
        let backend = TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend).expect("create TestBackend terminal");
        terminal
            .draw(|frame| draw_at(frame, app, cache, fixed_now(), now))
            .expect("draw frame");
        terminal.backend().buffer().clone()
    };

    let mut app = App::new(Some(sample_git_ctx()), Some(42));
    let mut cache = ThreadRenderCache::default();
    let t0 = Instant::now();

    // 1. Initial Connecting -> Yellow "◌ connecting…".
    let buf = render_at(&mut app, &mut cache, t0);
    assert_substr_style(
        &buf,
        0,
        "◌ connecting…",
        Color::Yellow,
        true,
        "initial connecting",
    );

    // 2. Connected with fast in-flight RPC -> Green "● alice"; Thread View has NO inline "refreshing…".
    let reqs = app.handle_worker_event_at(
        WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        },
        t0,
    );
    let thread_seq = reqs
        .iter()
        .find_map(|r| match r {
            WorkerRequest::GetItem {
                seq,
                target: LoadTarget::ThreadView,
                ..
            } => Some(*seq),
            _ => None,
        })
        .unwrap();
    let fast_buf = render_at(&mut app, &mut cache, t0 + Duration::from_millis(500));
    assert_substr_style(&fast_buf, 0, "● alice", Color::Green, true, "healthy green");

    // 3. Past 1.5s slow grace -> Yellow "◌ waiting…".
    let slow_buf = render_at(&mut app, &mut cache, t0 + Duration::from_millis(1600));
    assert_substr_style(
        &slow_buf,
        0,
        "◌ waiting…",
        Color::Yellow,
        true,
        "slow waiting yellow",
    );

    // Load thread detail and trigger R refresh -> bottom bar shows "Refreshing…", NO inline "refreshing…".
    let _ = app.handle_worker_event_at(
        WorkerEvent::ItemLoaded {
            seq: thread_seq,
            target: LoadTarget::ThreadView,
            detail: sample_thread_detail(),
        },
        t0 + Duration::from_millis(1700),
    );
    let _ = app.handle_key_at(key(KeyCode::Char('R')), t0 + Duration::from_secs(2));
    let refresh_buf = render_at(&mut app, &mut cache, t0 + Duration::from_secs(2));
    let refresh_text = buffer_text(&refresh_buf);
    assert!(
        row_text(&refresh_buf, 23).contains("Refreshing…"),
        "expected bottom status bar Refreshing…:\n{refresh_text}"
    );
    assert!(
        !refresh_text.contains("refreshing…"),
        "Thread View meta_block must not show inline refreshing…:\n{refresh_text}"
    );

    // 4. Timeout -> sticky Red "✕ retry in 2s" + banner + first R arms live prompt.
    let td = t0 + Duration::from_secs(14);
    let _ = app.handle_worker_event_at(
        WorkerEvent::Disconnected {
            message: "timed out after 12s".into(),
            timed_out: true,
            source: DisconnectSource::Read,
        },
        td,
    );
    let cd_buf = render_at(&mut app, &mut cache, td);
    assert_substr_style(
        &cd_buf,
        0,
        "✕ retry in 2s",
        Color::Red,
        true,
        "red cooldown header",
    );
    assert!(row_text(&cd_buf, 1).contains("Disconnected — retry 1/5 in 2s"));

    // Arm double-R -> footer shows live yellow countdown prompt.
    let _ = app.handle_key_at(key(KeyCode::Char('R')), td);
    let armed_buf = render_at(&mut app, &mut cache, td);
    assert_substr_style(
        &armed_buf,
        23,
        "Retrying in 2s — press R again to force retry",
        Color::Yellow,
        true,
        "double-R armed prompt",
    );

    // Second R -> sticky Red "✕ retrying…" while attempt is in flight.
    let _ = app.handle_key_at(key(KeyCode::Char('R')), td);
    let retry_buf = render_at(&mut app, &mut cache, td);
    assert_substr_style(
        &retry_buf,
        0,
        "✕ retrying…",
        Color::Red,
        true,
        "sticky red retrying",
    );
    assert!(row_text(&retry_buf, 1).contains("Disconnected — retrying (attempt 1/5)…"));

    // 5. ManualOnly -> Red "✕ disconnected" + banner "✕ disconnected — press R to reconnect".
    app.connection = ConnectionState::Disconnected {
        reason: "down".into(),
        phase: DisconnectPhase::ManualOnly,
    };
    app.status = None;
    let manual_buf = render_at(&mut app, &mut cache, td);
    assert_substr_style(
        &manual_buf,
        0,
        "✕ disconnected",
        Color::Red,
        true,
        "manual only header",
    );
    assert!(row_text(&manual_buf, 1).contains("✕ disconnected — press R to reconnect"));
    assert!(row_text(&manual_buf, 23).contains("R:reconnect"));
}

#[cfg(unix)]
#[test]
fn worker_timeout_emits_typed_disconnect_and_drops_stale_queued_reads() {
    let target = TransportTarget::LocalCommand {
        program: "sh".to_string(),
        args: vec![
            "-c".to_string(),
            r#"IFS= read -r _hello
printf '{"req_id":1,"type":"hello_ok","server_version":1,"user":"alice"}\n'
exec sleep 30"#
                .to_string(),
        ],
    };

    let worker =
        TuiWorker::spawn_with_options(target, Duration::from_millis(150), false, None, None);
    match worker
        .recv_timeout(Duration::from_secs(2))
        .expect("Connected event")
    {
        WorkerEvent::Connected { user, .. } => assert_eq!(user, "alice"),
        other => panic!("expected Connected, got {other:?}"),
    }

    // Queue two reads: the first times out, the second must be dropped silently (no duplicate Disconnected).
    worker.send(WorkerRequest::ListItems {
        seq: 1,
        filter: ListItemsFilter::default(),
    });
    worker.send(WorkerRequest::GetItem {
        seq: 2,
        id: 1,
        target: LoadTarget::ThreadView,
    });

    match worker
        .recv_timeout(Duration::from_secs(2))
        .expect("Disconnected timeout event")
    {
        WorkerEvent::Disconnected {
            timed_out,
            source,
            message,
        } => {
            assert!(timed_out, "expected timed_out=true");
            assert_eq!(source, DisconnectSource::Read);
            assert!(message.contains("timed out"), "message={message}");
        }
        other => panic!("expected Disconnected, got {other:?}"),
    }

    // No duplicate Disconnected event for queued GetItem(seq=2).
    assert!(
        worker.recv_timeout(Duration::from_millis(150)).is_err(),
        "queued stale read must not emit a duplicate Disconnected event"
    );
    worker.shutdown();
}

#[test]
fn thread_view_renders_markdown_tables_alerts_tasks_strikethrough_and_long_urls() {
    let mut app = App::new(Some(sample_git_ctx()), Some(42));
    let mut cache = ThreadRenderCache::default();
    let mut detail = sample_thread_detail();
    detail.code_refs.clear();
    let long_url = format!(
        "https://example.invalid/long/unbroken/path/{}",
        "segment-".repeat(20)
    );
    detail.item.body = format!(
        "\
| Mode | Writers | p99 |
| :--- | ---: | ---: |
| Passive | 4 | 6.4 |
| Restart | 8 | 41.2 |

> [!NOTE]
> Heads up note.

- [x] Done item
- [ ] Open item

Old ~~deprecated~~ path.

> Outer
>> Inner

{long_url}"
    );
    detail.commit_links = vec![CommitLink {
        id: 21,
        item_id: 42,
        repo: "billing".to_string(),
        commit_sha: "cafe1234567890ab".to_string(),
        author: "dave".to_string(),
        summary: "Refs #42".to_string(),
        action: CommitAction::Refs,
        created_at: "2026-12-25T11:25:00Z".to_string(),
    }];

    let _ = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: 1,
        target: LoadTarget::ThreadView,
        detail,
    });

    for (w, h) in [(80u16, 40u16), (140u16, 40u16)] {
        let buf = render_to_buffer(&mut app, &mut cache, w, h);
        let text = buffer_text(&buf);
        for needle in [
            "Mode",
            "Writers",
            "Passive",
            "41.2",
            "Heads up note.",
            "[x] Done item",
            "[ ] Open item",
            "Inner",
            "cafe123",
            "(refs)",
        ] {
            assert!(
                text.contains(needle),
                "missing {needle:?} at {w}x{h}:\n{text}"
            );
        }

        // Strikethrough modifier on "deprecated".
        let dep_row = (0..h)
            .find(|&y| row_text(&buf, y).contains("deprecated"))
            .expect("deprecated row");
        let dep_line = row_text(&buf, dep_row);
        let dep_col = u16::try_from(
            dep_line[..dep_line.find("deprecated").unwrap()]
                .chars()
                .count(),
        )
        .unwrap();
        assert!(
            buf[(dep_col, dep_row)]
                .modifier
                .contains(Modifier::CROSSED_OUT),
            "expected CROSSED_OUT on 'deprecated' at {w}x{h}"
        );

        // Long URL wraps onto multiple lines.
        let url_rows = (0..h)
            .filter(|&y| {
                let r = row_text(&buf, y);
                r.contains("https://example.invalid") || r.contains("segment-")
            })
            .count();
        assert!(
            url_rows >= 2,
            "expected wrapped URL across >= 2 rows at {w}x{h}, got {url_rows}:\n{text}"
        );

        // Refs commit link uses Cyan prefix.
        let refs_row = (0..h)
            .find(|&y| row_text(&buf, y).contains("(refs)"))
            .expect("refs row");
        assert_substr_style(
            &buf,
            refs_row,
            "● commit ",
            Color::Cyan,
            false,
            &format!("refs commit link {w}x{h}"),
        );

        // Right-edge card borders remain intact inside feed rows (x = w - 2 if scrollbar else w - 1).
        let thread = app.thread.as_ref().expect("thread state");
        let card_right = if thread.total_lines > thread.viewport_height {
            w - 2
        } else {
            w - 1
        };
        let feed_area = thread.feed_area.expect("feed_area");
        let last_card_row = feed_area
            .y
            .saturating_add(thread.total_lines.min(feed_area.height))
            .min(h - 1);
        for y in feed_area.y..last_card_row {
            let sym = buf[(card_right, y)].symbol();
            assert!(
                matches!(sym, "╭" | "╮" | "╰" | "╯" | "│"),
                "damaged right card border at ({card_right},{y}) in {w}x{h} (total={}, vp={}): {sym:?} row={:?}",
                thread.total_lines,
                thread.viewport_height,
                row_text(&buf, y)
            );
        }
    }
}

#[test]
fn thread_view_loading_and_not_loaded_placeholders() {
    let mut cache = ThreadRenderCache::default();
    let mut app = App::new(Some(sample_git_ctx()), Some(99));

    let loading_text = buffer_text(&render_to_buffer(&mut app, &mut cache, 80, 24));
    assert!(
        loading_text.contains("Loading thread #99…"),
        "{loading_text}"
    );

    let reqs = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let thread_seq = reqs
        .iter()
        .find_map(|r| match r {
            WorkerRequest::GetItem {
                seq,
                target: LoadTarget::ThreadView,
                ..
            } => Some(*seq),
            _ => None,
        })
        .expect("thread fetch");
    let _ = app.handle_worker_event(WorkerEvent::RequestError {
        seq: thread_seq,
        message: "not found".into(),
    });
    let err_text = buffer_text(&render_to_buffer(&mut app, &mut cache, 80, 24));
    assert!(err_text.contains("Thread #99 not loaded."), "{err_text}");

    let mut disc_app = App::new(Some(sample_git_ctx()), Some(99));
    let _ = disc_app.handle_worker_event(WorkerEvent::Disconnected {
        message: "refused".into(),
        timed_out: false,
        source: DisconnectSource::Connect,
    });
    let disc_text = buffer_text(&render_to_buffer(&mut disc_app, &mut cache, 80, 24));
    assert!(disc_text.contains("Thread #99 not loaded."), "{disc_text}");
}

#[test]
fn thread_view_multi_ref_cycling_scrolls_body_and_comment_refs() {
    let mut app = App::new(Some(sample_git_ctx()), Some(42));
    let mut cache = ThreadRenderCache::default();
    let mut detail = sample_thread_detail();
    let filler = (1..=22)
        .map(|i| format!("Filler line {i:02}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    detail.item.body = format!("Top note\n\n@ref src/sync.rs:11\n\n{filler}");
    detail.comments[0].comment.body = "Reply ref:\n\n@ref src/worker.rs:20".to_string();
    detail.comments[0].code_refs = vec![CodeRef {
        id: 2,
        item_id: 42,
        comment_id: Some(10),
        ref_key: "src/worker.rs:20".to_string(),
        commit_sha: "abcdef1234567890".to_string(),
        path: "src/worker.rs".to_string(),
        start_line: 19,
        end_line: 22,
        highlight_line: Some(20),
        content: "fn work() {\n    tick();\n    wait();\n}".to_string(),
    }];

    let _ = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: 1,
        target: LoadTarget::ThreadView,
        detail,
    });

    // Initially at top: comment @ref is off-screen.
    let initial_buf = render_to_buffer(&mut app, &mut cache, 90, 22);
    let initial_text = buffer_text(&initial_buf);
    assert!(initial_text.contains("src/sync.rs:10-13"));
    assert!(
        !initial_text.contains("src/worker.rs:19-22"),
        "comment @ref should start below the viewport"
    );

    // First `]` focuses body @ref.
    let _ = app.handle_key(key(KeyCode::Char(']')));
    let body_buf = render_to_buffer(&mut app, &mut cache, 90, 22);
    assert!(buffer_text(&body_buf).contains("▶ src/sync.rs:10-13"));

    // Second `]` auto-scrolls down to comment @ref with yellow border and `▶ `.
    let _ = app.handle_key(key(KeyCode::Char(']')));
    let comment_buf = render_to_buffer(&mut app, &mut cache, 90, 22);
    let comment_text = buffer_text(&comment_buf);
    assert!(
        comment_text.contains("▶ src/worker.rs:19-22"),
        "expected focused comment @ref scrolled into view:\n{comment_text}"
    );
    let has_yellow_corner = (0..comment_buf.area.height).any(|y| {
        (0..comment_buf.area.width)
            .any(|x| comment_buf[(x, y)].symbol() == "┌" && comment_buf[(x, y)].fg == Color::Yellow)
    });
    assert!(
        has_yellow_corner,
        "comment @ref card should have yellow border"
    );
    assert!(app.thread.as_ref().unwrap().scroll > 0);

    // `[` wraps back to body @ref and scrolls back up.
    let _ = app.handle_key(key(KeyCode::Char('[')));
    let back_buf = render_to_buffer(&mut app, &mut cache, 90, 22);
    assert!(buffer_text(&back_buf).contains("▶ src/sync.rs:10-13"));
}

#[test]
fn list_view_responsive_columns_all_repos_filters_and_closed_styling() {
    use lore_client::tui::state::RepoScope;

    let mut app = App::new(None, None);
    let mut cache = ThreadRenderCache::default();
    let _ = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let items = vec![
        ItemSummary {
            id: 42,
            repo: "billing".to_string(),
            kind: ItemKind::Issue,
            status: ItemStatus::Open,
            pinned: true,
            title: "Retry loop drops backoff".to_string(),
            author: "alice".to_string(),
            branch: None,
            commit_sha: None,
            tags: vec!["bug".to_string(), "ops".to_string()],
            comment_count: 2,
            created_at: "2026-12-25T10:00:00Z".to_string(),
            updated_at: "2026-12-25T11:30:00Z".to_string(),
        },
        ItemSummary {
            id: 17,
            repo: "platform".to_string(),
            kind: ItemKind::Discussion,
            status: ItemStatus::Closed,
            pinned: false,
            title: "Archive old queues".to_string(),
            author: "bob".to_string(),
            branch: None,
            commit_sha: None,
            tags: vec!["rfc".to_string()],
            comment_count: 0,
            created_at: "2026-12-25T09:00:00Z".to_string(),
            updated_at: "2026-12-25T10:00:00Z".to_string(),
        },
    ];
    let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
        seq: 1,
        items: items.clone(),
    });
    assert_eq!(app.filter.scope, RepoScope::AllRepos);

    // 96 cols (row_width = 92 >= 78): all columns visible + exact badge/status/selection colors.
    let buf96 = render_to_buffer(&mut app, &mut cache, 96, 24);
    let text96 = buffer_text(&buf96);
    for needle in [
        "ALL REPOS",
        "billing",
        "platform",
        "open",
        "closed",
        "alice",
        "bob",
        "#bug",
        "#rfc",
    ] {
        assert!(
            text96.contains(needle),
            "missing {needle:?} at 96:\n{text96}"
        );
    }
    let row_open = (0..24u16)
        .find(|&y| row_text(&buf96, y).contains("#42"))
        .expect("open row");
    assert_substr_style(&buf96, row_open, "ISS", Color::LightRed, true, "ISS badge");
    let open_line = row_text(&buf96, row_open);
    let ptr_col =
        u16::try_from(open_line[..open_line.find("▸ ").unwrap()].chars().count()).unwrap();
    assert_eq!(buf96[(ptr_col, row_open)].bg, Color::Rgb(45, 52, 68));

    let row_closed = (0..24u16)
        .find(|&y| row_text(&buf96, y).contains("#17"))
        .expect("closed row");
    assert_substr_style(
        &buf96,
        row_closed,
        "DISC",
        Color::LightBlue,
        true,
        "DISC badge",
    );
    assert_substr_style(
        &buf96,
        row_closed,
        "closed",
        Color::DarkGray,
        false,
        "closed status",
    );

    // 78 cols (row_width = 74): author hidden, status + repo visible.
    let row78 = row_text(&render_to_buffer(&mut app, &mut cache, 78, 24), row_open);
    assert!(
        !row78.contains("alice"),
        "author should hide at 78: {row78:?}"
    );
    assert!(
        row78.contains("open"),
        "status should show at 78: {row78:?}"
    );
    assert!(
        row78.contains("billing"),
        "repo should show at 78: {row78:?}"
    );

    // 74 cols (row_width = 70): status hidden, repo visible.
    let row74 = row_text(&render_to_buffer(&mut app, &mut cache, 74, 24), row_open);
    assert!(
        !row74.contains("open"),
        "status should hide at 74: {row74:?}"
    );
    assert!(
        row74.contains("billing"),
        "repo should show at 74: {row74:?}"
    );

    // 66 cols (row_width = 62): repo hidden.
    let row66 = row_text(&render_to_buffer(&mut app, &mut cache, 66, 24), row_open);
    assert!(
        !row66.contains("billing"),
        "repo should hide at 66: {row66:?}"
    );

    // 46 cols (row_width = 42, middle_budget < 24): tags hidden.
    let row46 = row_text(&render_to_buffer(&mut app, &mut cache, 46, 24), row_open);
    assert!(!row46.contains("#bug"), "tags should hide at 46: {row46:?}");

    // Verify all filter badges in header.
    let _ = app.handle_key(key(KeyCode::Char('s'))); // closed
    let _ = app.handle_key(key(KeyCode::Tab)); // issues
    app.filter.tag = Some("ops".to_string());
    let h1 = row_text(&render_to_buffer(&mut app, &mut cache, 100, 24), 0);
    assert!(h1.contains("ALL REPOS"), "h1={h1:?}");
    assert!(h1.contains("closed"), "h1={h1:?}");
    assert!(h1.contains("issues"), "h1={h1:?}");
    assert!(h1.contains("tag:ops"), "h1={h1:?}");

    let _ = app.handle_key(key(KeyCode::Char('s'))); // all status
    let _ = app.handle_key(key(KeyCode::Tab)); // discussions
    let h2 = row_text(&render_to_buffer(&mut app, &mut cache, 100, 24), 0);
    assert!(h2.contains("all status"), "h2={h2:?}");
    assert!(h2.contains("discussions"), "h2={h2:?}");
}

#[test]
fn list_view_unicode_emojis_long_title_and_many_tags_preserve_alignment() {
    let mut app = App::new(Some(sample_git_ctx()), None);
    let mut cache = ThreadRenderCache::default();
    let _ = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let long_title = format!(
        "🐛 🚀 🦀 🇫🇮 ÅÄÖ åäö extremely long regression title checking unicode truncation alignment {}",
        "overflow-word ".repeat(8)
    );
    assert!(long_title.chars().count() >= 140);
    let item = ItemSummary {
        id: 3,
        repo: "billing".to_string(),
        kind: ItemKind::Issue,
        status: ItemStatus::Open,
        pinned: false,
        title: long_title,
        author: "matti".to_string(),
        branch: None,
        commit_sha: None,
        tags: vec![
            "unicode".into(),
            "emoji".into(),
            "layout".into(),
            "trunc".into(),
            "narrow".into(),
            "wide".into(),
        ],
        comment_count: 0,
        created_at: "2026-12-25T10:00:00Z".to_string(),
        updated_at: "2026-12-25T11:30:00Z".to_string(),
    };
    let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
        seq: 1,
        items: vec![item],
    });

    for (w, h) in [(80u16, 24u16), (100u16, 24u16), (140u16, 30u16)] {
        let buf = render_to_buffer(&mut app, &mut cache, w, h);
        let list_rect = app.list_area.expect("list_area populated");
        let row_y = (list_rect.y + 1..list_rect.y + list_rect.height - 1)
            .find(|&y| {
                row_slice(&buf, y, list_rect.x, list_rect.x + list_rect.width).contains("#3")
            })
            .expect("item #3 row");
        let slice = row_slice(&buf, row_y, list_rect.x, list_rect.x + list_rect.width);
        assert!(
            slice.contains('…'),
            "expected ellipsis at {w}x{h}: {slice:?}"
        );
        assert!(
            slice.contains("0r"),
            "missing reply count at {w}x{h}: {slice:?}"
        );
        assert!(
            slice.contains("30m ago"),
            "missing relative time at {w}x{h}: {slice:?}"
        );
        let right_x = list_rect.x + list_rect.width - 1;
        for y in (list_rect.y + 1)..(list_rect.y + list_rect.height - 1) {
            assert_eq!(
                buf[(right_x, y)].symbol(),
                "│",
                "right border broken at ({right_x},{y}) in {w}x{h}"
            );
        }
    }
}

#[test]
fn list_view_vertical_scroll_on_overflowing_item_list() {
    let mut app = App::new(Some(sample_git_ctx()), None);
    let mut cache = ThreadRenderCache::default();
    let _ = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let items: Vec<ItemSummary> = (1..=35)
        .map(|id| ItemSummary {
            id,
            repo: "billing".to_string(),
            kind: ItemKind::Issue,
            status: ItemStatus::Open,
            pinned: false,
            title: format!("Overflow item {id:02}"),
            author: "alice".to_string(),
            branch: None,
            commit_sha: None,
            tags: vec![],
            comment_count: 0,
            created_at: "2026-12-25T10:00:00Z".to_string(),
            updated_at: "2026-12-25T11:30:00Z".to_string(),
        })
        .collect();
    let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded { seq: 1, items });

    // 80x16 -> 12 visible rows inside list borders.
    let top = buffer_text(&render_to_buffer(&mut app, &mut cache, 80, 16));
    assert!(
        top.contains("▸   #1 ") && top.contains("Overflow item 12"),
        "{top}"
    );
    assert!(!top.contains("Overflow item 35"), "{top}");

    let _ = app.handle_key(key(KeyCode::End));
    let end = buffer_text(&render_to_buffer(&mut app, &mut cache, 80, 16));
    assert!(end.contains("▸   #35"), "{end}");
    assert!(!end.contains("Overflow item 01"), "{end}");

    let _ = app.handle_key(key(KeyCode::Home));
    let back = buffer_text(&render_to_buffer(&mut app, &mut cache, 80, 16));
    assert!(back.contains("▸   #1 "), "{back}");

    for _ in 0..15 {
        let _ = app.handle_key(key(KeyCode::Char('j')));
    }
    let mid = buffer_text(&render_to_buffer(&mut app, &mut cache, 80, 16));
    assert!(mid.contains("▸   #16"), "{mid}");
}

#[test]
fn input_bars_render_prompts_errors_and_utf8_cursor_position() {
    let mut app = App::new(Some(sample_git_ctx()), None);
    let mut cache = ThreadRenderCache::default();
    let _ = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });

    // Search prompt with ASCII + 1-col UTF-8 ('é') + 2-col emoji ('🦀') cursor math.
    let _ = app.handle_key(key(KeyCode::Char('/')));
    for ch in ['é', '🦀', 'a'] {
        let _ = app.handle_key(key(KeyCode::Char(ch)));
    }
    let (buf, cur) = render_to_buffer_and_cursor(&mut app, &mut cache, 80, 24);
    // Ratatui stores a trailing placeholder cell after a 2-column emoji in Buffer.
    assert!(row_text(&buf, 22).starts_with("Search: é🦀"));
    assert_eq!(buf[(11, 22)].symbol(), "a");
    // "Search: " (8) + 'é' (1) + '🦀' (2) + 'a' (1) = 12
    assert_eq!((cur.x, cur.y), (12, 22));

    let _ = app.handle_key(key(KeyCode::Left));
    let (_, cur) = render_to_buffer_and_cursor(&mut app, &mut cache, 80, 24);
    assert_eq!((cur.x, cur.y), (11, 22));

    let _ = app.handle_key(key(KeyCode::Left));
    let (_, cur) = render_to_buffer_and_cursor(&mut app, &mut cache, 80, 24);
    assert_eq!((cur.x, cur.y), (9, 22));

    let _ = app.handle_key(key(KeyCode::Home));
    let (_, cur) = render_to_buffer_and_cursor(&mut app, &mut cache, 80, 24);
    assert_eq!((cur.x, cur.y), (8, 22));

    let _ = app.handle_key(key(KeyCode::End));
    let (_, cur) = render_to_buffer_and_cursor(&mut app, &mut cache, 80, 24);
    assert_eq!((cur.x, cur.y), (12, 22));

    let _ = app.handle_key(key(KeyCode::Backspace));
    let (buf, cur) = render_to_buffer_and_cursor(&mut app, &mut cache, 80, 24);
    assert_eq!((cur.x, cur.y), (11, 22));
    assert!(row_text(&buf, 22).starts_with("Search: é🦀 "));

    let _ = app.handle_key(key(KeyCode::Home));
    let _ = app.handle_key(key(KeyCode::Delete));
    let (buf, cur) = render_to_buffer_and_cursor(&mut app, &mut cache, 80, 24);
    assert_eq!((cur.x, cur.y), (8, 22));
    assert!(row_text(&buf, 22).starts_with("Search: 🦀 "));

    let _ = app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    let (buf, cur) = render_to_buffer_and_cursor(&mut app, &mut cache, 80, 24);
    assert_eq!((cur.x, cur.y), (8, 22));
    assert_eq!(row_text(&buf, 22).trim_end(), "Search:");
    let _ = app.handle_key(key(KeyCode::Esc));

    // Tag filter prompt: invalid tag stays open and displays red error in footer.
    let _ = app.handle_key(key(KeyCode::Char('t')));
    for ch in "bad tag!".chars() {
        let _ = app.handle_key(key(KeyCode::Char(ch)));
    }
    let _ = app.handle_key(key(KeyCode::Enter));
    let (buf, cur) = render_to_buffer_and_cursor(&mut app, &mut cache, 80, 24);
    assert!(row_text(&buf, 22).contains("Filter tag: bad tag!"));
    assert_eq!((cur.x, cur.y), ("Filter tag: bad tag!".len() as u16, 22));
    assert!(app.status.as_ref().is_some_and(|s| s.is_error));
    let err_footer = row_text(&buf, 23);
    let first_non_space = err_footer.chars().position(|c| c != ' ').unwrap() as u16;
    assert_eq!(buf[(first_non_space, 23)].fg, Color::LightRed);
    let _ = app.handle_key(key(KeyCode::Esc));

    // Thread View Find: and Edit tags (comma-separated): prompts.
    let mut thread_app = App::new(Some(sample_git_ctx()), Some(42));
    let _ = thread_app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let _ = thread_app.handle_worker_event(WorkerEvent::ItemLoaded {
        seq: 1,
        target: LoadTarget::ThreadView,
        detail: sample_thread_detail(),
    });
    let _ = thread_app.handle_key(key(KeyCode::Char('/')));
    let (find_buf, find_cur) = render_to_buffer_and_cursor(&mut thread_app, &mut cache, 80, 24);
    assert!(row_text(&find_buf, 22).starts_with("Find:"));
    assert_eq!((find_cur.x, find_cur.y), ("Find: ".len() as u16, 22));
    let _ = thread_app.handle_key(key(KeyCode::Esc));

    let _ = thread_app.handle_key(key(KeyCode::Char('t')));
    let _ = thread_app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
    for ch in "bad tag!".chars() {
        let _ = thread_app.handle_key(key(KeyCode::Char(ch)));
    }
    let _ = thread_app.handle_key(key(KeyCode::Enter));
    let (edit_buf, edit_cur) = render_to_buffer_and_cursor(&mut thread_app, &mut cache, 80, 24);
    assert!(row_text(&edit_buf, 22).contains("Edit tags (comma-separated): bad tag!"));
    assert_eq!(
        (edit_cur.x, edit_cur.y),
        ("Edit tags (comma-separated): bad tag!".len() as u16, 22)
    );
    assert!(thread_app.status.as_ref().is_some_and(|s| s.is_error));
}

#[test]
fn help_overlay_scrolls_on_80x24_and_fits_without_scrollbar_on_tall_terminal() {
    use crossterm::event::{MouseEvent, MouseEventKind};
    use std::time::Instant;

    let mut app = App::new(Some(sample_git_ctx()), None);
    let mut cache = ThreadRenderCache::default();
    let _ = app.handle_worker_event(WorkerEvent::Connected {
        user: "alice".into(),
        server_version: 1,
    });
    let _ = app.handle_key(key(KeyCode::Char('?')));

    // 80x24: overflows, shows scrollbar and j/k:scroll hint; bottom bindings revealed on End.
    let buf = render_to_buffer(&mut app, &mut cache, 80, 24);
    let text = buffer_text(&buf);
    assert!(text.contains("Global") && text.contains("List View"));
    assert!(
        !text.contains("Open focused @ref"),
        "bottom help line should be clipped before scrolling on 80x24"
    );
    assert!(row_text(&buf, 23).contains("j/k:scroll"));
    assert!(row_text(&buf, 23).contains("?/Esc:close"));

    let help_rect = app.help_area.expect("help_area populated");
    let sb_x = help_rect.x + help_rect.width - 2;
    let has_scrollbar = (help_rect.y + 1..help_rect.y + help_rect.height - 1).any(|y| {
        let sym = buf[(sb_x, y)].symbol();
        sym == "█" || sym == "│" || sym == "║"
    });
    assert!(has_scrollbar, "expected scrollbar in 80x24 help overlay");

    let _ = app.handle_key(key(KeyCode::End));
    let bottom_text = buffer_text(&render_to_buffer(&mut app, &mut cache, 80, 24));
    assert!(bottom_text.contains("Open focused @ref"));
    assert!(bottom_text.contains("] / ["));
    let scroll_at_end = app.help_scroll;
    assert!(scroll_at_end > 0);

    // Wheel up inside help_area scrolls back up.
    let _ = app.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: help_rect.x + 2,
            row: help_rect.y + 2,
            modifiers: KeyModifiers::NONE,
        },
        Instant::now(),
    );
    assert!(app.help_scroll < scroll_at_end);

    // Closing resets scroll to 0.
    let _ = app.handle_key(key(KeyCode::Esc));
    assert!(!app.show_help);
    assert_eq!(app.help_scroll, 0);

    // 80x32: all lines fit immediately with no scrollbar and no j/k:scroll hint.
    let _ = app.handle_key(key(KeyCode::Char('?')));
    let tall_buf = render_to_buffer(&mut app, &mut cache, 80, 32);
    let tall_text = buffer_text(&tall_buf);
    assert!(tall_text.contains("Global"));
    assert!(tall_text.contains("Open focused @ref"));
    assert!(row_text(&tall_buf, 31).contains("?/Esc:close"));
    assert!(!row_text(&tall_buf, 31).contains("j/k:scroll"));
    let tall_rect = app.help_area.expect("tall help_area populated");
    let tall_sb_x = tall_rect.x + tall_rect.width - 2;
    let tall_has_sb = (tall_rect.y + 1..tall_rect.y + tall_rect.height - 1).any(|y| {
        let sym = tall_buf[(tall_sb_x, y)].symbol();
        sym == "█" || sym == "│" || sym == "║"
    });
    assert!(
        !tall_has_sb,
        "did not expect scrollbar in 80x32 help overlay"
    );
}

#[test]
fn verbose_log_modal_renders_dropped_count_scrollbar_and_clear() {
    use lore_client::tui::state::MAX_VERBOSE_LOG_ENTRIES;
    use lore_client::verbose::{LogKind, VerboseLogEntry};

    let mut cache = ThreadRenderCache::default();
    let mut app = App::new(Some(sample_git_ctx()), None).with_verbose(true);
    let entries: Vec<_> = (0..(MAX_VERBOSE_LOG_ENTRIES + 7))
        .map(|i| VerboseLogEntry::now(LogKind::Info, format!("verbose line {i}")))
        .collect();
    app.seed_verbose_logs(entries);
    let _ = app.handle_key(key(KeyCode::Char('L')));

    let buf = render_to_buffer(&mut app, &mut cache, 80, 16);
    let text = buffer_text(&buf);
    assert!(text.contains("+7 older dropped"), "{text}");
    assert!(text.contains("following"), "{text}");
    let modal_rect = app.verbose_log.area.expect("verbose_log.area populated");
    let sb_x = modal_rect.x + modal_rect.width - 2;
    let has_scrollbar = (modal_rect.y + 1..modal_rect.y + modal_rect.height - 1).any(|y| {
        let sym = buf[(sb_x, y)].symbol();
        sym == "█" || sym == "│" || sym == "║"
    });
    assert!(
        has_scrollbar,
        "expected scrollbar in overflowing verbose log modal"
    );

    let _ = app.handle_key(key(KeyCode::Char('c')));
    let cleared = buffer_text(&render_to_buffer(&mut app, &mut cache, 80, 16));
    assert!(cleared.contains("Verbose Log (0 entries)"), "{cleared}");
    assert!(
        cleared.contains("No verbose output recorded yet."),
        "{cleared}"
    );
}
