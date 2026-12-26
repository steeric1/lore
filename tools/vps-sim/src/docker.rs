//! Docker Compose lifecycle, ephemeral key provisioning, and demo repo setup.

use std::collections::HashMap;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::cli::{SimOptions, Topology};
use crate::cmd::{
    CmdOptions, CmdResult, clean_env_for_lore, ensure_local_lore_binary, git_env, git_ssh_command,
    run_cmd,
};
use crate::paths::{
    COMPOSE_PROFILE_DUAL, COMPOSE_PROFILE_SINGLE, COMPOSE_PROJECT, REMOTE_DEMO_BARE,
    REMOTE_GIT_KNOWN_HOSTS_PATH, REMOTE_HOOK_KEY_PATH, REMOTE_HOOK_SSH_CONFIG_PATH,
    REMOTE_LORE_HOST, SERVICE_GIT_VPS, SERVICE_LORE_VPS, SERVICE_SINGLE, SimContext, SimPaths,
    set_mode, shell_single_quote,
};
use crate::ssh_config::{
    extract_known_hosts_pubkey, parse_ssh_keyscan_ed25519, render_dual_lore_authorized_keys,
    render_dual_post_receive_hook, render_hook_ssh_config, render_lore_authorized_keys,
    render_post_receive_hook, render_ssh_config,
};

