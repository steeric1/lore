//! Fail-fast 10-step E2E suite for the split-host `dual-vps` (`git-vps` + `lore-vps`) topology.

use std::fs;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use lore_protocol::{
    ErrorCode, HookPushResponse, ItemKind, PROTOCOL_VERSION, Request, RequestEnvelope,
    decode_ndjson_line, encode_ndjson_line,
};

use crate::cli::SimOptions;
use crate::cmd::{CmdOptions, clean_env_for_lore, git_env, run_cmd};
use crate::docker::{
    ExecOptions, ServiceTarget, compose_base_args, compose_env, compose_exec, provision_dual,
    start_service, stop_service, wait_for_sshd_and_capture_host_key,
};
use crate::e2e::common::{
    assert_contains, assert_true, check_batch_mode_fail_fast, check_developer_ssh_identity,
    check_digest_and_wal_backup, check_multi_user_permissions,
};
use crate::e2e::dual_helpers::check_dual_helpers;
use crate::e2e::dual_multiuser::check_shared_home_multiuser;
use crate::e2e::origin_policy::check_allowed_origin_hosts;
use crate::paths::{
    COMPOSE_PROFILE_DUAL, REMOTE_DB, REMOTE_HOOK_KEY_PATH, REMOTE_HOOK_SSH_CONFIG_PATH,
    REMOTE_LORE_HOST, SERVICE_GIT_VPS, SERVICE_LORE_VPS, SimContext,
};
use crate::ssh_config::extract_known_hosts_pubkey;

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

    let provisioned = provision_dual(ctx, opts)?;
    let lore_bin_str = provisioned.lore_bin.to_string_lossy().into_owned();
    let initial_lore_host_pubkey = provisioned.lore_host_pubkey;
    let ssh_config_str = ctx.paths.ssh_config.to_string_lossy().into_owned();
    let demo_str = ctx.paths.demo_work_dir.to_string_lossy().into_owned();
    let git_env_map = git_env(&ctx.paths);

    // 1. Host isolation & developer SSH identity on lore-vps.
    step(
        "Host isolation checks and developer SSH forced-command identity",
        &mut || {
            compose_exec(
                ctx,
                opts,
                ServiceTarget {
                    profile: COMPOSE_PROFILE_DUAL,
                    service: SERVICE_GIT_VPS,
                },
                "test ! -e /usr/local/bin/lored && test ! -e /var/lib/lore && test -x /usr/local/bin/lore-hook",
                ExecOptions {
                    user: None,
                    stdin_text: None,
                    check: true,
                },
            )
            .context("verify git-vps isolation (no lored, no /var/lib/lore, has lore-hook)")?;

            compose_exec(
                ctx,
                opts,
                ServiceTarget {
                    profile: COMPOSE_PROFILE_DUAL,
                    service: SERVICE_LORE_VPS,
                },
                "test ! -e /srv/git && test ! -e /usr/local/bin/lore-hook && test ! -e /var/lib/lore/.ssh/known_hosts && test ! -e /var/lib/lore/.ssh/id_ed25519 && test ! -e /var/lib/lore/.ssh/id_rsa",
                ExecOptions {
                    user: None,
                    stdin_text: None,
                    check: true,
                },
            )
            .context("verify lore-vps isolation (no /srv/git, no lore-hook, no outbound SSH keys)")?;

            check_developer_ssh_identity(ctx, &lore_bin_str, &ssh_config_str)
        },
    )?;

    // 2. CLI CRUD, multi-user permissions, and split-VPS @ref behavior.
    step(
        "CLI CRUD, author-only permissions, and split-VPS @ref behavior",
        &mut || {
            let alice_env = clean_env_for_lore(
                &ctx.paths,
                &[
                    ("LORE_SSH_CONFIG", &ssh_config_str),
                    ("LORE_HOST", "lore-sim-alice"),
                ],
            );

            let created1 = run_cmd(
                &lore_bin_str,
                [
                    "new",
                    "-t",
                    "bug",
                    "-t",
                    "backend",
                    "--ref",
                    "src/lib.rs:2-4",
                    "Dual-VPS CRUD issue",
                ],
                CmdOptions {
                    cwd: Some(&ctx.paths.demo_work_dir),
                    env: Some(&alice_env),
                    ..Default::default()
                },
            )?;
            assert_contains(
                &created1.stdout,
                "Created issue #1 in demo",
                "lore new #1 stdout",
            )?;

            let created2 = run_cmd(
                &lore_bin_str,
                ["new", "-d", "--repo", "demo", "Dual-VPS refs target"],
                CmdOptions {
                    cwd: Some(&ctx.paths.outside_work_dir),
                    env: Some(&alice_env),
                    ..Default::default()
                },
            )?;
            assert_contains(
                &created2.stdout,
                "Created discussion #2 in demo",
                "lore new #2 stdout",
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
            assert_contains(&ls_local.stdout, "#1", "lore ls #1")?;
            assert_contains(&ls_local.stdout, "#2", "lore ls #2")?;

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
            assert_contains(&ls_all.stdout, "demo", "lore ls --all-repos repo")?;

            let show1 = run_cmd(
                &lore_bin_str,
                ["1"],
                CmdOptions {
                    cwd: Some(&ctx.paths.demo_work_dir),
                    env: Some(&alice_env),
                    ..Default::default()
                },
            )?;
            assert_contains(&show1.stdout, "# #1 Dual-VPS CRUD issue", "lore 1 title")?;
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

            check_multi_user_permissions(ctx, &lore_bin_str, &ssh_config_str)?;

            // Unresolved @ref from outside a Git clone must fail cleanly because lore-vps has no --repos-dir.
            let bob_env = clean_env_for_lore(
                &ctx.paths,
                &[
                    ("LORE_SSH_CONFIG", &ssh_config_str),
                    ("LORE_HOST", "lore-sim-bob"),
                ],
            );
            let unresolved = run_cmd(
                &lore_bin_str,
                [
                    "new",
                    "-d",
                    "--repo",
                    "demo",
                    "--ref",
                    "src/lib.rs:5-7",
                    "Unresolved outside clone",
                ],
                CmdOptions {
                    cwd: Some(&ctx.paths.outside_work_dir),
                    env: Some(&bob_env),
                    check: false,
                    ..Default::default()
                },
            )?;
            assert_true(
                unresolved.exit_code != 0,
                "expected unresolved @ref outside clone to fail without --repos-dir",
            )?;
            assert_contains(
                &unresolved.stderr,
                "server --repos-dir is not configured",
                "missing --repos-dir error",
            )?;

            let after_ls = run_cmd(
                &lore_bin_str,
                ["ls", "--all-repos"],
                CmdOptions {
                    cwd: Some(&ctx.paths.outside_work_dir),
                    env: Some(&alice_env),
                    ..Default::default()
                },
            )?;
            assert_true(
                !after_ls.stdout.contains("Unresolved outside clone"),
                "failed unresolved @ref must not create an item",
            )?;
            Ok(())
        },
    )?;

    // 3. Cross-VPS git push -> lore-hook -> lored ingest-push.
    step(
        "Cross-VPS git push -> lore-hook -> lored ingest-push (Refs, Fixes, #9999, special chars)",
        &mut || {
            let alice_env = clean_env_for_lore(
                &ctx.paths,
                &[
                    ("LORE_SSH_CONFIG", &ssh_config_str),
                    ("LORE_HOST", "lore-sim-alice"),
                ],
            );

            // Multiline + quotes + backslash + JSON + Unicode + emoji referencing #2 (keeps #2 open).
            fs::write(
                ctx.paths.demo_work_dir.join("README.md"),
                "# demo\n\nDual-VPS Refs update.\n",
            )?;
            run_cmd(
                "git",
                ["-C", &demo_str, "add", "README.md"],
                CmdOptions {
                    env: Some(&git_env_map),
                    ..Default::default()
                },
            )?;
            let refs_summary = r#"Handle "quoted" \slash\ {"k":1} ÅÄÖ 🦀"#;
            let refs_msg =
                format!("{refs_summary}\n\nMultiline details across two VPS hosts.\n\nRefs #2\n");
            run_cmd(
                "git",
                ["-C", &demo_str, "commit", "-m", &refs_msg],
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
            let refs_push = run_cmd(
                "git",
                ["-C", &demo_str, "push", "origin", "main"],
                CmdOptions {
                    env: Some(&git_env_map),
                    ..Default::default()
                },
            )?;
            assert_true(
                !refs_push.stderr.contains("lore-hook: warning:"),
                format!("unexpected lore-hook warning: {}", refs_push.stderr),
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
            assert_contains(&show2.stdout, refs_summary, "Refs #2 special-char summary")?;

            // Fixes #1 closes #1.
            fs::write(
                ctx.paths.demo_work_dir.join("README.md"),
                "# demo\n\nFixes #1 across hosts.\n",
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
                    "fix: resolve split-vps issue (Fixes #1)",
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
            let fix_push = run_cmd(
                "git",
                ["-C", &demo_str, "push", "origin", "main"],
                CmdOptions {
                    env: Some(&git_env_map),
                    ..Default::default()
                },
            )?;
            assert_true(
                !fix_push.stderr.contains("lore-hook: warning:"),
                format!("unexpected lore-hook warning: {}", fix_push.stderr),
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

            // Fixes #9999 never blocks push.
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
            let missing_push = run_cmd(
                "git",
                ["-C", &demo_str, "push", "origin", "main"],
                CmdOptions {
                    env: Some(&git_env_map),
                    ..Default::default()
                },
            )?;
            assert_true(
                !missing_push.stderr.contains("lore-hook: warning:"),
                format!("unexpected lore-hook warning: {}", missing_push.stderr),
            )?;
            Ok(())
        },
    )?;

    // 4. Least-privilege boundary check: git-vps hook key cannot invoke developer RPCs or impersonate alice.
    step(
        "Least-privilege boundary: hook deploy key cannot invoke lored serve RPCs",
        &mut || {
            let hello = encode_ndjson_line(&RequestEnvelope::new(
                1,
                Request::Hello {
                    protocol_version: PROTOCOL_VERSION,
                },
            ))?;
            let create = encode_ndjson_line(&RequestEnvelope::new(
                2,
                Request::CreateItem {
                    repo: "demo".to_string(),
                    kind: ItemKind::Issue,
                    title: "Hijacked by hook key".to_string(),
                    body: String::new(),
                    branch: None,
                    commit_sha: None,
                    tags: vec![],
                    code_refs: vec![],
                },
            ))?;
            let update = encode_ndjson_line(&RequestEnvelope::new(
                3,
                Request::UpdateItem {
                    id: 2,
                    title: Some("Hijacked".to_string()),
                    body: None,
                    kind: None,
                    code_refs: None,
                },
            ))?;
            let payload = format!("{hello}{create}{update}");

            let mut args = compose_base_args(ctx, COMPOSE_PROFILE_DUAL);
            args.extend([
                "exec".to_string(),
                "-T".to_string(),
                "-u".to_string(),
                "git".to_string(),
                SERVICE_GIT_VPS.to_string(),
                "ssh".to_string(),
                "-T".to_string(),
                "-o".to_string(),
                "BatchMode=yes".to_string(),
                "-F".to_string(),
                REMOTE_HOOK_SSH_CONFIG_PATH.to_string(),
                "-i".to_string(),
                REMOTE_HOOK_KEY_PATH.to_string(),
                format!("lore@{REMOTE_LORE_HOST}"),
                format!("lored --db {REMOTE_DB} --user alice"),
            ]);
            let env_map = compose_env(opts);
            let res = run_cmd(
                "docker",
                &args,
                CmdOptions {
                    cwd: Some(&ctx.repo_root),
                    env: Some(&env_map),
                    stdin_text: Some(&payload),
                    ..Default::default()
                },
            )?;

            let lines: Vec<&str> = res.stdout.lines().collect();
            assert_true(
                lines.len() == 3,
                format!(
                    "expected 3 hook error responses, got {}: {:?}",
                    lines.len(),
                    lines
                ),
            )?;
            for (idx, line) in lines.iter().enumerate() {
                let decoded: HookPushResponse = decode_ndjson_line(line)
                    .with_context(|| format!("decode response[{idx}]: {line:?}"))?;
                match decoded {
                    HookPushResponse::Error {
                        code: ErrorCode::InvalidRequest,
                        ..
                    } => {}
                    other => bail!(
                        "ASSERTION FAILED: expected HookPushResponse::Error(InvalidRequest) for response[{idx}], got {other:?}"
                    ),
                }
            }

            let alice_env = clean_env_for_lore(
                &ctx.paths,
                &[
                    ("LORE_SSH_CONFIG", &ssh_config_str),
                    ("LORE_HOST", "lore-sim-alice"),
                ],
            );
            let ls_all = run_cmd(
                &lore_bin_str,
                ["ls", "--all-repos"],
                CmdOptions {
                    cwd: Some(&ctx.paths.outside_work_dir),
                    env: Some(&alice_env),
                    ..Default::default()
                },
            )?;
            assert_true(
                !ls_all.stdout.contains("Hijacked by hook key"),
                "hook key must not be able to create items",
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
            assert_contains(
                &show2.stdout,
                "# #2 Dual-VPS refs target",
                "hook key must not mutate #2 title",
            )?;
            Ok(())
        },
    )?;

    // 5. Outage resilience drill & delete-only skip.
    step(
        "Outage resilience drill (lore-vps stopped) & delete-only push skips SSH",
        &mut || {
            let alice_env = clean_env_for_lore(
                &ctx.paths,
                &[
                    ("LORE_SSH_CONFIG", &ssh_config_str),
                    ("LORE_HOST", "lore-sim-alice"),
                ],
            );

            run_cmd(
                "git",
                ["-C", &demo_str, "branch", "chore/delete-me"],
                CmdOptions {
                    env: Some(&git_env_map),
                    ..Default::default()
                },
            )?;
            let branch_push = run_cmd(
                "git",
                ["-C", &demo_str, "push", "origin", "chore/delete-me"],
                CmdOptions {
                    env: Some(&git_env_map),
                    ..Default::default()
                },
            )?;
            assert_true(
                !branch_push.stderr.contains("lore-hook: warning:"),
                format!("unexpected lore-hook warning: {}", branch_push.stderr),
            )?;

            stop_service(ctx, opts, COMPOSE_PROFILE_DUAL, SERVICE_LORE_VPS)?;

            // Push commit while lore-vps is down: must exit 0 promptly and warn on stderr.
            fs::write(
                ctx.paths.demo_work_dir.join("README.md"),
                "# demo\n\nOutage commit.\n",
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
                    "chore: outage push (Refs #2)",
                ],
                CmdOptions {
                    env: Some(&git_env_map),
                    ..Default::default()
                },
            )?;
            let outage_t0 = Instant::now();
            let outage_push = run_cmd(
                "git",
                ["-C", &demo_str, "push", "origin", "main"],
                CmdOptions {
                    env: Some(&git_env_map),
                    ..Default::default()
                },
            )?;
            let outage_elapsed = outage_t0.elapsed();
            assert_true(
                outage_elapsed < Duration::from_secs(12),
                format!(
                    "outage push took too long ({}ms, expected < 12000ms)",
                    outage_elapsed.as_millis()
                ),
            )?;
            assert_contains(
                &outage_push.stderr,
                "lore-hook: warning:",
                "outage push warning on stderr",
            )?;

            // Delete-only push while lore-vps is still down: must skip SSH cleanly (no warning).
            let delete_push = run_cmd(
                "git",
                [
                    "-C",
                    &demo_str,
                    "push",
                    "origin",
                    "--delete",
                    "chore/delete-me",
                ],
                CmdOptions {
                    env: Some(&git_env_map),
                    ..Default::default()
                },
            )?;
            assert_true(
                !delete_push.stderr.contains("lore-hook: warning:"),
                format!(
                    "delete-only push should skip SSH without warnings, got: {}",
                    delete_push.stderr
                ),
            )?;

            // Restart lore-vps and verify host key persists unchanged across restart.
            start_service(ctx, opts, COMPOSE_PROFILE_DUAL, SERVICE_LORE_VPS)?;
            let restarted_key = wait_for_sshd_and_capture_host_key(opts.port)?;
            let restarted_pubkey = extract_known_hosts_pubkey(&restarted_key)?;
            assert_true(
                restarted_pubkey == initial_lore_host_pubkey,
                format!(
                    "lore-vps host key changed across restart: before={initial_lore_host_pubkey:?}, after={restarted_pubkey:?}"
                ),
            )?;

            // Subsequent push after recovery must ingest cleanly.
            fs::write(
                ctx.paths.demo_work_dir.join("README.md"),
                "# demo\n\nRecovery commit.\n",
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
                    "chore: recovery push (Refs #2)",
                ],
                CmdOptions {
                    env: Some(&git_env_map),
                    ..Default::default()
                },
            )?;
            let recovery_sha = run_cmd(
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
            let recovery_push = run_cmd(
                "git",
                ["-C", &demo_str, "push", "origin", "main"],
                CmdOptions {
                    env: Some(&git_env_map),
                    ..Default::default()
                },
            )?;
            assert_true(
                !recovery_push.stderr.contains("lore-hook: warning:"),
                format!(
                    "unexpected lore-hook warning after recovery: {}",
                    recovery_push.stderr
                ),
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
            assert_contains(
                &show2.stdout,
                &format!("commit `{recovery_sha}`"),
                "recovery push linked SHA",
            )?;
            Ok(())
        },
    )?;

    // 6. lore digest over SSH + WAL-safe online SQLite backup (as user `lore`) on lore-vps.
    step(
        "lore digest over SSH + WAL-safe online SQLite backup on lore-vps",
        &mut || {
            check_digest_and_wal_backup(
                ctx,
                opts,
                ServiceTarget {
                    profile: COMPOSE_PROFILE_DUAL,
                    service: SERVICE_LORE_VPS,
                },
                Some("lore"),
                2,
                &lore_bin_str,
                &ssh_config_str,
            )
        },
    )?;

    // 7. BatchMode=yes fail-fast checks on lore-vps.
    step(
        "BatchMode=yes fail-fast (missing LORE_SSH_CONFIG & bad host key)",
        &mut || check_batch_mode_fail_fast(ctx, opts, &lore_bin_str),
    )?;

    // 8. Multi-user shared-$HOME no-sudo layout (Scenario 3a) via lore-hook + lored helpers.
    step(
        "Multi-user shared-$HOME no-sudo layout via helpers (doctor, push, rollback)",
        &mut || check_shared_home_multiuser(ctx, opts, &lore_bin_str, &ssh_config_str),
    )?;

    // 9. Single-user (--layout user) lore-hook + lored helpers, doctor connectivity, push, rollback.
    step(
        "Single-user dual-vps helpers (init, add-hook, doctor 0 writes, push, rollback)",
        &mut || check_dual_helpers(ctx, opts, &lore_bin_str, &ssh_config_str),
    )?;

    // 10. allowed_origin_hosts (client config.toml, server lored.toml, server flag, ssh -G, --repo ops).
    step(
        "allowed_origin_hosts (client config, lored.toml, server flag, ssh -G, --repo ops)",
        &mut || {
            check_allowed_origin_hosts(
                ctx,
                opts,
                ServiceTarget {
                    profile: COMPOSE_PROFILE_DUAL,
                    service: SERVICE_LORE_VPS,
                },
                false,
                &lore_bin_str,
                &ssh_config_str,
            )
        },
    )?;

    println!(
        "\nAll {passed} dual-VPS E2E checks passed in {}ms.",
        started.elapsed().as_millis()
    );
    Ok(())
}
