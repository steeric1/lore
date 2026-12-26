//! End-to-end checks for `allowed_origin_hosts` (client `config.toml`, server `lored.toml`,
//! server `--allowed-origin-hosts` flag, explicit `--repo ops`, and offline `ssh -G` aliases).

use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};

use crate::cli::SimOptions;
use crate::cmd::{CmdOptions, clean_env_for_lore, git_env, run_cmd};
use crate::docker::{ExecOptions, ServiceTarget, compose_exec};
use crate::e2e::common::{assert_contains, assert_true};
use crate::paths::{REMOTE_DB, REMOTE_REPOS_DIR, SimContext, set_mode};
use crate::ssh_config::render_dev_host_ssh_config;

const REMOTE_SERVER_CONFIG: &str = "/var/lib/lore/lored.toml";
const REMOTE_AUTHORIZED_KEYS: &str = "/var/lib/lore/.ssh/authorized_keys";

fn parse_created_id(stdout: &str) -> Result<String> {
    let marker = "Created issue #";
    let rest = stdout
        .split_once(marker)
        .map(|(_, tail)| tail)
        .with_context(|| format!("could not find {marker:?} in stdout: {stdout:?}"))?;
    let id: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if id.is_empty() {
        bail!("could not parse numeric item id from stdout: {stdout:?}");
    }
    Ok(id)
}

fn write_remote_server_config(
    ctx: &SimContext,
    opts: &SimOptions,
    target: ServiceTarget<'_>,
    contents: &str,
) -> Result<()> {
    compose_exec(
        ctx,
        opts,
        target,
        &format!(
            "cat > {REMOTE_SERVER_CONFIG} && chown lore:lore {REMOTE_SERVER_CONFIG} && chmod 0644 {REMOTE_SERVER_CONFIG}"
        ),
        ExecOptions {
            user: None,
            stdin_text: Some(contents),
            check: true,
        },
    )?;
    Ok(())
}

fn write_remote_authorized_keys(
    ctx: &SimContext,
    opts: &SimOptions,
    target: ServiceTarget<'_>,
    contents: &str,
) -> Result<()> {
    compose_exec(
        ctx,
        opts,
        target,
        &format!(
            "cat > {REMOTE_AUTHORIZED_KEYS} && chown lore:lore {REMOTE_AUTHORIZED_KEYS} && chmod 0600 {REMOTE_AUTHORIZED_KEYS}"
        ),
        ExecOptions {
            user: None,
            stdin_text: Some(contents),
            check: true,
        },
    )?;
    Ok(())
}

fn prepare_stray_oss_repo(ctx: &SimContext) -> Result<PathBuf> {
    let stray_dir = ctx.paths.work_dir.join("stray-oss");
    let _ = fs::remove_dir_all(&stray_dir);
    fs::create_dir_all(&stray_dir).with_context(|| format!("create {}", stray_dir.display()))?;
    let stray_str = stray_dir.to_string_lossy().into_owned();
    let git_env_map = git_env(&ctx.paths);

    run_cmd(
        "git",
        ["-C", &stray_str, "init", "-b", "main"],
        CmdOptions {
            env: Some(&git_env_map),
            ..Default::default()
        },
    )?;
    fs::write(stray_dir.join("README.md"), "# ripgrep (stray fixture)\n")
        .context("write stray README.md")?;
    run_cmd(
        "git",
        ["-C", &stray_str, "add", "README.md"],
        CmdOptions {
            env: Some(&git_env_map),
            ..Default::default()
        },
    )?;
    run_cmd(
        "git",
        ["-C", &stray_str, "commit", "-m", "chore: stray repo"],
        CmdOptions {
            env: Some(&git_env_map),
            ..Default::default()
        },
    )?;
    run_cmd(
        "git",
        [
            "-C",
            &stray_str,
            "remote",
            "add",
            "origin",
            "https://github.com/BurntSushi/ripgrep.git",
        ],
        CmdOptions {
            env: Some(&git_env_map),
            ..Default::default()
        },
    )?;

    Ok(stray_dir)
}