#[derive(Debug, Clone)]
pub struct SimPubKeys {
    pub alice: String,
    pub bob: String,
    pub git: String,
    pub hook: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DualProvisioned {
    pub lore_bin: PathBuf,
    pub lore_host_pubkey: String,
}

pub fn compose_base_args(ctx: &SimContext, profile: &str) -> Vec<String> {
    vec![
        "compose".to_string(),
        "-p".to_string(),
        COMPOSE_PROJECT.to_string(),
        "-f".to_string(),
        ctx.compose_file.to_string_lossy().into_owned(),
        "--profile".to_string(),
        profile.to_string(),
    ]
}

pub fn compose_all_profiles_args(ctx: &SimContext) -> Vec<String> {
    vec![
        "compose".to_string(),
        "-p".to_string(),
        COMPOSE_PROJECT.to_string(),
        "-f".to_string(),
        ctx.compose_file.to_string_lossy().into_owned(),
        "--profile".to_string(),
        COMPOSE_PROFILE_SINGLE.to_string(),
        "--profile".to_string(),
        COMPOSE_PROFILE_DUAL.to_string(),
    ]
}

pub fn compose_env(opts: &SimOptions) -> HashMap<OsString, OsString> {
    let mut env_map: HashMap<OsString, OsString> = env::vars_os().collect();
    env_map.insert(
        OsString::from("LORE_SIM_SSH_PORT"),
        OsString::from(opts.port.to_string()),
    );
    env_map.insert(
        OsString::from("LORE_SIM_GIT_SSH_PORT"),
        OsString::from(opts.git_port.to_string()),
    );
    env_map.insert(
        OsString::from("LORE_SIM_CARGO_PROFILE"),
        OsString::from(if opts.release { "release" } else { "debug" }),
    );
    env_map
}

#[derive(Debug, Clone, Copy)]
pub struct ServiceTarget<'a> {
    pub profile: &'a str,
    pub service: &'a str,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ExecOptions<'a> {
    pub user: Option<&'a str>,
    pub stdin_text: Option<&'a str>,
    pub check: bool,
}

pub fn compose_exec(
    ctx: &SimContext,
    opts: &SimOptions,
    target: ServiceTarget<'_>,
    script: &str,
    exec_opts: ExecOptions<'_>,
) -> Result<CmdResult> {
    let env_map = compose_env(opts);
    let mut args = compose_base_args(ctx, target.profile);
    args.push("exec".to_string());
    args.push("-T".to_string());
    if let Some(u) = exec_opts.user {
        args.push("-u".to_string());
        args.push(u.to_string());
    }
    args.extend([
        target.service.to_string(),
        "sh".to_string(),
        "-eu".to_string(),
        "-c".to_string(),
        script.to_string(),
    ]);
    run_cmd(
        "docker",
        &args,
        CmdOptions {
            cwd: Some(&ctx.repo_root),
            env: Some(&env_map),
            stdin_text: exec_opts.stdin_text,
            check: exec_opts.check,
        },
    )
}

pub fn stop_service(
    ctx: &SimContext,
    opts: &SimOptions,
    profile: &str,
    service: &str,
) -> Result<()> {
    let mut args = compose_base_args(ctx, profile);
    args.extend(["stop".to_string(), service.to_string()]);
    let env_map = compose_env(opts);
    run_cmd(
        "docker",
        &args,
        CmdOptions {
            cwd: Some(&ctx.repo_root),
            env: Some(&env_map),
            ..Default::default()
        },
    )?;
    Ok(())
}

pub fn start_service(
    ctx: &SimContext,
    opts: &SimOptions,
    profile: &str,
    service: &str,
) -> Result<()> {
    let mut args = compose_base_args(ctx, profile);
    args.extend(["start".to_string(), service.to_string()]);
    let env_map = compose_env(opts);
    run_cmd(
        "docker",
        &args,
        CmdOptions {
            cwd: Some(&ctx.repo_root),
            env: Some(&env_map),
            ..Default::default()
        },
    )?;
    Ok(())
}

pub fn teardown(ctx: &SimContext, opts: &SimOptions) -> Result<()> {
    println!("Tearing down lore-sim containers, volumes, networks, and /tmp/lore-vps-sim...");
    let mut args = compose_all_profiles_args(ctx);
    args.extend([
        "down".to_string(),
        "-v".to_string(),
        "--remove-orphans".to_string(),
    ]);
    let env_map = compose_env(opts);
    let result = run_cmd(
        "docker",
        &args,
        CmdOptions {
            cwd: Some(&ctx.repo_root),
            env: Some(&env_map),
            check: false,
            ..Default::default()
        },
    )?;
    if result.exit_code != 0 && !result.stderr.trim().is_empty() {
        eprintln!("docker compose down warning: {}", result.stderr.trim());
    }
    match fs::remove_dir_all(&ctx.paths.sim_dir) {
        Ok(()) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => {
            return Err(err).with_context(|| format!("remove {}", ctx.paths.sim_dir.display()));
        }
    }
    Ok(())
}

pub fn ensure_keys(paths: &SimPaths, include_hook: bool) -> Result<SimPubKeys> {
    fs::create_dir_all(&paths.keys_dir)
        .with_context(|| format!("create {}", paths.keys_dir.display()))?;
    set_mode(&paths.keys_dir, 0o700)?;

    let mut names = vec!["alice", "bob", "git"];
    if include_hook {
        names.push("hook");
    }

    let mut pubs = HashMap::new();
    for name in names {
        let key_path = paths.key_path(name);
        let pub_path = PathBuf::from(format!("{}.pub", key_path.display()));
        if !key_path.exists() || !pub_path.exists() {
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
                    &format!("{name}@lore-sim"),
                    "-f",
                    &key_path.to_string_lossy(),
                ],
                CmdOptions::default(),
            )?;
        }
        set_mode(&key_path, 0o600)?;
        let pub_key = fs::read_to_string(&pub_path)
            .with_context(|| format!("read {}", pub_path.display()))?
            .trim()
            .to_string();
        pubs.insert(name, pub_key);
    }

    Ok(SimPubKeys {
        alice: pubs["alice"].clone(),
        bob: pubs["bob"].clone(),
        git: pubs["git"].clone(),
        hook: pubs.get("hook").cloned(),
    })
}

