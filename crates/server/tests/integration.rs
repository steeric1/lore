use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::Duration;

use lore_protocol::{
    CodeRefInput, CommitAction, ErrorCode, HOOK_PROTOCOL_VERSION, HookCommit, HookIngestStats,
    HookPushRequest, HookPushResponse, ItemKind, ItemStatus, ListItemsFilter, PROTOCOL_VERSION,
    RefRange, Request, RequestEnvelope, Response, ResponseEnvelope, decode_ndjson_line,
    encode_ndjson_line,
};
use tempfile::TempDir;

struct LoredProcess {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_req_id: u64,
}

impl LoredProcess {
    fn spawn(db_path: &Path, user: &str, repos_dir: Option<&Path>, explicit_serve: bool) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_lored"));
        if explicit_serve {
            cmd.arg("serve");
        }
        cmd.arg("--db").arg(db_path).arg("--user").arg(user);
        if let Some(dir) = repos_dir {
            cmd.arg("--repos-dir").arg(dir);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn lored");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        Self {
            child,
            stdin: Some(stdin),
            stdout,
            next_req_id: 1,
        }
    }

    fn send_raw_line(&mut self, raw: &str) -> ResponseEnvelope {
        let stdin = self.stdin.as_mut().expect("stdin open");
        stdin.write_all(raw.as_bytes()).expect("write stdin");
        if !raw.ends_with('\n') {
            stdin.write_all(b"\n").expect("write newline");
        }
        stdin.flush().expect("flush stdin");

        let mut resp_line = String::new();
        let n = self.stdout.read_line(&mut resp_line).expect("read stdout");
        assert!(n > 0, "lored closed stdout unexpectedly");
        assert!(
            resp_line.ends_with('\n'),
            "response must be newline-terminated"
        );
        let body = &resp_line[..resp_line.len() - 1];
        assert!(
            !body.contains('\n') && !body.contains('\r'),
            "response must be compact single-line NDJSON: {resp_line:?}"
        );
        decode_ndjson_line(&resp_line).unwrap_or_else(|err| {
            panic!("invalid NDJSON on stdout: {err}; raw={resp_line:?}");
        })
    }

    fn call(&mut self, payload: Request) -> ResponseEnvelope {
        let req_id = self.next_req_id;
        self.next_req_id += 1;
        let line = encode_ndjson_line(&RequestEnvelope::new(req_id, payload)).expect("encode");
        let resp = self.send_raw_line(&line);
        assert_eq!(resp.req_id, req_id, "server must echo req_id");
        resp
    }

    fn hello(&mut self) -> String {
        let resp = self.call(Request::Hello {
            protocol_version: PROTOCOL_VERSION,
        });
        match resp.payload {
            Response::HelloOk {
                server_version,
                user,
                ..
            } => {
                assert_eq!(server_version, PROTOCOL_VERSION);
                user
            }
            other => panic!("expected HelloOk, got {other:?}"),
        }
    }

    fn finish(mut self) -> std::process::ExitStatus {
        drop(self.stdin.take());
        self.child.wait().expect("wait lored")
    }
}

impl Drop for LoredProcess {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.wait();
    }
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=Test User",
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
        "git {:?} failed: stdout={} stderr={}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf8 git stdout")
}

/// Creates `<repos_dir>/<repo_name>.git` with two commits modifying `src/sync.rs`.
/// Returns `(first_commit_sha, head_commit_sha)`.
fn setup_bare_repo(repos_dir: &Path, repo_name: &str) -> (String, String) {
    let bare_path = repos_dir.join(format!("{repo_name}.git"));
    let work_dir = repos_dir.join(format!("{repo_name}-work-tmp"));
    std::fs::create_dir_all(&bare_path).expect("create bare dir");
    std::fs::create_dir_all(&work_dir).expect("create work dir");

    run_git(&bare_path, &["init", "--bare"]);
    run_git(&work_dir, &["init"]);

    let src_dir = work_dir.join("src");
    std::fs::create_dir_all(&src_dir).expect("create src dir");
    let file_path = src_dir.join("sync.rs");

    let mut lines: Vec<String> = (1..=70).map(|i| format!("line {i}")).collect();
    std::fs::write(&file_path, format!("{}\n", lines.join("\n"))).expect("write v1");
    run_git(&work_dir, &["add", "src/sync.rs"]);
    run_git(&work_dir, &["commit", "-m", "initial commit"]);
    let sha1 = run_git(&work_dir, &["rev-parse", "HEAD"])
        .trim()
        .to_string();

    lines[19] = "line 20 updated in head".to_string();
    std::fs::write(&file_path, format!("{}\n", lines.join("\n"))).expect("write v2");
    run_git(&work_dir, &["add", "src/sync.rs"]);
    run_git(&work_dir, &["commit", "-m", "update line 20"]);
    let sha2 = run_git(&work_dir, &["rev-parse", "HEAD"])
        .trim()
        .to_string();

    run_git(
        &work_dir,
        &[
            "remote",
            "add",
            "origin",
            bare_path.to_str().expect("utf8 path"),
        ],
    );
    run_git(&work_dir, &["push", "origin", "main"]);
    run_git(&bare_path, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    std::fs::remove_dir_all(&work_dir).expect("cleanup work dir");

    (sha1, sha2)
}

#[test]
fn handshake_wire_framing_and_malformed_recovery() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("lore.db");
    let mut proc = LoredProcess::spawn(&db_path, "alice", None, false);

    // Pre-handshake request must be rejected.
    let pre = proc.call(Request::ListRepos {});
    match pre.payload {
        Response::Error { code, .. } => assert_eq!(code, ErrorCode::InvalidRequest),
        other => panic!("expected InvalidRequest before handshake, got {other:?}"),
    }

    // Wrong protocol version must return version_mismatch.
    let bad_ver = proc.call(Request::Hello {
        protocol_version: PROTOCOL_VERSION + 99,
    });
    match bad_ver.payload {
        Response::Error { code, .. } => assert_eq!(code, ErrorCode::VersionMismatch),
        other => panic!("expected VersionMismatch, got {other:?}"),
    }

    // Valid handshake succeeds.
    assert_eq!(proc.hello(), "alice");

    // Malformed JSON without req_id echoes 0.
    let mal1 = proc.send_raw_line("{not valid json");
    assert_eq!(mal1.req_id, 0);
    match mal1.payload {
        Response::Error { code, .. } => assert_eq!(code, ErrorCode::InvalidRequest),
        other => panic!("expected InvalidRequest, got {other:?}"),
    }

    // Malformed request JSON with req_id echoes that req_id.
    let mal2 = proc.send_raw_line(r#"{"req_id":777,"type":"does_not_exist"}"#);
    assert_eq!(mal2.req_id, 777);
    match mal2.payload {
        Response::Error { code, .. } => assert_eq!(code, ErrorCode::InvalidRequest),
        other => panic!("expected InvalidRequest, got {other:?}"),
    }

    // Session recovers cleanly after malformed input.
    let repos = proc.call(Request::ListRepos {});
    match repos.payload {
        Response::Repos { repos } => assert!(repos.is_empty()),
        other => panic!("expected Repos, got {other:?}"),
    }

    let status = proc.finish();
    assert!(status.success(), "expected clean exit 0, got {status:?}");
}

#[test]
fn explicit_serve_subcommand_works() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("lore.db");
    let mut proc = LoredProcess::spawn(&db_path, "dev", None, true);
    assert_eq!(proc.hello(), "dev");
    assert!(proc.finish().success());
}

