#![cfg(unix)]

mod common;

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use common::{LoredClient, lored_bin, quote_shell_arg, set_executable};
use tempfile::TempDir;

const HOST_KEY_1: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";
const HOST_KEY_2: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";
const UNRELATED_KEY: &str = "AAAAC3NzaC1lZDI1NTE5AAAAICCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC";

fn stdout_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn file_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

fn assert_no_bak_or_tmp_files(dir: &Path) {
    if !dir.is_dir() {
        return;
    }
    for entry in fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.ends_with(".bak") && !name.starts_with(".lore-tmp."),
            "unexpected backup/temp file in {}: {name}",
            dir.display()
        );
    }
}

fn make_bare_repo(path: &Path) {
    fs::create_dir_all(path).unwrap();
    let out = Command::new("git")
        .args(["init", "--bare", "-b", "main"])
        .arg(path)
        .output()
        .expect("git init --bare");
    assert!(
        out.status.success(),
        "git init --bare failed: {}",
        stderr_str(&out)
    );
}

fn write_mock_keyscan(dir: &Path, key_data: &str) -> PathBuf {
    let script = dir.join("mock-keyscan.sh");
    let body = format!(
        "#!/bin/sh\n\
         PORT=22\n\
         HOST=''\n\
         while [ $# -gt 0 ]; do\n\
           case \"$1\" in\n\
             -p) PORT=\"$2\"; shift 2 ;;\n\
             -T|-t) shift 2 ;;\n\
             *) HOST=\"$1\"; shift ;;\n\
           esac\n\
         done\n\
         printf '# %s:%s SSH-2.0-OpenSSH_mock\\n' \"$HOST\" \"$PORT\"\n\
         if [ \"$PORT\" = '22' ]; then\n\
           printf '%s ssh-ed25519 {key_data}\\n' \"$HOST\"\n\
         else\n\
           printf '[%s]:%s ssh-ed25519 {key_data}\\n' \"$HOST\" \"$PORT\"\n\
         fi\n"
    );
    fs::write(&script, body).unwrap();
    set_executable(&script);
    script
}

fn run_hook_cli(
    home: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
    stdin_data: Option<&str>,
) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_lore-hook"));
    cmd.env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin")),
        )
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(if stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn lore-hook");
    if let Some(data) = stdin_data {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(data.as_bytes())
            .unwrap();
    }
    child.wait_with_output().expect("wait lore-hook")
}

