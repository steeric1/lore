//! Synchronous subprocess runner, environment builders, and local `lore` binary resolution.

use std::collections::HashMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

use crate::cli::SimOptions;
use crate::paths::{SimContext, SimPaths, shell_single_quote};

#[derive(Debug, Clone)]
pub struct CmdResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone)]
pub struct CmdOptions<'a> {
    pub cwd: Option<&'a Path>,
    pub env: Option<&'a HashMap<OsString, OsString>>,
    pub stdin_text: Option<&'a str>,
    pub check: bool,
}

impl Default for CmdOptions<'_> {
    fn default() -> Self {
        Self {
            cwd: None,
            env: None,
            stdin_text: None,
            check: true,
        }
    }
}

pub fn run_cmd<I, S>(program: &str, args: I, opts: CmdOptions<'_>) -> Result<CmdResult>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let arg_vec: Vec<OsString> = args
        .into_iter()
        .map(|a| a.as_ref().to_os_string())
        .collect();
    let mut cmd = Command::new(program);
    cmd.args(&arg_vec)
        .stdin(if opts.stdin_text.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(cwd) = opts.cwd {
        cmd.current_dir(cwd);
    }
    if let Some(env_map) = opts.env {
        cmd.env_clear().envs(env_map);
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn command: {}", format_cmd(program, &arg_vec)))?;

    if let Some(text) = opts.stdin_text {
        let mut stdin = child
            .stdin
            .take()
            .context("child stdin was not piped despite stdin_text")?;
        stdin.write_all(text.as_bytes()).with_context(|| {
            format!("failed to write stdin to {}", format_cmd(program, &arg_vec))
        })?;
        drop(stdin);
    }

    let output = child.wait_with_output().with_context(|| {
        format!(
            "failed waiting on command: {}",
            format_cmd(program, &arg_vec)
        )
    })?;

    let exit_code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    if opts.check && exit_code != 0 {
        bail!(
            "Command failed (exit {exit_code}): {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            format_cmd(program, &arg_vec)
        );
    }

    Ok(CmdResult {
        exit_code,
        stdout,
        stderr,
    })
}

fn format_cmd(program: &str, args: &[OsString]) -> String {
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(program.to_string());
    for arg in args {
        parts.push(arg.to_string_lossy().into_owned());
    }
    parts.join(" ")
}

pub fn git_ssh_command(ssh_config: &Path) -> String {
    format!(
        "ssh -F {} -o BatchMode=yes",
        shell_single_quote(&ssh_config.to_string_lossy())
    )
}

pub fn clean_env_for_lore(paths: &SimPaths, extra: &[(&str, &str)]) -> HashMap<OsString, OsString> {
    clean_env_from(env::vars_os(), paths, extra)
}

fn clean_env_from<I>(
    base: I,
    paths: &SimPaths,
    extra: &[(&str, &str)],
) -> HashMap<OsString, OsString>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let mut env_map: HashMap<OsString, OsString> = base.into_iter().collect();
    for key in [
        "LORE_LOCAL_CMD",
        "LORE_HOST",
        "LORE_CONFIG",
        "LORE_SSH_CONFIG",
    ] {
        env_map.remove(OsStr::new(key));
    }
    env_map.insert(
        OsString::from("LORE_CONFIG"),
        paths.empty_config.as_os_str().to_os_string(),
    );
    for (k, v) in extra {
        env_map.insert(OsString::from(*k), OsString::from(*v));
    }
    env_map
}

pub fn git_env(paths: &SimPaths) -> HashMap<OsString, OsString> {
    let mut env_map: HashMap<OsString, OsString> = env::vars_os().collect();
    env_map.insert(
        OsString::from("GIT_SSH_COMMAND"),
        OsString::from(git_ssh_command(&paths.ssh_config)),
    );
    env_map.insert(
        OsString::from("GIT_AUTHOR_NAME"),
        OsString::from("Alice Sim"),
    );
    env_map.insert(
        OsString::from("GIT_AUTHOR_EMAIL"),
        OsString::from("alice@lore-sim.local"),
    );
    env_map.insert(
        OsString::from("GIT_COMMITTER_NAME"),
        OsString::from("Alice Sim"),
    );
    env_map.insert(
        OsString::from("GIT_COMMITTER_EMAIL"),
        OsString::from("alice@lore-sim.local"),
    );
    env_map
}

pub fn ensure_local_lore_binary(ctx: &SimContext, opts: &SimOptions) -> Result<PathBuf> {
    let profile = if opts.release { "release" } else { "debug" };
    if opts.skip_build {
        let target_root = env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| ctx.repo_root.join("target"));
        let bin_name = format!("lore{}", env::consts::EXE_SUFFIX);
        let bin = target_root.join(profile).join(bin_name);
        if !bin.is_file() {
            bail!(
                "Local lore binary not found at {}. Re-run without --skip-build.",
                bin.display()
            );
        }
        return Ok(bin);
    }

    println!("Building local lore binary ({profile})...");
    let cargo_bin = env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let manifest_path = ctx.repo_root.join("Cargo.toml");
    let mut args = vec![
        OsString::from("build"),
        OsString::from("--manifest-path"),
        manifest_path.into_os_string(),
        OsString::from("-p"),
        OsString::from("lore-client"),
        OsString::from("--bin"),
        OsString::from("lore"),
    ];
    if opts.release {
        args.push(OsString::from("--release"));
    }
    args.push(OsString::from("--message-format=json"));

    let res = run_cmd(
        &cargo_bin,
        &args,
        CmdOptions {
            cwd: Some(&ctx.repo_root),
            ..Default::default()
        },
    )?;

    let bin = parse_cargo_lore_artifact(&res.stdout)?;
    if !bin.is_file() {
        bail!(
            "Compiled lore binary reported by cargo does not exist at {}.",
            bin.display()
        );
    }
    Ok(bin)
}

