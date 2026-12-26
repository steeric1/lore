//! Step 9 E2E check for single-user (`--layout user`) `lore-hook` + `lored` helpers,
//! `doctor --check-connectivity` (0 DB mutations), push ingestion, and two-host surgical rollback.

use std::fs;

use anyhow::{Context, Result};

use crate::cli::SimOptions;
use crate::cmd::{CmdOptions, clean_env_for_lore, git_env, run_cmd};
use crate::docker::{ExecOptions, ServiceTarget, compose_exec};
use crate::e2e::common::{assert_contains, assert_true};
use crate::paths::{
    COMPOSE_PROFILE_DUAL, REMOTE_DB, SERVICE_GIT_VPS, SERVICE_LORE_VPS, SimContext,
};

const HELPER_DUAL_BARE: &str = "/srv/git/helper-dual.git";
const CUSTOM_DUAL_BARE: &str = "/srv/git/custom-dual.git";
const GIT_KH_SENTINEL_COMMENT: &str = "# sentinel-git-keep";
const GIT_KH_SENTINEL_KEY: &str = "unrelated.example ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl sentinel";
const LORE_AK_SENTINEL: &str = "# sentinel-lore-keep";

fn query_lore_counts(
    ctx: &SimContext,
    opts: &SimOptions,
    lore_target: ServiceTarget<'_>,
) -> Result<(usize, usize)> {
    let out = compose_exec(
        ctx,
        opts,
        lore_target,
        &format!(
            "sqlite3 {REMOTE_DB} \"SELECT COUNT(*) FROM items; SELECT COUNT(*) FROM commit_links;\""
        ),
        ExecOptions {
            user: Some("lore"),
            stdin_text: None,
            check: true,
        },
    )?
    .stdout;
    let nums: Vec<usize> = out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| l.parse::<usize>().context("parse sqlite count"))
        .collect::<Result<Vec<_>>>()?;
    assert_true(
        nums.len() == 2,
        format!("expected 2 sqlite counts, got {nums:?}"),
    )?;
    Ok((nums[0], nums[1]))
}