fn start_profile(ctx: &SimContext, opts: &SimOptions, profile: &str) -> Result<()> {
    let cargo_profile = if opts.release { "release" } else { "debug" };
    let build_flag = if opts.skip_build {
        "--no-build"
    } else {
        "--build"
    };
    let build_label = if opts.skip_build { "no-build" } else { "build" };
    if profile == COMPOSE_PROFILE_DUAL {
        println!(
            "Starting {SERVICE_LORE_VPS} (127.0.0.1:{}) and {SERVICE_GIT_VPS} (127.0.0.1:{}) ({build_label}, profile={cargo_profile})...",
            opts.port, opts.git_port
        );
    } else {
        println!(
            "Starting {SERVICE_SINGLE} on 127.0.0.1:{} ({build_label}, profile={cargo_profile})...",
            opts.port
        );
    }
    let mut args = compose_base_args(ctx, profile);
    args.extend(["up".to_string(), "-d".to_string(), build_flag.to_string()]);
    let env_map = compose_env(opts);
    run_cmd(
        "docker",
        &args,
        CmdOptions {
            cwd: Some(&ctx.repo_root),
            env: Some(&env_map),
            ..Default::default()
        },
    )?;
    Ok(())
}

pub fn wait_for_sshd_and_capture_host_key(port: u16) -> Result<String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let port_str = port.to_string();
    let mut last_stderr = String::new();
    while Instant::now() < deadline {
        let res = run_cmd(
            "ssh-keyscan",
            ["-p", &port_str, "-t", "ed25519", "127.0.0.1"],
            CmdOptions {
                check: false,
                ..Default::default()
            },
        )?;
        if res.exit_code == 0
            && let Some(keys) = parse_ssh_keyscan_ed25519(&res.stdout)
        {
            return Ok(keys);
        }
        last_stderr = res.stderr.trim().to_string();
        thread::sleep(Duration::from_millis(200));
    }
    bail!("Timed out waiting for sshd on 127.0.0.1:{port}. Last ssh-keyscan stderr: {last_stderr}");
}

pub fn wait_for_container_sshd_keyscan(
    ctx: &SimContext,
    opts: &SimOptions,
    profile: &str,
    from_service: &str,
    target_host: &str,
) -> Result<String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let script = format!(
        "ssh-keyscan -p 22 -t ed25519 {}",
        shell_single_quote(target_host)
    );
    let mut last_stderr = String::new();
    while Instant::now() < deadline {
        let res = compose_exec(
            ctx,
            opts,
            ServiceTarget {
                profile,
                service: from_service,
            },
            &script,
            ExecOptions {
                user: Some("git"),
                stdin_text: None,
                check: false,
            },
        )?;
        if res.exit_code == 0
            && let Some(keys) = parse_ssh_keyscan_ed25519(&res.stdout)
        {
            return Ok(keys);
        }
        last_stderr = res.stderr.trim().to_string();
        thread::sleep(Duration::from_millis(200));
    }
    bail!(
        "Timed out waiting for ssh-keyscan from {from_service} to {target_host}:22. Last stderr: {last_stderr}"
    );
}

pub fn write_client_ssh_files(
    paths: &SimPaths,
    lore_port: u16,
    git_port: u16,
    known_hosts_content: &str,
) -> Result<()> {
    fs::create_dir_all(&paths.sim_dir)
        .with_context(|| format!("create {}", paths.sim_dir.display()))?;
    set_mode(&paths.sim_dir, 0o700)?;
    fs::create_dir_all(&paths.work_dir)
        .with_context(|| format!("create {}", paths.work_dir.display()))?;
    fs::create_dir_all(&paths.outside_work_dir)
        .with_context(|| format!("create {}", paths.outside_work_dir.display()))?;

    fs::write(&paths.known_hosts, known_hosts_content)
        .with_context(|| format!("write {}", paths.known_hosts.display()))?;
    set_mode(&paths.known_hosts, 0o600)?;

    fs::write(&paths.empty_config, "")
        .with_context(|| format!("write {}", paths.empty_config.display()))?;

    let ssh_config = render_ssh_config(lore_port, git_port, paths);
    fs::write(&paths.ssh_config, ssh_config)
        .with_context(|| format!("write {}", paths.ssh_config.display()))?;
    set_mode(&paths.ssh_config, 0o600)?;
    Ok(())
}

