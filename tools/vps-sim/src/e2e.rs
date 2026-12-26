//! Fail-fast 7-step E2E suite exercising `lore`, `lored`, OpenSSH, Git hooks, and SQLite WAL.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use lore_protocol::{ErrorCode, ItemStatus, Request, Response};

use crate::cli::SimOptions;
use crate::cmd::{CmdOptions, clean_env_for_lore, git_env, run_cmd};
use crate::docker::{compose_base_args, compose_env, provision_all, teardown};
use crate::paths::{REMOTE_DB, SERVICE_NAME, SimContext};
use crate::ssh_client::SshNdjsonClient;
use crate::ssh_config::{extract_pubkey_type_and_data, render_bad_host_ssh_config};

fn assert_true(condition: bool, message: impl Into<String>) -> Result<()> {
    if !condition {
        bail!("ASSERTION FAILED: {}", message.into());
    }
    Ok(())
}

fn assert_contains(haystack: &str, needle: &str, label: &str) -> Result<()> {
    if !haystack.contains(needle) {
        bail!(
            "ASSERTION FAILED ({label}): expected output to contain {needle:?}\n--- actual ---\n{haystack}\n--------------"
        );
    }
    Ok(())
}

pub fn run_tests(ctx: &SimContext, opts: &SimOptions) -> Result<()> {
    teardown(ctx, opts)?;
    let suite_result = run_test_suite(ctx, opts);

    if opts.keep {
        println!(
            "\n--keep set: leaving containers and {} running for debugging.\nRun 'cargo run -p vps-sim -- --down' when finished.",
            ctx.paths.sim_dir.display()
        );
    } else if let Err(err) = teardown(ctx, opts) {
        eprintln!("teardown warning: {err:#}");
    }

    suite_result
}

