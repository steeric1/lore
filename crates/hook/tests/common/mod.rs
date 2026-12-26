#![allow(dead_code)]

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};
use std::sync::OnceLock;

use lore_protocol::{
    ItemKind, ItemStatus, PROTOCOL_VERSION, Request, RequestEnvelope, Response, ResponseEnvelope,
    ThreadDetail, decode_ndjson_line, encode_ndjson_line,
};
use tempfile::TempDir;

/// Builds (if needed) and returns the path to the locally compiled `lored` binary
/// matching the active Cargo profile of `lore-hook`.
pub fn lored_bin() -> &'static Path {
    static LORED_BIN: OnceLock<PathBuf> = OnceLock::new();
    LORED_BIN
        .get_or_init(|| {
            let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
            let workspace_root = manifest_dir
                .parent()
                .and_then(Path::parent)
                .expect("lore-hook manifest lives under <workspace>/crates/hook");
            let cargo_manifest = workspace_root.join("Cargo.toml");
            let cargo_bin =
                std::env::var_os("CARGO").unwrap_or_else(|| OsString::from(env!("CARGO")));

            let hook_exe = Path::new(env!("CARGO_BIN_EXE_lore-hook"));
            let profile_dir = hook_exe
                .parent()
                .expect("lore-hook binary should have parent dir");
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

#[cfg(unix)]
pub fn set_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path).expect("stat script").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).expect("chmod script");
}

/// Minimal NDJSON client speaking `lore-protocol` directly to `lored serve`.
pub struct LoredClient {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_req_id: u64,
}