/// Exercises `allowed_origin_hosts` across real OpenSSH:
/// 1. Client `config.toml` + offline `ssh -G` alias (`git-sim` -> `127.0.0.1`) + explicit `--repo ops`.
/// 2. Server `/var/lib/lore/lored.toml` overriding a conflicting client config.
/// 3. Server `--allowed-origin-hosts` CLI flag overriding `/var/lib/lore/lored.toml` (block & allow).
pub fn check_allowed_origin_hosts(
    ctx: &SimContext,
    opts: &SimOptions,
    target: ServiceTarget<'_>,
    include_repos_dir: bool,
    lore_bin_str: &str,
    ssh_config_str: &str,
) -> Result<()> {
    let original_authorized_keys = compose_exec(
        ctx,
        opts,
        target,
        &format!("cat {REMOTE_AUTHORIZED_KEYS}"),
        ExecOptions {
            user: None,
            stdin_text: None,
            check: true,
        },
    )?
    .stdout;

    let result = run_origin_policy_checks(
        ctx,
        opts,
        target,
        include_repos_dir,
        lore_bin_str,
        ssh_config_str,
        &original_authorized_keys,
    );

    // Always restore original server state so `--keep` stays clean even on failure.
    let cleanup_cfg = compose_exec(
        ctx,
        opts,
        target,
        &format!("rm -f {REMOTE_SERVER_CONFIG}"),
        ExecOptions {
            user: None,
            stdin_text: None,
            check: false,
        },
    );
    let cleanup_keys = write_remote_authorized_keys(ctx, opts, target, &original_authorized_keys);

    result?;
    cleanup_cfg?;
    cleanup_keys?;
    Ok(())
}