fn run_lored_cmd(args: &[&str], stdin_data: Option<&str>) -> Output {
    let mut cmd = Command::new(lored_bin());
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(if stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    let mut child = cmd.spawn().expect("spawn lored");
    if let Some(data) = stdin_data {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(data.as_bytes())
            .unwrap();
    }
    child.wait_with_output().expect("wait lored")
}

fn extract_pubkey_from_init_output(out: &str) -> String {
    let mut after_header = false;
    for line in out.lines() {
        let trimmed = line.trim();
        if trimmed == "Public key:" {
            after_header = true;
            continue;
        }
        if after_header && trimmed.starts_with("ssh-ed25519 ") {
            return trimmed.to_string();
        }
    }
    panic!("failed to find public key in init output:\n{out}");
}

#[test]
fn scenario_1_system_full_lifecycle_and_lored_cross_check() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let key_dir = tmp.path().join("etc-lore-hook");
    let identity = key_dir.join("id_ed25519");
    let pub_path = key_dir.join("id_ed25519.pub");
    let ssh_dir = tmp.path().join("git-ssh");
    let kh = ssh_dir.join("known_hosts");
    let bare = tmp.path().join("billing.git");
    make_bare_repo(&bare);
    let db = tmp.path().join("lore.db");
    let ak = tmp.path().join("lore-vps-ssh").join("authorized_keys");
    let mock_keyscan = write_mock_keyscan(tmp.path(), HOST_KEY_1);
    let keyscan_env = quote_shell_arg(&mock_keyscan.to_string_lossy());

    // Pre-seed an unrelated known_hosts entry without a trailing newline.
    fs::create_dir_all(&ssh_dir).unwrap();
    fs::write(
        &kh,
        format!("# ops comment\ngithub.com ssh-ed25519 {UNRELATED_KEY}"),
    )
    .unwrap();

    // 1. init --dry-run does not touch disk.
    let dry = run_hook_cli(
        &home,
        &[
            "init",
            "--layout",
            "system",
            "--host",
            "lore@lore-vps.example.com",
            "--identity",
            identity.to_str().unwrap(),
            "--known-hosts",
            kh.to_str().unwrap(),
            "--lore-db",
            db.to_str().unwrap(),
            "--dry-run",
        ],
        &[("LORE_HOOK_KEYSCAN_CMD", &keyscan_env)],
        None,
    );
    assert!(dry.status.success(), "{}", stderr_str(&dry));
    let dry_out = stdout_str(&dry);
    assert!(dry_out.contains("DRY RUN"));
    assert!(dry_out.contains("lore:managed:v1 kind=known-hosts host=lore-vps.example.com"));
    assert!(!identity.exists());
    assert!(
        !fs::read_to_string(&kh)
            .unwrap()
            .contains("lore-vps.example.com")
    );

    // 2. Apply init.
    let apply = run_hook_cli(
        &home,
        &[
            "init",
            "--layout",
            "system",
            "--host",
            "lore@lore-vps.example.com",
            "--identity",
            identity.to_str().unwrap(),
            "--known-hosts",
            kh.to_str().unwrap(),
            "--lore-db",
            db.to_str().unwrap(),
        ],
        &[("LORE_HOOK_KEYSCAN_CMD", &keyscan_env)],
        None,
    );
    assert!(apply.status.success(), "{}", stderr_str(&apply));
    let apply_out = stdout_str(&apply);
    assert!(apply_out.contains("lored key add-hook --db "));
    assert!(apply_out.contains("--label git-vps --pubkey-stdin"));
    assert_eq!(file_mode(&key_dir), 0o700);
    assert_eq!(file_mode(&identity), 0o600);
    assert_eq!(file_mode(&pub_path), 0o644);
    assert_eq!(file_mode(&ssh_dir), 0o700);
    assert_eq!(file_mode(&kh), 0o644);
    assert_no_bak_or_tmp_files(&key_dir);
    assert_no_bak_or_tmp_files(&ssh_dir);

    // 3. Cross-verify Slice 1 + Slice 2: pipe printed pubkey directly into real `lored key add-hook`.
    let pubkey = extract_pubkey_from_init_output(&apply_out);
    let add_hook = run_lored_cmd(
        &[
            "--db",
            db.to_str().unwrap(),
            "key",
            "add-hook",
            "--label",
            "git-vps",
            "--pubkey-stdin",
            "--authorized-keys",
            ak.to_str().unwrap(),
        ],
        Some(&format!("{pubkey}\n")),
    );
    assert!(add_hook.status.success(), "{}", stderr_str(&add_hook));

    // 4. Idempotent re-run of init.
    let rerun = run_hook_cli(
        &home,
        &[
            "init",
            "--layout",
            "system",
            "--host",
            "lore@lore-vps.example.com",
            "--identity",
            identity.to_str().unwrap(),
            "--known-hosts",
            kh.to_str().unwrap(),
            "--lore-db",
            db.to_str().unwrap(),
        ],
        &[("LORE_HOOK_KEYSCAN_CMD", &keyscan_env)],
        None,
    );
    assert!(rerun.status.success(), "{}", stderr_str(&rerun));
    let kh_text = fs::read_to_string(&kh).unwrap();
    assert_eq!(
        kh_text
            .lines()
            .filter(|l| l.contains("host=lore-vps.example.com"))
            .count(),
        1
    );

    // 5. install-hook --dry-run, apply, and idempotent re-run.
    let hook_dry = run_hook_cli(
        &home,
        &[
            "install-hook",
            "--layout",
            "system",
            "--host",
            "lore@lore-vps.example.com",
            "--hook-bin",
            env!("CARGO_BIN_EXE_lore-hook"),
            "--identity",
            identity.to_str().unwrap(),
            "--dry-run",
            bare.to_str().unwrap(),
        ],
        &[],
        None,
    );
    assert!(hook_dry.status.success(), "{}", stderr_str(&hook_dry));
    assert!(stdout_str(&hook_dry).contains("DRY RUN"));
    let hook_path = bare.join("hooks/post-receive");
    assert!(!hook_path.exists());

    let hook_apply = run_hook_cli(
        &home,
        &[
            "install-hook",
            "--layout",
            "system",
            "--host",
            "lore@lore-vps.example.com",
            "--hook-bin",
            env!("CARGO_BIN_EXE_lore-hook"),
            "--identity",
            identity.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
        &[],
        None,
    );
    assert!(hook_apply.status.success(), "{}", stderr_str(&hook_apply));
    assert_eq!(file_mode(&hook_path), 0o755);
    let hook_content = fs::read_to_string(&hook_path).unwrap();
    assert!(
        hook_content.contains("lore:managed:v1 kind=post-receive tool=lore-hook layout=system")
    );
    assert!(hook_content.contains(&format!("--identity {}", identity.display())));
    assert!(!hook_content.contains("--ssh-config"));

    // 6. Initialize DB via LoredClient (0 items), then run doctor --check-connectivity.
    let client = LoredClient::connect(&db, "alice");
    client.finish();
    let local_cmd = format!(
        "{} ingest-push --db {}",
        quote_shell_arg(&lored_bin().to_string_lossy()),
        quote_shell_arg(&db.to_string_lossy())
    );
    let doctor = run_hook_cli(
        &home,
        &[
            "doctor",
            "--layout",
            "system",
            "--host",
            "lore@lore-vps.example.com",
            "--identity",
            identity.to_str().unwrap(),
            "--known-hosts",
            kh.to_str().unwrap(),
            "--check-connectivity",
            bare.to_str().unwrap(),
        ],
        &[("LORE_HOOK_LOCAL_CMD", &local_cmd)],
        None,
    );
    assert!(
        doctor.status.success(),
        "doctor failed:\nstdout={}\nstderr={}",
        stdout_str(&doctor),
        stderr_str(&doctor)
    );
    let doc_out = stdout_str(&doctor);
    assert!(doc_out.contains("[PASS] connectivity"));
    assert!(doc_out.contains("0 writes"));
    assert!(doc_out.contains("0 failed"));

    // 7. Surgical uninstall-hook and uninstall preserve unrelated known_hosts entries.
    let uh = run_hook_cli(
        &home,
        &["uninstall-hook", bare.to_str().unwrap()],
        &[],
        None,
    );
    assert!(uh.status.success(), "{}", stderr_str(&uh));
    assert!(!hook_path.exists());

    let un = run_hook_cli(
        &home,
        &[
            "uninstall",
            "--layout",
            "system",
            "--host",
            "lore@lore-vps.example.com",
            "--identity",
            identity.to_str().unwrap(),
            "--known-hosts",
            kh.to_str().unwrap(),
            "--label",
            "git-vps",
        ],
        &[],
        None,
    );
    assert!(un.status.success(), "{}", stderr_str(&un));
    let un_out = stdout_str(&un);
    assert!(un_out.contains("lored key remove --hook git-vps"));
    assert!(!identity.exists());
    assert!(!pub_path.exists());
    let kh_after = fs::read_to_string(&kh).unwrap();
    assert!(kh_after.contains("# ops comment"));
    assert!(kh_after.contains(&format!("github.com ssh-ed25519 {UNRELATED_KEY}")));
    assert!(!kh_after.contains("lore-vps.example.com"));
    assert_eq!(file_mode(&kh), 0o644);
    assert_no_bak_or_tmp_files(&key_dir);
    assert_no_bak_or_tmp_files(&ssh_dir);
}

#[test]
fn scenario_2_user_layout_uses_home_paths() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let local_bin = home.join(".local/bin");
    fs::create_dir_all(&local_bin).unwrap();
    let installed_hook = local_bin.join("lore-hook");
    fs::copy(env!("CARGO_BIN_EXE_lore-hook"), &installed_hook).unwrap();
    set_executable(&installed_hook);

    let bare = tmp.path().join("app.git");
    make_bare_repo(&bare);
    let mock_keyscan = write_mock_keyscan(tmp.path(), HOST_KEY_1);
    let keyscan_env = quote_shell_arg(&mock_keyscan.to_string_lossy());

    let init = run_hook_cli(
        &home,
        &[
            "init",
            "--layout",
            "user",
            "--host",
            "lore@lore-vps.example.com",
        ],
        &[("LORE_HOOK_KEYSCAN_CMD", &keyscan_env)],
        None,
    );
    assert!(init.status.success(), "{}", stderr_str(&init));
    assert_eq!(file_mode(&home.join(".ssh")), 0o700);
    assert_eq!(file_mode(&home.join(".ssh/lore_hook_ed25519")), 0o600);
    assert_eq!(file_mode(&home.join(".ssh/known_hosts")), 0o644);

    let ih = run_hook_cli(
        &home,
        &[
            "install-hook",
            "--layout",
            "user",
            "--host",
            "lore@lore-vps.example.com",
            bare.to_str().unwrap(),
        ],
        &[],
        None,
    );
    assert!(ih.status.success(), "{}", stderr_str(&ih));
    let hook_content = fs::read_to_string(bare.join("hooks/post-receive")).unwrap();
    assert!(hook_content.contains("exec \"$HOME/.local/bin/lore-hook\" \\"));
    assert!(hook_content.contains("--identity \"$HOME/.ssh/lore_hook_ed25519\""));

    let doc = run_hook_cli(
        &home,
        &[
            "doctor",
            "--layout",
            "user",
            "--host",
            "lore@lore-vps.example.com",
            bare.to_str().unwrap(),
        ],
        &[],
        None,
    );
    assert!(doc.status.success(), "{}", stdout_str(&doc));
}

