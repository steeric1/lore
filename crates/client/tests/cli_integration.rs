mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use lore_client::transport::{CreateItemParams, SshClient};
use lore_protocol::{ItemKind, ItemStatus, ListItemsFilter};
use tempfile::TempDir;

fn lored_bin() -> PathBuf {
    common::lored_bin().to_path_buf()
}

fn quote_shell_arg(s: &str) -> String {
    let escaped = s.replace('\'', "'\\''");
    format!("'{escaped}'")
}

fn local_cmd_str(db_path: &Path, user: &str, repos_dir: Option<&Path>) -> String {
    let lored = lored_bin();
    assert!(
        lored.exists(),
        "lored binary not found at '{}' (run `cargo build --bin lored` first)",
        lored.display()
    );
    let mut parts = vec![
        quote_shell_arg(&lored.to_string_lossy()),
        "--db".to_string(),
        quote_shell_arg(&db_path.to_string_lossy()),
        "--user".to_string(),
        quote_shell_arg(user),
    ];
    if let Some(dir) = repos_dir {
        parts.push("--repos-dir".to_string());
        parts.push(quote_shell_arg(&dir.to_string_lossy()));
    }
    parts.join(" ")
}

fn run_lore(cwd: &Path, local_cmd: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_lore"))
        .current_dir(cwd)
        .env("LORE_LOCAL_CMD", local_cmd)
        .env_remove("LORE_HOST")
        .env_remove("LORE_SSH_CONFIG")
        .args(args)
        .output()
        .expect("run lore")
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
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn init_local_repo_with_sample(parent: &Path, name: &str) -> (PathBuf, String) {
    let repo_dir = parent.join(name);
    std::fs::create_dir_all(repo_dir.join("src")).expect("create src");
    run_git(&repo_dir, &["init"]);
    let code = (1..=12)
        .map(|i| format!("let line_{i} = {i};"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(repo_dir.join("src/lib.rs"), code).expect("write src/lib.rs");
    run_git(&repo_dir, &["add", "src/lib.rs"]);
    run_git(&repo_dir, &["commit", "-m", "initial commit"]);
    let sha = run_git(&repo_dir, &["rev-parse", "--short=12", "HEAD"]);
    (repo_dir, sha)
}

#[test]
fn ssh_client_handshake_crud_digest_and_errors() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("lore.db");

    #[cfg(unix)]
    {
        use lore_client::error::TransportError;

        // Version mismatch error during handshake.
        let mut mismatch_cmd = Command::new("sh");
        mismatch_cmd.args([
            "-c",
            r#"read line; printf '{"req_id":1,"type":"error","code":"version_mismatch","message":"expected v99"}\n'"#,
        ]);
        match SshClient::connect_with_command(mismatch_cmd) {
            Err(TransportError::VersionMismatch(msg)) => assert!(msg.contains("expected v99")),
            Ok(_) => panic!("expected VersionMismatch error"),
            Err(other) => panic!("expected VersionMismatch, got {other:?}"),
        }

        // Immediate EOF captures stderr diagnostics.
        let mut eof_cmd = Command::new("sh");
        eof_cmd.args(["-c", "echo 'boom from remote' >&2; exit 255"]);
        match SshClient::connect_with_command(eof_cmd) {
            Err(TransportError::Disconnected { stderr }) => {
                assert!(stderr.contains("boom from remote"), "stderr={stderr:?}");
            }
            Ok(_) => panic!("expected Disconnected error"),
            Err(other) => panic!("expected Disconnected, got {other:?}"),
        }
    }

    // Full CRUD + digest round-trip against local lored.
    let mut cmd = Command::new(lored_bin());
    cmd.arg("--db").arg(&db_path).args(["--user", "alice"]);
    let mut client = SshClient::connect_with_command(cmd).expect("connect lored");
    assert_eq!(client.user(), "alice");
    assert_eq!(client.server_version(), lore_protocol::PROTOCOL_VERSION);

    let created = client
        .create_item(CreateItemParams {
            repo: "billing".to_string(),
            kind: ItemKind::Issue,
            title: "Retry backoff".to_string(),
            body: "details".to_string(),
            branch: Some("main".to_string()),
            commit_sha: Some("abcdef123456".to_string()),
            tags: vec!["bug".to_string()],
            code_refs: vec![],
        })
        .expect("create_item");
    let id = created.item.id;

    assert_eq!(client.list_repos().expect("list_repos"), vec!["billing"]);
    assert_eq!(
        client
            .list_items(ListItemsFilter::default())
            .expect("list_items")
            .len(),
        1
    );

    let pinned = client.set_item_pinned(id, true).expect("pin");
    assert!(pinned.item.pinned);

    let tagged = client
        .set_item_tags(id, vec!["bug".to_string(), "ops".to_string()])
        .expect("tags");
    assert_eq!(tagged.tags, vec!["bug", "ops"]);

    let comment = client
        .add_comment(id, "looking into it".to_string(), vec![])
        .expect("add_comment");
    let edited_comment = client
        .update_comment(comment.comment.id, "found root cause".to_string(), None)
        .expect("update_comment");
    assert_eq!(edited_comment.comment.body, "found root cause");

    let updated = client
        .update_item(id, Some("Retry backoff v2".to_string()), None, None, None)
        .expect("update_item");
    assert_eq!(updated.item.title, "Retry backoff v2");

    let closed = client
        .set_item_status(id, ItemStatus::Closed)
        .expect("close");
    assert_eq!(closed.item.status, ItemStatus::Closed);

    let report = client.digest(86_400, None).expect("digest");
    assert_eq!(report.repos.len(), 1);
    assert_eq!(report.repos[0].entries[0].new_comment_count, 1);

    let loaded = client.get_item(id).expect("get_item");
    assert_eq!(loaded.comments.len(), 1);

    assert_eq!(
        client
            .delete_comment(comment.comment.id)
            .expect("del comment"),
        comment.comment.id
    );
    assert_eq!(client.delete_item(id).expect("del item"), id);
}

#[test]
fn cli_new_ls_show_digest_and_bare_repo_fallback() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("lore.db");
    let repos_dir = dir.path().join("bare-repos");
    std::fs::create_dir(&repos_dir).expect("create repos dir");

    // Set up local repo `billing` and push to bare repo for fallback resolution.
    let (billing_dir, billing_sha) = init_local_repo_with_sample(dir.path(), "billing");
    let billing_bare = repos_dir.join("billing.git");
    run_git(
        billing_bare.parent().unwrap(),
        &["init", "--bare", "billing.git"],
    );
    run_git(
        &billing_dir,
        &["remote", "add", "origin", &billing_bare.to_string_lossy()],
    );
    run_git(&billing_dir, &["push", "origin", "main"]);

    let outside_dir = dir.path().join("outside");
    std::fs::create_dir(&outside_dir).expect("create outside");

    let local_cmd = local_cmd_str(&db_path, "alice", Some(&repos_dir));

    // Bare `lore` without a TTY exits non-zero with a TTY requirement error.
    let bare_out = run_lore(&outside_dir, &local_cmd, &[]);
    assert!(!bare_out.status.success());
    assert!(
        String::from_utf8_lossy(&bare_out.stderr).contains("TTY"),
        "stderr: {}",
        String::from_utf8_lossy(&bare_out.stderr)
    );

    // Idle digest exits 0 with empty stdout.
    let idle = run_lore(&outside_dir, &local_cmd, &["digest", "--since", "24h"]);
    assert!(idle.status.success());
    assert!(idle.stdout.is_empty());

    // Modify local file (dirty) before creating issue with --ref.
    std::fs::write(billing_dir.join("src/lib.rs"), "dirty working tree\n").expect("dirty file");

    let new_out = run_lore(
        &billing_dir,
        &local_cmd,
        &[
            "new",
            "-t",
            "bug",
            "-t",
            "Backend",
            "--ref",
            "src/lib.rs:5",
            "Retry drops backoff",
        ],
    );
    assert!(
        new_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&new_out.stderr)
    );
    let new_stderr = String::from_utf8_lossy(&new_out.stderr);
    assert!(
        new_stderr.contains("uncommitted local changes"),
        "expected dirty-file warning, got: {new_stderr}"
    );
    assert!(String::from_utf8_lossy(&new_out.stdout).contains("Created issue #1 in billing"));

    // Create discussion in `billing` from outside repo using server bare-repo fallback @ref.
    let fallback_out = run_lore(
        &outside_dir,
        &local_cmd,
        &[
            "new",
            "-d",
            "--repo",
            "billing",
            "-t",
            "rfc",
            "--ref",
            "src/lib.rs:2-4",
            "Design notes",
        ],
    );
    assert!(
        fallback_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&fallback_out.stderr)
    );

    // Create issue in another repo `core`.
    let core_out = run_lore(
        &outside_dir,
        &local_cmd,
        &["new", "--repo", "core", "-t", "ops", "Core alert"],
    );
    assert!(
        core_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&core_out.stderr)
    );

    // Close item #2 directly via SshClient to test --closed and --all-status.
    let mut client = SshClient::connect_with_command({
        let mut c = Command::new(lored_bin());
        c.arg("--db").arg(&db_path).args(["--user", "alice"]);
        c
    })
    .expect("connect");
    client
        .set_item_status(2, ItemStatus::Closed)
        .expect("close #2");
    drop(client);

    // `lore ls` inside billing shows only open billing items (#1).
    let ls_local = run_lore(&billing_dir, &local_cmd, &["ls"]);
    assert!(ls_local.status.success());
    let ls_local_text = String::from_utf8_lossy(&ls_local.stdout);
    assert!(ls_local_text.contains("#1"));
    assert!(!ls_local_text.contains("#2"));
    assert!(!ls_local_text.contains("#3"));

    // `--closed` shows #2.
    let ls_closed = run_lore(&billing_dir, &local_cmd, &["ls", "--closed"]);
    let ls_closed_text = String::from_utf8_lossy(&ls_closed.stdout);
    assert!(ls_closed_text.contains("#2"));
    assert!(!ls_closed_text.contains("#1"));

    // `--all-repos --all-status` shows #1, #2, #3 and REPO column.
    let ls_all = run_lore(
        &outside_dir,
        &local_cmd,
        &["ls", "--all-repos", "--all-status"],
    );
    let ls_all_text = String::from_utf8_lossy(&ls_all.stdout);
    assert!(ls_all_text.contains("REPO"));
    assert!(ls_all_text.contains("#1"));
    assert!(ls_all_text.contains("#2"));
    assert!(ls_all_text.contains("#3"));

    // `--repo`, `--kind`, `--tag`, `--search`.
    let ls_repo = run_lore(&outside_dir, &local_cmd, &["ls", "--repo", "core"]);
    let ls_repo_text = String::from_utf8_lossy(&ls_repo.stdout);
    assert!(ls_repo_text.contains("#3"));
    assert!(!ls_repo_text.contains("#1"));

    let ls_kind = run_lore(
        &billing_dir,
        &local_cmd,
        &["ls", "--all-status", "--kind", "discussion"],
    );
    let ls_kind_text = String::from_utf8_lossy(&ls_kind.stdout);
    assert!(ls_kind_text.contains("#2"));
    assert!(!ls_kind_text.contains("#1"));

    let ls_tag = run_lore(
        &outside_dir,
        &local_cmd,
        &["ls", "--all-repos", "--tag", "backend"],
    );
    assert!(String::from_utf8_lossy(&ls_tag.stdout).contains("#1"));

    let ls_search = run_lore(
        &outside_dir,
        &local_cmd,
        &["ls", "--all-repos", "--search", "let line_5"],
    );
    assert!(String::from_utf8_lossy(&ls_search.stdout).contains("#1"));

    // Delete local file completely and verify `lore 1` still renders immutable @ref snapshot.
    std::fs::remove_file(billing_dir.join("src/lib.rs")).expect("remove local file");
    let show1 = run_lore(&billing_dir, &local_cmd, &["1"]);
    assert!(
        show1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&show1.stderr)
    );
    let md1 = String::from_utf8_lossy(&show1.stdout);
    assert!(md1.contains("# #1 Retry drops backoff"));
    assert!(md1.contains(&format!("commit: `{billing_sha}`")));
    assert!(md1.contains("5 > let line_5 = 5;"));
    assert!(md1.contains("```rust"));

    // Verify bare-repo fallback snapshot on #2.
    let show2 = run_lore(&outside_dir, &local_cmd, &["#2"]);
    assert!(show2.status.success());
    let md2 = String::from_utf8_lossy(&show2.stdout);
    assert!(md2.contains("2 | let line_2 = 2;"));
    assert!(md2.contains("4 | let line_4 = 4;"));

    // Digest text and slack-mrkdwn.
    let digest_text = run_lore(&outside_dir, &local_cmd, &["digest", "--since", "24h"]);
    assert!(digest_text.status.success());
    let dt = String::from_utf8_lossy(&digest_text.stdout);
    assert!(dt.contains("[billing]"));
    assert!(dt.contains("[core]"));

    let digest_slack = run_lore(
        &outside_dir,
        &local_cmd,
        &[
            "digest",
            "--since",
            "24h",
            "--repo",
            "billing",
            "--format",
            "slack-mrkdwn",
        ],
    );
    assert!(digest_slack.status.success());
    let ds = String::from_utf8_lossy(&digest_slack.stdout);
    assert!(ds.contains("*billing*"));
    assert!(ds.contains("opened & closed"));
    assert!(!ds.contains("*core*"));
}