fn provision_single_container(
    ctx: &SimContext,
    opts: &SimOptions,
    pubs: &SimPubKeys,
) -> Result<()> {
    let exec_script = |script: &str, stdin_text: &str| -> Result<()> {
        compose_exec(
            ctx,
            opts,
            ServiceTarget {
                profile: COMPOSE_PROFILE_SINGLE,
                service: SERVICE_SINGLE,
            },
            script,
            ExecOptions {
                user: None,
                stdin_text: Some(stdin_text),
                check: true,
            },
        )?;
        Ok(())
    };

    let lore_authorized_keys = render_lore_authorized_keys(&pubs.alice, &pubs.bob);
    exec_script(
        &[
            "mkdir -p /var/lib/lore/.ssh /home/git/.ssh",
            "chown lore:git /var/lib/lore && chmod 2770 /var/lib/lore",
            "chown lore:lore /var/lib/lore/.ssh && chmod 0700 /var/lib/lore/.ssh",
            "cat > /var/lib/lore/.ssh/authorized_keys",
            "chown lore:lore /var/lib/lore/.ssh/authorized_keys && chmod 0600 /var/lib/lore/.ssh/authorized_keys",
        ]
        .join(" && "),
        &lore_authorized_keys,
    )?;

    let git_authorized_keys = format!("{}\n", pubs.git);
    exec_script(
        &[
            "chown git:git /home/git/.ssh && chmod 0700 /home/git/.ssh",
            "cat > /home/git/.ssh/authorized_keys",
            "chown git:git /home/git/.ssh/authorized_keys && chmod 0600 /home/git/.ssh/authorized_keys",
        ]
        .join(" && "),
        &git_authorized_keys,
    )?;

    let post_receive_hook = render_post_receive_hook();
    exec_script(
        &[
            format!("if [ ! -d {REMOTE_DEMO_BARE}/objects ]; then"),
            format!(
                "  su -s /bin/sh git -c \"git init --bare --shared=group --initial-branch=main {REMOTE_DEMO_BARE}\""
            ),
            "fi".to_string(),
            format!("cat > {REMOTE_DEMO_BARE}/hooks/post-receive"),
            format!("chown git:git {REMOTE_DEMO_BARE}/hooks/post-receive"),
            format!("chmod 0755 {REMOTE_DEMO_BARE}/hooks/post-receive"),
            format!("chmod -R g+rX {REMOTE_DEMO_BARE}"),
        ]
        .join("\n"),
        &post_receive_hook,
    )?;
    Ok(())
}