#[test]
fn scenario_3a_shared_home_two_step_isolation_ssh_config_and_doctor() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("shared-home");
    fs::create_dir_all(&home).unwrap();
    let local_bin = home.join(".local/bin");
    fs::create_dir_all(&local_bin).unwrap();
    let installed_hook = local_bin.join("lore-hook");
    fs::copy(env!("CARGO_BIN_EXE_lore-hook"), &installed_hook).unwrap();
    set_executable(&installed_hook);

    let bare = tmp.path().join("team.git");
    make_bare_repo(&bare);
    let _ = Command::new("git")
        .arg("--git-dir")
        .arg(&bare)
        .args(["config", "core.sharedRepository", "group"])
        .status()
        .unwrap();

    let mock_keyscan = write_mock_keyscan(tmp.path(), HOST_KEY_1);
    let keyscan_env = quote_shell_arg(&mock_keyscan.to_string_lossy());

    // Step 1: --shared-only creates 1775 keys dir, 0755 .ssh, 0644 known_hosts, no key.
    let s1 = run_hook_cli(
        &home,
        &[
            "init",
            "--layout",
            "shared-home",
            "--host",
            "lore@lore-vps.example.com",
            "--shared-only",
        ],
        &[("LORE_HOOK_KEYSCAN_CMD", &keyscan_env)],
        None,
    );
    assert!(s1.status.success(), "{}", stderr_str(&s1));
    let keys_dir = home.join(".lore-hook/keys");
    assert_eq!(file_mode(&keys_dir), 0o1775);
    assert_eq!(file_mode(&home.join(".ssh")), 0o755);
    assert_eq!(file_mode(&home.join(".ssh/known_hosts")), 0o644);
    assert!(fs::read_dir(&keys_dir).unwrap().next().is_none());

    // Seed another teammate's key inside the shared directory.
    let other_key = keys_dir.join("teammate.ed25519");
    let other_pub = keys_dir.join("teammate.ed25519.pub");
    fs::write(&other_key, "other-priv\n").unwrap();
    fs::write(
        &other_pub,
        format!("ssh-ed25519 {UNRELATED_KEY} teammate\n"),
    )
    .unwrap();

    // Step 2: --user-only creates only current user's 0600 key.
    let s2 = run_hook_cli(
        &home,
        &[
            "init",
            "--layout",
            "shared-home",
            "--host",
            "lore@lore-vps.example.com",
            "--user-only",
        ],
        &[],
        None,
    );
    assert!(s2.status.success(), "{}", stderr_str(&s2));
    assert!(stdout_str(&s2).contains("verified"));
    assert!(other_key.exists());

    // Find current user's generated key.
    let my_user = lore_hook::setup::current_username().unwrap();
    let my_key = keys_dir.join(format!("{my_user}.ed25519"));
    assert_eq!(file_mode(&my_key), 0o600);

    // install-hook defaults to --ssh-config /dev/null.
    let ih = run_hook_cli(
        &home,
        &[
            "install-hook",
            "--layout",
            "shared-home",
            "--host",
            "lore@lore-vps.example.com",
            bare.to_str().unwrap(),
        ],
        &[],
        None,
    );
    assert!(ih.status.success(), "{}", stderr_str(&ih));
    let hook_text = fs::read_to_string(bare.join("hooks/post-receive")).unwrap();
    assert!(hook_text.contains("USER_NAME=\"$(id -un)\""));
    assert!(hook_text.contains("--identity \"$HOME/.lore-hook/keys/${USER_NAME}.ed25519\""));
    assert!(hook_text.contains("--ssh-config /dev/null"));

    // --per-user-ssh-config emits per-user config path.
    let ih_per_user = run_hook_cli(
        &home,
        &[
            "install-hook",
            "--layout",
            "shared-home",
            "--host",
            "lore@lore-vps.example.com",
            "--per-user-ssh-config",
            bare.to_str().unwrap(),
        ],
        &[],
        None,
    );
    assert!(ih_per_user.status.success(), "{}", stderr_str(&ih_per_user));
    let per_user_text = fs::read_to_string(bare.join("hooks/post-receive")).unwrap();
    assert!(per_user_text.contains("--ssh-config \"$HOME/.lore-hook/ssh-config.${USER_NAME}\""));

    // Healthy doctor passes.
    let doc_ok = run_hook_cli(
        &home,
        &[
            "doctor",
            "--layout",
            "shared-home",
            "--host",
            "lore@lore-vps.example.com",
            bare.to_str().unwrap(),
        ],
        &[],
        None,
    );
    assert!(doc_ok.status.success(), "{}", stdout_str(&doc_ok));

    // Shared ~/.ssh/config emits warning in shared-home when no --ssh-config given.
    fs::write(home.join(".ssh/config"), "Host *\n  BatchMode yes\n").unwrap();
    lore_hook::setup::fs_tx::set_mode(&home.join(".ssh/config"), 0o600).unwrap();
    let doc_warn = run_hook_cli(
        &home,
        &[
            "doctor",
            "--layout",
            "shared-home",
            "--host",
            "lore@lore-vps.example.com",
        ],
        &[],
        None,
    );
    assert!(doc_warn.status.success());
    assert!(stdout_str(&doc_warn).contains("[WARN] ssh-config"));

    // Removing sticky bit fails doctor.
    lore_hook::setup::fs_tx::set_mode(&keys_dir, 0o775).unwrap();
    let doc_bad = run_hook_cli(
        &home,
        &[
            "doctor",
            "--layout",
            "shared-home",
            "--host",
            "lore@lore-vps.example.com",
        ],
        &[],
        None,
    );
    assert!(!doc_bad.status.success());
    assert!(stdout_str(&doc_bad).contains("[FAIL] identity-dir"));
    lore_hook::setup::fs_tx::set_mode(&keys_dir, 0o1775).unwrap();

    // uninstall --user-only removes only current user's key, keeping teammate's key and known_hosts.
    let un = run_hook_cli(
        &home,
        &["uninstall", "--layout", "shared-home", "--user-only"],
        &[],
        None,
    );
    assert!(un.status.success(), "{}", stderr_str(&un));
    assert!(!my_key.exists());
    assert!(other_key.exists());
    assert!(home.join(".ssh/known_hosts").exists());
}

