//! Docker Compose lifecycle, ephemeral key provisioning, and demo repo setup.

use std::collections::HashMap;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::cli::SimOptions;
use crate::cmd::{
    CmdOptions, clean_env_for_lore, ensure_local_lore_binary, git_env, git_ssh_command, run_cmd,
};
use crate::paths::{
    COMPOSE_PROFILE, COMPOSE_PROJECT, REMOTE_DEMO_BARE, SERVICE_NAME, SimContext, SimPaths,
    set_mode, shell_single_quote,
};
use crate::ssh_config::{
    parse_ssh_keyscan_ed25519, render_lore_authorized_keys, render_post_receive_hook,
    render_ssh_config,
};

#[derive(Debug, Clone)]
pub struct SimPubKeys {
    pub alice: String,
    pub bob: String,
    pub git: String,
}

pub fn compose_base_args(ctx: &SimContext) -> Vec<String> {
    vec![
        "compose".to_string(),
        "-p".to_string(),
        COMPOSE_PROJECT.to_string(),
        "-f".to_string(),
        ctx.compose_file.to_string_lossy().into_owned(),
        "--profile".to_string(),
        COMPOSE_PROFILE.to_string(),
    ]
}

pub fn compose_env(opts: &SimOptions) -> HashMap<OsString, OsString> {
    let mut env_map: HashMap<OsString, OsString> = env::vars_os().collect();
    env_map.insert(
        OsString::from("LORE_SIM_SSH_PORT"),
        OsString::from(opts.port.to_string()),
    );
    env_map.insert(
        OsString::from("LORE_SIM_CARGO_PROFILE"),
        OsString::from(if opts.release { "release" } else { "debug" }),
    );
    env_map
}

pub fn teardown(ctx: &SimContext, opts: &SimOptions) -> Result<()> {
    println!("Tearing down lore-sim containers, volumes, and /tmp/lore-vps-sim...");
    let mut args = compose_base_args(ctx);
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

pub fn ensure_keys(paths: &SimPaths) -> Result<SimPubKeys> {
    fs::create_dir_all(&paths.keys_dir)
        .with_context(|| format!("create {}", paths.keys_dir.display()))?;
    set_mode(&paths.keys_dir, 0o700)?;

    let mut pubs = HashMap::new();
    for name in ["alice", "bob", "git"] {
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
    })
}

pub fn start_container(ctx: &SimContext, opts: &SimOptions) -> Result<()> {
    let profile = if opts.release { "release" } else { "debug" };
    let build_flag = if opts.skip_build {
        "--no-build"
    } else {
        "--build"
    };
    println!(
        "Starting {SERVICE_NAME} on 127.0.0.1:{} ({}, profile={profile})...",
        opts.port,
        if opts.skip_build { "no-build" } else { "build" }
    );
    let mut args = compose_base_args(ctx);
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

pub fn write_client_ssh_files(
    paths: &SimPaths,
    port: u16,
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

    let ssh_config = render_ssh_config(port, paths);
    fs::write(&paths.ssh_config, ssh_config)
        .with_context(|| format!("write {}", paths.ssh_config.display()))?;
    set_mode(&paths.ssh_config, 0o600)?;
    Ok(())
}

pub fn provision_container_keys_and_repo(
    ctx: &SimContext,
    opts: &SimOptions,
    pubs: &SimPubKeys,
) -> Result<()> {
    let env_map = compose_env(opts);
    let base = compose_base_args(ctx);

    let exec_script = |script: &str, stdin_text: &str| -> Result<()> {
        let mut args = base.clone();
        args.extend([
            "exec".to_string(),
            "-T".to_string(),
            SERVICE_NAME.to_string(),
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
                stdin_text: Some(stdin_text),
                ..Default::default()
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

pub fn ensure_local_demo_clone(paths: &SimPaths) -> Result<()> {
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
            "# demo\n\nSynthetic repository hosted inside lore-sim single-vps.\n",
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

pub fn provision_all(ctx: &SimContext, opts: &SimOptions) -> Result<PathBuf> {
    let lore_bin = ensure_local_lore_binary(ctx, opts)?;
    let pubs = ensure_keys(&ctx.paths)?;
    start_container(ctx, opts)?;
    let host_key = wait_for_sshd_and_capture_host_key(opts.port)?;
    write_client_ssh_files(&ctx.paths, opts.port, &host_key)?;
    provision_container_keys_and_repo(ctx, opts, &pubs)?;
    ensure_local_demo_clone(&ctx.paths)?;
    Ok(lore_bin)
}

pub fn run_up(ctx: &SimContext, opts: &SimOptions) -> Result<()> {
    if opts.reset {
        teardown(ctx, opts)?;
    }
    let lore_bin = provision_all(ctx, opts)?;
    let lore_bin_str = lore_bin.to_string_lossy();
    let ssh_config_str = ctx.paths.ssh_config.to_string_lossy();
    let empty_config_str = ctx.paths.empty_config.to_string_lossy();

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

    println!("\nSingle-VPS simulator is ready (127.0.0.1:{}).", opts.port);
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