#[cfg(unix)]
#[test]
fn cli_new_editor_cleans_on_success_and_preserves_on_failure() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("lore.db");
    let (repo_dir, _sha) = init_local_repo_with_sample(dir.path(), "billing");
    let local_cmd = local_cmd_str(&db_path, "alice", None);

    let capture_path = dir.path().join("last_draft_path");
    let ok_editor = dir.path().join("ok_editor.sh");
    std::fs::write(
        &ok_editor,
        format!(
            "#!/bin/sh\nprintf '%s' \"$1\" > {}\nprintf '\\nEdited body line\\n' >> \"$1\"\n",
            quote_shell_arg(&capture_path.to_string_lossy())
        ),
    )
    .expect("write ok editor");
    run_chmod_exec(&ok_editor);

    // 1. Success path deletes the draft temp file.
    let ok_out = Command::new(env!("CARGO_BIN_EXE_lore"))
        .current_dir(&repo_dir)
        .env("LORE_LOCAL_CMD", &local_cmd)
        .env("VISUAL", &ok_editor)
        .args(["new", "-e", "--ref", "src/lib.rs:3", "Editor success"])
        .output()
        .expect("run lore new -e success");
    assert!(
        ok_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    let ok_draft = PathBuf::from(std::fs::read_to_string(&capture_path).expect("read draft path"));
    assert!(!ok_draft.exists(), "draft should be deleted on success");

    // 2. Bad @ref preserves draft and reports its path.
    let bad_ref_editor = dir.path().join("bad_ref_editor.sh");
    std::fs::write(
        &bad_ref_editor,
        format!(
            "#!/bin/sh\nprintf '%s' \"$1\" > {}\nprintf '\\n@ref src/missing.rs:1\\nMy precious draft\\n' >> \"$1\"\n",
            quote_shell_arg(&capture_path.to_string_lossy())
        ),
    )
    .expect("write bad_ref editor");
    run_chmod_exec(&bad_ref_editor);

    let bad_ref_out = Command::new(env!("CARGO_BIN_EXE_lore"))
        .current_dir(&repo_dir)
        .env("LORE_LOCAL_CMD", &local_cmd)
        .env("VISUAL", &bad_ref_editor)
        .args(["new", "-e", "Bad ref draft"])
        .output()
        .expect("run lore new -e bad ref");
    assert!(!bad_ref_out.status.success());
    let preserved_ref_draft =
        PathBuf::from(std::fs::read_to_string(&capture_path).expect("read draft path"));
    assert!(
        preserved_ref_draft.exists(),
        "draft must be preserved on @ref failure"
    );
    let preserved_text = std::fs::read_to_string(&preserved_ref_draft).unwrap();
    assert!(preserved_text.contains("My precious draft"));
    assert!(
        String::from_utf8_lossy(&bad_ref_out.stderr)
            .contains(&preserved_ref_draft.to_string_lossy().into_owned())
    );
    let _ = std::fs::remove_file(&preserved_ref_draft);

    // 3. Failing server preserves draft and reports its path.
    let fail_cmd_out = Command::new(env!("CARGO_BIN_EXE_lore"))
        .current_dir(&repo_dir)
        .env("LORE_LOCAL_CMD", "sh -c 'exit 1'")
        .env("VISUAL", &ok_editor)
        .args(["new", "-e", "Server failure draft"])
        .output()
        .expect("run lore new -e failing server");
    assert!(!fail_cmd_out.status.success());
    let preserved_srv_draft =
        PathBuf::from(std::fs::read_to_string(&capture_path).expect("read draft path"));
    assert!(
        preserved_srv_draft.exists(),
        "draft must be preserved on server/transport failure"
    );
    assert!(
        String::from_utf8_lossy(&fail_cmd_out.stderr)
            .contains(&preserved_srv_draft.to_string_lossy().into_owned())
    );
    let _ = std::fs::remove_file(&preserved_srv_draft);
}

