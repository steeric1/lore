//! Steps 8 and 9 E2E checks for `lored` setup, rollback, and `doctor` helpers on `single-vps`.

use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};

use crate::cli::SimOptions;
use crate::cmd::{CmdOptions, clean_env_for_lore, git_env, run_cmd};
use crate::docker::{ExecOptions, ServiceTarget, compose_exec};
use crate::e2e::common::{assert_contains, assert_true};
use crate::paths::{COMPOSE_PROFILE_SINGLE, REMOTE_DB, SERVICE_SINGLE, SimContext, set_mode};
use crate::ssh_config::render_dev_host_ssh_config;

const HELPER_DEMO_BARE: &str = "/srv/git/helper-demo.git";
const CUSTOM_DEMO_BARE: &str = "/srv/git/custom-demo.git";
const SINGLE_SENTINEL: &str = "# sentinel-keep-single";

pub fn check_lored_key_helpers(
    ctx: &SimContext,
    opts: &SimOptions,
    lore_bin_str: &str,
) -> Result<()> {
    let target = ServiceTarget {
        profile: COMPOSE_PROFILE_SINGLE,
        service: SERVICE_SINGLE,
    };

    // 1. Generate ephemeral carol keypair and isolated SSH config.
    let carol_key = ctx.paths.key_path("carol");
    let carol_pub_path = PathBuf::from(format!("{}.pub", carol_key.display()));
    let _ = fs::remove_file(&carol_key);
    let _ = fs::remove_file(&carol_pub_path);
    run_cmd(
        "ssh-keygen",
        [
            "-q",
            "-t",
            "ed25519",
            "-N",
            "",
            "-C",
            "carol@lore-sim",
            "-f",
            &carol_key.to_string_lossy(),
        ],
        CmdOptions::default(),
    )?;
    set_mode(&carol_key, 0o600)?;
    let carol_pub = fs::read_to_string(&carol_pub_path)
        .with_context(|| format!("read {}", carol_pub_path.display()))?
        .trim()
        .to_string();
    let carol_pub_stdin = format!("{carol_pub}\n");

    let carol_cfg_path = ctx.paths.sim_dir.join("ssh_config_carol");
    let carol_cfg_text = render_dev_host_ssh_config(
        opts.port,
        "lore-sim-carol",
        &carol_key,
        &ctx.paths.known_hosts,
    );
    fs::write(&carol_cfg_path, carol_cfg_text)
        .with_context(|| format!("write {}", carol_cfg_path.display()))?;
    set_mode(&carol_cfg_path, 0o600)?;
    let carol_cfg_str = carol_cfg_path.to_string_lossy().into_owned();

    // 2. Append unrelated sentinel comment and snapshot authorized_keys (as lore).
    let before_ak = compose_exec(
        ctx,
        opts,
        target,
        &format!(
            "printf '%s\\n' '{SINGLE_SENTINEL}' >> /var/lib/lore/.ssh/authorized_keys && chmod 0600 /var/lib/lore/.ssh/authorized_keys && cat /var/lib/lore/.ssh/authorized_keys"
        ),
        ExecOptions {
            user: Some("lore"),
            stdin_text: None,
            check: true,
        },
    )?
    .stdout;

    // 3. --dry-run previews without modifying disk.
    let dry_add = compose_exec(
        ctx,
        opts,
        target,
        &format!(
            "lored key add-dev --db {REMOTE_DB} --repos-dir /srv/git --user carol --label laptop --pubkey-stdin --dry-run"
        ),
        ExecOptions {
            user: Some("lore"),
            stdin_text: Some(&carol_pub_stdin),
            check: true,
        },
    )?;
    assert_contains(&dry_add.stdout, "DRY RUN", "key add-dev dry-run header")?;
    assert_contains(
        &dry_add.stdout,
        "lore:managed:v1 role=dev user=carol label=laptop",
        "key add-dev dry-run diff marker",
    )?;
    let after_dry_ak = compose_exec(
        ctx,
        opts,
        target,
        "cat /var/lib/lore/.ssh/authorized_keys",
        ExecOptions {
            user: Some("lore"),
            stdin_text: None,
            check: true,
        },
    )?
    .stdout;
    assert_true(
        after_dry_ak == before_ak,
        "key add-dev --dry-run must not modify authorized_keys",
    )?;

    // 4. Apply add-dev and verify mode 0600 + marker.
    compose_exec(
        ctx,
        opts,
        target,
        &format!(
            "lored key add-dev --db {REMOTE_DB} --repos-dir /srv/git --user carol --label laptop --pubkey-stdin"
        ),
        ExecOptions {
            user: Some("lore"),
            stdin_text: Some(&carol_pub_stdin),
            check: true,
        },
    )?;
    let after_add = compose_exec(
        ctx,
        opts,
        target,
        "MODE=\"$(stat -c '%a' /var/lib/lore/.ssh/authorized_keys)\" && test \"$MODE\" = \"600\" && cat /var/lib/lore/.ssh/authorized_keys",
        ExecOptions {
            user: Some("lore"),
            stdin_text: None,
            check: true,
        },
    )?
    .stdout;
    assert_contains(
        &after_add,
        "lore:managed:v1 role=dev user=carol label=laptop",
        "added carol managed marker",
    )?;
    assert_contains(&after_add, SINGLE_SENTINEL, "sentinel survived add-dev")?;

    // 5. Idempotency: re-running identical add-dev makes no changes.
    let idem_add = compose_exec(
        ctx,
        opts,
        target,
        &format!(
            "lored key add-dev --db {REMOTE_DB} --repos-dir /srv/git --user carol --label laptop --pubkey-stdin"
        ),
        ExecOptions {
            user: Some("lore"),
            stdin_text: Some(&carol_pub_stdin),
            check: true,
        },
    )?;
    assert_contains(
        &idem_add.stdout,
        "No changes needed",
        "key add-dev idempotency message",
    )?;
    let after_idem = compose_exec(
        ctx,
        opts,
        target,
        "cat /var/lib/lore/.ssh/authorized_keys",
        ExecOptions {
            user: Some("lore"),
            stdin_text: None,
            check: true,
        },
    )?
    .stdout;
    assert_true(
        after_idem == after_add,
        "idempotent key add-dev must leave authorized_keys byte-identical",
    )?;

    // 6. lored key list shows managed carol alongside unmanaged alice/bob.
    let list_res = compose_exec(
        ctx,
        opts,
        target,
        "lored key list",
        ExecOptions {
            user: Some("lore"),
            stdin_text: None,
            check: true,
        },
    )?;
    assert_contains(
        &list_res.stdout,
        "user=carol label=laptop",
        "key list carol",
    )?;
    assert_contains(&list_res.stdout, "unmanaged", "key list unmanaged entries")?;

    // 7. Real SSH authentication with the helper-added carol key.
    let carol_env = clean_env_for_lore(
        &ctx.paths,
        &[
            ("LORE_SSH_CONFIG", &carol_cfg_str),
            ("LORE_HOST", "lore-sim-carol"),
        ],
    );
    let carol_ls = run_cmd(
        lore_bin_str,
        ["-v", "ls", "--all-repos"],
        CmdOptions {
            cwd: Some(&ctx.paths.outside_work_dir),
            env: Some(&carol_env),
            ..Default::default()
        },
    )?;
    assert_contains(
        &carol_ls.stderr,
        "\"user\":\"carol\"",
        "real SSH handshake identity for carol",
    )?;

    // 8. Surgical removal: --dry-run first, then apply.
    let dry_rm = compose_exec(
        ctx,
        opts,
        target,
        "lored key remove --dev carol --label laptop --dry-run",
        ExecOptions {
            user: Some("lore"),
            stdin_text: None,
            check: true,
        },
    )?;
    assert_contains(&dry_rm.stdout, "DRY RUN", "key remove dry-run header")?;
    let after_dry_rm = compose_exec(
        ctx,
        opts,
        target,
        "cat /var/lib/lore/.ssh/authorized_keys",
        ExecOptions {
            user: Some("lore"),
            stdin_text: None,
            check: true,
        },
    )?
    .stdout;
    assert_true(
        after_dry_rm == after_add,
        "key remove --dry-run must not modify authorized_keys",
    )?;

    compose_exec(
        ctx,
        opts,
        target,
        "lored key remove --dev carol --label laptop",
        ExecOptions {
            user: Some("lore"),
            stdin_text: None,
            check: true,
        },
    )?;
    let after_rm = compose_exec(
        ctx,
        opts,
        target,
        "MODE=\"$(stat -c '%a' /var/lib/lore/.ssh/authorized_keys)\" && test \"$MODE\" = \"600\" && cat /var/lib/lore/.ssh/authorized_keys",
        ExecOptions {
            user: Some("lore"),
            stdin_text: None,
            check: true,
        },
    )?
    .stdout;
    assert_true(
        !after_rm.contains("user=carol"),
        "removed carol entry must not remain in authorized_keys",
    )?;
    assert_contains(&after_rm, SINGLE_SENTINEL, "sentinel survived key remove")?;
    assert_contains(&after_rm, "--user alice", "alice entry survived key remove")?;
    assert_contains(&after_rm, "--user bob", "bob entry survived key remove")?;

    // Removed key must be rejected by OpenSSH while alice still connects cleanly.
    let rejected = run_cmd(
        lore_bin_str,
        ["ls", "--all-repos"],
        CmdOptions {
            cwd: Some(&ctx.paths.outside_work_dir),
            env: Some(&carol_env),
            check: false,
            ..Default::default()
        },
    )?;
    assert_true(
        rejected.exit_code != 0,
        "removed carol key must be rejected over SSH",
    )?;
    assert_contains(
        &rejected.stderr,
        "Permission denied",
        "carol SSH rejection stderr",
    )?;

    let ssh_config_str = ctx.paths.ssh_config.to_string_lossy().into_owned();
    let alice_env = clean_env_for_lore(
        &ctx.paths,
        &[
            ("LORE_SSH_CONFIG", &ssh_config_str),
            ("LORE_HOST", "lore-sim-alice"),
        ],
    );
    run_cmd(
        lore_bin_str,
        ["ls", "--all-repos"],
        CmdOptions {
            cwd: Some(&ctx.paths.outside_work_dir),
            env: Some(&alice_env),
            ..Default::default()
        },
    )?;

    Ok(())
}

