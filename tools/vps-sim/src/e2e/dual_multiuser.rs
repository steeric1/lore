//! Step 8 E2E check for Scenario 3a (multi-user shared-`$HOME`, no-`sudo` `git-vps` layout)
//! driven through `lore-hook` and `lored` setup, diagnostic, and rollback helpers.

use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};

use crate::cli::SimOptions;
use crate::cmd::{CmdOptions, clean_env_for_lore, git_env, git_ssh_command, run_cmd};
use crate::docker::{ExecOptions, ServiceTarget, compose_exec};
use crate::e2e::common::{assert_contains, assert_true};
use crate::paths::{
    COMPOSE_PROFILE_DUAL, REMOTE_DB, SERVICE_GIT_VPS, SERVICE_LORE_VPS, SimContext, set_mode,
};
use crate::ssh_config::{render_multiuser_git_ssh_config, render_shared_home_post_receive_hook};

const SHARED_HOME: &str = "/srv/shared-home";
const SHARED_REPOS_DIR: &str = "/srv/shared-home/repos";
const SHARED_TEAM_BARE: &str = "/srv/shared-home/repos/team.git";
const SHARED_KNOWN_HOSTS_SENTINEL: &str = "unrelated-shared.example ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl sentinel";

pub fn check_shared_home_multiuser(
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

    // 1. Generate ephemeral dev1/dev2 SSH login keys and dedicated SSH config.
    let mut login_pubs = Vec::new();
    for user in ["dev1", "dev2"] {
        let key_path = ctx.paths.key_path(user);
        let pub_path = PathBuf::from(format!("{}.pub", key_path.display()));
        let _ = fs::remove_file(&key_path);
        let _ = fs::remove_file(&pub_path);
        run_cmd(
            "ssh-keygen",
            [
                "-q",
                "-t",
                "ed25519",
                "-N",
                "",
                "-C",
                &format!("{user}@lore-sim"),
                "-f",
                &key_path.to_string_lossy(),
            ],
            CmdOptions::default(),
        )?;
        set_mode(&key_path, 0o600)?;
        let pub_key = fs::read_to_string(&pub_path)
            .with_context(|| format!("read {}", pub_path.display()))?
            .trim()
            .to_string();
        login_pubs.push(pub_key);
    }
    let login_authorized_keys = format!("{}\n{}\n", login_pubs[0], login_pubs[1]);

    let multiuser_ssh_cfg = ctx.paths.sim_dir.join("ssh_config_multiuser");
    let multiuser_cfg_text = render_multiuser_git_ssh_config(
        opts.git_port,
        &ctx.paths.key_path("dev1"),
        &ctx.paths.key_path("dev2"),
        &ctx.paths.known_hosts,
    );
    fs::write(&multiuser_ssh_cfg, multiuser_cfg_text)
        .with_context(|| format!("write {}", multiuser_ssh_cfg.display()))?;
    set_mode(&multiuser_ssh_cfg, 0o600)?;

    let mut multiuser_git_env = git_env(&ctx.paths);
    multiuser_git_env.insert(
        OsString::from("GIT_SSH_COMMAND"),
        OsString::from(git_ssh_command(&multiuser_ssh_cfg)),
    );

    // 2. Create `devs` group, shared $HOME, and unprivileged users `dev1` and `dev2` on git-vps.
    compose_exec(
        ctx,
        opts,
        git_target,
        &[
            "groupadd -f devs".to_string(),
            format!("mkdir -p {SHARED_HOME} {SHARED_REPOS_DIR}"),
            format!(
                "id -u dev1 >/dev/null 2>&1 || useradd --home-dir {SHARED_HOME} --no-create-home --gid devs --shell /bin/sh dev1"
            ),
            format!(
                "id -u dev2 >/dev/null 2>&1 || useradd --home-dir {SHARED_HOME} --no-create-home --gid devs --shell /bin/sh dev2"
            ),
            "usermod -p '*' dev1".to_string(),
            "usermod -p '*' dev2".to_string(),
            format!("chown dev1:devs {SHARED_HOME} {SHARED_REPOS_DIR}"),
            format!("chmod 0755 {SHARED_HOME}"),
            format!("chmod 2775 {SHARED_REPOS_DIR}"),
        ]
        .join("\n"),
        ExecOptions {
            user: None,
            stdin_text: None,
            check: true,
        },
    )
    .context("provision devs group and dev1/dev2 users on git-vps")?;

    // 3. One-time shared setup as non-root `dev1` using `lore-hook init --shared-only`.
    compose_exec(
        ctx,
        opts,
        git_target,
        &[
            "mkdir -p \"$HOME/.local/bin\" \"$HOME/.ssh\"",
            "install -m 0755 /usr/local/bin/lore-hook \"$HOME/.local/bin/lore-hook\"",
            "chmod 0755 \"$HOME/.ssh\"",
            &format!(
                "printf '%s\\n' '{SHARED_KNOWN_HOSTS_SENTINEL}' > \"$HOME/.ssh/known_hosts\" && chmod 0644 \"$HOME/.ssh/known_hosts\""
            ),
            "printf 'Host *\\n  BatchMode yes\\n' > \"$HOME/.ssh/config\"",
            "chmod 0644 \"$HOME/.ssh/config\"",
            "cat > \"$HOME/.ssh/authorized_keys\"",
            "chmod 0644 \"$HOME/.ssh/authorized_keys\"",
        ]
        .join("\n"),
        ExecOptions {
            user: Some("dev1"),
            stdin_text: Some(&login_authorized_keys),
            check: true,
        },
    )
    .context("prepare shared bin, sentinel known_hosts, config, and authorized_keys as dev1")?;

    let dry_shared = compose_exec(
        ctx,
        opts,
        git_target,
        "\"$HOME/.local/bin/lore-hook\" init --layout shared-home --shared-only --host lore@lore-vps --dry-run",
        ExecOptions {
            user: Some("dev1"),
            stdin_text: None,
            check: true,
        },
    )?;
    assert_contains(
        &dry_shared.stdout,
        "DRY RUN",
        "shared-home --shared-only dry-run header",
    )?;
    compose_exec(
        ctx,
        opts,
        git_target,
        "test ! -e \"$HOME/.lore-hook/keys\"",
        ExecOptions {
            user: Some("dev1"),
            stdin_text: None,
            check: true,
        },
    )
    .context("shared-home --shared-only --dry-run must not create keys dir")?;

    compose_exec(
        ctx,
        opts,
        git_target,
        "\"$HOME/.local/bin/lore-hook\" init --layout shared-home --shared-only --host lore@lore-vps",
        ExecOptions {
            user: Some("dev1"),
            stdin_text: None,
            check: true,
        },
    )
    .context("run Scenario 3a shared-only init as dev1")?;

    let shared_state = compose_exec(
        ctx,
        opts,
        git_target,
        &[
            "test \"$(stat -c '%a' \"$HOME/.lore-hook/keys\")\" = \"1775\"",
            "test \"$(stat -c '%a' \"$HOME/.ssh\")\" = \"755\"",
            "test \"$(stat -c '%a' \"$HOME/.ssh/known_hosts\")\" = \"644\"",
            "cat \"$HOME/.ssh/known_hosts\"",
        ]
        .join("\n"),
        ExecOptions {
            user: Some("dev1"),
            stdin_text: None,
            check: true,
        },
    )?
    .stdout;
    assert_contains(
        &shared_state,
        SHARED_KNOWN_HOSTS_SENTINEL,
        "unrelated sentinel preserved in shared known_hosts",
    )?;
    assert_contains(
        &shared_state,
        "lore:managed:v1 kind=known-hosts host=lore-vps",
        "Lore-managed lore-vps entry pinned in shared known_hosts",
    )?;

    // 4. Per-user 0600 hook keys via `lore-hook init --layout shared-home --user-only`.
    let mut hook_pubs = Vec::new();
    for user in ["dev1", "dev2"] {
        let init_res = compose_exec(
            ctx,
            opts,
            git_target,
            "\"$HOME/.local/bin/lore-hook\" init --layout shared-home --user-only --host lore@lore-vps",
            ExecOptions {
                user: Some(user),
                stdin_text: None,
                check: true,
            },
        )
        .with_context(|| format!("run lore-hook init --user-only as {user}"))?;
        assert_contains(
            &init_res.stdout,
            &format!("lored key add-hook --db {REMOTE_DB} --label git-vps-{user} --pubkey-stdin"),
            &format!("printed lored key add-hook command for {user}"),
        )?;

        let pub_res = compose_exec(
            ctx,
            opts,
            git_target,
            &[
                "USER_NAME=\"$(id -un)\"",
                "test \"$(stat -c '%a' \"$HOME/.lore-hook/keys/${USER_NAME}.ed25519\")\" = \"600\"",
                "test \"$(stat -c '%a' \"$HOME/.lore-hook/keys/${USER_NAME}.ed25519.pub\")\" = \"644\"",
                "cat \"$HOME/.lore-hook/keys/${USER_NAME}.ed25519.pub\"",
            ]
            .join("\n"),
            ExecOptions {
                user: Some(user),
                stdin_text: None,
                check: true,
            },
        )
        .with_context(|| format!("verify per-user key modes and read pubkey as {user}"))?;
        hook_pubs.push(pub_res.stdout.trim().to_string());
    }

    // 5. Verify sticky-bit 1775 directory + 0600 key isolation as dev2.
    compose_exec(
        ctx,
        opts,
        git_target,
        &[
            "! cat \"$HOME/.lore-hook/keys/dev1.ed25519\" >/dev/null 2>&1",
            "! rm -f \"$HOME/.lore-hook/keys/dev1.ed25519\" 2>/dev/null",
            "test -f \"$HOME/.lore-hook/keys/dev1.ed25519\"",
        ]
        .join("\n"),
        ExecOptions {
            user: Some("dev2"),
            stdin_text: None,
            check: true,
        },
    )
    .context("verify dev2 cannot read or delete dev1's 0600 hook key")?;

    // 6. Verify non-interactive SSH PATH omits $HOME/.local/bin.
    let path_res = run_cmd(
        "ssh",
        [
            "-F",
            &multiuser_ssh_cfg.to_string_lossy(),
            "-o",
            "BatchMode=yes",
            "git-sim-dev2",
            "printf '%s\\n' \"$PATH\"",
        ],
        CmdOptions::default(),
    )
    .context("inspect non-interactive SSH PATH for dev2")?;
    assert_true(
        !path_res.stdout.contains("/srv/shared-home/.local/bin"),
        format!(
            "expected non-interactive SSH PATH to omit /srv/shared-home/.local/bin, got: {}",
            path_res.stdout.trim()
        ),
    )?;

    // 7. Register both dev1 and dev2 hook .pub keys on lore-vps via `lored key add-hook` (as lore).
    for (user, pub_key) in ["dev1", "dev2"].iter().zip(hook_pubs.iter()) {
        let pub_stdin = format!("{pub_key}\n");
        compose_exec(
            ctx,
            opts,
            lore_target,
            &format!("lored key add-hook --db {REMOTE_DB} --label git-vps-{user} --pubkey-stdin"),
            ExecOptions {
                user: Some("lore"),
                stdin_text: Some(&pub_stdin),
                check: true,
            },
        )
        .with_context(|| format!("register {user} hook key via lored key add-hook"))?;
    }

    // 8. Initialize shared bare repo team.git as dev1 and install hook via `lore-hook install-hook`.
    compose_exec(
        ctx,
        opts,
        git_target,
        &format!("git init --bare --shared=group --initial-branch=main {SHARED_TEAM_BARE}"),
        ExecOptions {
            user: Some("dev1"),
            stdin_text: None,
            check: true,
        },
    )
    .context("init shared bare repo team.git as dev1")?;

    let dry_hook = compose_exec(
        ctx,
        opts,
        git_target,
        &format!(
            "\"$HOME/.local/bin/lore-hook\" install-hook --layout shared-home --host lore@lore-vps {SHARED_TEAM_BARE} --dry-run"
        ),
        ExecOptions {
            user: Some("dev1"),
            stdin_text: None,
            check: true,
        },
    )?;
    assert_contains(
        &dry_hook.stdout,
        "DRY RUN",
        "shared-home install-hook dry-run header",
    )?;
    compose_exec(
        ctx,
        opts,
        git_target,
        &format!("test ! -e {SHARED_TEAM_BARE}/hooks/post-receive"),
        ExecOptions {
            user: Some("dev1"),
            stdin_text: None,
            check: true,
        },
    )
    .context("shared-home install-hook --dry-run must not create hook")?;

    compose_exec(
        ctx,
        opts,
        git_target,
        &format!(
            "\"$HOME/.local/bin/lore-hook\" install-hook --layout shared-home --host lore@lore-vps {SHARED_TEAM_BARE}"
        ),
        ExecOptions {
            user: Some("dev1"),
            stdin_text: None,
            check: true,
        },
    )
    .context("install shared-home post-receive hook via lore-hook install-hook")?;

    let installed_hook = compose_exec(
        ctx,
        opts,
        git_target,
        &format!("cat {SHARED_TEAM_BARE}/hooks/post-receive"),
        ExecOptions {
            user: Some("dev1"),
            stdin_text: None,
            check: true,
        },
    )?
    .stdout;
    assert_contains(
        &installed_hook,
        "layout=shared-home",
        "shared-home hook marker layout",
    )?;
    assert_contains(
        &installed_hook,
        "--ssh-config /dev/null",
        "shared-home hook emits --ssh-config /dev/null",
    )?;

    // 9. Clone as dev1, push initial commit, add dev2 remote, and create #3 in team.
    let team_work_dir = ctx.paths.work_dir.join("team");
    let team_str = team_work_dir.to_string_lossy().into_owned();
    let _ = fs::remove_dir_all(&team_work_dir);
    run_cmd(
        "git",
        [
            "clone",
            &format!("git-sim-dev1:{SHARED_TEAM_BARE}"),
            &team_str,
        ],
        CmdOptions {
            env: Some(&multiuser_git_env),
            ..Default::default()
        },
    )?;
    run_cmd(
        "git",
        [
            "-C",
            &team_str,
            "remote",
            "add",
            "dev2",
            &format!("git-sim-dev2:{SHARED_TEAM_BARE}"),
        ],
        CmdOptions {
            env: Some(&multiuser_git_env),
            ..Default::default()
        },
    )?;
    run_cmd(
        "git",
        ["-C", &team_str, "symbolic-ref", "HEAD", "refs/heads/main"],
        CmdOptions {
            env: Some(&multiuser_git_env),
            ..Default::default()
        },
    )?;
    fs::write(team_work_dir.join("README.md"), "# team\n\nInitial.\n")?;
    run_cmd(
        "git",
        ["-C", &team_str, "add", "README.md"],
        CmdOptions {
            env: Some(&multiuser_git_env),
            ..Default::default()
        },
    )?;
    run_cmd(
        "git",
        ["-C", &team_str, "commit", "-m", "chore: initial team repo"],
        CmdOptions {
            env: Some(&multiuser_git_env),
            ..Default::default()
        },
    )?;
    run_cmd(
        "git",
        ["-C", &team_str, "push", "-u", "origin", "main"],
        CmdOptions {
            env: Some(&multiuser_git_env),
            ..Default::default()
        },
    )?;

    let alice_env = clean_env_for_lore(
        &ctx.paths,
        &[
            ("LORE_SSH_CONFIG", ssh_config_str),
            ("LORE_HOST", "lore-sim-alice"),
        ],
    );
    let created3 = run_cmd(
        lore_bin_str,
        ["new", "--repo", "team", "Shared-HOME multi-user hook test"],
        CmdOptions {
            cwd: Some(&ctx.paths.outside_work_dir),
            env: Some(&alice_env),
            ..Default::default()
        },
    )?;
    assert_contains(
        &created3.stdout,
        "Created issue #3 in team",
        "lore new #3 in team stdout",
    )?;

    // 10. Negative -> positive Git safe.directory check.
    fs::write(
        team_work_dir.join("README.md"),
        "# team\n\nPush without -F /dev/null.\n",
    )?;
    run_cmd(
        "git",
        ["-C", &team_str, "add", "README.md"],
        CmdOptions {
            env: Some(&multiuser_git_env),
            ..Default::default()
        },
    )?;
    run_cmd(
        "git",
        [
            "-C",
            &team_str,
            "commit",
            "-m",
            "chore: dev2 push without -F /dev/null (Refs #3)",
        ],
        CmdOptions {
            env: Some(&multiuser_git_env),
            ..Default::default()
        },
    )?;
    let no_safe_sha = run_cmd(
        "git",
        ["-C", &team_str, "rev-parse", "--short=7", "HEAD"],
        CmdOptions {
            env: Some(&multiuser_git_env),
            ..Default::default()
        },
    )?
    .stdout
    .trim()
    .to_string();

    let dubious_push = run_cmd(
        "git",
        ["-C", &team_str, "push", "dev2", "main"],
        CmdOptions {
            env: Some(&multiuser_git_env),
            check: false,
            ..Default::default()
        },
    )?;
    assert_true(
        dubious_push.exit_code != 0,
        "expected dev2 push to fail before safe.directory is configured",
    )?;
    assert_contains(
        &dubious_push.stderr,
        "dubious ownership",
        "dubious ownership error before safe.directory",
    )?;

    // Also verify `lore-hook doctor` as dev2 (without --ssh-config /dev/null) flags both traps.
    let bad_doctor = compose_exec(
        ctx,
        opts,
        git_target,
        &format!(
            "\"$HOME/.local/bin/lore-hook\" doctor --layout shared-home --host lore@lore-vps {SHARED_TEAM_BARE}"
        ),
        ExecOptions {
            user: Some("dev2"),
            stdin_text: None,
            check: false,
        },
    )?;
    assert_true(
        bad_doctor.exit_code != 0,
        "expected lore-hook doctor as dev2 to fail before safe.directory and without --ssh-config /dev/null",
    )?;
    assert_contains(
        &bad_doctor.stdout,
        "is not in Git safe.directory",
        "doctor flags missing safe.directory",
    )?;
    assert_contains(
        &bad_doctor.stdout,
        "Bad owner or permissions on /srv/shared-home/.ssh/config",
        "doctor flags foreign-owned ~/.ssh/config",
    )?;

    compose_exec(
        ctx,
        opts,
        git_target,
        &format!("git config --global --add safe.directory {SHARED_TEAM_BARE}"),
        ExecOptions {
            user: Some("dev1"),
            stdin_text: None,
            check: true,
        },
    )
    .context("configure shared safe.directory in /srv/shared-home/.gitconfig")?;

    // 11. Negative -> positive --ssh-config /dev/null check (foreign-owned ~/.ssh/config).
    let hook_without_dev_null = render_shared_home_post_receive_hook(false);
    compose_exec(
        ctx,
        opts,
        git_target,
        &[
            format!("cat > {SHARED_TEAM_BARE}/hooks/post-receive"),
            format!("chmod 0755 {SHARED_TEAM_BARE}/hooks/post-receive"),
        ]
        .join("\n"),
        ExecOptions {
            user: Some("dev1"),
            stdin_text: Some(&hook_without_dev_null),
            check: true,
        },
    )
    .context("install hook without --ssh-config /dev/null")?;

    let bad_cfg_push = run_cmd(
        "git",
        ["-C", &team_str, "push", "dev2", "main"],
        CmdOptions {
            env: Some(&multiuser_git_env),
            ..Default::default()
        },
    )?;
    assert_contains(
        &bad_cfg_push.stderr,
        "lore-hook: warning:",
        "warning when ~/.ssh/config is owned by another UID",
    )?;
    assert_contains(
        &bad_cfg_push.stderr,
        "Bad owner or permissions on /srv/shared-home/.ssh/config",
        "OpenSSH bad owner error without -F /dev/null",
    )?;

    let show3_unlinked = run_cmd(
        lore_bin_str,
        ["3"],
        CmdOptions {
            cwd: Some(&ctx.paths.outside_work_dir),
            env: Some(&alice_env),
            ..Default::default()
        },
    )?;
    assert_true(
        !show3_unlinked.stdout.contains(&no_safe_sha),
        format!("commit {no_safe_sha} should not be linked when hook hit bad ~/.ssh/config"),
    )?;

    // 12. Restore helper-managed hook (--ssh-config /dev/null), run doctor, and push as dev1/dev2.
    compose_exec(
        ctx,
        opts,
        git_target,
        &format!(
            "\"$HOME/.local/bin/lore-hook\" install-hook --layout shared-home --force --host lore@lore-vps {SHARED_TEAM_BARE}"
        ),
        ExecOptions {
            user: Some("dev1"),
            stdin_text: None,
            check: true,
        },
    )
    .context("restore helper-managed shared-home hook with --force")?;

    for user in ["dev1", "dev2"] {
        let doc = compose_exec(
            ctx,
            opts,
            git_target,
            &format!(
                "\"$HOME/.local/bin/lore-hook\" doctor --layout shared-home --host lore@lore-vps --ssh-config /dev/null --check-connectivity {SHARED_TEAM_BARE}"
            ),
            ExecOptions {
                user: Some(user),
                stdin_text: None,
                check: true,
            },
        )
        .with_context(|| format!("run lore-hook doctor --check-connectivity as {user}"))?;
        assert_contains(
            &doc.stdout,
            "0 failed",
            &format!("doctor 0 failed for {user}"),
        )?;
        assert_contains(
            &doc.stdout,
            "[PASS] connectivity",
            &format!("doctor connectivity pass for {user}"),
        )?;
        assert_contains(
            &doc.stdout,
            "0 writes",
            &format!("doctor connectivity 0 writes for {user}"),
        )?;
    }

    fs::write(
        team_work_dir.join("README.md"),
        "# team\n\ndev1 push with -F /dev/null.\n",
    )?;
    run_cmd(
        "git",
        ["-C", &team_str, "add", "README.md"],
        CmdOptions {
            env: Some(&multiuser_git_env),
            ..Default::default()
        },
    )?;
    run_cmd(
        "git",
        [
            "-C",
            &team_str,
            "commit",
            "-m",
            "feat: dev1 shared-HOME push (Refs #3)",
        ],
        CmdOptions {
            env: Some(&multiuser_git_env),
            ..Default::default()
        },
    )?;
    let dev1_sha = run_cmd(
        "git",
        ["-C", &team_str, "rev-parse", "--short=7", "HEAD"],
        CmdOptions {
            env: Some(&multiuser_git_env),
            ..Default::default()
        },
    )?
    .stdout
    .trim()
    .to_string();
    let dev1_push = run_cmd(
        "git",
        ["-C", &team_str, "push", "origin", "main"],
        CmdOptions {
            env: Some(&multiuser_git_env),
            ..Default::default()
        },
    )?;
    assert_true(
        !dev1_push.stderr.contains("lore-hook: warning:"),
        format!(
            "unexpected lore-hook warning on dev1 push: {}",
            dev1_push.stderr
        ),
    )?;

    let show3_after_dev1 = run_cmd(
        lore_bin_str,
        ["3"],
        CmdOptions {
            cwd: Some(&ctx.paths.outside_work_dir),
            env: Some(&alice_env),
            ..Default::default()
        },
    )?;
    assert_contains(
        &show3_after_dev1.stdout,
        "status: open",
        "dev1 Refs #3 keeps #3 open",
    )?;
    assert_contains(
        &show3_after_dev1.stdout,
        &format!("commit `{dev1_sha}`"),
        "dev1 linked commit SHA",
    )?;

    fs::write(
        team_work_dir.join("README.md"),
        "# team\n\ndev2 push with -F /dev/null.\n",
    )?;
    run_cmd(
        "git",
        ["-C", &team_str, "add", "README.md"],
        CmdOptions {
            env: Some(&multiuser_git_env),
            ..Default::default()
        },
    )?;
    run_cmd(
        "git",
        [
            "-C",
            &team_str,
            "commit",
            "-m",
            "fix: dev2 shared-HOME push (Fixes #3)",
        ],
        CmdOptions {
            env: Some(&multiuser_git_env),
            ..Default::default()
        },
    )?;
    let dev2_sha = run_cmd(
        "git",
        ["-C", &team_str, "rev-parse", "--short=7", "HEAD"],
        CmdOptions {
            env: Some(&multiuser_git_env),
            ..Default::default()
        },
    )?
    .stdout
    .trim()
    .to_string();
    let dev2_push = run_cmd(
        "git",
        ["-C", &team_str, "push", "dev2", "main"],
        CmdOptions {
            env: Some(&multiuser_git_env),
            ..Default::default()
        },
    )?;
    assert_true(
        !dev2_push.stderr.contains("lore-hook: warning:"),
        format!(
            "unexpected lore-hook warning on dev2 push: {}",
            dev2_push.stderr
        ),
    )?;

    let show3_after_dev2 = run_cmd(
        lore_bin_str,
        ["3"],
        CmdOptions {
            cwd: Some(&ctx.paths.outside_work_dir),
            env: Some(&alice_env),
            ..Default::default()
        },
    )?;
    assert_contains(
        &show3_after_dev2.stdout,
        "status: closed",
        "dev2 Fixes #3 closes #3",
    )?;
    assert_contains(
        &show3_after_dev2.stdout,
        &format!("commit `{dev1_sha}`"),
        "dev1 linked commit SHA retained",
    )?;
    assert_contains(
        &show3_after_dev2.stdout,
        &format!("commit `{dev2_sha}`"),
        "dev2 linked commit SHA",
    )?;

    // 13. Clean surgical rollback across both hosts.
    compose_exec(
        ctx,
        opts,
        git_target,
        &format!(
            "\"$HOME/.local/bin/lore-hook\" uninstall-hook {SHARED_TEAM_BARE} && test ! -e {SHARED_TEAM_BARE}/hooks/post-receive"
        ),
        ExecOptions {
            user: Some("dev1"),
            stdin_text: None,
            check: true,
        },
    )
    .context("uninstall shared-home hook as dev1")?;

    compose_exec(
        ctx,
        opts,
        git_target,
        &[
            "\"$HOME/.local/bin/lore-hook\" uninstall --layout shared-home --user-only",
            "test ! -e \"$HOME/.lore-hook/keys/dev2.ed25519\"",
            "test ! -e \"$HOME/.lore-hook/keys/dev2.ed25519.pub\"",
            "test -f \"$HOME/.lore-hook/keys/dev1.ed25519\"",
            "test -f \"$HOME/.ssh/known_hosts\"",
        ]
        .join("\n"),
        ExecOptions {
            user: Some("dev2"),
            stdin_text: None,
            check: true,
        },
    )
    .context("uninstall dev2 keypair with --user-only leaving dev1 and known_hosts intact")?;

    compose_exec(
        ctx,
        opts,
        git_target,
        &[
            "\"$HOME/.local/bin/lore-hook\" uninstall --layout shared-home --host lore@lore-vps",
            "test ! -e \"$HOME/.lore-hook/keys/dev1.ed25519\"",
            "test ! -e \"$HOME/.lore-hook/keys/dev1.ed25519.pub\"",
        ]
        .join("\n"),
        ExecOptions {
            user: Some("dev1"),
            stdin_text: None,
            check: true,
        },
    )
    .context("uninstall dev1 keypair and Lore-managed shared known_hosts entry")?;

    let kh_after_rb = compose_exec(
        ctx,
        opts,
        git_target,
        "cat \"$HOME/.ssh/known_hosts\"",
        ExecOptions {
            user: Some("dev1"),
            stdin_text: None,
            check: true,
        },
    )
    .context("read shared known_hosts after rollback")?
    .stdout;
    assert_true(
        !kh_after_rb.contains("lore:managed:v1 kind=known-hosts host=lore-vps"),
        "Lore-managed lore-vps entry must be removed from shared known_hosts",
    )?;
    assert_contains(
        &kh_after_rb,
        SHARED_KNOWN_HOSTS_SENTINEL,
        "unrelated sentinel survived shared-home rollback",
    )?;

    for user in ["dev1", "dev2"] {
        compose_exec(
            ctx,
            opts,
            lore_target,
            &format!("lored key remove --hook git-vps-{user}"),
            ExecOptions {
                user: Some("lore"),
                stdin_text: None,
                check: true,
            },
        )
        .with_context(|| format!("remove git-vps-{user} hook key from lore-vps"))?;
    }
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
        !ak_after_rb.contains("git-vps-dev1") && !ak_after_rb.contains("git-vps-dev2"),
        "removed shared-home hook keys must not remain in authorized_keys",
    )?;
    assert_contains(&ak_after_rb, "--user alice", "alice survived 3a rollback")?;
    assert_contains(&ak_after_rb, "--user bob", "bob survived 3a rollback")?;
    assert_contains(
        &ak_after_rb,
        "lored ingest-push",
        "fixture hook key survived 3a rollback",
    )?;

    Ok(())
}