#[cfg(unix)]
fn run_chmod_exec(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).unwrap();
}

#[test]
fn ssh_client_verbose_sink_captures_handshake_crud_latency_stderr_and_eof() {
    use std::sync::{Arc, Mutex};

    use lore_client::verbose::{LogKind, VerboseSink};

    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("lore.db");

    // 1. Live child stderr + EOF disconnect capture.
    #[cfg(unix)]
    {
        let logs = Arc::new(Mutex::new(Vec::new()));
        let logs_clone = Arc::clone(&logs);
        let sink: VerboseSink = Arc::new(move |entry| {
            logs_clone.lock().unwrap().push(entry);
        });

        let mut eof_cmd = Command::new("sh");
        eof_cmd.args([
            "-c",
            "IFS= read -r _line; echo 'ssh auth notice' >&2; exit 255",
        ]);
        assert!(SshClient::connect_with_command_and_sink(eof_cmd, Some(sink)).is_err());

        let recorded = logs.lock().unwrap();
        assert!(
            recorded
                .iter()
                .any(|e| e.kind == LogKind::Info && e.message.contains("transport: spawning"))
        );
        assert!(
            recorded
                .iter()
                .any(|e| e.kind == LogKind::Request && e.message.contains(r#""type":"hello""#))
        );
        assert!(
            recorded
                .iter()
                .any(|e| e.kind == LogKind::Error && e.message.contains("stderr: ssh auth notice"))
        );
        assert!(
            recorded
                .iter()
                .any(|e| e.kind == LogKind::Error && e.message.contains("disconnected (EOF"))
        );
    }

    // 2. Full handshake + CRUD with latency against local lored.
    let logs = Arc::new(Mutex::new(Vec::new()));
    let logs_clone = Arc::clone(&logs);
    let sink: VerboseSink = Arc::new(move |entry| {
        logs_clone.lock().unwrap().push(entry);
    });
    let mut cmd = Command::new(lored_bin());
    cmd.arg("--db").arg(&db_path).args(["--user", "alice"]);
    let mut client =
        SshClient::connect_with_command_and_sink(cmd, Some(sink)).expect("connect with sink");
    let _ = client
        .list_items(ListItemsFilter::default())
        .expect("list_items");
    drop(client);

    let recorded = logs.lock().unwrap();
    assert!(recorded.iter().any(|e| e.kind == LogKind::Response
        && e.message.contains("ms)")
        && e.message.contains(r#""type":"hello_ok""#)));
    assert!(
        recorded
            .iter()
            .any(|e| e.kind == LogKind::Info && e.message.contains("connected as alice"))
    );
    assert!(
        recorded
            .iter()
            .any(|e| e.kind == LogKind::Request && e.message.contains(r#""type":"list_items""#))
    );
    assert!(recorded.iter().any(|e| e.kind == LogKind::Response
        && e.message.contains("ms)")
        && e.message.contains(r#""type":"items""#)));
}

#[test]
fn cli_verbose_logs_to_stderr_without_polluting_stdout() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("lore.db");
    let (repo_dir, _sha) = init_local_repo_with_sample(dir.path(), "billing");
    let local_cmd = local_cmd_str(&db_path, "alice", None);

    // Non-verbose `ls` emits nothing to stderr.
    let quiet_ls = run_lore(&repo_dir, &local_cmd, &["ls"]);
    assert!(quiet_ls.status.success());
    assert!(
        quiet_ls.stderr.is_empty(),
        "expected empty stderr, got: {}",
        String::from_utf8_lossy(&quiet_ls.stderr)
    );

    // Verbose `new` + `ls` + `digest` + non-TTY `<id>` keep stdout clean and log to stderr.
    let verbose_new = run_lore(
        &repo_dir,
        &local_cmd,
        &[
            "--verbose",
            "new",
            "--ref",
            "src/lib.rs:2-3",
            "Verbose test",
        ],
    );
    assert!(verbose_new.status.success());
    assert!(String::from_utf8_lossy(&verbose_new.stdout).contains("Created issue #1 in billing"));
    let new_err = String::from_utf8_lossy(&verbose_new.stderr);
    assert!(
        new_err.contains("INF config: LORE_LOCAL_CMD ->"),
        "{new_err}"
    );
    assert!(
        new_err.contains("INF ref: @ref src/lib.rs:2-3 -> resolved locally"),
        "{new_err}"
    );
    assert!(
        new_err.contains("--> {\"req_id\":1,\"type\":\"hello\""),
        "{new_err}"
    );
    assert!(new_err.contains("<-- ("), "{new_err}");
    assert!(new_err.contains("create_item"), "{new_err}");

    let verbose_ls = run_lore(&repo_dir, &local_cmd, &["ls", "--verbose"]);
    assert!(verbose_ls.status.success());
    let ls_out = String::from_utf8_lossy(&verbose_ls.stdout);
    assert!(
        !ls_out.contains("-->") && !ls_out.contains("INF config:"),
        "{ls_out}"
    );
    let ls_err = String::from_utf8_lossy(&verbose_ls.stderr);
    assert!(ls_err.contains("INF git: repo=billing"), "{ls_err}");
    assert!(ls_err.contains("list_items"), "{ls_err}");

    let verbose_show = run_lore(&repo_dir, &local_cmd, &["--verbose", "1"]);
    assert!(verbose_show.status.success());
    assert!(String::from_utf8_lossy(&verbose_show.stdout).contains("#1"));
    assert!(String::from_utf8_lossy(&verbose_show.stderr).contains("get_item"));

    let verbose_digest = run_lore(
        &repo_dir,
        &local_cmd,
        &["--verbose", "digest", "--since", "24h"],
    );
    assert!(verbose_digest.status.success());
    assert!(String::from_utf8_lossy(&verbose_digest.stderr).contains("digest"));
}

#[test]
fn cli_validates_lore_ssh_config_and_local_cmd_bypasses_it() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("lore.db");
    let outside_dir = dir.path().join("outside");
    std::fs::create_dir(&outside_dir).expect("create outside dir");

    let missing_cfg = dir.path().join("missing_ssh_config");
    let missing_out = Command::new(env!("CARGO_BIN_EXE_lore"))
        .current_dir(&outside_dir)
        .env_remove("LORE_LOCAL_CMD")
        .env("LORE_HOST", "example")
        .env("LORE_SSH_CONFIG", &missing_cfg)
        .args(["ls", "--all-repos"])
        .output()
        .expect("run lore with missing LORE_SSH_CONFIG");
    assert!(!missing_out.status.success());
    let missing_err = String::from_utf8_lossy(&missing_out.stderr);
    assert!(missing_err.contains("LORE_SSH_CONFIG"), "{missing_err}");
    assert!(missing_err.contains("does not exist"), "{missing_err}");

    let ws_out = Command::new(env!("CARGO_BIN_EXE_lore"))
        .current_dir(&outside_dir)
        .env_remove("LORE_LOCAL_CMD")
        .env("LORE_HOST", "example")
        .env("LORE_SSH_CONFIG", "   ")
        .args(["ls", "--all-repos"])
        .output()
        .expect("run lore with whitespace LORE_SSH_CONFIG");
    assert!(!ws_out.status.success());
    let ws_err = String::from_utf8_lossy(&ws_out.stderr);
    assert!(ws_err.contains("LORE_SSH_CONFIG"), "{ws_err}");

    let local_cmd = local_cmd_str(&db_path, "alice", None);
    let bypass_out = Command::new(env!("CARGO_BIN_EXE_lore"))
        .current_dir(&outside_dir)
        .env("LORE_LOCAL_CMD", &local_cmd)
        .env_remove("LORE_HOST")
        .env("LORE_SSH_CONFIG", &missing_cfg)
        .args(["-v", "ls", "--all-repos"])
        .output()
        .expect("run lore with LORE_LOCAL_CMD bypassing LORE_SSH_CONFIG");
    assert!(
        bypass_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&bypass_out.stderr)
    );
    let bypass_err = String::from_utf8_lossy(&bypass_out.stderr);
    assert!(
        bypass_err.contains("INF config: LORE_LOCAL_CMD ->"),
        "{bypass_err}"
    );
}

#[test]
fn cli_allowed_origin_hosts_client_and_server_override() {
    let dir = TempDir::new().expect("tempdir");
    let db_path = dir.path().join("lore.db");
    let config_path = dir.path().join("client.toml");

    // Two local repos: one on github.com ("ripgrep") and one on company host ("billing").
    let (ripgrep_dir, _rg_sha) = init_local_repo_with_sample(dir.path(), "ripgrep");
    run_git(
        &ripgrep_dir,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/BurntSushi/ripgrep.git",
        ],
    );
    let (billing_dir, _billing_sha) = init_local_repo_with_sample(dir.path(), "billing");
    run_git(
        &billing_dir,
        &[
            "remote",
            "add",
            "origin",
            "git@git-vps.example.com:team/billing.git",
        ],
    );

    let local_cmd = local_cmd_str(&db_path, "alice", None);

    // 1. Client config.toml allow-list blocks auto-detect inside ripgrep, allows explicit --repo ops,
    //    allows matching billing repo, and falls back to All Repos for `lore ls`.
    std::fs::write(
        &config_path,
        "allowed_origin_hosts = [\"git-vps.example.com\"]\n",
    )
    .unwrap();

    let blocked = Command::new(env!("CARGO_BIN_EXE_lore"))
        .current_dir(&ripgrep_dir)
        .env("LORE_CONFIG", &config_path)
        .env("LORE_LOCAL_CMD", &local_cmd)
        .env_remove("LORE_HOST")
        .env_remove("LORE_SSH_CONFIG")
        .args(["new", "Accidental issue"])
        .output()
        .expect("run blocked lore new");
    assert!(!blocked.status.success());
    let blocked_err = String::from_utf8_lossy(&blocked.stderr);
    assert!(blocked_err.contains("ripgrep"), "{blocked_err}");
    assert!(blocked_err.contains("github.com"), "{blocked_err}");
    assert!(blocked_err.contains("client"), "{blocked_err}");
    assert!(blocked_err.contains("--repo"), "{blocked_err}");

    let ops_out = Command::new(env!("CARGO_BIN_EXE_lore"))
        .current_dir(&ripgrep_dir)
        .env("LORE_CONFIG", &config_path)
        .env("LORE_LOCAL_CMD", &local_cmd)
        .env_remove("LORE_HOST")
        .env_remove("LORE_SSH_CONFIG")
        .args(["new", "--repo", "ops", "Rotate TLS certs"])
        .output()
        .expect("run explicit --repo ops");
    assert!(
        ops_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ops_out.stderr)
    );
    assert!(String::from_utf8_lossy(&ops_out.stdout).contains("Created issue #1 in ops"));

    // Verify ripgrep's branch/commit were NOT attached to the explicit ops item.
    let show_ops = Command::new(env!("CARGO_BIN_EXE_lore"))
        .current_dir(&ripgrep_dir)
        .env("LORE_CONFIG", &config_path)
        .env("LORE_LOCAL_CMD", &local_cmd)
        .env_remove("LORE_HOST")
        .env_remove("LORE_SSH_CONFIG")
        .args(["1"])
        .output()
        .expect("show ops #1");
    assert!(show_ops.status.success());
    let ops_md = String::from_utf8_lossy(&show_ops.stdout);
    assert!(!ops_md.contains("branch:"), "{ops_md}");
    assert!(!ops_md.contains("commit:"), "{ops_md}");

    let billing_out = Command::new(env!("CARGO_BIN_EXE_lore"))
        .current_dir(&billing_dir)
        .env("LORE_CONFIG", &config_path)
        .env("LORE_LOCAL_CMD", &local_cmd)
        .env_remove("LORE_HOST")
        .env_remove("LORE_SSH_CONFIG")
        .args(["new", "Valid billing issue"])
        .output()
        .expect("run allowed billing lore new");
    assert!(
        billing_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&billing_out.stderr)
    );
    assert!(String::from_utf8_lossy(&billing_out.stdout).contains("Created issue #2 in billing"));

    // `lore ls` inside ripgrep falls back to All Repos (shows REPO column and both #1 and #2).
    let ls_rg = Command::new(env!("CARGO_BIN_EXE_lore"))
        .current_dir(&ripgrep_dir)
        .env("LORE_CONFIG", &config_path)
        .env("LORE_LOCAL_CMD", &local_cmd)
        .env_remove("LORE_HOST")
        .env_remove("LORE_SSH_CONFIG")
        .args(["-v", "ls"])
        .output()
        .expect("run lore ls inside ripgrep");
    assert!(ls_rg.status.success());
    let ls_rg_out = String::from_utf8_lossy(&ls_rg.stdout);
    assert!(ls_rg_out.contains("REPO"), "{ls_rg_out}");
    assert!(ls_rg_out.contains("#1"), "{ls_rg_out}");
    assert!(ls_rg_out.contains("#2"), "{ls_rg_out}");
    assert!(
        String::from_utf8_lossy(&ls_rg.stderr).contains("ignored local repo 'ripgrep'"),
        "stderr: {}",
        String::from_utf8_lossy(&ls_rg.stderr)
    );

    // 2. Server-advertised `<db_dir>/lored.toml` overrides client config (both empty and different).
    std::fs::write(&config_path, "allowed_origin_hosts = [\"github.com\"]\n").unwrap();
    let server_cfg = dir.path().join("lored.toml");
    std::fs::write(
        &server_cfg,
        "allowed_origin_hosts = [\"git-vps.example.com\"]\n",
    )
    .unwrap();

    let srv_blocked = Command::new(env!("CARGO_BIN_EXE_lore"))
        .current_dir(&ripgrep_dir)
        .env("LORE_CONFIG", &config_path)
        .env("LORE_LOCAL_CMD", &local_cmd)
        .env_remove("LORE_HOST")
        .env_remove("LORE_SSH_CONFIG")
        .args(["new", "Server blocks github.com"])
        .output()
        .expect("run server-blocked lore new");
    assert!(!srv_blocked.status.success());
    let srv_err = String::from_utf8_lossy(&srv_blocked.stderr);
    assert!(srv_err.contains("server allowed_origin_hosts"), "{srv_err}");

    let srv_allowed = Command::new(env!("CARGO_BIN_EXE_lore"))
        .current_dir(&billing_dir)
        .env("LORE_CONFIG", &config_path)
        .env("LORE_LOCAL_CMD", &local_cmd)
        .env_remove("LORE_HOST")
        .env_remove("LORE_SSH_CONFIG")
        .args(["new", "Server allows git-vps.example.com"])
        .output()
        .expect("run server-allowed lore new");
    assert!(
        srv_allowed.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&srv_allowed.stderr)
    );
    assert!(String::from_utf8_lossy(&srv_allowed.stdout).contains("Created issue #3 in billing"));
}

#[cfg(unix)]
#[test]
fn cli_timeout_fails_fast_and_preserves_editor_draft() {
    let dir = TempDir::new().expect("tempdir");
    let work_dir = dir.path().join("work");
    std::fs::create_dir_all(&work_dir).expect("create work dir");

    // Server completes handshake, then hangs on create_item/list_items.
    let hang_after_hello = dir.path().join("hang-after-hello.sh");
    std::fs::write(
        &hang_after_hello,
        "#!/bin/sh\n\
         IFS= read -r _hello\n\
         printf '{\"req_id\":1,\"type\":\"hello_ok\",\"server_version\":1,\"user\":\"alice\"}\\n'\n\
         exec sleep 30\n",
    )
    .expect("write hung server script");
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&hang_after_hello).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&hang_after_hello, perms).unwrap();
    }
    let local_cmd = quote_shell_arg(&hang_after_hello.to_string_lossy());

    // 1. `lore ls` fails fast with non-zero exit code and no retries.
    let start = std::time::Instant::now();
    let ls_out = Command::new(env!("CARGO_BIN_EXE_lore"))
        .current_dir(&work_dir)
        .env("LORE_LOCAL_CMD", &local_cmd)
        .env("LORE_LOCAL_TIMEOUT_MS", "200")
        .env_remove("LORE_HOST")
        .env_remove("LORE_SSH_CONFIG")
        .args(["ls", "--all-repos"])
        .output()
        .expect("run timed-out lore ls");
    assert!(!ls_out.status.success());
    assert!(
        start.elapsed() < std::time::Duration::from_secs(3),
        "lore ls timeout took too long: {:?}",
        start.elapsed()
    );
    let ls_err = String::from_utf8_lossy(&ls_out.stderr);
    assert!(
        ls_err.contains("timed out after 200ms"),
        "expected timeout message in stderr, got: {ls_err}"
    );

    // 2. `lore new -e` preserves the $EDITOR draft file on disk when submission times out.
    let draft_marker = dir.path().join("draft_path.txt");
    let draft_marker_arg = quote_shell_arg(&draft_marker.to_string_lossy());
    let editor = dir.path().join("fake-editor.sh");
    std::fs::write(
        &editor,
        format!(
            "#!/bin/sh\n\
             printf '%s' \"$1\" > {draft_marker_arg}\n\
             printf 'Must survive timeout\\n' >> \"$1\"\n"
        ),
    )
    .expect("write fake editor");
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&editor).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&editor, perms).unwrap();
    }

    let new_out = Command::new(env!("CARGO_BIN_EXE_lore"))
        .current_dir(&work_dir)
        .env("LORE_LOCAL_CMD", &local_cmd)
        .env("LORE_LOCAL_TIMEOUT_MS", "200")
        .env("EDITOR", &editor)
        .env("VISUAL", &editor)
        .env_remove("LORE_HOST")
        .env_remove("LORE_SSH_CONFIG")
        .args(["new", "-e", "--repo", "billing", "Timed out item"])
        .output()
        .expect("run timed-out lore new -e");
    assert!(!new_out.status.success());
    let new_err = String::from_utf8_lossy(&new_out.stderr);
    assert!(
        new_err.contains("timed out after 200ms"),
        "expected timeout message in stderr, got: {new_err}"
    );
    assert!(
        new_err.contains("draft preserved at"),
        "expected preserved draft path in stderr, got: {new_err}"
    );
    let saved_path = PathBuf::from(std::fs::read_to_string(&draft_marker).unwrap().trim());
    assert!(
        saved_path.is_file(),
        "draft file should still exist at '{}'",
        saved_path.display()
    );
    assert!(
        std::fs::read_to_string(&saved_path)
            .unwrap()
            .contains("Must survive timeout")
    );
    let _ = std::fs::remove_file(&saved_path);

    // 3. Invalid LORE_TIMEOUT_SECS fails pre-spawn.
    let bad_timeout = Command::new(env!("CARGO_BIN_EXE_lore"))
        .current_dir(&work_dir)
        .env("LORE_LOCAL_CMD", &local_cmd)
        .env("LORE_TIMEOUT_SECS", "0")
        .env_remove("LORE_LOCAL_TIMEOUT_MS")
        .args(["ls", "--all-repos"])
        .output()
        .expect("run lore ls with invalid timeout");
    assert!(!bad_timeout.status.success());
    let bad_err = String::from_utf8_lossy(&bad_timeout.stderr);
    assert!(bad_err.contains("invalid timeout '0'"), "stderr={bad_err}");
}
