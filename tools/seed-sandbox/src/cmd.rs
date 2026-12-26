//! Synchronous subprocess runner, git helpers, and `lore`/`lored` binary resolution.

use std::collections::HashMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

#[derive(Debug, Clone)]
pub struct CmdResult {
    pub exit_code: i32,
    pub stdout: String,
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

    Ok(CmdResult { exit_code, stdout })
}

fn format_cmd(program: &str, args: &[OsString]) -> String {
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(program.to_string());
    for arg in args {
        parts.push(arg.to_string_lossy().into_owned());
    }
    parts.join(" ")
}

/// Normalizes CRLF/CR line endings to LF and strips the trailing empty element after a final newline.
pub fn split_lines_normalized(text: &str) -> Vec<String> {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    if normalized.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<String> = normalized.split('\n').map(str::to_string).collect();
    if lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines
}

pub fn git_text<I, S>(repo_dir: &Path, args: I) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut full: Vec<OsString> = vec![OsString::from("-C"), repo_dir.as_os_str().to_os_string()];
    full.extend(args.into_iter().map(|a| a.as_ref().to_os_string()));
    let res = run_cmd("git", &full, CmdOptions::default())?;
    Ok(res.stdout.trim().to_string())
}

pub fn git_lines<I, S>(repo_dir: &Path, args: I) -> Result<Vec<String>>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut full: Vec<OsString> = vec![OsString::from("-C"), repo_dir.as_os_str().to_os_string()];
    full.extend(args.into_iter().map(|a| a.as_ref().to_os_string()));
    let res = run_cmd("git", &full, CmdOptions::default())?;
    Ok(split_lines_normalized(&res.stdout))
}

pub fn git_commit(
    repo_dir: &Path,
    author_name: &str,
    author_email: &str,
    message: &str,
) -> Result<()> {
    let user_name = format!("user.name={author_name}");
    let user_email = format!("user.email={author_email}");
    run_cmd(
        "git",
        [
            "-C",
            &repo_dir.to_string_lossy(),
            "-c",
            &user_name,
            "-c",
            &user_email,
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            message,
        ],
        CmdOptions::default(),
    )?;
    Ok(())
}

/// Reads a Git object via `git show <spec>`, returning `None` if missing, empty, or binary.
pub fn try_read_git_file(repo_dir: &Path, spec: &str) -> Result<Option<String>> {
    let res = run_cmd(
        "git",
        ["-C", &repo_dir.to_string_lossy(), "show", spec],
        CmdOptions {
            check: false,
            ..Default::default()
        },
    )?;
    if res.exit_code != 0 {
        return Ok(None);
    }
    if res.stdout.is_empty() || res.stdout.contains('\0') || res.stdout.contains('\u{FFFD}') {
        return Ok(None);
    }
    Ok(Some(res.stdout))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxBinaries {
    pub lored: PathBuf,
    pub lore: PathBuf,
}

pub fn ensure_binaries(
    workspace_root: &Path,
    release: bool,
    skip_build: bool,
) -> Result<SandboxBinaries> {
    let profile = if release { "release" } else { "debug" };
    if skip_build {
        let target_root = env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| workspace_root.join("target"));
        let lored = target_root
            .join(profile)
            .join(format!("lored{}", env::consts::EXE_SUFFIX));
        let lore = target_root
            .join(profile)
            .join(format!("lore{}", env::consts::EXE_SUFFIX));
        if !lored.is_file() || !lore.is_file() {
            bail!(
                "Expected {profile} binaries at {} and {}. Run without --skip-build.",
                lored.display(),
                lore.display()
            );
        }
        return Ok(SandboxBinaries { lored, lore });
    }

    println!("Building {profile} lore and lored binaries...");
    let cargo_bin = env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let manifest_path = workspace_root.join("Cargo.toml");
    let mut args = vec![
        OsString::from("build"),
        OsString::from("--manifest-path"),
        manifest_path.into_os_string(),
        OsString::from("-p"),
        OsString::from("lore-server"),
        OsString::from("--bin"),
        OsString::from("lored"),
        OsString::from("-p"),
        OsString::from("lore-client"),
        OsString::from("--bin"),
        OsString::from("lore"),
    ];
    if release {
        args.push(OsString::from("--release"));
    }
    args.push(OsString::from("--message-format=json"));

    let res = run_cmd(
        &cargo_bin,
        &args,
        CmdOptions {
            cwd: Some(workspace_root),
            ..Default::default()
        },
    )?;

    let bins = parse_cargo_binaries(&res.stdout)?;
    if !bins.lored.is_file() || !bins.lore.is_file() {
        bail!(
            "Compiled binaries reported by cargo do not exist: {}, {}",
            bins.lored.display(),
            bins.lore.display()
        );
    }
    Ok(bins)
}

