#![allow(dead_code)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::OnceLock;

use tempfile::TempDir;

/// Builds (if needed) and returns the path to the locally compiled `lored` binary
/// matching the active Cargo profile of `lore`.
///
/// Using `cargo build --message-format=json` keeps cross-crate binary resolution
/// working on stable Rust even when running `cargo nextest run -p lore-client`
/// from a clean target directory.
pub fn lored_bin() -> &'static Path {
    static LORED_BIN: OnceLock<PathBuf> = OnceLock::new();
    LORED_BIN
        .get_or_init(|| {
            let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
            let workspace_root = manifest_dir
                .parent()
                .and_then(Path::parent)
                .expect("lore-client manifest should live under <workspace>/crates/client");
            let cargo_manifest = workspace_root.join("Cargo.toml");
            let cargo_bin =
                std::env::var_os("CARGO").unwrap_or_else(|| OsString::from(env!("CARGO")));

            let lore_exe = Path::new(env!("CARGO_BIN_EXE_lore"));
            let profile_dir = lore_exe
                .parent()
                .expect("lore binary should have parent dir");
            let profile_name = profile_dir.file_name().and_then(|n| n.to_str());

            let mut cmd = Command::new(cargo_bin);
            cmd.arg("build")
                .arg("--manifest-path")
                .arg(&cargo_manifest)
                .args(["--package", "lore-server", "--bin", "lored"])
                .arg("--message-format=json");

            match profile_name {
                Some("release") => {
                    cmd.arg("--release");
                }
                Some("debug") | None => {}
                Some(other) => {
                    cmd.args(["--profile", other]);
                }
            }

            // Preserve custom target directories when CARGO_TARGET_DIR is not exported.
            if std::env::var_os("CARGO_TARGET_DIR").is_none()
                && let Some(target_dir) = profile_dir.parent()
                && target_dir != workspace_root.join("target")
            {
                let looks_like_triple = target_dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| name.contains('-'));
                if !looks_like_triple {
                    cmd.arg("--target-dir").arg(target_dir);
                }
            }

            let output = cmd.output().expect("run cargo build for lore-server/lored");
            assert!(
                output.status.success(),
                "cargo build for lored failed (status={}):\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );

            let stdout = String::from_utf8(output.stdout).expect("cargo JSON stdout is UTF-8");
            let executable = stdout
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .find_map(|msg| {
                    if msg.get("reason")?.as_str()? != "compiler-artifact" {
                        return None;
                    }
                    let target = msg.get("target")?;
                    if target.get("name")?.as_str()? != "lored" {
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
                })
                .unwrap_or_else(|| {
                    panic!("failed to locate lored binary artifact in cargo JSON output:\n{stdout}")
                });

            assert!(
                executable.is_file(),
                "resolved lored binary does not exist at '{}'",
                executable.display()
            );
            executable
        })
        .as_path()
}

/// Quotes a string as a single POSIX shell argument.
pub fn quote_shell_arg(s: &str) -> String {
    let escaped = s.replace('\'', "'\\''");
    format!("'{escaped}'")
}

/// Isolated temporary workspace with private `HOME`, `XDG_CONFIG_HOME`, `TMPDIR`,
/// SQLite database, bare Git repository, and working clone.
pub struct SmokeEnv {
    _root: TempDir,
    pub home_dir: PathBuf,
    pub xdg_config_dir: PathBuf,
    pub tmp_dir: PathBuf,
    pub db_path: PathBuf,
    pub repos_dir: PathBuf,
    pub bare_repo: PathBuf,
    pub work_repo: PathBuf,
    pub repo_name: String,
}

impl SmokeEnv {
    pub fn new(repo_name: &str) -> Self {
        let root = TempDir::new().expect("create smoke tempdir");
        let base = root.path();

        let home_dir = base.join("home");
        let xdg_config_dir = base.join("xdg");
        let tmp_dir = base.join("tmp");
        let repos_dir = base.join("repos");
        let work_parent = base.join("work");

        for dir in [
            &home_dir,
            &xdg_config_dir,
            &tmp_dir,
            &repos_dir,
            &work_parent,
        ] {
            std::fs::create_dir_all(dir).expect("create isolated smoke dir");
        }

        let db_path = base.join("lore.db");
        let bare_repo = repos_dir.join(format!("{repo_name}.git"));
        let work_repo = work_parent.join(repo_name);

        Self {
            _root: root,
            home_dir,
            xdg_config_dir,
            tmp_dir,
            db_path,
            repos_dir,
            bare_repo,
            work_repo,
            repo_name: repo_name.to_string(),
        }
    }