#[test]
fn crud_global_ids_filters_and_sort_order() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("lore.db");
    let mut proc = LoredProcess::spawn(&db_path, "alice", None, false);
    proc.hello();

    let id1 = match proc
        .call(Request::CreateItem {
            repo: "billing".to_string(),
            kind: ItemKind::Issue,
            title: "First billing issue".to_string(),
            body: "body 1".to_string(),
            branch: Some("main".to_string()),
            commit_sha: Some("111111111111".to_string()),
            tags: vec![
                "Backend".to_string(),
                " backend ".to_string(),
                "P1".to_string(),
            ],
            code_refs: vec![],
        })
        .payload
    {
        Response::ItemDetail { detail } => {
            assert_eq!(detail.item.id, 1);
            assert_eq!(detail.tags, vec!["backend", "p1"]);
            detail.item.id
        }
        other => panic!("unexpected {other:?}"),
    };

    std::thread::sleep(Duration::from_millis(2));

    let id2 = match proc
        .call(Request::CreateItem {
            repo: "auth".to_string(),
            kind: ItemKind::Discussion,
            title: "Token rotation".to_string(),
            body: "body 2".to_string(),
            branch: None,
            commit_sha: None,
            tags: vec!["security".to_string()],
            code_refs: vec![],
        })
        .payload
    {
        Response::ItemDetail { detail } => {
            assert_eq!(detail.item.id, 2);
            detail.item.id
        }
        other => panic!("unexpected {other:?}"),
    };

    std::thread::sleep(Duration::from_millis(2));

    let id3 = match proc
        .call(Request::CreateItem {
            repo: "billing".to_string(),
            kind: ItemKind::Issue,
            title: "Invoice rounding".to_string(),
            body: "body 3".to_string(),
            branch: None,
            commit_sha: None,
            tags: vec!["backend".to_string()],
            code_refs: vec![],
        })
        .payload
    {
        Response::ItemDetail { detail } => {
            assert_eq!(detail.item.id, 3);
            detail.item.id
        }
        other => panic!("unexpected {other:?}"),
    };

    // ListRepos returns sorted distinct repo names.
    match proc.call(Request::ListRepos {}).payload {
        Response::Repos { repos } => assert_eq!(repos, vec!["auth", "billing"]),
        other => panic!("unexpected {other:?}"),
    }

    // Default sort order is pinned DESC, updated_at DESC => [3, 2, 1].
    let ids = match proc
        .call(Request::ListItems {
            filter: ListItemsFilter::default(),
        })
        .payload
    {
        Response::Items { items } => items.iter().map(|i| i.id).collect::<Vec<_>>(),
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(ids, vec![id3, id2, id1]);

    // Pinning item 1 moves it to top while preserving updated_at.
    let before_pin = match proc.call(Request::GetItem { id: id1 }).payload {
        Response::ItemDetail { detail } => detail.item.updated_at,
        other => panic!("unexpected {other:?}"),
    };
    std::thread::sleep(Duration::from_millis(2));
    let after_pin = match proc
        .call(Request::SetItemPinned {
            id: id1,
            pinned: true,
        })
        .payload
    {
        Response::ItemDetail { detail } => {
            assert!(detail.item.pinned);
            detail.item.updated_at
        }
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(before_pin, after_pin, "pinning must preserve updated_at");

    let ids_after_pin = match proc
        .call(Request::ListItems {
            filter: ListItemsFilter::default(),
        })
        .payload
    {
        Response::Items { items } => items.iter().map(|i| i.id).collect::<Vec<_>>(),
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(ids_after_pin, vec![id1, id3, id2]);

    // Closing item 2 bumps updated_at and filters properly.
    std::thread::sleep(Duration::from_millis(2));
    let closed_updated = match proc
        .call(Request::SetItemStatus {
            id: id2,
            status: ItemStatus::Closed,
        })
        .payload
    {
        Response::ItemDetail { detail } => {
            assert_eq!(detail.item.status, ItemStatus::Closed);
            detail.item.updated_at
        }
        other => panic!("unexpected {other:?}"),
    };
    assert!(closed_updated > after_pin);

    // Filter by repo + status + kind + tag + limit.
    let filtered = match proc
        .call(Request::ListItems {
            filter: ListItemsFilter {
                repo: Some("billing".to_string()),
                status: Some(ItemStatus::Open),
                kind: Some(ItemKind::Issue),
                tag: Some("BACKEND".to_string()),
                search: None,
                limit: Some(1),
            },
        })
        .payload
    {
        Response::Items { items } => items,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].id, id1);

    // SetItemTags replaces and normalizes tags.
    match proc
        .call(Request::SetItemTags {
            id: id1,
            tags: vec![
                "Urgent".to_string(),
                "URGENT".to_string(),
                "ops_1".to_string(),
            ],
        })
        .payload
    {
        Response::ItemDetail { detail } => assert_eq!(detail.tags, vec!["ops_1", "urgent"]),
        other => panic!("unexpected {other:?}"),
    }

    assert!(proc.finish().success());
}

#[test]
fn multi_user_wal_and_author_permissions() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("lore.db");

    let mut alice = LoredProcess::spawn(&db_path, "alice", None, false);
    let mut bob = LoredProcess::spawn(&db_path, "bob", None, false);
    assert_eq!(alice.hello(), "alice");
    assert_eq!(bob.hello(), "bob");

    let item_id = match alice
        .call(Request::CreateItem {
            repo: "core".to_string(),
            kind: ItemKind::Issue,
            title: "Alice issue".to_string(),
            body: "Original".to_string(),
            branch: None,
            commit_sha: None,
            tags: vec![],
            code_refs: vec![],
        })
        .payload
    {
        Response::ItemDetail { detail } => detail.item.id,
        other => panic!("unexpected {other:?}"),
    };

    // Bob can comment, tag, pin, and close Alice's item.
    let bob_comment_id = match bob
        .call(Request::AddComment {
            item_id,
            body: "Bob reply".to_string(),
            code_refs: vec![],
        })
        .payload
    {
        Response::CommentDetail { comment } => {
            assert_eq!(comment.comment.author, "bob");
            comment.comment.id
        }
        other => panic!("unexpected {other:?}"),
    };
    assert!(matches!(
        bob.call(Request::SetItemTags {
            id: item_id,
            tags: vec!["triaged".to_string()],
        })
        .payload,
        Response::ItemDetail { .. }
    ));
    assert!(matches!(
        bob.call(Request::SetItemPinned {
            id: item_id,
            pinned: true,
        })
        .payload,
        Response::ItemDetail { .. }
    ));
    assert!(matches!(
        bob.call(Request::SetItemStatus {
            id: item_id,
            status: ItemStatus::Closed,
        })
        .payload,
        Response::ItemDetail { .. }
    ));

    // Bob is forbidden from editing or deleting Alice's item.
    assert!(matches!(
        bob.call(Request::UpdateItem {
            id: item_id,
            title: Some("Hijacked".to_string()),
            body: None,
            kind: None,
            code_refs: None,
        })
        .payload,
        Response::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    assert!(matches!(
        bob.call(Request::DeleteItem { id: item_id }).payload,
        Response::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));

    // Alice is forbidden from editing or deleting Bob's comment.
    assert!(matches!(
        alice
            .call(Request::UpdateComment {
                id: bob_comment_id,
                body: "Nope".to_string(),
                code_refs: None,
            })
            .payload,
        Response::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    assert!(matches!(
        alice
            .call(Request::DeleteComment { id: bob_comment_id })
            .payload,
        Response::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));

    // Bob can edit and delete his own comment.
    assert!(matches!(
        bob.call(Request::UpdateComment {
            id: bob_comment_id,
            body: "Bob edited".to_string(),
            code_refs: None,
        })
        .payload,
        Response::CommentDetail { .. }
    ));
    assert!(matches!(
        bob.call(Request::DeleteComment { id: bob_comment_id }).payload,
        Response::Deleted { id } if id == bob_comment_id
    ));

    // Alice can delete her own item.
    assert!(matches!(
        alice.call(Request::DeleteItem { id: item_id }).payload,
        Response::Deleted { id } if id == item_id
    ));

    // Nonexistent item/comment return not_found.
    assert!(matches!(
        alice.call(Request::GetItem { id: 9999 }).payload,
        Response::Error {
            code: ErrorCode::NotFound,
            ..
        }
    ));
    assert!(matches!(
        alice.call(Request::DeleteComment { id: 9999 }).payload,
        Response::Error {
            code: ErrorCode::NotFound,
            ..
        }
    ));

    assert!(alice.finish().success());
    assert!(bob.finish().success());
}

#[test]
fn code_refs_guardrails_bare_repo_fallback_and_immutability() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("lore.db");
    let repos_dir = tmp.path().join("repos");
    std::fs::create_dir_all(&repos_dir).expect("create repos dir");

    let (sha1, sha2) = setup_bare_repo(&repos_dir, "billing");

    let mut proc = LoredProcess::spawn(&db_path, "alice", Some(&repos_dir), false);
    proc.hello();

    let sixty_lines = (1..=60)
        .map(|i| format!("resolved line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let sixty_one_lines = (1..=61)
        .map(|i| format!("resolved line {i}"))
        .collect::<Vec<_>>()
        .join("\n");

    // 61-line resolved ref is rejected.
    assert!(matches!(
        proc.call(Request::CreateItem {
            repo: "billing".to_string(),
            kind: ItemKind::Issue,
            title: "Too large".to_string(),
            body: "body".to_string(),
            branch: None,
            commit_sha: None,
            tags: vec![],
            code_refs: vec![CodeRefInput::Resolved {
                ref_key: "src/sync.rs:1-61".to_string(),
                commit_sha: sha2.clone(),
                path: "src/sync.rs".to_string(),
                start_line: 1,
                end_line: 61,
                highlight_line: None,
                content: sixty_one_lines,
            }],
        })
        .payload,
        Response::Error {
            code: ErrorCode::RefTooLarge,
            ..
        }
    ));

    // 60-line resolved ref + unresolved single-line (start/middle/EOF), 60-line range, and older commit.
    let detail = match proc
        .call(Request::CreateItem {
            repo: "billing".to_string(),
            kind: ItemKind::Issue,
            title: "Code ref snapshot test".to_string(),
            body: "See refs".to_string(),
            branch: None,
            commit_sha: None,
            tags: vec![],
            code_refs: vec![
                CodeRefInput::Resolved {
                    ref_key: "src/a.rs:1-60".to_string(),
                    commit_sha: "deadbeef".to_string(),
                    path: "src/a.rs".to_string(),
                    start_line: 1,
                    end_line: 60,
                    highlight_line: None,
                    content: sixty_lines,
                },
                CodeRefInput::Unresolved {
                    ref_key: "src/sync.rs:1".to_string(),
                    commit_spec: None,
                    path: "src/sync.rs".to_string(),
                    range: RefRange::SingleLine { line: 1 },
                },
                CodeRefInput::Unresolved {
                    ref_key: "src/sync.rs:20".to_string(),
                    commit_spec: None,
                    path: "src/sync.rs".to_string(),
                    range: RefRange::SingleLine { line: 20 },
                },
                CodeRefInput::Unresolved {
                    ref_key: "src/sync.rs:70".to_string(),
                    commit_spec: None,
                    path: "src/sync.rs".to_string(),
                    range: RefRange::SingleLine { line: 70 },
                },
                CodeRefInput::Unresolved {
                    ref_key: "src/sync.rs:1-60".to_string(),
                    commit_spec: None,
                    path: "src/sync.rs".to_string(),
                    range: RefRange::Range {
                        start_line: 1,
                        end_line: 60,
                    },
                },
                CodeRefInput::Unresolved {
                    ref_key: format!("{sha1}:src/sync.rs:20"),
                    commit_spec: Some(sha1.clone()),
                    path: "src/sync.rs".to_string(),
                    range: RefRange::SingleLine { line: 20 },
                },
            ],
        })
        .payload
    {
        Response::ItemDetail { detail } => detail,
        other => panic!("unexpected {other:?}"),
    };

    assert_eq!(detail.code_refs.len(), 6);

    // Start-of-file clamping: line 1 -> 1..=4
    let r_start = &detail.code_refs[1];
    assert_eq!((r_start.start_line, r_start.end_line), (1, 4));
    assert_eq!(r_start.highlight_line, Some(1));
    assert_eq!(r_start.commit_sha, sha2);

    // Middle single-line HEAD ref: line 20 -> 17..=23 with updated content
    let r_mid = &detail.code_refs[2];
    assert_eq!((r_mid.start_line, r_mid.end_line), (17, 23));
    assert_eq!(r_mid.highlight_line, Some(20));
    assert_eq!(r_mid.commit_sha, sha2);
    assert!(r_mid.content.contains("line 20 updated in head"));

    // EOF clamping: line 70 -> 67..=70
    let r_eof = &detail.code_refs[3];
    assert_eq!((r_eof.start_line, r_eof.end_line), (67, 70));
    assert_eq!(r_eof.highlight_line, Some(70));

    // Explicit 60-line range
    let r_range = &detail.code_refs[4];
    assert_eq!((r_range.start_line, r_range.end_line), (1, 60));
    assert_eq!(r_range.highlight_line, None);
    assert_eq!(r_range.content.lines().count(), 60);

    // Explicit older commit SHA1 differs from HEAD
    let r_old = &detail.code_refs[5];
    assert_eq!(r_old.commit_sha, sha1);
    assert!(r_old.content.contains("line 20"));
    assert!(!r_old.content.contains("updated in head"));

    let item_id = detail.item.id;

    // Attach a resolved ref to a comment as well.
    let comment_detail = match proc
        .call(Request::AddComment {
            item_id,
            body: "See comment snippet".to_string(),
            code_refs: vec![CodeRefInput::Resolved {
                ref_key: "src/c.rs:5".to_string(),
                commit_sha: sha2.clone(),
                path: "src/c.rs".to_string(),
                start_line: 5,
                end_line: 5,
                highlight_line: Some(5),
                content: "comment_snippet_token".to_string(),
            }],
        })
        .payload
    {
        Response::CommentDetail { comment } => comment,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(comment_detail.code_refs.len(), 1);

    // Unresolved 61-line range fails with ref_too_large.
    assert!(matches!(
        proc.call(Request::AddComment {
            item_id,
            body: "too big".to_string(),
            code_refs: vec![CodeRefInput::Unresolved {
                ref_key: "src/sync.rs:1-61".to_string(),
                commit_spec: None,
                path: "src/sync.rs".to_string(),
                range: RefRange::Range {
                    start_line: 1,
                    end_line: 61,
                },
            }],
        })
        .payload,
        Response::Error {
            code: ErrorCode::RefTooLarge,
            ..
        }
    ));

    // Error cases: missing file, out-of-range line, unknown commit, missing repo.
    for bad in [
        CodeRefInput::Unresolved {
            ref_key: "src/missing.rs:1".to_string(),
            commit_spec: None,
            path: "src/missing.rs".to_string(),
            range: RefRange::SingleLine { line: 1 },
        },
        CodeRefInput::Unresolved {
            ref_key: "src/sync.rs:999".to_string(),
            commit_spec: None,
            path: "src/sync.rs".to_string(),
            range: RefRange::SingleLine { line: 999 },
        },
        CodeRefInput::Unresolved {
            ref_key: "nonexistent:src/sync.rs:1".to_string(),
            commit_spec: Some("nonexistent".to_string()),
            path: "src/sync.rs".to_string(),
            range: RefRange::SingleLine { line: 1 },
        },
    ] {
        assert!(matches!(
            proc.call(Request::AddComment {
                item_id,
                body: "bad ref".to_string(),
                code_refs: vec![bad],
            })
            .payload,
            Response::Error {
                code: ErrorCode::RefResolutionFailed,
                ..
            }
        ));
    }

    // Delete the bare repo completely; saved snapshots must remain intact!
    std::fs::remove_dir_all(&repos_dir).expect("delete bare repos");
    let reloaded = match proc.call(Request::GetItem { id: item_id }).payload {
        Response::ItemDetail { detail } => detail,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(reloaded.code_refs.len(), 6);
    assert!(
        reloaded.code_refs[2]
            .content
            .contains("line 20 updated in head")
    );
    assert_eq!(
        reloaded.comments[0].code_refs[0].content,
        "comment_snippet_token"
    );

    assert!(proc.finish().success());
}

#[test]
fn fts5_search_indexing_updates_filters_and_special_chars() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("lore.db");
    let mut proc = LoredProcess::spawn(&db_path, "alice", None, false);
    proc.hello();

    let id1 = match proc
        .call(Request::CreateItem {
            repo: "billing".to_string(),
            kind: ItemKind::Issue,
            title: "Retry-backoff titletoken".to_string(),
            body: "Mentions src/sync.rs:112 and bodytoken".to_string(),
            branch: None,
            commit_sha: None,
            tags: vec!["backend".to_string()],
            code_refs: vec![CodeRefInput::Resolved {
                ref_key: "src/sync.rs:112".to_string(),
                commit_sha: "abcdef".to_string(),
                path: "src/sync.rs".to_string(),
                start_line: 112,
                end_line: 112,
                highlight_line: Some(112),
                content: "fn snippettoken() {}".to_string(),
            }],
        })
        .payload
    {
        Response::ItemDetail { detail } => detail.item.id,
        other => panic!("unexpected {other:?}"),
    };

    let comment_id = match proc
        .call(Request::AddComment {
            item_id: id1,
            body: "commenttoken discovered here".to_string(),
            code_refs: vec![],
        })
        .payload
    {
        Response::CommentDetail { comment } => comment.comment.id,
        other => panic!("unexpected {other:?}"),
    };

    let search =
        |proc: &mut LoredProcess, query: &str, repo: Option<&str>, tag: Option<&str>| match proc
            .call(Request::ListItems {
                filter: ListItemsFilter {
                    repo: repo.map(str::to_string),
                    status: None,
                    kind: None,
                    tag: tag.map(str::to_string),
                    search: Some(query.to_string()),
                    limit: None,
                },
            })
            .payload
        {
            Response::Items { items } => items.iter().map(|i| i.id).collect::<Vec<_>>(),
            other => panic!("unexpected search response for {query:?}: {other:?}"),
        };

    for token in ["titletoken", "bodytoken", "commenttoken", "snippettoken"] {
        assert_eq!(
            search(&mut proc, token, None, None),
            vec![id1],
            "token={token}"
        );
    }

    // Combined filters.
    assert_eq!(
        search(&mut proc, "titletoken", Some("billing"), Some("backend")),
        vec![id1]
    );
    assert!(search(&mut proc, "titletoken", Some("other"), Some("backend")).is_empty());
    assert!(search(&mut proc, "titletoken", Some("billing"), Some("frontend")).is_empty());

    // Special-character queries must never error.
    assert_eq!(search(&mut proc, "src/sync.rs:112", None, None), vec![id1]);
    assert_eq!(search(&mut proc, "retry-backoff", None, None), vec![id1]);
    assert!(search(&mut proc, "\"unclosed", None, None).is_empty());
    assert!(search(&mut proc, "---", None, None).is_empty());

    // Updating item re-syncs FTS5.
    assert!(matches!(
        proc.call(Request::UpdateItem {
            id: id1,
            title: Some("New heading".to_string()),
            body: Some("updatedbodytoken".to_string()),
            kind: None,
            code_refs: None,
        })
        .payload,
        Response::ItemDetail { .. }
    ));
    assert!(search(&mut proc, "titletoken", None, None).is_empty());
    assert_eq!(search(&mut proc, "updatedbodytoken", None, None), vec![id1]);

    // Updating and deleting comment re-syncs FTS5.
    assert!(matches!(
        proc.call(Request::UpdateComment {
            id: comment_id,
            body: "editedcommenttoken".to_string(),
            code_refs: None,
        })
        .payload,
        Response::CommentDetail { .. }
    ));
    assert!(search(&mut proc, "commenttoken", None, None).is_empty());
    assert_eq!(
        search(&mut proc, "editedcommenttoken", None, None),
        vec![id1]
    );

    assert!(matches!(
        proc.call(Request::DeleteComment { id: comment_id }).payload,
        Response::Deleted { .. }
    ));
    assert!(search(&mut proc, "editedcommenttoken", None, None).is_empty());

    // Deleting item removes it from FTS5.
    assert!(matches!(
        proc.call(Request::DeleteItem { id: id1 }).payload,
        Response::Deleted { .. }
    ));
    assert!(search(&mut proc, "updatedbodytoken", None, None).is_empty());

    assert!(proc.finish().success());
}

#[test]
fn digest_over_ndjson_and_cli_subcommand() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("lore.db");

    // Empty database: CLI digest exits 0 with empty stdout and needs no --user/$USER.
    let empty_out = Command::new(env!("CARGO_BIN_EXE_lored"))
        .args(["digest", "--db"])
        .arg(&db_path)
        .args(["--since", "24h", "--format", "slack-mrkdwn"])
        .env_remove("USER")
        .output()
        .expect("run lored digest");
    assert!(
        empty_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&empty_out.stderr)
    );
    assert!(
        empty_out.stdout.is_empty(),
        "expected empty stdout on idle digest"
    );

    // Populate items via NDJSON session.
    let mut proc = LoredProcess::spawn(&db_path, "alice", None, false);
    proc.hello();

    let id_billing = match proc
        .call(Request::CreateItem {
            repo: "billing".to_string(),
            kind: ItemKind::Issue,
            title: "Retry <loop>".to_string(),
            body: "body".to_string(),
            branch: None,
            commit_sha: None,
            tags: vec![],
            code_refs: vec![],
        })
        .payload
    {
        Response::ItemDetail { detail } => detail.item.id,
        other => panic!("expected ItemDetail, got {other:?}"),
    };

    assert!(matches!(
        proc.call(Request::CreateItem {
            repo: "core".to_string(),
            kind: ItemKind::Discussion,
            title: "RFC notes".to_string(),
            body: "body".to_string(),
            branch: None,
            commit_sha: None,
            tags: vec![],
            code_refs: vec![],
        })
        .payload,
        Response::ItemDetail { .. }
    ));

    assert!(matches!(
        proc.call(Request::AddComment {
            item_id: id_billing,
            body: "investigating".to_string(),
            code_refs: vec![],
        })
        .payload,
        Response::CommentDetail { .. }
    ));

    // Zero duration is rejected.
    assert!(matches!(
        proc.call(Request::Digest {
            since_secs: 0,
            repo: None,
        })
        .payload,
        Response::Error {
            code: ErrorCode::InvalidRequest,
            ..
        }
    ));

    // Full digest via NDJSON.
    let report = match proc
        .call(Request::Digest {
            since_secs: 86_400,
            repo: None,
        })
        .payload
    {
        Response::Digest { report } => report,
        other => panic!("expected Digest, got {other:?}"),
    };
    assert_eq!(report.repos.len(), 2);
    assert_eq!(report.repos[0].repo, "billing");
    assert_eq!(report.repos[0].entries[0].new_comment_count, 1);
    assert_eq!(report.repos[1].repo, "core");

    // Repo-filtered digest via NDJSON.
    let filtered = match proc
        .call(Request::Digest {
            since_secs: 86_400,
            repo: Some("billing".to_string()),
        })
        .payload
    {
        Response::Digest { report } => report,
        other => panic!("expected Digest, got {other:?}"),
    };
    assert_eq!(filtered.repos.len(), 1);
    assert_eq!(filtered.repos[0].repo, "billing");

    assert!(proc.finish().success());

    // CLI text digest (no --user / $USER).
    let text_out = Command::new(env!("CARGO_BIN_EXE_lored"))
        .args(["digest", "--db"])
        .arg(&db_path)
        .args(["--since", "24h", "--format", "text"])
        .env_remove("USER")
        .output()
        .expect("run lored digest text");
    assert!(text_out.status.success());
    let text = String::from_utf8(text_out.stdout).expect("utf8");
    assert!(text.contains("[billing]"));
    assert!(text.contains("Retry <loop> — new, +1 reply (alice)"));
    assert!(text.contains("[core]"));

    // CLI slack-mrkdwn digest filtered to billing.
    let slack_out = Command::new(env!("CARGO_BIN_EXE_lored"))
        .args(["digest", "--db"])
        .arg(&db_path)
        .args([
            "--since",
            "24h",
            "--repo",
            "billing",
            "--format",
            "slack-mrkdwn",
        ])
        .env_remove("USER")
        .output()
        .expect("run lored digest slack");
    assert!(slack_out.status.success());
    let slack = String::from_utf8(slack_out.stdout).expect("utf8");
    assert!(slack.contains("*billing*"));
    assert!(slack.contains("Retry &lt;loop&gt;"));
    assert!(!slack.contains("*core*"));
}

#[test]
fn ingest_hook_via_git_push_links_closes_and_is_idempotent() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("lore.db");
    let bare_path = dir.path().join("billing.git");
    let work_dir = dir.path().join("billing-work");
    std::fs::create_dir_all(&bare_path).unwrap();
    std::fs::create_dir_all(&work_dir).unwrap();

    // Seed two open items: #1 (refs target) and #2 (fixes target).
    let mut proc = LoredProcess::spawn(&db_path, "alice", None, false);
    proc.hello();
    let item1 = match proc
        .call(Request::CreateItem {
            repo: "billing".into(),
            kind: ItemKind::Issue,
            title: "Track retry behavior".into(),
            body: "body 1".into(),
            branch: Some("main".into()),
            commit_sha: None,
            tags: vec![],
            code_refs: vec![],
        })
        .payload
    {
        Response::ItemDetail { detail } => detail,
        other => panic!("expected ItemDetail, got {other:?}"),
    };
    let item2 = match proc
        .call(Request::CreateItem {
            repo: "billing".into(),
            kind: ItemKind::Issue,
            title: "Crash on empty queue".into(),
            body: "body 2".into(),
            branch: Some("main".into()),
            commit_sha: None,
            tags: vec![],
            code_refs: vec![],
        })
        .payload
    {
        Response::ItemDetail { detail } => detail,
        other => panic!("expected ItemDetail, got {other:?}"),
    };
    let item1_initial_updated = item1.item.updated_at.clone();
    assert!(proc.finish().success());

    // Initialize bare repo and install real post-receive hook.
    run_git(&bare_path, &["init", "--bare", "-b", "main"]);
    let hook_path = bare_path.join("hooks").join("post-receive");
    let lored_bin = env!("CARGO_BIN_EXE_lored");
    let hook_script = format!(
        "#!/bin/sh\nexec \"{lored_bin}\" ingest-hook --db \"{}\" --repo billing --git-dir \"$(pwd)\"\n",
        db_path.display()
    );
    std::fs::write(&hook_path, hook_script).unwrap();
    let mut perms = std::fs::metadata(&hook_path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&hook_path, perms).unwrap();

    // Clone, commit initial + Refs #1 + Fixes #2 + missing #9999, and push.
    run_git(&work_dir, &["init", "-b", "main"]);
    run_git(
        &work_dir,
        &["remote", "add", "origin", bare_path.to_str().unwrap()],
    );

    std::fs::write(work_dir.join("README.md"), "init\n").unwrap();
    run_git(&work_dir, &["add", "README.md"]);
    run_git(&work_dir, &["commit", "-m", "chore: initial"]);
    run_git(&work_dir, &["push", "-u", "origin", "main"]);

    std::fs::write(work_dir.join("retry.rs"), "fn retry() {}\n").unwrap();
    run_git(&work_dir, &["add", "retry.rs"]);
    run_git(
        &work_dir,
        &[
            "commit",
            "-m",
            &format!("Add retry stub\n\nRefs #{}, also see #9999", item1.item.id),
        ],
    );
    let refs_sha = run_git(&work_dir, &["rev-parse", "HEAD"])
        .trim()
        .to_string();

    std::fs::write(work_dir.join("queue.rs"), "fn pop() {}\n").unwrap();
    run_git(&work_dir, &["add", "queue.rs"]);
    run_git(
        &work_dir,
        &[
            "commit",
            "-m",
            &format!("Handle empty queue (Fixes #{})", item2.item.id),
        ],
    );
    let fixes_sha = run_git(&work_dir, &["rev-parse", "HEAD"])
        .trim()
        .to_string();

    // Slight pause so updated_at strictly advances.
    std::thread::sleep(Duration::from_millis(20));
    run_git(&work_dir, &["push", "origin", "main"]);

    // Verify commit links, status change, updated_at bump, and digest counts.
    let mut proc = LoredProcess::spawn(&db_path, "alice", None, false);
    proc.hello();
    let d1 = match proc.call(Request::GetItem { id: item1.item.id }).payload {
        Response::ItemDetail { detail } => detail,
        other => panic!("expected ItemDetail, got {other:?}"),
    };
    assert_eq!(d1.item.status, ItemStatus::Open);
    assert!(d1.item.updated_at > item1_initial_updated);
    assert_eq!(d1.commit_links.len(), 1);
    assert_eq!(d1.commit_links[0].commit_sha, refs_sha);
    assert_eq!(d1.commit_links[0].action, CommitAction::Refs);

    let d2 = match proc.call(Request::GetItem { id: item2.item.id }).payload {
        Response::ItemDetail { detail } => detail,
        other => panic!("expected ItemDetail, got {other:?}"),
    };
    assert_eq!(d2.item.status, ItemStatus::Closed);
    assert_eq!(d2.commit_links.len(), 1);
    assert_eq!(d2.commit_links[0].commit_sha, fixes_sha);
    assert_eq!(d2.commit_links[0].action, CommitAction::Fixes);

    let report = match proc
        .call(Request::Digest {
            since_secs: 3600,
            repo: Some("billing".into()),
        })
        .payload
    {
        Response::Digest { report } => report,
        other => panic!("expected Digest, got {other:?}"),
    };
    let e2 = report.repos[0]
        .entries
        .iter()
        .find(|e| e.id == item2.item.id)
        .expect("item2 in digest");
    assert!(e2.closed_in_window);
    assert_eq!(e2.new_commit_link_count, 1);

    // Manually reopen item #2, then push a new branch pointing at the same commit
    // and re-run ingest-hook directly: must be idempotent and NOT re-close #2.
    let reopened = match proc
        .call(Request::SetItemStatus {
            id: item2.item.id,
            status: ItemStatus::Open,
        })
        .payload
    {
        Response::ItemDetail { detail } => detail,
        other => panic!("expected ItemDetail, got {other:?}"),
    };
    let reopened_updated_at = reopened.item.updated_at.clone();
    assert!(proc.finish().success());

    // Push a new branch with one extra commit referencing #1 (oldrev = 0000...).
    run_git(&work_dir, &["checkout", "-b", "feat/extra"]);
    std::fs::write(work_dir.join("extra.rs"), "fn extra() {}\n").unwrap();
    run_git(&work_dir, &["add", "extra.rs"]);
    run_git(
        &work_dir,
        &[
            "commit",
            "-m",
            &format!("Extra note see #{}", item1.item.id),
        ],
    );
    let extra_sha = run_git(&work_dir, &["rev-parse", "HEAD"])
        .trim()
        .to_string();
    run_git(&work_dir, &["push", "origin", "feat/extra"]);

    // Branch deletion (newrev = 0000...) must exit 0 cleanly.
    run_git(&work_dir, &["push", "origin", "--delete", "feat/extra"]);

    // Re-run ingest-hook manually with malformed line + valid duplicate Fixes #2.
    let zero_oid = "0".repeat(40);
    let stdin_data = format!("bad malformed line\n{zero_oid} {fixes_sha} refs/heads/replay\n");
    let mut hook_cmd = Command::new(lored_bin)
        .args(["ingest-hook", "--db"])
        .arg(&db_path)
        .args(["--repo", "billing", "--git-dir"])
        .arg(&bare_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ingest-hook");
    hook_cmd
        .stdin
        .take()
        .unwrap()
        .write_all(stdin_data.as_bytes())
        .unwrap();
    let hook_out = hook_cmd.wait_with_output().unwrap();
    assert!(hook_out.status.success(), "ingest-hook must exit 0");
    assert!(
        hook_out.stdout.is_empty(),
        "ingest-hook stdout must be empty"
    );
    let stderr_str = String::from_utf8_lossy(&hook_out.stderr);
    assert!(stderr_str.contains("warning"), "expected warning on stderr");

    // Verify no duplicate links and reopened #2 stayed Open with unchanged updated_at.
    let mut proc = LoredProcess::spawn(&db_path, "alice", None, false);
    proc.hello();
    let d1_after = match proc.call(Request::GetItem { id: item1.item.id }).payload {
        Response::ItemDetail { detail } => detail,
        other => panic!("expected ItemDetail, got {other:?}"),
    };
    assert_eq!(d1_after.commit_links.len(), 2);
    assert!(
        d1_after
            .commit_links
            .iter()
            .any(|l| l.commit_sha == extra_sha)
    );

    let d2_after = match proc.call(Request::GetItem { id: item2.item.id }).payload {
        Response::ItemDetail { detail } => detail,
        other => panic!("expected ItemDetail, got {other:?}"),
    };
    assert_eq!(d2_after.commit_links.len(), 1);
    assert_eq!(d2_after.item.status, ItemStatus::Open);
    assert_eq!(d2_after.item.updated_at, reopened_updated_at);
    assert!(proc.finish().success());

    // Non-existent --git-dir must still exit 0 with warning on stderr.
    let bad_dir_out = Command::new(lored_bin)
        .args(["ingest-hook", "--db"])
        .arg(&db_path)
        .args(["--repo", "billing", "--git-dir"])
        .arg(dir.path().join("does-not-exist.git"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(bad_dir_out.status.success());
    assert!(bad_dir_out.stdout.is_empty());
    assert!(!bad_dir_out.stderr.is_empty());
}

#[test]
fn item_timestamps_equal_on_create_and_bump_per_spec() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("lore.db");
    let mut proc = LoredProcess::spawn(&db_path, "alice", None, false);
    proc.hello();

    fn detail_of(resp: ResponseEnvelope) -> lore_protocol::ThreadDetail {
        match resp.payload {
            Response::ItemDetail { detail } => detail,
            other => panic!("unexpected {other:?}"),
        }
    }

    // 1. Creation: created_at == updated_at, in both the detail and the list summary.
    let created = detail_of(proc.call(Request::CreateItem {
        repo: "billing".to_string(),
        kind: ItemKind::Issue,
        title: "Timestamp item".to_string(),
        body: "body".to_string(),
        branch: None,
        commit_sha: None,
        tags: vec![],
        code_refs: vec![],
    }));
    let id = created.item.id;
    let created_at = created.item.created_at.clone();
    assert_eq!(created_at, created.item.updated_at);
    match proc
        .call(Request::ListItems {
            filter: ListItemsFilter::default(),
        })
        .payload
    {
        Response::Items { items } => {
            let summary = items.iter().find(|i| i.id == id).expect("summary");
            assert_eq!(summary.created_at, summary.updated_at);
            assert_eq!(summary.created_at, created_at);
        }
        other => panic!("unexpected {other:?}"),
    }

    // 2. Comment bumps updated_at; created_at is untouched.
    std::thread::sleep(Duration::from_millis(2));
    match proc
        .call(Request::AddComment {
            item_id: id,
            body: "reply".to_string(),
            code_refs: vec![],
        })
        .payload
    {
        Response::CommentDetail { .. } => {}
        other => panic!("unexpected {other:?}"),
    }
    let after_comment = detail_of(proc.call(Request::GetItem { id }));
    assert_eq!(after_comment.item.created_at, created_at);
    assert!(after_comment.item.updated_at > created_at);

    // 3. Edit and status change each strictly advance updated_at.
    std::thread::sleep(Duration::from_millis(2));
    let after_edit = detail_of(proc.call(Request::UpdateItem {
        id,
        title: Some("Timestamp item (edited)".to_string()),
        body: None,
        kind: None,
        code_refs: None,
    }));
    assert_eq!(after_edit.item.created_at, created_at);
    assert!(after_edit.item.updated_at > after_comment.item.updated_at);

    std::thread::sleep(Duration::from_millis(2));
    let after_status = detail_of(proc.call(Request::SetItemStatus {
        id,
        status: ItemStatus::Closed,
    }));
    assert_eq!(after_status.item.created_at, created_at);
    assert!(after_status.item.updated_at > after_edit.item.updated_at);

    // 4. Tag edits do not bump updated_at (SPEC.md: edit, comment, status change, commit link).
    std::thread::sleep(Duration::from_millis(2));
    let after_tags = detail_of(proc.call(Request::SetItemTags {
        id,
        tags: vec!["later".to_string()],
    }));
    assert_eq!(after_tags.tags, vec!["later".to_string()]);
    assert_eq!(after_tags.item.created_at, created_at);
    assert_eq!(after_tags.item.updated_at, after_status.item.updated_at);
}

#[test]
fn ingest_push_over_ndjson_stdio_and_repo_restriction() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("lore.db");
    let lored_bin = env!("CARGO_BIN_EXE_lored");

    let mut proc = LoredProcess::spawn(&db_path, "alice", None, false);
    proc.hello();
    let item1 = match proc
        .call(Request::CreateItem {
            repo: "billing".into(),
            kind: ItemKind::Issue,
            title: "First issue".into(),
            body: "body".into(),
            branch: Some("main".into()),
            commit_sha: None,
            tags: vec![],
            code_refs: vec![],
        })
        .payload
    {
        Response::ItemDetail { detail } => detail,
        other => panic!("expected ItemDetail, got {other:?}"),
    };
    let item2 = match proc
        .call(Request::CreateItem {
            repo: "billing".into(),
            kind: ItemKind::Issue,
            title: "Second issue".into(),
            body: "body".into(),
            branch: Some("main".into()),
            commit_sha: None,
            tags: vec![],
            code_refs: vec![],
        })
        .payload
    {
        Response::ItemDetail { detail } => detail,
        other => panic!("expected ItemDetail, got {other:?}"),
    };
    assert!(proc.finish().success());

    let sha1 = "1".repeat(40);
    let sha2 = "2".repeat(40);
    let batch1 = encode_ndjson_line(&HookPushRequest {
        protocol_version: HOOK_PROTOCOL_VERSION,
        repo: "billing".to_string(),
        commits: vec![HookCommit {
            sha: sha1.clone(),
            author: "Bob Å".to_string(),
            summary: "Add backoff \"quoted\"".to_string(),
            message: format!(
                "Add backoff \"quoted\"\n\nRefs #{}, see #9999\nUnicode: ÅÄÖ 🦀",
                item1.item.id
            ),
        }],
    })
    .unwrap();
    let dev_hello = "{\"req_id\":1,\"type\":\"hello\",\"protocol_version\":1}\n".to_string();
    let dev_delete = format!(
        "{{\"req_id\":2,\"type\":\"delete_item\",\"id\":{}}}\n",
        item1.item.id
    );
    let bad_version = encode_ndjson_line(&HookPushRequest {
        protocol_version: HOOK_PROTOCOL_VERSION + 10,
        repo: "billing".to_string(),
        commits: vec![],
    })
    .unwrap();
    let bad_json = "not json at all\n".to_string();
    let batch2 = encode_ndjson_line(&HookPushRequest {
        protocol_version: HOOK_PROTOCOL_VERSION,
        repo: "billing".to_string(),
        commits: vec![HookCommit {
            sha: sha2.clone(),
            author: "Bob".to_string(),
            summary: "Close issue".to_string(),
            message: format!("Fixes #{}", item2.item.id),
        }],
    })
    .unwrap();

    // Run without $USER to confirm ingest-push never requires user identity.
    let mut child = Command::new(lored_bin)
        .args(["ingest-push", "--db"])
        .arg(&db_path)
        .env_remove("USER")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn lored ingest-push");
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(
            format!("{batch1}{dev_hello}{dev_delete}{bad_version}{bad_json}{batch2}").as_bytes(),
        )
        .unwrap();
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let responses: Vec<HookPushResponse> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| decode_ndjson_line(l).unwrap())
        .collect();
    assert_eq!(responses.len(), 6);
    assert_eq!(
        responses[0],
        HookPushResponse::IngestOk {
            server_version: HOOK_PROTOCOL_VERSION,
            stats: HookIngestStats {
                inserted_links: 1,
                duplicate_links: 0,
                closed_items: 0,
                skipped_missing_items: 1,
            },
        }
    );
    assert!(matches!(
        responses[1],
        HookPushResponse::Error {
            code: ErrorCode::InvalidRequest,
            ..
        }
    ));
    assert!(matches!(
        responses[2],
        HookPushResponse::Error {
            code: ErrorCode::InvalidRequest,
            ..
        }
    ));
    assert!(matches!(
        responses[3],
        HookPushResponse::Error {
            code: ErrorCode::VersionMismatch,
            ..
        }
    ));
    assert!(matches!(
        responses[4],
        HookPushResponse::Error {
            code: ErrorCode::InvalidRequest,
            ..
        }
    ));
    assert_eq!(
        responses[5],
        HookPushResponse::IngestOk {
            server_version: HOOK_PROTOCOL_VERSION,
            stats: HookIngestStats {
                inserted_links: 1,
                duplicate_links: 0,
                closed_items: 1,
                skipped_missing_items: 0,
            },
        }
    );

    // Verify item1 stayed intact & open, item2 auto-closed.
    let mut proc = LoredProcess::spawn(&db_path, "alice", None, false);
    proc.hello();
    let d1 = match proc.call(Request::GetItem { id: item1.item.id }).payload {
        Response::ItemDetail { detail } => detail,
        other => panic!("expected ItemDetail, got {other:?}"),
    };
    assert_eq!(d1.item.status, ItemStatus::Open);
    assert_eq!(d1.commit_links.len(), 1);
    assert_eq!(d1.commit_links[0].commit_sha, sha1);
    assert_eq!(d1.commit_links[0].action, CommitAction::Refs);

    let reopened = match proc
        .call(Request::SetItemStatus {
            id: item2.item.id,
            status: ItemStatus::Open,
        })
        .payload
    {
        Response::ItemDetail { detail } => detail,
        other => panic!("expected ItemDetail, got {other:?}"),
    };
    let reopened_updated_at = reopened.item.updated_at.clone();
    assert!(proc.finish().success());

    // Enforce --repo allow-list and replay batch2 idempotently.
    let other_repo = encode_ndjson_line(&HookPushRequest {
        protocol_version: HOOK_PROTOCOL_VERSION,
        repo: "other".to_string(),
        commits: vec![],
    })
    .unwrap();
    let mut restricted = Command::new(lored_bin)
        .args(["ingest-push", "--db"])
        .arg(&db_path)
        .args(["--repo", "billing"])
        .env_remove("USER")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn restricted ingest-push");
    let mut r_stdin = restricted.stdin.take().unwrap();
    r_stdin
        .write_all(format!("{other_repo}{batch2}").as_bytes())
        .unwrap();
    drop(r_stdin);
    let r_out = restricted.wait_with_output().unwrap();
    assert!(r_out.status.success());
    let r_resps: Vec<HookPushResponse> = String::from_utf8(r_out.stdout)
        .unwrap()
        .lines()
        .map(|l| decode_ndjson_line(l).unwrap())
        .collect();
    assert_eq!(r_resps.len(), 2);
    assert!(matches!(
        r_resps[0],
        HookPushResponse::Error {
            code: ErrorCode::Forbidden,
            ..
        }
    ));
    assert_eq!(
        r_resps[1],
        HookPushResponse::IngestOk {
            server_version: HOOK_PROTOCOL_VERSION,
            stats: HookIngestStats {
                inserted_links: 0,
                duplicate_links: 1,
                closed_items: 0,
                skipped_missing_items: 0,
            },
        }
    );

    // Reopened item must stay open with unchanged updated_at.
    let mut proc = LoredProcess::spawn(&db_path, "alice", None, false);
    proc.hello();
    let d2 = match proc.call(Request::GetItem { id: item2.item.id }).payload {
        Response::ItemDetail { detail } => detail,
        other => panic!("expected ItemDetail, got {other:?}"),
    };
    assert_eq!(d2.item.status, ItemStatus::Open);
    assert_eq!(d2.item.updated_at, reopened_updated_at);
    assert_eq!(d2.commit_links.len(), 1);
    assert!(proc.finish().success());
}

#[test]
fn hello_ok_allowed_origin_hosts_config_and_overrides() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("lore.db");

    // 1. Default: no lored.toml, no flag -> empty list omitted from wire JSON.
    let mut default_proc = LoredProcess::spawn(&db_path, "alice", None, false);
    let default_raw = default_proc.send_raw_line(&format!(
        r#"{{"req_id":1,"type":"hello","protocol_version":{PROTOCOL_VERSION}}}"#
    ));
    assert_eq!(
        default_raw.payload,
        Response::HelloOk {
            server_version: PROTOCOL_VERSION,
            user: "alice".to_string(),
            allowed_origin_hosts: vec![],
        }
    );
    assert!(default_proc.finish().success());

    // Confirm raw stdout omits the field when empty.
    let mut raw_check = Command::new(env!("CARGO_BIN_EXE_lored"))
        .arg("--db")
        .arg(&db_path)
        .args(["--user", "alice"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn raw lored");
    {
        let mut stdin = raw_check.stdin.take().unwrap();
        writeln!(
            stdin,
            r#"{{"req_id":1,"type":"hello","protocol_version":{PROTOCOL_VERSION}}}"#
        )
        .unwrap();
        stdin.flush().unwrap();
    }
    let out = raw_check.wait_with_output().expect("wait raw lored");
    assert!(out.status.success());
    let stdout_str = String::from_utf8(out.stdout).unwrap();
    assert!(!stdout_str.contains("allowed_origin_hosts"), "{stdout_str}");

    // 2. `<db_dir>/lored.toml` advertises normalized hosts.
    let cfg_path = dir.path().join("lored.toml");
    std::fs::write(
        &cfg_path,
        "allowed_origin_hosts = [\" Git-VPS.Example.com \", \"\", \"git-vps.example.com\", \"code.corp\"]\n",
    )
    .unwrap();
    let mut cfg_proc = LoredProcess::spawn(&db_path, "alice", None, false);
    let cfg_resp = cfg_proc.call(Request::Hello {
        protocol_version: PROTOCOL_VERSION,
    });
    assert_eq!(
        cfg_resp.payload,
        Response::HelloOk {
            server_version: PROTOCOL_VERSION,
            user: "alice".to_string(),
            allowed_origin_hosts: vec!["git-vps.example.com".to_string(), "code.corp".to_string()],
        }
    );
    assert!(cfg_proc.finish().success());

    // 3. CLI `--allowed-origin-hosts` overrides `lored.toml`.
    let mut cli_child = Command::new(env!("CARGO_BIN_EXE_lored"))
        .arg("--db")
        .arg(&db_path)
        .args([
            "--allowed-origin-hosts",
            "Cli.Example.com,alt.example.com",
            "--allowed-origin-hosts",
            "cli.example.com",
            "--user",
            "alice",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn cli lored");
    {
        let mut stdin = cli_child.stdin.take().unwrap();
        writeln!(
            stdin,
            r#"{{"req_id":1,"type":"hello","protocol_version":{PROTOCOL_VERSION}}}"#
        )
        .unwrap();
        stdin.flush().unwrap();
    }
    let cli_out = cli_child.wait_with_output().expect("wait cli lored");
    assert!(cli_out.status.success());
    let cli_env: ResponseEnvelope =
        decode_ndjson_line(String::from_utf8_lossy(&cli_out.stdout).trim()).unwrap();
    assert_eq!(
        cli_env.payload,
        Response::HelloOk {
            server_version: PROTOCOL_VERSION,
            user: "alice".to_string(),
            allowed_origin_hosts: vec![
                "cli.example.com".to_string(),
                "alt.example.com".to_string(),
            ],
        }
    );

    // 4. Env `LORE_ALLOWED_ORIGIN_HOSTS` overrides `lored.toml`.
    let mut env_child = Command::new(env!("CARGO_BIN_EXE_lored"))
        .arg("--db")
        .arg(&db_path)
        .env("LORE_ALLOWED_ORIGIN_HOSTS", "Env.Corp, second.corp")
        .args(["--user", "alice"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn env lored");
    {
        let mut stdin = env_child.stdin.take().unwrap();
        writeln!(
            stdin,
            r#"{{"req_id":1,"type":"hello","protocol_version":{PROTOCOL_VERSION}}}"#
        )
        .unwrap();
        stdin.flush().unwrap();
    }
    let env_out = env_child.wait_with_output().expect("wait env lored");
    assert!(env_out.status.success());
    let env_env: ResponseEnvelope =
        decode_ndjson_line(String::from_utf8_lossy(&env_out.stdout).trim()).unwrap();
    assert_eq!(
        env_env.payload,
        Response::HelloOk {
            server_version: PROTOCOL_VERSION,
            user: "alice".to_string(),
            allowed_origin_hosts: vec!["env.corp".to_string(), "second.corp".to_string()],
        }
    );

    // 5. Missing explicit `--config` fails non-zero.
    let missing_cfg = dir.path().join("does-not-exist.toml");
    let bad_explicit = Command::new(env!("CARGO_BIN_EXE_lored"))
        .arg("--db")
        .arg(&db_path)
        .arg("--config")
        .arg(&missing_cfg)
        .args(["--user", "alice"])
        .output()
        .expect("run missing config");
    assert!(!bad_explicit.status.success());

    // 6. Invalid TOML in default `<db_dir>/lored.toml` fails non-zero when read.
    std::fs::write(&cfg_path, "allowed_origin_hosts = [broken").unwrap();
    let bad_toml = Command::new(env!("CARGO_BIN_EXE_lored"))
        .arg("--db")
        .arg(&db_path)
        .args(["--user", "alice"])
        .output()
        .expect("run bad toml");
    assert!(!bad_toml.status.success());

    // 7. Unknown key in `<db_dir>/lored.toml` fails non-zero (strict schema).
    std::fs::write(&cfg_path, "allowed_origin_host = [\"typo.example\"]\n").unwrap();
    let bad_key = Command::new(env!("CARGO_BIN_EXE_lored"))
        .arg("--db")
        .arg(&db_path)
        .args(["--user", "alice"])
        .output()
        .expect("run unknown key");
    assert!(!bad_key.status.success());
    assert!(
        String::from_utf8_lossy(&bad_key.stderr).contains("unknown field"),
        "{}",
        String::from_utf8_lossy(&bad_key.stderr)
    );

    // 8. CLI `--allowed-origin-hosts` short-circuits broken implicit `<db_dir>/lored.toml`.
    std::fs::write(&cfg_path, "allowed_origin_hosts = [broken").unwrap();
    let mut override_child = Command::new(env!("CARGO_BIN_EXE_lored"))
        .arg("--db")
        .arg(&db_path)
        .args(["--allowed-origin-hosts", "cli.corp", "--user", "alice"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn override lored");
    {
        let mut stdin = override_child.stdin.take().unwrap();
        writeln!(
            stdin,
            r#"{{"req_id":1,"type":"hello","protocol_version":{PROTOCOL_VERSION}}}"#
        )
        .unwrap();
        stdin.flush().unwrap();
    }
    let override_out = override_child
        .wait_with_output()
        .expect("wait override lored");
    assert!(override_out.status.success());
    let override_env: ResponseEnvelope =
        decode_ndjson_line(String::from_utf8_lossy(&override_out.stdout).trim()).unwrap();
    assert_eq!(
        override_env.payload,
        Response::HelloOk {
            server_version: PROTOCOL_VERSION,
            user: "alice".to_string(),
            allowed_origin_hosts: vec!["cli.corp".to_string()],
        }
    );

    // 9. CLI `--allowed-origin-hosts ""` and env `LORE_ALLOWED_ORIGIN_HOSTS=""` clear `lored.toml`.
    std::fs::write(&cfg_path, "allowed_origin_hosts = [\"file.corp\"]\n").unwrap();
    for (extra_args, extra_env) in [
        (vec!["--allowed-origin-hosts", ""], None),
        (vec![], Some(("LORE_ALLOWED_ORIGIN_HOSTS", ""))),
    ] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_lored"));
        cmd.arg("--db")
            .arg(&db_path)
            .args(&extra_args)
            .args(["--user", "alice"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        if let Some((k, v)) = extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn clear lored");
        {
            let mut stdin = child.stdin.take().unwrap();
            writeln!(
                stdin,
                r#"{{"req_id":1,"type":"hello","protocol_version":{PROTOCOL_VERSION}}}"#
            )
            .unwrap();
            stdin.flush().unwrap();
        }
        let clear_out = child.wait_with_output().expect("wait clear lored");
        assert!(clear_out.status.success());
        let clear_stdout = String::from_utf8(clear_out.stdout).unwrap();
        assert!(
            !clear_stdout.contains("allowed_origin_hosts"),
            "{clear_stdout}"
        );
    }

    // 10. Explicit missing/invalid `--config` still fails even when `--allowed-origin-hosts` is passed.
    let explicit_missing_with_override = Command::new(env!("CARGO_BIN_EXE_lored"))
        .arg("--db")
        .arg(&db_path)
        .arg("--config")
        .arg(&missing_cfg)
        .args(["--allowed-origin-hosts", "cli.corp", "--user", "alice"])
        .output()
        .expect("run missing explicit config with override");
    assert!(!explicit_missing_with_override.status.success());

    // 11. Valid explicit `--config` + `--allowed-origin-hosts` uses CLI override.
    let explicit_valid = dir.path().join("explicit.toml");
    std::fs::write(&explicit_valid, "allowed_origin_hosts = [\"exp.corp\"]\n").unwrap();
    let mut exp_child = Command::new(env!("CARGO_BIN_EXE_lored"))
        .arg("--db")
        .arg(&db_path)
        .arg("--config")
        .arg(&explicit_valid)
        .args(["--allowed-origin-hosts", "cli.corp", "--user", "alice"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn explicit override lored");
    {
        let mut stdin = exp_child.stdin.take().unwrap();
        writeln!(
            stdin,
            r#"{{"req_id":1,"type":"hello","protocol_version":{PROTOCOL_VERSION}}}"#
        )
        .unwrap();
        stdin.flush().unwrap();
    }
    let exp_out = exp_child.wait_with_output().expect("wait explicit lored");
    assert!(exp_out.status.success());
    let exp_env: ResponseEnvelope =
        decode_ndjson_line(String::from_utf8_lossy(&exp_out.stdout).trim()).unwrap();
    assert_eq!(
        exp_env.payload,
        Response::HelloOk {
            server_version: PROTOCOL_VERSION,
            user: "alice".to_string(),
            allowed_origin_hosts: vec!["cli.corp".to_string()],
        }
    );

    // 12. Serve-only flags are rejected on `digest`, while exported env vars do not break it.
    let bad_digest_cfg = Command::new(env!("CARGO_BIN_EXE_lored"))
        .arg("--db")
        .arg(&db_path)
        .arg("--config")
        .arg(&explicit_valid)
        .arg("digest")
        .output()
        .expect("run digest with --config");
    assert!(!bad_digest_cfg.status.success());

    let bad_digest_hosts = Command::new(env!("CARGO_BIN_EXE_lored"))
        .arg("--db")
        .arg(&db_path)
        .args(["--allowed-origin-hosts", "x.corp", "digest"])
        .output()
        .expect("run digest with --allowed-origin-hosts");
    assert!(!bad_digest_hosts.status.success());

    let digest_with_env = Command::new(env!("CARGO_BIN_EXE_lored"))
        .arg("--db")
        .arg(&db_path)
        .arg("digest")
        .env("LORE_SERVER_CONFIG", &missing_cfg)
        .env("LORE_ALLOWED_ORIGIN_HOSTS", "x.corp")
        .output()
        .expect("run digest with env vars");
    assert!(
        digest_with_env.status.success(),
        "{}",
        String::from_utf8_lossy(&digest_with_env.stderr)
    );
}
