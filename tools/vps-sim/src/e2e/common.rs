//! Shared assertions and reusable E2E checks across single-VPS and dual-VPS suites.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use lore_protocol::{ErrorCode, ItemStatus, Request, Response};

use crate::cli::SimOptions;
use crate::cmd::{CmdOptions, clean_env_for_lore, run_cmd};
use crate::docker::{ExecOptions, ServiceTarget, compose_exec};
use crate::paths::{REMOTE_DB, SimContext};
use crate::ssh_client::SshNdjsonClient;
use crate::ssh_config::{extract_pubkey_type_and_data, render_bad_host_ssh_config};

pub fn assert_true(condition: bool, message: impl Into<String>) -> Result<()> {
    if !condition {
        bail!("ASSERTION FAILED: {}", message.into());
    }
    Ok(())
}

pub fn assert_contains(haystack: &str, needle: &str, label: &str) -> Result<()> {
    if !haystack.contains(needle) {
        bail!(
            "ASSERTION FAILED ({label}): expected output to contain {needle:?}\n--- actual ---\n{haystack}\n--------------"
        );
    }
    Ok(())
}

/// Verifies `LORE_SSH_CONFIG` + `-F <path>` verbose logs, forced-command ignoring client
/// `remote_cmd`, and distinct `alice` / `bob` identities.
pub fn check_developer_ssh_identity(
    ctx: &SimContext,
    lore_bin_str: &str,
    ssh_config_str: &str,
) -> Result<()> {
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
            ("LORE_SSH_CONFIG", ssh_config_str),
        ],
    );
    let alice_res = run_cmd(
        lore_bin_str,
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
            ("LORE_SSH_CONFIG", ssh_config_str),
            ("LORE_HOST", "lore-sim-bob"),
        ],
    );
    let bob_res = run_cmd(
        lore_bin_str,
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
}

/// Verifies `bob` can comment/close/reopen `alice`'s `#1`, while `update_item` and `delete_item`
/// are rejected with wire `ErrorCode::Forbidden`.
pub fn check_multi_user_permissions(
    ctx: &SimContext,
    lore_bin_str: &str,
    ssh_config_str: &str,
) -> Result<()> {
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
            bail!("ASSERTION FAILED: bob should be able to close alice's item, got {other:?}")
        }
    }

    let reopened_resp = bob.request_ok(Request::SetItemStatus {
        id: 1,
        status: ItemStatus::Open,
    })?;
    match reopened_resp {
        Response::ItemDetail { detail } if detail.item.status == ItemStatus::Open => {}
        other => {
            bail!("ASSERTION FAILED: bob should be able to reopen alice's item, got {other:?}")
        }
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
            ("LORE_SSH_CONFIG", ssh_config_str),
            ("LORE_HOST", "lore-sim-alice"),
        ],
    );
    let show1 = run_cmd(
        lore_bin_str,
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
}

/// Verifies `lore digest --since 24h --format slack-mrkdwn` over SSH and WAL-safe online
/// `sqlite3 .backup` + `PRAGMA integrity_check = ok` inside the server container.
pub fn check_digest_and_wal_backup(
    ctx: &SimContext,
    opts: &SimOptions,
    target: ServiceTarget<'_>,
    db_user: Option<&str>,
    expected_items: usize,
    lore_bin_str: &str,
    ssh_config_str: &str,
) -> Result<()> {
    let alice_env = clean_env_for_lore(
        &ctx.paths,
        &[
            ("LORE_SSH_CONFIG", ssh_config_str),
            ("LORE_HOST", "lore-sim-alice"),
        ],
    );
    let digest = run_cmd(
        lore_bin_str,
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

    let script = [
        format!("MODE=\"$(sqlite3 {REMOTE_DB} \"PRAGMA journal_mode;\")\""),
        "test \"$MODE\" = \"wal\" || { echo \"expected wal, got $MODE\" >&2; exit 1; }".to_string(),
        "rm -f /tmp/lore-backup.db".to_string(),
        format!("sqlite3 {REMOTE_DB} \".backup '/tmp/lore-backup.db'\""),
        "CHECK=\"$(sqlite3 /tmp/lore-backup.db \"PRAGMA integrity_check;\")\"".to_string(),
        "test \"$CHECK\" = \"ok\" || { echo \"integrity_check failed: $CHECK\" >&2; exit 1; }"
            .to_string(),
        "COUNT=\"$(sqlite3 /tmp/lore-backup.db \"SELECT COUNT(*) FROM items;\")\"".to_string(),
        format!(
            "test \"$COUNT\" = \"{expected_items}\" || {{ echo \"expected {expected_items} items, got $COUNT\" >&2; exit 1; }}"
        ),
        "rm -f /tmp/lore-backup.db".to_string(),
        "echo \"mode=$MODE check=$CHECK items=$COUNT\"".to_string(),
    ]
    .join("\n");

    let backup_res = compose_exec(
        ctx,
        opts,
        target,
        &script,
        ExecOptions {
            user: db_user,
            stdin_text: None,
            check: true,
        },
    )?;
    assert_contains(
        &backup_res.stdout,
        &format!("mode=wal check=ok items={expected_items}"),
        "WAL backup verification",
    )?;
    Ok(())
}

/// Verifies missing `LORE_SSH_CONFIG` fails pre-spawn and mismatched host keys fail fast.
pub fn check_batch_mode_fail_fast(
    ctx: &SimContext,
    opts: &SimOptions,
    lore_bin_str: &str,
) -> Result<()> {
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
        lore_bin_str,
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
    let bad_cfg_text =
        render_bad_host_ssh_config(opts.port, &ctx.paths.key_path("alice"), &bad_known_hosts);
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
        lore_bin_str,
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
}