impl LoredClient {
    pub fn connect(db_path: &Path, user: &str) -> Self {
        let mut child = Command::new(lored_bin())
            .args(["serve", "--db"])
            .arg(db_path)
            .args(["--user", user])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn lored serve");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        let mut client = Self {
            child,
            stdin: Some(stdin),
            stdout,
            next_req_id: 1,
        };
        let resp = client.call(Request::Hello {
            protocol_version: PROTOCOL_VERSION,
        });
        assert!(matches!(resp, Response::HelloOk { .. }), "got {resp:?}");
        client
    }

    pub fn call(&mut self, payload: Request) -> Response {
        let req_id = self.next_req_id;
        self.next_req_id += 1;
        let line = encode_ndjson_line(&RequestEnvelope::new(req_id, payload)).unwrap();
        let stdin = self.stdin.as_mut().expect("stdin open");
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.flush().unwrap();

        let mut resp_line = String::new();
        let n = self.stdout.read_line(&mut resp_line).unwrap();
        assert!(n > 0, "lored closed stdout unexpectedly");
        let env: ResponseEnvelope = decode_ndjson_line(&resp_line).unwrap();
        assert_eq!(env.req_id, req_id);
        env.payload
    }

    pub fn create_issue(&mut self, repo: &str, title: &str) -> ThreadDetail {
        match self.call(Request::CreateItem {
            repo: repo.to_string(),
            kind: ItemKind::Issue,
            title: title.to_string(),
            body: "body".to_string(),
            branch: Some("main".to_string()),
            commit_sha: None,
            tags: vec![],
            code_refs: vec![],
        }) {
            Response::ItemDetail { detail } => detail,
            other => panic!("expected ItemDetail, got {other:?}"),
        }
    }

    pub fn get_item(&mut self, id: i64) -> ThreadDetail {
        match self.call(Request::GetItem { id }) {
            Response::ItemDetail { detail } => detail,
            other => panic!("expected ItemDetail, got {other:?}"),
        }
    }

    pub fn set_status(&mut self, id: i64, status: ItemStatus) -> ThreadDetail {
        match self.call(Request::SetItemStatus { id, status }) {
            Response::ItemDetail { detail } => detail,
            other => panic!("expected ItemDetail, got {other:?}"),
        }
    }

    pub fn finish(mut self) {
        drop(self.stdin.take());
        let output = self.child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "lored exited non-zero: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// Isolated temporary workspace with a bare Git repository, working clone, and SQLite DB.
pub struct HookEnv {
    _root: TempDir,
    pub root_dir: PathBuf,
    pub home_dir: PathBuf,
    pub db_path: PathBuf,
    pub bare_repo: PathBuf,
    pub work_repo: PathBuf,
    pub repo_name: String,
}

impl HookEnv {
    pub fn new(repo_name: &str) -> Self {
        let root = TempDir::new().expect("create tempdir");
        let root_dir = root.path().to_path_buf();
        let home_dir = root_dir.join("home");
        let bare_repo = root_dir.join(format!("{repo_name}.git"));
        let work_repo = root_dir.join(repo_name);
        let db_path = root_dir.join("lore.db");

        std::fs::create_dir_all(&home_dir).unwrap();
        std::fs::create_dir_all(&bare_repo).unwrap();
        std::fs::create_dir_all(&work_repo).unwrap();

        Self {
            _root: root,
            root_dir,
            home_dir,
            db_path,
            bare_repo,
            work_repo,
            repo_name: repo_name.to_string(),
        }
    }

    pub fn base_env(&self) -> Vec<(&'static str, OsString)> {
        vec![
            (
                "PATH",
                std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin")),
            ),
            ("HOME", self.home_dir.as_os_str().to_os_string()),
            ("GIT_AUTHOR_NAME", OsString::from("Alice Å")),
            ("GIT_AUTHOR_EMAIL", OsString::from("alice@example.test")),
            ("GIT_COMMITTER_NAME", OsString::from("Alice Å")),
            ("GIT_COMMITTER_EMAIL", OsString::from("alice@example.test")),
            ("GIT_CONFIG_NOSYSTEM", OsString::from("1")),
        ]
    }

    pub fn local_ingest_cmd(&self, extra_args: &str) -> String {
        let lored = quote_shell_arg(&lored_bin().to_string_lossy());
        let db = quote_shell_arg(&self.db_path.to_string_lossy());
        if extra_args.is_empty() {
            format!("{lored} ingest-push --db {db}")
        } else {
            format!("{lored} ingest-push --db {db} {extra_args}")
        }
    }

    pub fn git_output(&self, dir: &Path, args: &[&str]) -> Output {
        let mut cmd = Command::new("git");
        cmd.current_dir(dir).env_clear();
        for (k, v) in self.base_env() {
            cmd.env(k, v);
        }
        cmd.args(args).output().expect("run git")
    }

    pub fn git(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.git_output(dir, args);
        assert!(
            out.status.success(),
            "git {:?} failed:\nstdout: {}\nstderr: {}",
            args,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[cfg(unix)]
    pub fn install_post_receive_hook(&self, local_cmd: &str, extra_hook_args: &str) {
        let hook_bin = quote_shell_arg(env!("CARGO_BIN_EXE_lore-hook"));
        let repo = quote_shell_arg(&self.repo_name);
        let cmd_q = quote_shell_arg(local_cmd);
        let script = format!(
            "#!/bin/sh\n\
             export LORE_HOOK_LOCAL_CMD={cmd_q}\n\
             exec {hook_bin} --repo {repo} --git-dir \"$(pwd)\" {extra_hook_args}\n"
        );
        let hook_path = self.bare_repo.join("hooks").join("post-receive");
        std::fs::write(&hook_path, script).unwrap();
        set_executable(&hook_path);
    }

    #[cfg(unix)]
    pub fn init_repo_and_initial_push(&self, local_cmd: &str) {
        self.git(&self.bare_repo, &["init", "--bare", "-b", "main"]);
        self.install_post_receive_hook(local_cmd, "");

        self.git(&self.work_repo, &["init", "-b", "main"]);
        self.git(
            &self.work_repo,
            &["remote", "add", "origin", self.bare_repo.to_str().unwrap()],
        );
        std::fs::write(self.work_repo.join("README.md"), "init\n").unwrap();
        self.git(&self.work_repo, &["add", "README.md"]);
        self.git(&self.work_repo, &["commit", "-m", "chore: initial"]);
        self.git(&self.work_repo, &["push", "-u", "origin", "main"]);
    }

    pub fn run_lore_hook(
        &self,
        local_cmd: Option<&str>,
        args: &[&str],
        stdin_data: &str,
    ) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_lore-hook"));
        cmd.current_dir(&self.bare_repo).env_clear();
        for (k, v) in self.base_env() {
            cmd.env(k, v);
        }
        if let Some(local) = local_cmd {
            cmd.env("LORE_HOOK_LOCAL_CMD", local);
        }
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn lore-hook");
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(stdin_data.as_bytes()).unwrap();
        }
        child.wait_with_output().unwrap()
    }
}