fn provision_dual_containers(
    ctx: &SimContext,
    opts: &SimOptions,
    pubs: &SimPubKeys,
    inter_vps_known_hosts: &str,
) -> Result<()> {
    let hook_pub = pubs
        .hook
        .as_deref()
        .context("missing generated hook public key")?;
    let hook_priv_path = ctx.paths.key_path("hook");
    let hook_priv = fs::read_to_string(&hook_priv_path)
        .with_context(|| format!("read {}", hook_priv_path.display()))?;

    let lore_authorized_keys = render_dual_lore_authorized_keys(&pubs.alice, &pubs.bob, hook_pub);
    let lore_target = ServiceTarget {
        profile: COMPOSE_PROFILE_DUAL,
        service: SERVICE_LORE_VPS,
    };
    let git_target = ServiceTarget {
        profile: COMPOSE_PROFILE_DUAL,
        service: SERVICE_GIT_VPS,
    };
    compose_exec(
        ctx,
        opts,
        lore_target,
        &[
            "mkdir -p /var/lib/lore/.ssh",
            "chown lore:lore /var/lib/lore && chmod 0700 /var/lib/lore",
            "chown lore:lore /var/lib/lore/.ssh && chmod 0700 /var/lib/lore/.ssh",
            "cat > /var/lib/lore/.ssh/authorized_keys",
            "chown lore:lore /var/lib/lore/.ssh/authorized_keys && chmod 0600 /var/lib/lore/.ssh/authorized_keys",
        ]
        .join(" && "),
        ExecOptions {
            user: None,
            stdin_text: Some(&lore_authorized_keys),
            check: true,
        },
    )?;

    let git_authorized_keys = format!("{}\n", pubs.git);
    compose_exec(
        ctx,
        opts,
        git_target,
        &[
            "mkdir -p /home/git/.ssh /etc/lore-hook",
            "chown git:git /home/git/.ssh && chmod 0700 /home/git/.ssh",
            "cat > /home/git/.ssh/authorized_keys",
            "chown git:git /home/git/.ssh/authorized_keys && chmod 0600 /home/git/.ssh/authorized_keys",
        ]
        .join(" && "),
        ExecOptions {
            user: None,
            stdin_text: Some(&git_authorized_keys),
            check: true,
        },
    )?;

    compose_exec(
        ctx,
        opts,
        git_target,
        &format!(
            "cat > {REMOTE_GIT_KNOWN_HOSTS_PATH} && chown git:git {REMOTE_GIT_KNOWN_HOSTS_PATH} && chmod 0644 {REMOTE_GIT_KNOWN_HOSTS_PATH}"
        ),
        ExecOptions {
            user: None,
            stdin_text: Some(inter_vps_known_hosts),
            check: true,
        },
    )?;

    compose_exec(
        ctx,
        opts,
        git_target,
        &format!(
            "chown git:git /etc/lore-hook && chmod 0700 /etc/lore-hook && cat > {REMOTE_HOOK_KEY_PATH} && chown git:git {REMOTE_HOOK_KEY_PATH} && chmod 0600 {REMOTE_HOOK_KEY_PATH}"
        ),
        ExecOptions {
            user: None,
            stdin_text: Some(&hook_priv),
            check: true,
        },
    )?;

    let hook_ssh_cfg = render_hook_ssh_config();
    compose_exec(
        ctx,
        opts,
        git_target,
        &format!(
            "cat > {REMOTE_HOOK_SSH_CONFIG_PATH} && chown git:git {REMOTE_HOOK_SSH_CONFIG_PATH} && chmod 0600 {REMOTE_HOOK_SSH_CONFIG_PATH}"
        ),
        ExecOptions {
            user: None,
            stdin_text: Some(&hook_ssh_cfg),
            check: true,
        },
    )?;

    let dual_hook = render_dual_post_receive_hook();
    compose_exec(
        ctx,
        opts,
        git_target,
        &[
            format!("if [ ! -d {REMOTE_DEMO_BARE}/objects ]; then"),
            format!(
                "  su -s /bin/sh git -c \"git init --bare --initial-branch=main {REMOTE_DEMO_BARE}\""
            ),
            "fi".to_string(),
            format!("cat > {REMOTE_DEMO_BARE}/hooks/post-receive"),
            format!("chown git:git {REMOTE_DEMO_BARE}/hooks/post-receive"),
            format!("chmod 0755 {REMOTE_DEMO_BARE}/hooks/post-receive"),
        ]
        .join("\n"),
        ExecOptions {
            user: None,
            stdin_text: Some(&dual_hook),
            check: true,
        },
    )?;

    Ok(())
}