pub fn parse_cargo_binaries(stdout: &str) -> Result<SandboxBinaries> {
    let mut lored = None;
    let mut lore = None;

    for line in stdout.lines() {
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if msg.get("reason").and_then(serde_json::Value::as_str) != Some("compiler-artifact") {
            continue;
        }
        let Some(target) = msg.get("target") else {
            continue;
        };
        let is_bin = target
            .get("kind")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|kinds| kinds.iter().any(|k| k.as_str() == Some("bin")));
        if !is_bin {
            continue;
        }
        let Some(exe) = msg.get("executable").and_then(serde_json::Value::as_str) else {
            continue;
        };
        match target.get("name").and_then(serde_json::Value::as_str) {
            Some("lored") => lored = Some(PathBuf::from(exe)),
            Some("lore") => lore = Some(PathBuf::from(exe)),
            _ => {}
        }
    }

    Ok(SandboxBinaries {
        lored: lored.context("failed to locate lored binary artifact in cargo JSON output")?,
        lore: lore.context("failed to locate lore binary artifact in cargo JSON output")?,
    })
}

pub fn clean_env_for_sandbox(config_path: &Path, local_cmd: &str) -> HashMap<OsString, OsString> {
    clean_env_from(env::vars_os(), config_path, local_cmd)
}

fn clean_env_from<I>(base: I, config_path: &Path, local_cmd: &str) -> HashMap<OsString, OsString>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let mut env_map: HashMap<OsString, OsString> = base.into_iter().collect();
    env_map.remove(OsStr::new("LORE_HOST"));
    env_map.remove(OsStr::new("LORE_SSH_CONFIG"));
    env_map.insert(
        OsString::from("LORE_CONFIG"),
        config_path.as_os_str().to_os_string(),
    );
    env_map.insert(OsString::from("LORE_LOCAL_CMD"), OsString::from(local_cmd));
    env_map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_lines_normalized_handles_crlf_and_trailing_newline() {
        assert_eq!(split_lines_normalized(""), Vec::<String>::new());
        assert_eq!(split_lines_normalized("a\r\nb\nc\r"), vec!["a", "b", "c"]);
        assert_eq!(split_lines_normalized("a\n\n"), vec!["a", ""]);
    }

    #[test]
    fn parse_cargo_binaries_finds_both_executables() {
        let json_stream = [
            r#"{"reason":"compiler-artifact","target":{"kind":["lib"],"name":"lore-server"},"executable":null}"#,
            r#"{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"lored"},"executable":"/tmp/target/debug/lored"}"#,
            r#"{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"lore"},"executable":"/tmp/target/debug/lore"}"#,
            r#"{"reason":"build-finished","success":true}"#,
        ]
        .join("\n");

        assert_eq!(
            parse_cargo_binaries(&json_stream).unwrap(),
            SandboxBinaries {
                lored: PathBuf::from("/tmp/target/debug/lored"),
                lore: PathBuf::from("/tmp/target/debug/lore"),
            }
        );
        assert!(parse_cargo_binaries("not json\n").is_err());
        assert!(
            parse_cargo_binaries(
                r#"{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"lore"},"executable":"/tmp/lore"}"#
            )
            .is_err()
        );
    }

    #[test]
    fn clean_env_strips_ssh_overrides_and_sets_sandbox_vars() {
        let base = [
            ("PATH", "/usr/bin"),
            ("LORE_HOST", "prod-vps"),
            ("LORE_SSH_CONFIG", "/home/user/.ssh/config"),
            ("LORE_CONFIG", "/home/user/.config/lore/config.toml"),
        ]
        .into_iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)));

        let env_map = clean_env_from(
            base,
            Path::new("/tmp/lore-sandbox/config.toml"),
            "'/tmp/lored' --db '/tmp/lore.db' --user 'alice'",
        );

        assert_eq!(env_map.get(OsStr::new("PATH")).unwrap(), "/usr/bin");
        assert!(!env_map.contains_key(OsStr::new("LORE_HOST")));
        assert!(!env_map.contains_key(OsStr::new("LORE_SSH_CONFIG")));
        assert_eq!(
            env_map.get(OsStr::new("LORE_CONFIG")).unwrap(),
            "/tmp/lore-sandbox/config.toml"
        );
        assert_eq!(
            env_map.get(OsStr::new("LORE_LOCAL_CMD")).unwrap(),
            "'/tmp/lored' --db '/tmp/lore.db' --user 'alice'"
        );
    }
}