pub fn check_dual_helpers(
    ctx: &SimContext,
    opts: &SimOptions,
    lore_bin_str: &str,
    ssh_config_str: &str,
) -> Result<()> {
    let git_target = ServiceTarget {
        profile: COMPOSE_PROFILE_DUAL,
        service: SERVICE_GIT_VPS,
    };
    let lore_target = ServiceTarget {
        profile: COMPOSE_PROFILE_DUAL,
        service: SERVICE_LORE_VPS,
    };
    let git_env_map = git_env(&ctx.paths);

    // 1. Stage local lore-hook binary, back up git-vps known_hosts, seed sentinels on both hosts.
    compose_exec(
        ctx,
        opts,
        git_target,
        &[
            "mkdir -p \"$HOME/.local/bin\" \"$HOME/.ssh\"",
            "install -m 0755 /usr/local/bin/lore-hook \"$HOME/.local/bin/lore-hook\"",
            "cp \"$HOME/.ssh/known_hosts\" /tmp/orig_known_hosts",
            &format!(
                "printf '%s\\n%s\\n' '{GIT_KH_SENTINEL_COMMENT}' '{GIT_KH_SENTINEL_KEY}' > \"$HOME/.ssh/known_hosts\""
            ),
            "chmod 0644 \"$HOME/.ssh/known_hosts\"",
        ]
        .join("\n"),
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )
    .context("prepare git-vps sentinel known_hosts and local lore-hook")?;

    compose_exec(
        ctx,
        opts,
        lore_target,
        &format!(
            "printf '%s\\n' '{LORE_AK_SENTINEL}' >> /var/lib/lore/.ssh/authorized_keys && chmod 0600 /var/lib/lore/.ssh/authorized_keys"
        ),
        ExecOptions {
            user: Some("lore"),
            stdin_text: None,
            check: true,
        },
    )
    .context("append sentinel to lore-vps authorized_keys")?;

    // 2. lore-hook init (--layout user): --dry-run, apply, idempotency.
    let dry_init = compose_exec(
        ctx,
        opts,
        git_target,
        "\"$HOME/.local/bin/lore-hook\" init --layout user --host lore@lore-vps --label git-vps-helper --repo helper-dual --dry-run",
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )?;
    assert_contains(&dry_init.stdout, "DRY RUN", "lore-hook init dry-run header")?;
    compose_exec(
        ctx,
        opts,
        git_target,
        "test ! -e \"$HOME/.ssh/lore_hook_ed25519\"",
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )
    .context("lore-hook init --dry-run must not generate keypair")?;

    let init_res = compose_exec(
        ctx,
        opts,
        git_target,
        "\"$HOME/.local/bin/lore-hook\" init --layout user --host lore@lore-vps --label git-vps-helper --repo helper-dual",
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )?;
    assert_contains(
        &init_res.stdout,
        &format!(
            "lored key add-hook --db {REMOTE_DB} --label git-vps-helper --pubkey-stdin --repo helper-dual"
        ),
        "lore-hook init prints repo-pinned lored key add-hook command",
    )?;

    let key_and_kh = compose_exec(
        ctx,
        opts,
        git_target,
        &[
            "test \"$(stat -c '%a' \"$HOME/.ssh/lore_hook_ed25519\")\" = \"600\"",
            "test \"$(stat -c '%a' \"$HOME/.ssh/lore_hook_ed25519.pub\")\" = \"644\"",
            "cat \"$HOME/.ssh/known_hosts\"",
        ]
        .join("\n"),
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )?
    .stdout;
    assert_contains(
        &key_and_kh,
        GIT_KH_SENTINEL_COMMENT,
        "sentinel comment preserved in git-vps known_hosts",
    )?;
    assert_contains(
        &key_and_kh,
        GIT_KH_SENTINEL_KEY,
        "unrelated host preserved in git-vps known_hosts",
    )?;
    assert_contains(
        &key_and_kh,
        "lore:managed:v1 kind=known-hosts host=lore-vps",
        "Lore-managed lore-vps host key pinned",
    )?;

    let idem_init = compose_exec(
        ctx,
        opts,
        git_target,
        "\"$HOME/.local/bin/lore-hook\" init --layout user --host lore@lore-vps --label git-vps-helper --repo helper-dual",
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )?;
    assert_contains(
        &idem_init.stdout,
        "skipped key:",
        "idempotent init skips existing key",
    )?;
    assert_contains(
        &idem_init.stdout,
        "skipped known_hosts:",
        "idempotent init skips existing known_hosts entry",
    )?;

    let hook_pub = compose_exec(
        ctx,
        opts,
        git_target,
        "cat \"$HOME/.ssh/lore_hook_ed25519.pub\"",
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )?
    .stdout;

    // 3. Register generated key on lore-vps via lored key add-hook (--dry-run -> apply) & run lored doctor.
    let dry_add_hook = compose_exec(
        ctx,
        opts,
        lore_target,
        &format!(
            "lored key add-hook --db {REMOTE_DB} --label git-vps-helper --repo helper-dual --pubkey-stdin --dry-run"
        ),
        ExecOptions {
            user: Some("lore"),
            stdin_text: Some(&hook_pub),
            check: true,
        },
    )?;
    assert_contains(
        &dry_add_hook.stdout,
        "DRY RUN",
        "lored key add-hook dry-run header",
    )?;

    compose_exec(
        ctx,
        opts,
        lore_target,
        &format!(
            "lored key add-hook --db {REMOTE_DB} --label git-vps-helper --repo helper-dual --pubkey-stdin"
        ),
        ExecOptions {
            user: Some("lore"),
            stdin_text: Some(&hook_pub),
            check: true,
        },
    )?;

    let lore_doc = compose_exec(
        ctx,
        opts,
        lore_target,
        &format!(
            "lored doctor --db {REMOTE_DB} --authorized-keys /var/lib/lore/.ssh/authorized_keys"
        ),
        ExecOptions {
            user: Some("lore"),
            stdin_text: None,
            check: true,
        },
    )?;
    assert_contains(&lore_doc.stdout, "0 failed", "lored doctor 0 failed")?;
    assert_contains(
        &lore_doc.stdout,
        "split-VPS",
        "lored doctor repos-dir split-VPS pass",
    )?;
    assert_contains(
        &lore_doc.stdout,
        "1 hook",
        "lored doctor counts managed hook key",
    )?;

    // 4. Create helper-dual.git and custom-dual.git, test install-hook (--dry-run, apply, custom refusal).
    let custom_script = "#!/bin/sh\necho custom-dual-hook\n";
    compose_exec(
        ctx,
        opts,
        git_target,
        &format!(
            "rm -rf {HELPER_DUAL_BARE} {CUSTOM_DUAL_BARE} && git init --bare --initial-branch=main {HELPER_DUAL_BARE} && git init --bare --initial-branch=main {CUSTOM_DUAL_BARE} && cat > {CUSTOM_DUAL_BARE}/hooks/post-receive && chmod 0755 {CUSTOM_DUAL_BARE}/hooks/post-receive"
        ),
        ExecOptions {
            user: Some("git"),
            stdin_text: Some(custom_script),
            check: true,
        },
    )?;

    let dry_install = compose_exec(
        ctx,
        opts,
        git_target,
        &format!(
            "\"$HOME/.local/bin/lore-hook\" install-hook --layout user --host lore@lore-vps {HELPER_DUAL_BARE} --dry-run"
        ),
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )?;
    assert_contains(
        &dry_install.stdout,
        "DRY RUN",
        "dual install-hook dry-run header",
    )?;
    compose_exec(
        ctx,
        opts,
        git_target,
        &format!("test ! -e {HELPER_DUAL_BARE}/hooks/post-receive"),
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )
    .context("dual install-hook --dry-run must not create hook")?;

    compose_exec(
        ctx,
        opts,
        git_target,
        &format!(
            "\"$HOME/.local/bin/lore-hook\" install-hook --layout user --host lore@lore-vps {HELPER_DUAL_BARE}"
        ),
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )?;

    let refused = compose_exec(
        ctx,
        opts,
        git_target,
        &format!(
            "\"$HOME/.local/bin/lore-hook\" install-hook --layout user --host lore@lore-vps {CUSTOM_DUAL_BARE}"
        ),
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: false,
        },
    )?;
    assert_true(
        refused.exit_code != 0,
        "lore-hook install-hook must refuse to clobber custom hook without --force",
    )?;
    assert_contains(
        &refused.stderr,
        "refusing to overwrite",
        "custom dual hook refusal message",
    )?;

    // 5. lore-hook doctor --check-connectivity (positive + repo allow-list negative) with 0 DB mutations.
    let counts_before = query_lore_counts(ctx, opts, lore_target)?;

    let doc_ok = compose_exec(
        ctx,
        opts,
        git_target,
        &format!(
            "\"$HOME/.local/bin/lore-hook\" doctor --layout user --host lore@lore-vps --check-connectivity {HELPER_DUAL_BARE}"
        ),
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )?;
    assert_contains(
        &doc_ok.stdout,
        "0 warnings, 0 failed",
        "dual lore-hook doctor clean summary",
    )?;
    assert_contains(
        &doc_ok.stdout,
        "0 writes",
        "dual lore-hook doctor non-mutating probe",
    )?;

    let doc_wrong_repo = compose_exec(
        ctx,
        opts,
        git_target,
        "\"$HOME/.local/bin/lore-hook\" doctor --layout user --host lore@lore-vps --repo wrong-repo --check-connectivity",
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: false,
        },
    )?;
    assert_true(
        doc_wrong_repo.exit_code != 0,
        "repo-pinned deploy key must fail doctor connectivity for wrong-repo",
    )?;
    assert_contains(
        &doc_wrong_repo.stdout,
        "deploy key rejected repo 'wrong-repo'",
        "doctor reports repo-pinned rejection",
    )?;

    let counts_after = query_lore_counts(ctx, opts, lore_target)?;
    assert_true(
        counts_before == counts_after,
        format!(
            "lore-hook doctor --check-connectivity must not mutate lore.db (before={counts_before:?}, after={counts_after:?})"
        ),
    )?;

    // 6. Real cross-VPS push triggering helper-installed hook and closing #4.
    let alice_env = clean_env_for_lore(
        &ctx.paths,
        &[
            ("LORE_SSH_CONFIG", ssh_config_str),
            ("LORE_HOST", "lore-sim-alice"),
        ],
    );
    let created4 = run_cmd(
        lore_bin_str,
        ["new", "--repo", "helper-dual", "Dual helper push test"],
        CmdOptions {
            cwd: Some(&ctx.paths.outside_work_dir),
            env: Some(&alice_env),
            ..Default::default()
        },
    )?;
    assert_contains(
        &created4.stdout,
        "Created issue #4 in helper-dual",
        "created #4 in helper-dual",
    )?;

    let helper_work = ctx.paths.work_dir.join("helper-dual");
    let helper_str = helper_work.to_string_lossy().into_owned();
    let _ = fs::remove_dir_all(&helper_work);
    run_cmd(
        "git",
        ["clone", &format!("git-sim:{HELPER_DUAL_BARE}"), &helper_str],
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
    fs::write(helper_work.join("README.md"), "# helper-dual\n")?;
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
            "fix: dual helper push (Fixes #4)",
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
    let push_res = run_cmd(
        "git",
        ["-C", &helper_str, "push", "-u", "origin", "main"],
        CmdOptions {
            env: Some(&git_env_map),
            ..Default::default()
        },
    )?;
    assert_true(
        !push_res.stderr.contains("lore-hook: warning:"),
        format!(
            "unexpected lore-hook warning on helper-dual push: {}",
            push_res.stderr
        ),
    )?;

    let show4 = run_cmd(
        lore_bin_str,
        ["4"],
        CmdOptions {
            cwd: Some(&ctx.paths.outside_work_dir),
            env: Some(&alice_env),
            ..Default::default()
        },
    )?;
    assert_contains(&show4.stdout, "status: closed", "helper-dual closed #4")?;
    assert_contains(
        &show4.stdout,
        &format!("commit `{fix_sha}`"),
        "helper-dual linked commit SHA",
    )?;

    // 7. Surgical rollback on both hosts (preserving unrelated known_hosts & authorized_keys lines).
    let dry_un_hook = compose_exec(
        ctx,
        opts,
        git_target,
        &format!("\"$HOME/.local/bin/lore-hook\" uninstall-hook {HELPER_DUAL_BARE} --dry-run"),
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )?;
    assert_contains(
        &dry_un_hook.stdout,
        "DRY RUN",
        "uninstall-hook dry-run header",
    )?;
    compose_exec(
        ctx,
        opts,
        git_target,
        &format!(
            "\"$HOME/.local/bin/lore-hook\" uninstall-hook {HELPER_DUAL_BARE} && test ! -e {HELPER_DUAL_BARE}/hooks/post-receive && test -x /srv/git/demo.git/hooks/post-receive && test -x {CUSTOM_DUAL_BARE}/hooks/post-receive"
        ),
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )
    .context("uninstall helper-dual hook while preserving demo.git and custom-dual.git")?;

    let dry_un = compose_exec(
        ctx,
        opts,
        git_target,
        "\"$HOME/.local/bin/lore-hook\" uninstall --layout user --host lore@lore-vps --dry-run",
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )?;
    assert_contains(&dry_un.stdout, "DRY RUN", "uninstall dry-run header")?;

    compose_exec(
        ctx,
        opts,
        git_target,
        &[
            "\"$HOME/.local/bin/lore-hook\" uninstall --layout user --host lore@lore-vps",
            "test ! -e \"$HOME/.ssh/lore_hook_ed25519\"",
            "test ! -e \"$HOME/.ssh/lore_hook_ed25519.pub\"",
        ]
        .join("\n"),
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )?;

    let kh_after_rb = compose_exec(
        ctx,
        opts,
        git_target,
        "cat \"$HOME/.ssh/known_hosts\"",
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )?
    .stdout;
    assert_true(
        !kh_after_rb.contains("lore:managed:v1 kind=known-hosts host=lore-vps"),
        "Lore-managed lore-vps entry removed from git-vps known_hosts",
    )?;
    assert_contains(
        &kh_after_rb,
        GIT_KH_SENTINEL_COMMENT,
        "sentinel comment survived git-vps uninstall",
    )?;
    assert_contains(
        &kh_after_rb,
        GIT_KH_SENTINEL_KEY,
        "unrelated host survived git-vps uninstall",
    )?;

    // Restore original known_hosts so `--keep` leaves demo.git pushes working.
    compose_exec(
        ctx,
        opts,
        git_target,
        "mv /tmp/orig_known_hosts \"$HOME/.ssh/known_hosts\" && chmod 0644 \"$HOME/.ssh/known_hosts\"",
        ExecOptions {
            user: Some("git"),
            stdin_text: None,
            check: true,
        },
    )
    .context("restore original git-vps known_hosts")?;

    let dry_rm_hook = compose_exec(
        ctx,
        opts,
        lore_target,
        "lored key remove --hook git-vps-helper --dry-run",
        ExecOptions {
            user: Some("lore"),
            stdin_text: None,
            check: true,
        },
    )?;
    assert_contains(
        &dry_rm_hook.stdout,
        "DRY RUN",
        "lored key remove --hook dry-run header",
    )?;

    compose_exec(
        ctx,
        opts,
        lore_target,
        "lored key remove --hook git-vps-helper",
        ExecOptions {
            user: Some("lore"),
            stdin_text: None,
            check: true,
        },
    )?;

    let ak_after_rb = compose_exec(
        ctx,
        opts,
        lore_target,
        "MODE=\"$(stat -c '%a' /var/lib/lore/.ssh/authorized_keys)\" && test \"$MODE\" = \"600\" && cat /var/lib/lore/.ssh/authorized_keys",
        ExecOptions {
            user: Some("lore"),
            stdin_text: None,
            check: true,
        },
    )?
    .stdout;
    assert_true(
        !ak_after_rb.contains("git-vps-helper"),
        "removed git-vps-helper key must not remain in authorized_keys",
    )?;
    assert_contains(
        &ak_after_rb,
        LORE_AK_SENTINEL,
        "sentinel survived lore-vps key remove",
    )?;
    assert_contains(&ak_after_rb, "--user alice", "alice survived key remove")?;
    assert_contains(&ak_after_rb, "--user bob", "bob survived key remove")?;
    assert_contains(
        &ak_after_rb,
        "lored ingest-push",
        "fixture hook key survived key remove",
    )?;

    // Confirm alice still authenticates cleanly.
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