fn run_origin_policy_checks(
    ctx: &SimContext,
    opts: &SimOptions,
    target: ServiceTarget<'_>,
    include_repos_dir: bool,
    lore_bin_str: &str,
    ssh_config_str: &str,
    original_authorized_keys: &str,
) -> Result<()> {
    let stray_dir = prepare_stray_oss_repo(ctx)?;

    // --- Phase A: Client config.toml + ssh -G alias resolution + explicit --repo ops ---
    let client_cfg_path = ctx.paths.sim_dir.join("origin-client.toml");
    fs::write(
        &client_cfg_path,
        "host = \"lore-sim-alice\"\nallowed_origin_hosts = [\"127.0.0.1\"]\n",
    )
    .with_context(|| format!("write {}", client_cfg_path.display()))?;
    let client_cfg_str = client_cfg_path.to_string_lossy();
    let client_env = clean_env_for_lore(
        &ctx.paths,
        &[
            ("LORE_CONFIG", &client_cfg_str),
            ("LORE_SSH_CONFIG", ssh_config_str),
        ],
    );

    // `demo_work_dir` has origin `git-sim:/srv/git/demo.git`; ssh -G resolves `git-sim` -> `127.0.0.1`.
    let alias_pass = run_cmd(
        lore_bin_str,
        ["new", "Origin client alias pass"],
        CmdOptions {
            cwd: Some(&ctx.paths.demo_work_dir),
            env: Some(&client_env),
            ..Default::default()
        },
    )?;
    assert_contains(&alias_pass.stdout, "Created issue #", "client alias create")?;
    assert_contains(
        &alias_pass.stdout,
        " in demo: Origin client alias pass",
        "client alias demo repo",
    )?;

    // Unrelated repo on github.com is blocked without --repo.
    let client_blocked = run_cmd(
        lore_bin_str,
        ["new", "Blocked by client config"],
        CmdOptions {
            cwd: Some(&stray_dir),
            env: Some(&client_env),
            check: false,
            ..Default::default()
        },
    )?;
    assert_true(
        client_blocked.exit_code != 0,
        "expected client allowed_origin_hosts to block stray repo",
    )?;
    assert_contains(&client_blocked.stderr, "ripgrep", "client block repo name")?;
    assert_contains(
        &client_blocked.stderr,
        "github.com",
        "client block origin host",
    )?;
    assert_contains(
        &client_blocked.stderr,
        "client allowed_origin_hosts",
        "client block source",
    )?;
    assert_contains(&client_blocked.stderr, "--repo", "client block hint")?;

    // Explicit --repo ops succeeds from inside stray-oss without attaching stray branch/commit.
    let ops_created = run_cmd(
        lore_bin_str,
        ["new", "--repo", "ops", "Explicit ops bucket (client)"],
        CmdOptions {
            cwd: Some(&stray_dir),
            env: Some(&client_env),
            ..Default::default()
        },
    )?;
    assert_contains(
        &ops_created.stdout,
        " in ops: Explicit ops bucket (client)",
        "client explicit ops created",
    )?;
    let ops_id = parse_created_id(&ops_created.stdout)?;
    let ops_show = run_cmd(
        lore_bin_str,
        [ops_id.as_str()],
        CmdOptions {
            cwd: Some(&stray_dir),
            env: Some(&client_env),
            ..Default::default()
        },
    )?;
    assert_contains(
        &ops_show.stdout,
        "Explicit ops bucket (client)",
        "ops item title",
    )?;
    assert_true(
        !ops_show.stdout.contains("branch:"),
        "explicit ops item must not inherit stray-oss branch",
    )?;
    assert_true(
        !ops_show.stdout.contains("commit:"),
        "explicit ops item must not inherit stray-oss commit",
    )?;

    // `lore -v ls` inside stray-oss falls back to All Repos.
    let ls_fallback = run_cmd(
        lore_bin_str,
        ["-v", "ls"],
        CmdOptions {
            cwd: Some(&stray_dir),
            env: Some(&client_env),
            ..Default::default()
        },
    )?;
    assert_contains(&ls_fallback.stdout, "REPO", "ls fallback REPO column")?;
    assert_contains(&ls_fallback.stdout, "demo", "ls fallback shows demo")?;
    assert_contains(&ls_fallback.stdout, "ops", "ls fallback shows ops")?;
    assert_contains(
        &ls_fallback.stdout,
        "Origin client alias pass",
        "ls fallback shows demo item",
    )?;
    assert_contains(
        &ls_fallback.stdout,
        "Explicit ops bucket (client)",
        "ls fallback shows ops item",
    )?;
    assert_contains(
        &ls_fallback.stderr,
        "ignored local repo 'ripgrep'",
        "ls fallback verbose log",
    )?;

    // --- Phase B: Server /var/lib/lore/lored.toml overrides conflicting client config ---
    write_remote_server_config(
        ctx,
        opts,
        target,
        "allowed_origin_hosts = [\"127.0.0.1\"]\n",
    )?;
    let conflict_cfg_path = ctx.paths.sim_dir.join("origin-conflict.toml");
    fs::write(
        &conflict_cfg_path,
        "host = \"lore-sim-alice\"\nallowed_origin_hosts = [\"github.com\"]\n",
    )
    .with_context(|| format!("write {}", conflict_cfg_path.display()))?;
    let conflict_cfg_str = conflict_cfg_path.to_string_lossy();
    let conflict_env = clean_env_for_lore(
        &ctx.paths,
        &[
            ("LORE_CONFIG", &conflict_cfg_str),
            ("LORE_SSH_CONFIG", ssh_config_str),
        ],
    );

    let srv_file_blocked = run_cmd(
        lore_bin_str,
        ["-v", "new", "Blocked by server lored.toml"],
        CmdOptions {
            cwd: Some(&stray_dir),
            env: Some(&conflict_env),
            check: false,
            ..Default::default()
        },
    )?;
    assert_true(
        srv_file_blocked.exit_code != 0,
        "expected server lored.toml to override client github.com and block stray-oss",
    )?;
    assert_contains(
        &srv_file_blocked.stderr,
        "\"allowed_origin_hosts\":[\"127.0.0.1\"]",
        "server lored.toml hello_ok",
    )?;
    assert_contains(
        &srv_file_blocked.stderr,
        "server allowed_origin_hosts",
        "server lored.toml error source",
    )?;

    let srv_file_allowed = run_cmd(
        lore_bin_str,
        ["-v", "new", "Allowed by server lored.toml via ssh -G"],
        CmdOptions {
            cwd: Some(&ctx.paths.demo_work_dir),
            env: Some(&conflict_env),
            ..Default::default()
        },
    )?;
    assert_contains(
        &srv_file_allowed.stdout,
        " in demo: Allowed by server lored.toml via ssh -G",
        "server lored.toml allows demo via ssh -G",
    )?;
    assert_contains(
        &srv_file_allowed.stderr,
        "\"allowed_origin_hosts\":[\"127.0.0.1\"]",
        "server lored.toml hello_ok on allow",
    )?;

    let srv_file_ops = run_cmd(
        lore_bin_str,
        [
            "new",
            "--repo",
            "ops",
            "Explicit ops under server lored.toml",
        ],
        CmdOptions {
            cwd: Some(&stray_dir),
            env: Some(&conflict_env),
            ..Default::default()
        },
    )?;
    assert_contains(
        &srv_file_ops.stdout,
        " in ops: Explicit ops under server lored.toml",
        "server lored.toml allows explicit ops",
    )?;

    // --- Phase C: Server --allowed-origin-hosts flag overrides /var/lib/lore/lored.toml ---
    let flag_key_path = ctx.paths.key_path("origin_flag");
    let flag_pub_path = PathBuf::from(format!("{}.pub", flag_key_path.display()));
    let _ = fs::remove_file(&flag_key_path);
    let _ = fs::remove_file(&flag_pub_path);
    run_cmd(
        "ssh-keygen",
        [
            "-q",
            "-t",
            "ed25519",
            "-N",
            "",
            "-C",
            "origin-flag@lore-sim",
            "-f",
            &flag_key_path.to_string_lossy(),
        ],
        CmdOptions::default(),
    )?;
    set_mode(&flag_key_path, 0o600)?;
    let flag_pub = fs::read_to_string(&flag_pub_path)
        .with_context(|| format!("read {}", flag_pub_path.display()))?
        .trim()
        .to_string();

    // Combine lore-sim-origin-flag with the base ssh_config so Host git-sim is available to ssh -G.
    let base_ssh_cfg = fs::read_to_string(&ctx.paths.ssh_config)
        .with_context(|| format!("read {}", ctx.paths.ssh_config.display()))?;
    let flag_ssh_cfg_path = ctx.paths.sim_dir.join("origin-flag-ssh-config");
    let flag_ssh_cfg = format!(
        "{}\n{}",
        render_dev_host_ssh_config(
            opts.port,
            "lore-sim-origin-flag",
            &flag_key_path,
            &ctx.paths.known_hosts
        ),
        base_ssh_cfg
    );
    fs::write(&flag_ssh_cfg_path, flag_ssh_cfg)
        .with_context(|| format!("write {}", flag_ssh_cfg_path.display()))?;
    set_mode(&flag_ssh_cfg_path, 0o600)?;
    let flag_ssh_cfg_str = flag_ssh_cfg_path.to_string_lossy();
    let empty_cfg_str = ctx.paths.empty_config.to_string_lossy();
    let flag_env = clean_env_for_lore(
        &ctx.paths,
        &[
            ("LORE_CONFIG", &empty_cfg_str),
            ("LORE_SSH_CONFIG", &flag_ssh_cfg_str),
            ("LORE_HOST", "lore-sim-origin-flag"),
        ],
    );

    let repos_dir_arg = if include_repos_dir {
        format!(" --repos-dir {REMOTE_REPOS_DIR}")
    } else {
        String::new()
    };
    let install_flag_key = |host_arg: &str| -> Result<()> {
        let line = format!(
            "restrict,command=\"/usr/local/bin/lored --db {REMOTE_DB} --user bob{repos_dir_arg} --allowed-origin-hosts {host_arg}\" {flag_pub}\n"
        );
        let mut combined = original_authorized_keys.to_string();
        if !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&line);
        write_remote_authorized_keys(ctx, opts, target, &combined)
    };

    // Blocking override: lored.toml allows 127.0.0.1, flag restricts to other-host.example.
    install_flag_key("other-host.example")?;
    let flag_blocked = run_cmd(
        lore_bin_str,
        ["-v", "new", "Blocked by server flag"],
        CmdOptions {
            cwd: Some(&ctx.paths.demo_work_dir),
            env: Some(&flag_env),
            check: false,
            ..Default::default()
        },
    )?;
    assert_true(
        flag_blocked.exit_code != 0,
        "expected --allowed-origin-hosts flag to override lored.toml and block demo",
    )?;
    assert_contains(
        &flag_blocked.stderr,
        "\"allowed_origin_hosts\":[\"other-host.example\"]",
        "blocking flag hello_ok",
    )?;
    assert_contains(
        &flag_blocked.stderr,
        "origin host 'git-sim' (resolved '127.0.0.1')",
        "blocking flag resolved alias in error",
    )?;
    assert_contains(
        &flag_blocked.stderr,
        "server allowed_origin_hosts",
        "blocking flag error source",
    )?;

    // Allowing override: lored.toml restricts to other-host.example, flag allows 127.0.0.1.
    write_remote_server_config(
        ctx,
        opts,
        target,
        "allowed_origin_hosts = [\"other-host.example\"]\n",
    )?;
    install_flag_key("127.0.0.1")?;
    let flag_allowed = run_cmd(
        lore_bin_str,
        ["-v", "new", "Allowed by server flag via ssh -G"],
        CmdOptions {
            cwd: Some(&ctx.paths.demo_work_dir),
            env: Some(&flag_env),
            ..Default::default()
        },
    )?;
    assert_contains(
        &flag_allowed.stdout,
        " in demo: Allowed by server flag via ssh -G",
        "allowing flag permits demo via ssh -G",
    )?;
    assert_contains(
        &flag_allowed.stderr,
        "\"allowed_origin_hosts\":[\"127.0.0.1\"]",
        "allowing flag hello_ok",
    )?;

    Ok(())
}