fn run_test_suite(ctx: &SimContext, opts: &SimOptions) -> Result<()> {
    let started = Instant::now();
    let mut passed = 0usize;

    let mut step = |name: &str, f: &mut dyn FnMut() -> Result<()>| -> Result<()> {
        let t0 = Instant::now();
        println!("\n[{}/7] {name}", passed + 1);
        f()?;
        passed += 1;
        println!("  PASS ({}ms)", t0.elapsed().as_millis());
        Ok(())
    };

    let lore_bin = provision_all(ctx, opts)?;
    let lore_bin_str = lore_bin.to_string_lossy().into_owned();
    let ssh_config_str = ctx.paths.ssh_config.to_string_lossy().into_owned();
    let demo_str = ctx.paths.demo_work_dir.to_string_lossy().into_owned();
    let git_env_map = git_env(&ctx.paths);

    // 1. Real SSH handshake + forced-command identity (alice vs bob), ignoring client remote_cmd.
    step(
        "SSH handshake, LORE_SSH_CONFIG verbose log, and forced-command identity",
        &mut || {
            let forced_cfg_path = ctx.paths.sim_dir.join("forced-cmd-test.toml");
            fs::write(
                &forced_cfg_path,
                "host = \"lore-sim-alice\"\nremote_cmd = \"definitely-nonexistent-remote-cmd\"\n",
            )
            .with_context(|| format!("write {}", forced_cfg_path.display()))?;
            let forced_cfg_str = forced_cfg_path.to_string_lossy();

            let alice_env = clean_env_for_lore(
                &ctx.paths,
                &[
                    ("LORE_CONFIG", &forced_cfg_str),
                    ("LORE_SSH_CONFIG", &ssh_config_str),
                ],
            );
            let alice_res = run_cmd(
                &lore_bin_str,
                ["-v", "ls", "--all-repos"],
                CmdOptions {
                    cwd: Some(&ctx.paths.demo_work_dir),
                    env: Some(&alice_env),
                    ..Default::default()
                },
            )?;
            assert_contains(
                &alice_res.stderr,
                "LORE_SSH_CONFIG",
                "verbose LORE_SSH_CONFIG source",
            )?;
            assert_contains(
                &alice_res.stderr,
                &format!("-F {ssh_config_str}"),
                "verbose ssh -F argv",
            )?;
            assert_contains(
                &alice_res.stderr,
                "definitely-nonexistent-remote-cmd",
                "client remote_cmd passed on argv",
            )?;
            assert_contains(
                &alice_res.stderr,
                "\"user\":\"alice\"",
                "forced command alice identity",
            )?;

            let bob_env = clean_env_for_lore(
                &ctx.paths,
                &[
                    ("LORE_SSH_CONFIG", &ssh_config_str),
                    ("LORE_HOST", "lore-sim-bob"),
                ],
            );
            let bob_res = run_cmd(
                &lore_bin_str,
                ["-v", "ls", "--all-repos"],
                CmdOptions {
                    cwd: Some(&ctx.paths.demo_work_dir),
                    env: Some(&bob_env),
                    ..Default::default()
                },
            )?;
            assert_contains(
                &bob_res.stderr,
                "\"user\":\"bob\"",
                "forced command bob identity",
            )?;
            Ok(())
        },
    )?;

    // 2. CLI CRUD round-trip over SSH.
    step(
        "CLI CRUD round-trip over SSH (new, ls, piped show)",
        &mut || {
            let alice_env = clean_env_for_lore(
                &ctx.paths,
                &[
                    ("LORE_SSH_CONFIG", &ssh_config_str),
                    ("LORE_HOST", "lore-sim-alice"),
                ],
            );

            let created = run_cmd(
                &lore_bin_str,
                [
                    "new",
                    "-t",
                    "bug",
                    "-t",
                    "backend",
                    "--ref",
                    "src/lib.rs:2-4",
                    "SSH CRUD issue",
                ],
                CmdOptions {
                    cwd: Some(&ctx.paths.demo_work_dir),
                    env: Some(&alice_env),
                    ..Default::default()
                },
            )?;
            assert_contains(
                &created.stdout,
                "Created issue #1 in demo",
                "lore new stdout",
            )?;

            let ls_local = run_cmd(
                &lore_bin_str,
                ["ls"],
                CmdOptions {
                    cwd: Some(&ctx.paths.demo_work_dir),
                    env: Some(&alice_env),
                    ..Default::default()
                },
            )?;
            assert_contains(&ls_local.stdout, "#1", "lore ls id")?;
            assert_contains(&ls_local.stdout, "bug", "lore ls tag bug")?;
            assert_contains(&ls_local.stdout, "backend", "lore ls tag backend")?;
            assert_contains(&ls_local.stdout, "alice", "lore ls author")?;

            let ls_all = run_cmd(
                &lore_bin_str,
                ["ls", "--all-repos"],
                CmdOptions {
                    cwd: Some(&ctx.paths.outside_work_dir),
                    env: Some(&alice_env),
                    ..Default::default()
                },
            )?;
            assert_contains(&ls_all.stdout, "REPO", "lore ls --all-repos header")?;
            assert_contains(&ls_all.stdout, "demo", "lore ls --all-repos repo name")?;
            assert_contains(&ls_all.stdout, "#1", "lore ls --all-repos item")?;

            let show1 = run_cmd(
                &lore_bin_str,
                ["1"],
                CmdOptions {
                    cwd: Some(&ctx.paths.demo_work_dir),
                    env: Some(&alice_env),
                    ..Default::default()
                },
            )?;
            assert_contains(&show1.stdout, "# #1 SSH CRUD issue", "lore 1 title")?;
            assert_contains(&show1.stdout, "src/lib.rs:2-4", "lore 1 ref header")?;
            assert_contains(
                &show1.stdout,
                "pub fn step_2() -> u32 { 2 }",
                "lore 1 line 2",
            )?;
            assert_contains(
                &show1.stdout,
                "pub fn step_4() -> u32 { 4 }",
                "lore 1 line 4",
            )?;
            Ok(())
        },
    )?;

    // 3. Multi-user author-only permissions (bob vs alice) using typed lore-protocol.
    step(
        "Multi-user permissions: bob comment/close/reopen allowed, edit/delete forbidden",
        &mut || {
            let mut bob = SshNdjsonClient::spawn(
                &ctx.paths.ssh_config,
                "lore-sim-bob",
                "ignored-by-forced-cmd",
            )?;
            let user = bob.connect()?;
            assert_true(user == "bob", format!("expected user bob, got {user}"))?;

            let comment_resp = bob.request_ok(Request::AddComment {
                item_id: 1,
                body: "Bob checked this over real OpenSSH.".to_string(),
                code_refs: vec![],
            })?;
            match comment_resp {
                Response::CommentDetail { comment } if comment.comment.author == "bob" => {}
                other => bail!("ASSERTION FAILED: expected comment author bob, got {other:?}"),
            }

            let closed_resp = bob.request_ok(Request::SetItemStatus {
                id: 1,
                status: ItemStatus::Closed,
            })?;
            match closed_resp {
                Response::ItemDetail { detail } if detail.item.status == ItemStatus::Closed => {}
                other => {
                    bail!(
                        "ASSERTION FAILED: bob should be able to close alice's item, got {other:?}"
                    )
                }
            }

            let reopened_resp = bob.request_ok(Request::SetItemStatus {
                id: 1,
                status: ItemStatus::Open,
            })?;
            match reopened_resp {
                Response::ItemDetail { detail } if detail.item.status == ItemStatus::Open => {}
                other => bail!(
                    "ASSERTION FAILED: bob should be able to reopen alice's item, got {other:?}"
                ),
            }

            let edit_resp = bob.raw_request(Request::UpdateItem {
                id: 1,
                title: Some("Hijacked title".to_string()),
                body: None,
                kind: None,
                code_refs: None,
            })?;
            match edit_resp {
                Response::Error {
                    code: ErrorCode::Forbidden,
                    ..
                } => {}
                other => {
                    bail!("ASSERTION FAILED: expected forbidden on bob update_item, got {other:?}")
                }
            }

            let del_resp = bob.raw_request(Request::DeleteItem { id: 1 })?;
            match del_resp {
                Response::Error {
                    code: ErrorCode::Forbidden,
                    ..
                } => {}
                other => {
                    bail!("ASSERTION FAILED: expected forbidden on bob delete_item, got {other:?}")
                }
            }

            bob.close()?;

            let alice_env = clean_env_for_lore(
                &ctx.paths,
                &[
                    ("LORE_SSH_CONFIG", &ssh_config_str),
                    ("LORE_HOST", "lore-sim-alice"),
                ],
            );
            let show1 = run_cmd(
                &lore_bin_str,
                ["1"],
                CmdOptions {
                    cwd: Some(&ctx.paths.demo_work_dir),
                    env: Some(&alice_env),
                    ..Default::default()
                },
            )?;
            assert_contains(
                &show1.stdout,
                "Bob checked this over real OpenSSH.",
                "bob comment rendered",
            )?;
            assert_contains(&show1.stdout, "status: open", "reopened status rendered")?;
            Ok(())
        },
    )?;

    // 4. Server-side --repos-dir @ref fallback from outside any Git clone.
    step(
        "Server-side --repos-dir @ref fallback outside Git clone",
        &mut || {
            let bob_env = clean_env_for_lore(
                &ctx.paths,
                &[
                    ("LORE_SSH_CONFIG", &ssh_config_str),
                    ("LORE_HOST", "lore-sim-bob"),
                ],
            );
            let created = run_cmd(
                &lore_bin_str,
                [
                    "new",
                    "-d",
                    "--repo",
                    "demo",
                    "--ref",
                    "src/lib.rs:5-7",
                    "Fallback ref from outside clone",
                ],
                CmdOptions {
                    cwd: Some(&ctx.paths.outside_work_dir),
                    env: Some(&bob_env),
                    ..Default::default()
                },
            )?;
            assert_contains(
                &created.stdout,
                "Created discussion #2 in demo",
                "fallback item created",
            )?;

            let alice_env = clean_env_for_lore(
                &ctx.paths,
                &[
                    ("LORE_SSH_CONFIG", &ssh_config_str),
                    ("LORE_HOST", "lore-sim-alice"),
                ],
            );
            let show2 = run_cmd(
                &lore_bin_str,
                ["2"],
                CmdOptions {
                    cwd: Some(&ctx.paths.outside_work_dir),
                    env: Some(&alice_env),
                    ..Default::default()
                },
            )?;
            assert_contains(&show2.stdout, "src/lib.rs:5-7", "fallback ref header")?;
            assert_contains(
                &show2.stdout,
                "pub fn step_5() -> u32 { 5 }",
                "fallback line 5",
            )?;
            assert_contains(
                &show2.stdout,
                "pub fn step_7() -> u32 { 7 }",
                "fallback line 7",
            )?;
            Ok(())
        },
    )?;

    // 5. Real git commit + push over SSH triggering bare-repo post-receive -> lored ingest-hook.
    step(
        "Real git push over SSH triggers post-receive hook (Refs, Fixes, #9999)",
        &mut || {
            let alice_env = clean_env_for_lore(
                &ctx.paths,
                &[
                    ("LORE_SSH_CONFIG", &ssh_config_str),
                    ("LORE_HOST", "lore-sim-alice"),
                ],
            );

            // Refs #2 keeps #2 open
            fs::write(
                ctx.paths.demo_work_dir.join("README.md"),
                "# demo\n\nRefs update.\n",
            )?;
            run_cmd(
                "git",
                ["-C", &demo_str, "add", "README.md"],
                CmdOptions {
                    env: Some(&git_env_map),
                    ..Default::default()
                },
            )?;
            run_cmd(
                "git",
                [
                    "-C",
                    &demo_str,
                    "commit",
                    "-m",
                    "docs: update readme (Refs #2)",
                ],
                CmdOptions {
                    env: Some(&git_env_map),
                    ..Default::default()
                },
            )?;
            let refs_sha = run_cmd(
                "git",
                ["-C", &demo_str, "rev-parse", "--short=7", "HEAD"],
                CmdOptions {
                    env: Some(&git_env_map),
                    ..Default::default()
                },
            )?
            .stdout
            .trim()
            .to_string();
            run_cmd(
                "git",
                ["-C", &demo_str, "push", "origin", "main"],
                CmdOptions {
                    env: Some(&git_env_map),
                    ..Default::default()
                },
            )?;

            let show2 = run_cmd(
                &lore_bin_str,
                ["2"],
                CmdOptions {
                    cwd: Some(&ctx.paths.outside_work_dir),
                    env: Some(&alice_env),
                    ..Default::default()
                },
            )?;
            assert_contains(&show2.stdout, "status: open", "Refs #2 keeps #2 open")?;
            assert_contains(
                &show2.stdout,
                &format!("commit `{refs_sha}`"),
                "Refs #2 linked SHA",
            )?;
            assert_contains(&show2.stdout, "Refs #2", "Refs #2 summary")?;

            // Fixes #1 closes #1
            fs::write(
                ctx.paths.demo_work_dir.join("README.md"),
                "# demo\n\nFixes #1.\n",
            )?;
            run_cmd(
                "git",
                ["-C", &demo_str, "add", "README.md"],
                CmdOptions {
                    env: Some(&git_env_map),
                    ..Default::default()
                },
            )?;
            run_cmd(
                "git",
                [
                    "-C",
                    &demo_str,
                    "commit",
                    "-m",
                    "fix: resolve issue (Fixes #1)",
                ],
                CmdOptions {
                    env: Some(&git_env_map),
                    ..Default::default()
                },
            )?;
            let fix_sha = run_cmd(
                "git",
                ["-C", &demo_str, "rev-parse", "--short=7", "HEAD"],
                CmdOptions {
                    env: Some(&git_env_map),
                    ..Default::default()
                },
            )?
            .stdout
            .trim()
            .to_string();
            run_cmd(
                "git",
                ["-C", &demo_str, "push", "origin", "main"],
                CmdOptions {
                    env: Some(&git_env_map),
                    ..Default::default()
                },
            )?;

            let ls_open = run_cmd(
                &lore_bin_str,
                ["ls"],
                CmdOptions {
                    cwd: Some(&ctx.paths.demo_work_dir),
                    env: Some(&alice_env),
                    ..Default::default()
                },
            )?;
            assert_true(
                !ls_open.stdout.contains("#1"),
                "closed #1 should not appear in open lore ls",
            )?;

            let ls_closed = run_cmd(
                &lore_bin_str,
                ["ls", "--closed"],
                CmdOptions {
                    cwd: Some(&ctx.paths.demo_work_dir),
                    env: Some(&alice_env),
                    ..Default::default()
                },
            )?;
            assert_contains(&ls_closed.stdout, "#1", "closed #1 appears in --closed")?;

            let show1 = run_cmd(
                &lore_bin_str,
                ["1"],
                CmdOptions {
                    cwd: Some(&ctx.paths.demo_work_dir),
                    env: Some(&alice_env),
                    ..Default::default()
                },
            )?;
            assert_contains(&show1.stdout, "status: closed", "Fixes #1 closed status")?;
            assert_contains(
                &show1.stdout,
                &format!("commit `{fix_sha}`"),
                "Fixes #1 linked SHA",
            )?;

            // Fixes #9999 never blocks push
            fs::write(
                ctx.paths.demo_work_dir.join("README.md"),
                "# demo\n\nMissing ref.\n",
            )?;
            run_cmd(
                "git",
                ["-C", &demo_str, "add", "README.md"],
                CmdOptions {
                    env: Some(&git_env_map),
                    ..Default::default()
                },
            )?;
            run_cmd(
                "git",
                ["-C", &demo_str, "commit", "-m", "chore: Fixes #9999"],
                CmdOptions {
                    env: Some(&git_env_map),
                    ..Default::default()
                },
            )?;
            run_cmd(
                "git",
                ["-C", &demo_str, "push", "origin", "main"],
                CmdOptions {
                    env: Some(&git_env_map),
                    ..Default::default()
                },
            )?;
            Ok(())
        },
    )?;

    // 6. lore digest over SSH + WAL-safe online SQLite backup & integrity_check.
    step(
        "lore digest over SSH + WAL-safe online SQLite backup",
        &mut || {
            let alice_env = clean_env_for_lore(
                &ctx.paths,
                &[
                    ("LORE_SSH_CONFIG", &ssh_config_str),
                    ("LORE_HOST", "lore-sim-alice"),
                ],
            );
            let digest = run_cmd(
                &lore_bin_str,
                ["digest", "--since", "24h", "--format", "slack-mrkdwn"],
                CmdOptions {
                    cwd: Some(&ctx.paths.outside_work_dir),
                    env: Some(&alice_env),
                    ..Default::default()
                },
            )?;
            assert_contains(&digest.stdout, "*demo*", "digest repo heading")?;
            assert_contains(&digest.stdout, "`#1`", "digest item #1")?;
            assert_contains(&digest.stdout, "`#2`", "digest item #2")?;
            assert_contains(&digest.stdout, "opened & closed", "digest status summary")?;

            let mut args = compose_base_args(ctx);
            args.extend([
                "exec".to_string(),
                "-T".to_string(),
                SERVICE_NAME.to_string(),
                "sh".to_string(),
                "-eu".to_string(),
                "-c".to_string(),
                [
                    format!("MODE=\"$(sqlite3 {REMOTE_DB} \"PRAGMA journal_mode;\")\""),
                    "test \"$MODE\" = \"wal\" || { echo \"expected wal, got $MODE\" >&2; exit 1; }".to_string(),
                    "rm -f /tmp/lore-backup.db".to_string(),
                    format!("sqlite3 {REMOTE_DB} \".backup '/tmp/lore-backup.db'\""),
                    "CHECK=\"$(sqlite3 /tmp/lore-backup.db \"PRAGMA integrity_check;\")\"".to_string(),
                    "test \"$CHECK\" = \"ok\" || { echo \"integrity_check failed: $CHECK\" >&2; exit 1; }".to_string(),
                    "COUNT=\"$(sqlite3 /tmp/lore-backup.db \"SELECT COUNT(*) FROM items;\")\"".to_string(),
                    "test \"$COUNT\" = \"2\" || { echo \"expected 2 items, got $COUNT\" >&2; exit 1; }".to_string(),
                    "rm -f /tmp/lore-backup.db".to_string(),
                    "echo \"mode=$MODE check=$CHECK items=$COUNT\"".to_string(),
                ]
                .join("\n"),
            ]);
            let env_map = compose_env(opts);
            let backup_res = run_cmd(
                "docker",
                &args,
                CmdOptions {
                    cwd: Some(&ctx.repo_root),
                    env: Some(&env_map),
                    ..Default::default()
                },
            )?;
            assert_contains(
                &backup_res.stdout,
                "mode=wal check=ok items=2",
                "WAL backup verification",
            )?;
            Ok(())
        },
    )?;

    // 7. BatchMode=yes fail-fast checks (missing LORE_SSH_CONFIG & bad host key).
    step(
        "BatchMode=yes fail-fast (missing LORE_SSH_CONFIG & bad host key)",
        &mut || {
            let missing_path = ctx.paths.sim_dir.join("missing-ssh-config");
            let missing_str = missing_path.to_string_lossy();
            let missing_env = clean_env_for_lore(
                &ctx.paths,
                &[
                    ("LORE_SSH_CONFIG", &missing_str),
                    ("LORE_HOST", "lore-sim-alice"),
                ],
            );
            let missing_res = run_cmd(
                &lore_bin_str,
                ["ls", "--all-repos"],
                CmdOptions {
                    cwd: Some(&ctx.paths.outside_work_dir),
                    env: Some(&missing_env),
                    check: false,
                    ..Default::default()
                },
            )?;
            assert_true(
                missing_res.exit_code != 0,
                "expected non-zero exit for missing LORE_SSH_CONFIG",
            )?;
            assert_contains(
                &missing_res.stderr,
                "LORE_SSH_CONFIG",
                "missing config stderr",
            )?;
            assert_contains(
                &missing_res.stderr,
                "does not exist",
                "missing config reason",
            )?;

            let dummy_key_path = ctx.paths.sim_dir.join("dummy_host_ed25519");
            let dummy_pub_path = PathBuf::from(format!("{}.pub", dummy_key_path.display()));
            let _ = fs::remove_file(&dummy_key_path);
            let _ = fs::remove_file(&dummy_pub_path);
            run_cmd(
                "ssh-keygen",
                [
                    "-q",
                    "-t",
                    "ed25519",
                    "-N",
                    "",
                    "-f",
                    &dummy_key_path.to_string_lossy(),
                ],
                CmdOptions::default(),
            )?;
            let dummy_pub_raw = fs::read_to_string(&dummy_pub_path)
                .with_context(|| format!("read {}", dummy_pub_path.display()))?;
            let dummy_pub = extract_pubkey_type_and_data(&dummy_pub_raw)?;
            let bad_known_hosts = ctx.paths.sim_dir.join("bad_known_hosts");
            fs::write(
                &bad_known_hosts,
                format!("[127.0.0.1]:{} {dummy_pub}\n", opts.port),
            )?;
            let bad_ssh_config = ctx.paths.sim_dir.join("bad_ssh_config");
            let bad_cfg_text = render_bad_host_ssh_config(
                opts.port,
                &ctx.paths.key_path("alice"),
                &bad_known_hosts,
            );
            fs::write(&bad_ssh_config, bad_cfg_text)?;
            let bad_cfg_str = bad_ssh_config.to_string_lossy();

            let bad_env = clean_env_for_lore(
                &ctx.paths,
                &[
                    ("LORE_SSH_CONFIG", &bad_cfg_str),
                    ("LORE_HOST", "lore-sim-bad"),
                ],
            );
            let t0 = Instant::now();
            let bad_host_res = run_cmd(
                &lore_bin_str,
                ["ls", "--all-repos"],
                CmdOptions {
                    cwd: Some(&ctx.paths.outside_work_dir),
                    env: Some(&bad_env),
                    check: false,
                    ..Default::default()
                },
            )?;
            let elapsed = t0.elapsed();
            assert_true(
                bad_host_res.exit_code != 0,
                "expected non-zero exit for bad host key",
            )?;
            assert_true(
                elapsed < Duration::from_secs(10),
                format!(
                    "bad host key check hung too long ({}ms)",
                    elapsed.as_millis()
                ),
            )?;
            assert_contains(
                &bad_host_res.stderr,
                "Host key verification failed",
                "bad host key stderr",
            )?;
            Ok(())
        },
    )?;

    println!(
        "\nAll {passed} VPS simulator E2E checks passed in {}ms.",
        started.elapsed().as_millis()
    );
    Ok(())
}