#[test]
fn scenario_3b_separate_home_requires_shared_hook_bin() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("alice-home");
    fs::create_dir_all(&home).unwrap();
    let shared_bin_dir = tmp.path().join("opt/team/bin");
    fs::create_dir_all(&shared_bin_dir).unwrap();
    let shared_bin = shared_bin_dir.join("lore-hook");
    fs::copy(env!("CARGO_BIN_EXE_lore-hook"), &shared_bin).unwrap();
    set_executable(&shared_bin);

    let bare = tmp.path().join("shared.git");
    make_bare_repo(&bare);
    let _ = Command::new("git")
        .arg("--git-dir")
        .arg(&bare)
        .args(["config", "core.sharedRepository", "group"])
        .status()
        .unwrap();

    let mock_keyscan = write_mock_keyscan(tmp.path(), HOST_KEY_1);
    let keyscan_env = quote_shell_arg(&mock_keyscan.to_string_lossy());

    let init = run_hook_cli(
        &home,
        &[
            "init",
            "--layout",
            "separate-home",
            "--host",
            "lore@lore-vps.example.com",
        ],
        &[("LORE_HOOK_KEYSCAN_CMD", &keyscan_env)],
        None,
    );
    assert!(init.status.success(), "{}", stderr_str(&init));

    // Rejects $HOME/... hook-bin.
    let bad = run_hook_cli(
        &home,
        &[
            "install-hook",
            "--layout",
            "separate-home",
            "--host",
            "lore@lore-vps.example.com",
            "--hook-bin",
            "$HOME/.local/bin/lore-hook",
            bare.to_str().unwrap(),
        ],
        &[],
        None,
    );
    assert!(!bad.status.success());

    // Accepts shared absolute path outside $HOME.
    let ok = run_hook_cli(
        &home,
        &[
            "install-hook",
            "--layout",
            "separate-home",
            "--host",
            "lore@lore-vps.example.com",
            "--hook-bin",
            shared_bin.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
        &[],
        None,
    );
    assert!(ok.status.success(), "{}", stderr_str(&ok));
    let hook_text = fs::read_to_string(bare.join("hooks/post-receive")).unwrap();
    assert!(hook_text.contains(&format!("exec {} \\", shared_bin.display())));
    assert!(hook_text.contains("--identity \"$HOME/.ssh/lore_hook_ed25519\""));
    assert!(!hook_text.contains("--ssh-config"));

    let doc = run_hook_cli(
        &home,
        &[
            "doctor",
            "--layout",
            "separate-home",
            "--host",
            "lore@lore-vps.example.com",
            bare.to_str().unwrap(),
        ],
        &[],
        None,
    );
    assert!(doc.status.success(), "{}", stdout_str(&doc));
}