pub fn parse_cargo_lore_artifact(stdout: &str) -> Result<PathBuf> {
    let found = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find_map(|msg| {
            if msg.get("reason")?.as_str()? != "compiler-artifact" {
                return None;
            }
            let target = msg.get("target")?;
            if target.get("name")?.as_str()? != "lore" {
                return None;
            }
            let is_bin = target
                .get("kind")?
                .as_array()?
                .iter()
                .any(|k| k.as_str() == Some("bin"));
            if !is_bin {
                return None;
            }
            msg.get("executable")?.as_str().map(PathBuf::from)
        });

    found.context("failed to locate lore binary artifact in cargo JSON output")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_single_quote_escapes_embedded_quotes() {
        assert_eq!(shell_single_quote("/tmp/a/b"), "'/tmp/a/b'");
        assert_eq!(shell_single_quote("/tmp/it's/dir"), "'/tmp/it'\\''s/dir'");
    }

    #[test]
    fn git_ssh_command_quotes_config_path() {
        assert_eq!(
            git_ssh_command(Path::new("/tmp/lore vps's/ssh_config")),
            "ssh -F '/tmp/lore vps'\\''s/ssh_config' -o BatchMode=yes"
        );
    }

    #[test]
    fn clean_env_strips_ambient_overrides_and_applies_extra() {
        let paths = SimPaths::new(PathBuf::from("/tmp/lore-vps-sim"));
        let base = [
            ("PATH", "/usr/bin"),
            ("LORE_LOCAL_CMD", "/evil/lored"),
            ("LORE_HOST", "prod-vps"),
            ("LORE_CONFIG", "/home/user/.config/lore/config.toml"),
            ("LORE_SSH_CONFIG", "/home/user/.ssh/config"),
        ]
        .into_iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)));

        let env_map = clean_env_from(base, &paths, &[("LORE_HOST", "lore-sim-alice")]);

        assert_eq!(env_map.get(OsStr::new("PATH")).unwrap(), "/usr/bin");
        assert!(!env_map.contains_key(OsStr::new("LORE_LOCAL_CMD")));
        assert!(!env_map.contains_key(OsStr::new("LORE_SSH_CONFIG")));
        assert_eq!(
            env_map.get(OsStr::new("LORE_CONFIG")).unwrap(),
            "/tmp/lore-vps-sim/empty-config.toml"
        );
        assert_eq!(
            env_map.get(OsStr::new("LORE_HOST")).unwrap(),
            "lore-sim-alice"
        );
    }

    #[test]
    fn parse_cargo_lore_artifact_finds_bin_executable() {
        let json_stream = [
            r#"{"reason":"compiler-artifact","target":{"kind":["lib"],"name":"lore-client"},"executable":null}"#,
            r#"{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"lored"},"executable":"/tmp/target/debug/lored"}"#,
            r#"{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"lore"},"executable":"/tmp/target/debug/lore"}"#,
            r#"{"reason":"build-finished","success":true}"#,
        ]
        .join("\n");

        assert_eq!(
            parse_cargo_lore_artifact(&json_stream).unwrap(),
            PathBuf::from("/tmp/target/debug/lore")
        );
        assert!(parse_cargo_lore_artifact("not json\n").is_err());
    }
}