pub fn ensure_local_demo_clone(paths: &SimPaths, label: &str) -> Result<()> {
    let env_map = git_env(paths);
    let demo_str = paths.demo_work_dir.to_string_lossy().into_owned();

    if !paths.demo_work_dir.join(".git").join("HEAD").exists() {
        let _ = fs::remove_dir_all(&paths.demo_work_dir);
        run_cmd(
            "git",
            ["clone", &format!("git-sim:{REMOTE_DEMO_BARE}"), &demo_str],
            CmdOptions {
                env: Some(&env_map),
                ..Default::default()
            },
        )?;
    }

    let head_check = run_cmd(
        "git",
        ["-C", &demo_str, "rev-parse", "--verify", "HEAD"],
        CmdOptions {
            env: Some(&env_map),
            check: false,
            ..Default::default()
        },
    )?;

    if head_check.exit_code != 0 {
        run_cmd(
            "git",
            ["-C", &demo_str, "symbolic-ref", "HEAD", "refs/heads/main"],
            CmdOptions {
                env: Some(&env_map),
                ..Default::default()
            },
        )?;
        let src_dir = paths.demo_work_dir.join("src");
        fs::create_dir_all(&src_dir).with_context(|| format!("create {}", src_dir.display()))?;
        let lines = (1..=12)
            .map(|n| format!("pub fn step_{n}() -> u32 {{ {n} }}"))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(src_dir.join("lib.rs"), format!("{lines}\n")).context("write demo src/lib.rs")?;
        fs::write(
            paths.demo_work_dir.join("README.md"),
            format!("# demo\n\nSynthetic repository hosted inside lore-sim {label}.\n"),
        )
        .context("write demo README.md")?;
        run_cmd(
            "git",
            ["-C", &demo_str, "add", "."],
            CmdOptions {
                env: Some(&env_map),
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
                "chore: initial demo repository",
            ],
            CmdOptions {
                env: Some(&env_map),
                ..Default::default()
            },
        )?;
        run_cmd(
            "git",
            ["-C", &demo_str, "push", "-u", "origin", "main"],
            CmdOptions {
                env: Some(&env_map),
                ..Default::default()
            },
        )?;
    }
    Ok(())
}

pub fn provision_single(ctx: &SimContext, opts: &SimOptions) -> Result<PathBuf> {
    let lore_bin = ensure_local_lore_binary(ctx, opts)?;
    let pubs = ensure_keys(&ctx.paths, false)?;
    start_profile(ctx, opts, COMPOSE_PROFILE_SINGLE)?;
    let host_key = wait_for_sshd_and_capture_host_key(opts.port)?;
    write_client_ssh_files(&ctx.paths, opts.port, opts.port, &host_key)?;
    provision_single_container(ctx, opts, &pubs)?;
    ensure_local_demo_clone(&ctx.paths, COMPOSE_PROFILE_SINGLE)?;
    Ok(lore_bin)
}

pub fn provision_dual(ctx: &SimContext, opts: &SimOptions) -> Result<DualProvisioned> {
    let lore_bin = ensure_local_lore_binary(ctx, opts)?;
    let pubs = ensure_keys(&ctx.paths, true)?;
    start_profile(ctx, opts, COMPOSE_PROFILE_DUAL)?;
    let lore_host_key = wait_for_sshd_and_capture_host_key(opts.port)?;
    let git_host_key = wait_for_sshd_and_capture_host_key(opts.git_port)?;
    let inter_vps_key = wait_for_container_sshd_keyscan(
        ctx,
        opts,
        COMPOSE_PROFILE_DUAL,
        SERVICE_GIT_VPS,
        REMOTE_LORE_HOST,
    )?;

    let lore_host_pubkey = extract_known_hosts_pubkey(&lore_host_key)
        .context("extract lore-vps host pubkey from host keyscan")?;
    let inter_vps_pubkey = extract_known_hosts_pubkey(&inter_vps_key)
        .context("extract lore-vps host pubkey from git-vps keyscan")?;
    if lore_host_pubkey != inter_vps_pubkey {
        bail!(
            "Host key mismatch for lore-vps: host saw {lore_host_pubkey:?}, git-vps saw {inter_vps_pubkey:?}"
        );
    }

    let combined_known_hosts = format!("{lore_host_key}{git_host_key}");
    write_client_ssh_files(&ctx.paths, opts.port, opts.git_port, &combined_known_hosts)?;
    provision_dual_containers(ctx, opts, &pubs, &inter_vps_key)?;
    ensure_local_demo_clone(&ctx.paths, COMPOSE_PROFILE_DUAL)?;

    Ok(DualProvisioned {
        lore_bin,
        lore_host_pubkey,
    })
}