pub fn check_lored_hook_and_doctor_helpers(
    ctx: &SimContext,
    opts: &SimOptions,
    lore_bin_str: &str,
    ssh_config_str: &str,
) -> Result<()> {
    let target = ServiceTarget {
        profile: COMPOSE_PROFILE_SINGLE,
        service: SERVICE_SINGLE,
    };
    let git_env_map = git_env(&ctx.paths);

    // 1. Create fresh bare repo /srv/git/helper-demo.git as git.
    compose_exec(
        ctx,
        opts,
        target,
        &format!(
            "rm -rf {HELPER_DEMO_BARE} && git init --bare --shared=group --initial-branch=main {HELPER_DEMO_BARE} && chmod -R g+rX {HELPER_DEMO_BARE}"
        ),
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )?;

    // 2. --dry-run preview must not create hooks/post-receive.
    let dry_install = compose_exec(
        ctx,
        opts,
        target,
        &format!("lored hook install --db {REMOTE_DB} {HELPER_DEMO_BARE} --dry-run"),
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )?;
    assert_contains(
        &dry_install.stdout,
        "DRY RUN",
        "hook install dry-run header",
    )?;
    compose_exec(
        ctx,
        opts,
        target,
        &format!("test ! -e {HELPER_DEMO_BARE}/hooks/post-receive"),
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )
    .context("hook install --dry-run must not create post-receive")?;

    // 3. Install hook as git, verify 0755 + markers + checksum, and check idempotency.
    compose_exec(
        ctx,
        opts,
        target,
        &format!("lored hook install --db {REMOTE_DB} {HELPER_DEMO_BARE}"),
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )?;
    let hook_content = compose_exec(
        ctx,
        opts,
        target,
        &format!(
            "MODE=\"$(stat -c '%a' {HELPER_DEMO_BARE}/hooks/post-receive)\" && test \"$MODE\" = \"755\" && cat {HELPER_DEMO_BARE}/hooks/post-receive"
        ),
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )?
    .stdout;
    assert_contains(
        &hook_content,
        "# lore:managed:v1 kind=post-receive",
        "helper-installed hook marker",
    )?;
    assert_contains(
        &hook_content,
        "# lore:checksum=",
        "helper-installed hook checksum",
    )?;

    let idem_install = compose_exec(
        ctx,
        opts,
        target,
        &format!("lored hook install --db {REMOTE_DB} {HELPER_DEMO_BARE}"),
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )?;
    assert_contains(
        &idem_install.stdout,
        "skipped (already installed",
        "hook install idempotency",
    )?;

    // 4. lored doctor against healthy single-vps container.
    let doctor_res = compose_exec(
        ctx,
        opts,
        target,
        &format!(
            "lored doctor --db {REMOTE_DB} --repos-dir /srv/git --authorized-keys /var/lib/lore/.ssh/authorized_keys"
        ),
        ExecOptions {
            user: Some("lore"),
            stdin_text: None,
            check: true,
        },
    )?;
    for check_name in [
        "db-dir",
        "db",
        "git",
        "repos-dir",
        "config",
        "ssh-dir",
        "authorized-keys",
    ] {
        assert_contains(
            &doctor_res.stdout,
            &format!("[PASS] {check_name}"),
            &format!("lored doctor check {check_name}"),
        )?;
    }
    assert_contains(
        &doctor_res.stdout,
        "Summary: 7 passed, 0 warnings, 0 failed",
        "lored doctor clean summary",
    )?;

    // 5. Real git push triggers helper-installed hook and closes #3.
    let alice_env = clean_env_for_lore(
        &ctx.paths,
        &[
            ("LORE_SSH_CONFIG", ssh_config_str),
            ("LORE_HOST", "lore-sim-alice"),
        ],
    );
    let created3 = run_cmd(
        lore_bin_str,
        ["new", "--repo", "helper-demo", "Helper hook push test"],
        CmdOptions {
            cwd: Some(&ctx.paths.outside_work_dir),
            env: Some(&alice_env),
            ..Default::default()
        },
    )?;
    assert_contains(
        &created3.stdout,
        "Created issue #3 in helper-demo",
        "created #3 in helper-demo",
    )?;

    let helper_work = ctx.paths.work_dir.join("helper-demo");
    let helper_str = helper_work.to_string_lossy().into_owned();
    let _ = fs::remove_dir_all(&helper_work);
    run_cmd(
        "git",
        ["clone", &format!("git-sim:{HELPER_DEMO_BARE}"), &helper_str],
        CmdOptions {
            env: Some(&git_env_map),
            ..Default::default()
        },
    )?;
    run_cmd(
        "git",
        ["-C", &helper_str, "symbolic-ref", "HEAD", "refs/heads/main"],
        CmdOptions {
            env: Some(&git_env_map),
            ..Default::default()
        },
    )?;
    fs::write(helper_work.join("README.md"), "# helper-demo\n")?;
    run_cmd(
        "git",
        ["-C", &helper_str, "add", "README.md"],
        CmdOptions {
            env: Some(&git_env_map),
            ..Default::default()
        },
    )?;
    run_cmd(
        "git",
        [
            "-C",
            &helper_str,
            "commit",
            "-m",
            "fix: verify helper hook (Fixes #3)",
        ],
        CmdOptions {
            env: Some(&git_env_map),
            ..Default::default()
        },
    )?;
    let fix_sha = run_cmd(
        "git",
        ["-C", &helper_str, "rev-parse", "--short=7", "HEAD"],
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
        ["-C", &helper_str, "push", "-u", "origin", "main"],
        CmdOptions {
            env: Some(&git_env_map),
            ..Default::default()
        },
    )?;

    let show3 = run_cmd(
        lore_bin_str,
        ["3"],
        CmdOptions {
            cwd: Some(&ctx.paths.outside_work_dir),
            env: Some(&alice_env),
            ..Default::default()
        },
    )?;
    assert_contains(&show3.stdout, "status: closed", "helper hook closed #3")?;
    assert_contains(
        &show3.stdout,
        &format!("commit `{fix_sha}`"),
        "helper hook linked commit SHA",
    )?;

    // 6. Custom hook protection: refuse both install and uninstall without --force.
    let custom_script = "#!/bin/sh\necho custom-hook\n";
    compose_exec(
        ctx,
        opts,
        target,
        &format!(
            "rm -rf {CUSTOM_DEMO_BARE} && git init --bare --shared=group --initial-branch=main {CUSTOM_DEMO_BARE} && cat > {CUSTOM_DEMO_BARE}/hooks/post-receive && chmod 0755 {CUSTOM_DEMO_BARE}/hooks/post-receive"
        ),
        ExecOptions {
            user: Some("git"),
            stdin_text: Some(custom_script),
            check: true,
        },
    )?;

    let refused_install = compose_exec(
        ctx,
        opts,
        target,
        &format!("lored hook install --db {REMOTE_DB} {CUSTOM_DEMO_BARE}"),
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: false,
        },
    )?;
    assert_true(
        refused_install.exit_code != 0,
        "hook install must refuse to clobber a custom hook without --force",
    )?;
    assert_contains(
        &refused_install.stderr,
        "refusing to overwrite",
        "custom hook install refusal stderr",
    )?;

    let refused_uninstall = compose_exec(
        ctx,
        opts,
        target,
        &format!("lored hook uninstall {CUSTOM_DEMO_BARE}"),
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: false,
        },
    )?;
    assert_true(
        refused_uninstall.exit_code != 0,
        "hook uninstall must refuse to remove a custom hook without --force",
    )?;
    assert_contains(
        &refused_uninstall.stderr,
        "refusing to remove",
        "custom hook uninstall refusal stderr",
    )?;

    let custom_after = compose_exec(
        ctx,
        opts,
        target,
        &format!("cat {CUSTOM_DEMO_BARE}/hooks/post-receive"),
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )?
    .stdout;
    assert_true(
        custom_after == custom_script,
        "custom hook content must remain byte-for-byte untouched",
    )?;

    // 7. Surgical uninstall: --dry-run then apply; leave demo.git and custom-demo.git intact.
    let dry_uninstall = compose_exec(
        ctx,
        opts,
        target,
        &format!("lored hook uninstall {HELPER_DEMO_BARE} --dry-run"),
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )?;
    assert_contains(
        &dry_uninstall.stdout,
        "DRY RUN",
        "hook uninstall dry-run header",
    )?;
    compose_exec(
        ctx,
        opts,
        target,
        &format!("test -f {HELPER_DEMO_BARE}/hooks/post-receive"),
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )
    .context("hook uninstall --dry-run must leave hook in place")?;

    compose_exec(
        ctx,
        opts,
        target,
        &format!("lored hook uninstall {HELPER_DEMO_BARE}"),
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )?;
    compose_exec(
        ctx,
        opts,
        target,
        &format!(
            "test ! -e {HELPER_DEMO_BARE}/hooks/post-receive && test -x /srv/git/demo.git/hooks/post-receive && test -x {CUSTOM_DEMO_BARE}/hooks/post-receive"
        ),
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )
    .context("verify helper-demo hook removed while demo.git and custom-demo.git survive")?;

    Ok(())
}
