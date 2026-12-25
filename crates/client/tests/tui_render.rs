use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use chrono::{DateTime, Utc};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use lore_client::config::TransportTarget;
use lore_client::git::GitContext;
use lore_client::transport::{CreateItemParams, SshClient};
use lore_client::tui::highlight::ThreadRenderCache;
use lore_client::tui::render::draw;
use lore_client::tui::state::{App, ConnectionState, View};
use lore_client::tui::worker::{LoadTarget, MutationKind, TuiWorker, WorkerEvent, WorkerRequest};
use lore_protocol::{
    CodeRef, Comment, CommentDetail, CommitAction, CommitLink, Item, ItemKind, ItemStatus,
    ItemSummary, ListItemsFilter, ThreadDetail,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::Color;
use tempfile::TempDir;

fn fixed_now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn lored_bin() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_lore"))
        .parent()
        .expect("lore parent dir")
        .join(format!("lored{}", std::env::consts::EXE_SUFFIX))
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

fn render_to_buffer(
    app: &mut App,
    cache: &mut ThreadRenderCache,
    width: u16,
    height: u16,
) -> Buffer {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("create TestBackend terminal");
    terminal
        .draw(|frame| draw(frame, app, cache, fixed_now()))
        .expect("draw frame");
    terminal.backend().buffer().clone()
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
    assert!(!narrow_text.contains("Preview #42"));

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
    assert!(wide_text.contains("Preview #42"));
    assert!(wide_text.contains("src/sync.rs:10-13"));
    assert!(wide_text.contains("backoff = 0;"));

    // Disconnected state shows banner while keeping list items visible.
    let _ = app.handle_worker_event(WorkerEvent::Disconnected {
        message: "connection closed".into(),
    });
    let disc_buf = render_to_buffer(&mut app, &mut cache, 140, 36);
    let disc_text = buffer_text(&disc_buf);
    assert!(disc_text.contains("Disconnected — press R to reconnect"));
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
    let lored = lored_bin();
    assert!(
        lored.exists(),
        "lored binary not found at '{}' (run `cargo build --bin lored` first)",
        lored.display()
    );

    // Seed one issue via SshClient.
    let mut seed_cmd = Command::new(&lored);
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