fn verify_developer_connectivity(ctx: &SimContext, lore_bin: &Path) -> Result<()> {
    let lore_bin_str = lore_bin.to_string_lossy();
    let ssh_config_str = ctx.paths.ssh_config.to_string_lossy();
    for host in ["lore-sim-alice", "lore-sim-bob"] {
        let env_map = clean_env_for_lore(
            &ctx.paths,
            &[("LORE_SSH_CONFIG", &ssh_config_str), ("LORE_HOST", host)],
        );
        let res = run_cmd(
            &lore_bin_str,
            ["ls", "--all-repos"],
            CmdOptions {
                cwd: Some(&ctx.paths.demo_work_dir),
                env: Some(&env_map),
                ..Default::default()
            },
        )?;
        if res.exit_code != 0 {
            bail!("connectivity check failed for {host}");
        }
    }
    Ok(())
}

pub fn run_up(ctx: &SimContext, opts: &SimOptions) -> Result<()> {
    if opts.reset {
        teardown(ctx, opts)?;
    }
    let lore_bin = match opts.topology {
        Topology::Single => provision_single(ctx, opts)?,
        Topology::Dual => provision_dual(ctx, opts)?.lore_bin,
        Topology::All => bail!("--up requires --topology single or --topology dual"),
    };
    verify_developer_connectivity(ctx, &lore_bin)?;

    let lore_bin_str = lore_bin.to_string_lossy();
    let ssh_config_str = ctx.paths.ssh_config.to_string_lossy();
    let empty_config_str = ctx.paths.empty_config.to_string_lossy();

    match opts.topology {
        Topology::Single => {
            println!("\nSingle-VPS simulator is ready (127.0.0.1:{}).", opts.port);
        }
        Topology::Dual => {
            println!(
                "\nDual-VPS simulator is ready (lore-vps: 127.0.0.1:{}, git-vps: 127.0.0.1:{}).",
                opts.port, opts.git_port
            );
            println!(
                "Inter-VPS trust: git-vps -> lore-vps (one-way, forced lored ingest-push, no shared volumes)."
            );
        }
        Topology::All => unreachable!("rejected above"),
    }

    println!("State directory: /tmp/lore-vps-sim (your real $HOME and ~/.ssh are untouched).\n");
    println!("Copy-pasteable shell exports:");
    println!("  unset LORE_LOCAL_CMD");
    println!(
        "  export LORE_SSH_CONFIG={}",
        shell_single_quote(&ssh_config_str)
    );
    println!(
        "  export LORE_CONFIG={}",
        shell_single_quote(&empty_config_str)
    );
    println!("  export LORE_HOST=lore-sim-alice");
    println!(
        "  export GIT_SSH_COMMAND={}",
        shell_single_quote(&git_ssh_command(&ctx.paths.ssh_config))
    );
    println!("\nQuickstart:");
    println!("  cd {}", ctx.paths.demo_work_dir.display());
    println!("  {} -v", shell_single_quote(&lore_bin_str));
    println!(
        "  {} new --ref src/lib.rs:2-4 -t bug \"Try real SSH\"",
        shell_single_quote(&lore_bin_str)
    );
    println!(
        "  LORE_HOST=lore-sim-bob {} ls --all-repos",
        shell_single_quote(&lore_bin_str)
    );
    println!("\nTeardown:");
    println!("  cargo run -p vps-sim -- --down");
    Ok(())
}