#[test]
fn hooks_refuse_custom_lored_and_tampered_and_support_all_repos() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let repos_dir = tmp.path().join("repos");
    let r1 = repos_dir.join("alpha.git");
    let r2 = repos_dir.join("beta.git");
    make_bare_repo(&r1);
    make_bare_repo(&r2);

    // Custom hook blocks install and uninstall without --force.
    let custom_hook = r1.join("hooks/post-receive");
    fs::write(&custom_hook, "#!/bin/sh\necho custom\n").unwrap();
    set_executable(&custom_hook);

    let refused = run_hook_cli(
        &home,
        &[
            "install-hook",
            "--layout",
            "system",
            "--host",
            "lore@lore-vps.example.com",
            "--all",
            "--repos-dir",
            repos_dir.to_str().unwrap(),
        ],
        &[],
        None,
    );
    assert!(!refused.status.success());
    assert!(stderr_str(&refused).contains("INPUT=\"$(cat)\""));
    assert!(!r2.join("hooks/post-receive").exists());

    // --force installs into both repos.
    let forced = run_hook_cli(
        &home,
        &[
            "install-hook",
            "--layout",
            "system",
            "--host",
            "lore@lore-vps.example.com",
            "--all",
            "--repos-dir",
            repos_dir.to_str().unwrap(),
            "--force",
        ],
        &[],
        None,
    );
    assert!(forced.status.success(), "{}", stderr_str(&forced));
    assert!(r2.join("hooks/post-receive").exists());

    // Tampered hook blocks uninstall without --force.
    let edited = format!(
        "{}\necho tampered\n",
        fs::read_to_string(&custom_hook).unwrap()
    );
    fs::write(&custom_hook, edited).unwrap();
    let u_refused = run_hook_cli(
        &home,
        &[
            "uninstall-hook",
            "--all",
            "--repos-dir",
            repos_dir.to_str().unwrap(),
        ],
        &[],
        None,
    );
    assert!(!u_refused.status.success());
    assert!(stderr_str(&u_refused).contains("checksum mismatch"));
    assert!(r2.join("hooks/post-receive").exists());

    // lored-managed hook also blocks install/uninstall without --force.
    fs::write(
        r2.join("hooks/post-receive"),
        "#!/bin/sh\n# lore:managed:v1 kind=post-receive\nexec /usr/local/bin/lored ingest-hook\n",
    )
    .unwrap();
    let lored_refused = run_hook_cli(&home, &["uninstall-hook", r2.to_str().unwrap()], &[], None);
    assert!(!lored_refused.status.success());
    assert!(stderr_str(&lored_refused).contains("lored-managed"));
}

