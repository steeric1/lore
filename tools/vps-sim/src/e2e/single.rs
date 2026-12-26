//! Fail-fast 10-step E2E suite for the `single-vps` topology.

use std::fs;
use std::time::Instant;

use anyhow::Result;

use crate::cli::SimOptions;
use crate::cmd::{CmdOptions, clean_env_for_lore, git_env, run_cmd};
use crate::docker::{ServiceTarget, provision_single};
use crate::e2e::common::{
    assert_contains, assert_true, check_batch_mode_fail_fast, check_developer_ssh_identity,
    check_digest_and_wal_backup, check_multi_user_permissions,
};
use crate::e2e::origin_policy::check_allowed_origin_hosts;
use crate::e2e::single_helpers::{check_lored_hook_and_doctor_helpers, check_lored_key_helpers};
use crate::paths::{COMPOSE_PROFILE_SINGLE, SERVICE_SINGLE, SimContext};

pub fn run_suite(ctx: &SimContext, opts: &SimOptions) -> Result<()> {
    let started = Instant::now();
    let mut passed = 0usize;

    let mut step = |name: &str, f: &mut dyn FnMut() -> Result<()>| -> Result<()> {
        let t0 = Instant::now();
        println!("\n[{}/10] {name}", passed + 1);
        f()?;
        passed += 1;
        println!("  PASS ({}ms)", t0.elapsed().as_millis());
        Ok(())
    };

    let lore_bin = provision_single(ctx, opts)?;
    let lore_bin_str = lore_bin.to_string_lossy().into_owned();
    let ssh_config_str = ctx.paths.ssh_config.to_string_lossy().into_owned();
    let demo_str = ctx.paths.demo_work_dir.to_string_lossy().into_owned();
    let git_env_map = git_env(&ctx.paths);

    // 1. Real SSH handshake + forced-command identity (alice vs bob), ignoring client remote_cmd.
    step(
        "SSH handshake, LORE_SSH_CONFIG verbose log, and forced-command identity",
        &mut || check_developer_ssh_identity(ctx, &lore_bin_str, &ssh_config_str),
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
        &mut || check_multi_user_permissions(ctx, &lore_bin_str, &ssh_config_str),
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
            check_digest_and_wal_backup(
                ctx,
                opts,
                ServiceTarget {
                    profile: COMPOSE_PROFILE_SINGLE,
                    service: SERVICE_SINGLE,
                },
                None,
                2,
                &lore_bin_str,
                &ssh_config_str,
            )
        },
    )?;

    // 7. BatchMode=yes fail-fast checks (missing LORE_SSH_CONFIG & bad host key).
    step(
        "BatchMode=yes fail-fast (missing LORE_SSH_CONFIG & bad host key)",
        &mut || check_batch_mode_fail_fast(ctx, opts, &lore_bin_str),
    )?;

    // 8. lored key helpers: --dry-run, add-dev, idempotency, list, real SSH auth, surgical remove.
    step(
        "lored key helpers (dry-run, add-dev, idempotency, SSH auth, surgical remove)",
        &mut || check_lored_key_helpers(ctx, opts, &lore_bin_str),
    )?;

    // 9. lored hook & doctor helpers: --dry-run, install, doctor, push, custom-hook refusal, uninstall.
    step(
        "lored hook & doctor helpers (dry-run, install, doctor, push, refusal, uninstall)",
        &mut || check_lored_hook_and_doctor_helpers(ctx, opts, &lore_bin_str, &ssh_config_str),
    )?;

    // 10. allowed_origin_hosts (client config.toml, server lored.toml, server flag, ssh -G, --repo ops).
    step(
        "allowed_origin_hosts (client config, lored.toml, server flag, ssh -G, --repo ops)",
        &mut || {
            check_allowed_origin_hosts(
                ctx,
                opts,
                ServiceTarget {
                    profile: COMPOSE_PROFILE_SINGLE,
                    service: SERVICE_SINGLE,
                },
                true,
                &lore_bin_str,
                &ssh_config_str,
            )
        },
    )?;

    println!(
        "\nAll {passed} single-VPS E2E checks passed in {}ms.",
        started.elapsed().as_millis()
    );
    Ok(())
}