    pub fn local_cmd(&self) -> String {
        let lored = lored_bin();
        [
            quote_shell_arg(&lored.to_string_lossy()),
            "--db".to_string(),
            quote_shell_arg(&self.db_path.to_string_lossy()),
            "--user".to_string(),
            quote_shell_arg("smoke"),
            "--repos-dir".to_string(),
            quote_shell_arg(&self.repos_dir.to_string_lossy()),
        ]
        .join(" ")
    }

    pub fn isolated_env(&self) -> Vec<(&'static str, OsString)> {
        vec![
            (
                "PATH",
                std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin")),
            ),
            ("TERM", OsString::from("xterm-256color")),
            ("HOME", self.home_dir.as_os_str().to_os_string()),
            (
                "XDG_CONFIG_HOME",
                self.xdg_config_dir.as_os_str().to_os_string(),
            ),
            ("TMPDIR", self.tmp_dir.as_os_str().to_os_string()),
            ("USER", OsString::from("smoke")),
            ("GIT_AUTHOR_NAME", OsString::from("Smoke Tester")),
            ("GIT_AUTHOR_EMAIL", OsString::from("smoke@example.test")),
            ("GIT_COMMITTER_NAME", OsString::from("Smoke Tester")),
            ("GIT_COMMITTER_EMAIL", OsString::from("smoke@example.test")),
            ("GIT_CONFIG_NOSYSTEM", OsString::from("1")),
            ("LORE_LOCAL_CMD", OsString::from(self.local_cmd())),
        ]
    }

    pub fn lore_cmd(&self) -> assert_cmd::Command {
        let mut cmd = assert_cmd::cargo::cargo_bin_cmd!("lore");
        cmd.current_dir(&self.work_repo).env_clear();
        for (key, val) in self.isolated_env() {
            cmd.env(key, val);
        }
        cmd
    }

    pub fn git_output(&self, dir: &Path, args: &[&str]) -> Output {
        let mut cmd = Command::new("git");
        cmd.current_dir(dir).env_clear();
        for (key, val) in self.isolated_env() {
            cmd.env(key, val);
        }
        cmd.args(args).output().expect("run git")
    }

    pub fn git(&self, dir: &Path, args: &[&str]) -> String {
        let output = self.git_output(dir, args);
        assert!(
            output.status.success(),
            "git {:?} failed (status={}):\nstdout: {}\nstderr: {}",
            args,
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// Initializes the bare repo (optionally installing `hooks/post-receive`),
    /// clones it to `work_repo`, commits a 12-line `src/lib.rs`, and pushes `main`.
    pub fn init_bare_and_clone(&self, install_hook: bool) {
        self.git(
            &self.repos_dir,
            &[
                "-c",
                "init.defaultBranch=main",
                "init",
                "--bare",
                &self.bare_repo.to_string_lossy(),
            ],
        );

        if install_hook {
            let lored = quote_shell_arg(&lored_bin().to_string_lossy());
            let db = quote_shell_arg(&self.db_path.to_string_lossy());
            let hook_script = format!(
                "#!/bin/sh\n\
                 REPO_NAME=\"$(basename \"$(pwd)\" .git)\"\n\
                 exec {lored} ingest-hook \\\n\
                   --db {db} \\\n\
                   --repo \"$REPO_NAME\" \\\n\
                   --git-dir \"$(pwd)\"\n"
            );
            let hook_path = self.bare_repo.join("hooks").join("post-receive");
            std::fs::write(&hook_path, hook_script).expect("write post-receive hook");
            set_executable(&hook_path);
        }

        let work_parent = self.work_repo.parent().expect("work_repo has parent");
        self.git(
            work_parent,
            &[
                "clone",
                &self.bare_repo.to_string_lossy(),
                &self.work_repo.to_string_lossy(),
            ],
        );
        // Ensure unborn clone defaults to `main` matching the bare repo.
        self.git(
            &self.work_repo,
            &["symbolic-ref", "HEAD", "refs/heads/main"],
        );

        std::fs::create_dir_all(self.work_repo.join("src")).expect("create src dir");
        let sample = (1..=12)
            .map(|i| format!("pub fn step_{i}() -> u32 {{ {i} }}"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(self.work_repo.join("src/lib.rs"), sample).expect("write src/lib.rs");

        self.git(&self.work_repo, &["add", "src/lib.rs"]);
        self.git(&self.work_repo, &["commit", "-m", "initial commit"]);
        self.git(&self.work_repo, &["push", "origin", "main"]);
    }

    pub fn write_executable_script(&self, name: &str, contents: &str) -> PathBuf {
        let path = self.tmp_dir.join(name);
        std::fs::write(&path, contents).expect("write executable script");
        set_executable(&path);
        path
    }
}

#[cfg(unix)]
fn set_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path).expect("stat script").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).expect("chmod script");
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) {}