#[test]
fn non_default_port_mitm_conflict_and_connectivity_probe_variants() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let db = tmp.path().join("lore.db");
    let client = LoredClient::connect(&db, "alice");
    client.finish();

    let keyscan_1 = write_mock_keyscan(tmp.path(), HOST_KEY_1);
    let ks1 = quote_shell_arg(&keyscan_1.to_string_lossy());
    let keyscan_2_dir = tmp.path().join("ks2");
    fs::create_dir_all(&keyscan_2_dir).unwrap();
    let keyscan_2 = write_mock_keyscan(&keyscan_2_dir, HOST_KEY_2);
    let ks2 = quote_shell_arg(&keyscan_2.to_string_lossy());

    // Non-22 port pins [host]:2222.
    let init = run_hook_cli(
        &home,
        &[
            "init",
            "--layout",
            "user",
            "--host",
            "lore@lore-vps.example.com",
            "--port",
            "2222",
        ],
        &[("LORE_HOOK_KEYSCAN_CMD", &ks1)],
        None,
    );
    assert!(init.status.success(), "{}", stderr_str(&init));
    let kh = home.join(".ssh/known_hosts");
    assert!(
        fs::read_to_string(&kh)
            .unwrap()
            .contains("[lore-vps.example.com]:2222 ssh-ed25519")
    );

    // Conflicting host key fails (MITM protection).
    let conflict = run_hook_cli(
        &home,
        &[
            "init",
            "--layout",
            "user",
            "--host",
            "lore@lore-vps.example.com",
            "--port",
            "2222",
        ],
        &[("LORE_HOOK_KEYSCAN_CMD", &ks2)],
        None,
    );
    assert!(!conflict.status.success());
    assert!(stderr_str(&conflict).contains("conflicting SSH host key"));

    // Repo-pinned connectivity checks.
    let pinned_cmd = format!(
        "{} ingest-push --db {} --repo billing",
        quote_shell_arg(&lored_bin().to_string_lossy()),
        quote_shell_arg(&db.to_string_lossy())
    );
    let ok_pinned = run_hook_cli(
        &home,
        &[
            "doctor",
            "--layout",
            "user",
            "--host",
            "lore@lore-vps.example.com",
            "--port",
            "2222",
            "--repo",
            "billing",
            "--check-connectivity",
        ],
        &[("LORE_HOOK_LOCAL_CMD", &pinned_cmd)],
        None,
    );
    assert!(ok_pinned.status.success(), "{}", stdout_str(&ok_pinned));

    let bad_pinned = run_hook_cli(
        &home,
        &[
            "doctor",
            "--layout",
            "user",
            "--host",
            "lore@lore-vps.example.com",
            "--port",
            "2222",
            "--repo",
            "other",
            "--check-connectivity",
        ],
        &[("LORE_HOOK_LOCAL_CMD", &pinned_cmd)],
        None,
    );
    assert!(!bad_pinned.status.success());
    assert!(stdout_str(&bad_pinned).contains("[FAIL] connectivity"));

    let synthetic_pinned = run_hook_cli(
        &home,
        &[
            "doctor",
            "--layout",
            "user",
            "--host",
            "lore@lore-vps.example.com",
            "--port",
            "2222",
            "--check-connectivity",
        ],
        &[("LORE_HOOK_LOCAL_CMD", &pinned_cmd)],
        None,
    );
    assert!(
        synthetic_pinned.status.success(),
        "{}",
        stdout_str(&synthetic_pinned)
    );
    assert!(stdout_str(&synthetic_pinned).contains("repo-pinned"));

    // Protocol mismatch fails connectivity check.
    let mismatch = run_hook_cli(
        &home,
        &[
            "doctor",
            "--layout",
            "user",
            "--host",
            "lore@lore-vps.example.com",
            "--port",
            "2222",
            "--check-connectivity",
        ],
        &[(
            "LORE_HOOK_LOCAL_CMD",
            r#"sh -c 'read -r _ && printf "{\"type\":\"error\",\"code\":\"version_mismatch\",\"message\":\"client=1, server=2\"}\n"'"#,
        )],
        None,
    );
    assert!(!mismatch.status.success());
    assert!(stdout_str(&mismatch).contains("version mismatch"));

    // Failing command fails connectivity check.
    let broken = run_hook_cli(
        &home,
        &[
            "doctor",
            "--layout",
            "user",
            "--host",
            "lore@lore-vps.example.com",
            "--port",
            "2222",
            "--check-connectivity",
        ],
        &[(
            "LORE_HOOK_LOCAL_CMD",
            "sh -c 'echo auth failed >&2; exit 255'",
        )],
        None,
    );
    assert!(!broken.status.success());
    assert!(stdout_str(&broken).contains("auth failed"));

    // Surgical uninstall removes [host]:2222 entry.
    let un = run_hook_cli(
        &home,
        &[
            "uninstall",
            "--layout",
            "user",
            "--host",
            "lore@lore-vps.example.com",
            "--port",
            "2222",
        ],
        &[],
        None,
    );
    assert!(un.status.success(), "{}", stderr_str(&un));
    assert!(!fs::read_to_string(&kh).unwrap().contains("2222"));
}

#[test]
fn exit_code_boundary_preserves_default_zero_and_fails_admin_errors() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();

    // Default post-receive mode exits 0 even on clap parse errors.
    let default_bad = run_hook_cli(&home, &["--connect-timeout", "nope"], &[], None);
    assert!(default_bad.status.success());
    assert!(stderr_str(&default_bad).contains("lore-hook: warning:"));

    // Admin subcommand exits non-zero on clap parse errors.
    let admin_bad = run_hook_cli(&home, &["init", "--unknown-flag"], &[], None);
    assert!(!admin_bad.status.success());

    // Top-level CLI flag before admin subcommand exits non-zero.
    let stray = run_hook_cli(&home, &["--host", "lore@example.com", "doctor"], &[], None);
    assert!(!stray.status.success());
    assert!(stderr_str(&stray).contains("before a subcommand"));

    // Environment variable LORE_HOOK_HOST does NOT break admin subcommands.
    let env_ok = run_hook_cli(
        &home,
        &["doctor"],
        &[("LORE_HOOK_HOST", "lore@lore-vps.example.com")],
        None,
    );
    assert!(!stderr_str(&env_ok).contains("before a subcommand"));
}
