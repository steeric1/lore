use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};

use lore_protocol::{
    ItemKind, ItemStatus, PROTOCOL_VERSION, Request, RequestEnvelope, Response, ResponseEnvelope,
    decode_ndjson_line, encode_ndjson_line,
};
use lore_server::db::Store;
use tempfile::TempDir;

const KEY_ALICE_1: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl alice@laptop";
const KEY_ALICE_2: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA alice@desktop";
const KEY_HOOK_1: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB hook-dev1";
const KEY_HOOK_2: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAICCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC hook-dev2";
const KEY_HOOK_3: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDD hook-billing";
const KEY_ADMIN: &str =
    "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEE admin@ops";

fn lored_cmd() -> Command {
    Command::new(env!("CARGO_BIN_EXE_lored"))
}

fn run_lored(args: &[&str], stdin_data: Option<&str>, envs: &[(&str, &str)]) -> Output {
    let mut cmd = lored_cmd();
    cmd.args(args)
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
    let mut child = cmd.spawn().expect("spawn lored");
    if let Some(data) = stdin_data {
        let mut stdin = child.stdin.take().expect("stdin");
        stdin.write_all(data.as_bytes()).expect("write stdin");
        drop(stdin);
    }
    child.wait_with_output().expect("wait lored")
}

fn stdout_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=Test Dev",
            "-c",
            "user.email=dev@example.com",
            "-c",
            "init.defaultBranch=main",
        ])
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {:?} failed: stdout={} stderr={}",
        args,
        stdout_str(&output),
        stderr_str(&output)
    );
    stdout_str(&output)
}

#[cfg(unix)]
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

#[test]
fn setup_key_add_dev_dry_run_apply_idempotent_legacy_and_stdin() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("lore.db");
    let repos = tmp.path().join("repos");
    fs::create_dir_all(&repos).unwrap();
    let ak = tmp.path().join(".ssh").join("authorized_keys");
    let pub1 = tmp.path().join("alice1.pub");
    fs::write(&pub1, format!("{KEY_ALICE_1}\n")).unwrap();

    // Relative --db is rejected for embedded authorized_keys commands.
    let rel = run_lored(
        &[
            "--db",
            "lore.db",
            "key",
            "add-dev",
            "--user",
            "alice",
            "--pubkey",
            pub1.to_str().unwrap(),
            "--authorized-keys",
            ak.to_str().unwrap(),
        ],
        None,
        &[],
    );
    assert!(!rel.status.success());
    assert!(stderr_str(&rel).contains("absolute"));

    // $USER is never silently inherited by `key add-dev`.
    let missing_user = run_lored(
        &[
            "--db",
            db.to_str().unwrap(),
            "key",
            "add-dev",
            "--pubkey",
            pub1.to_str().unwrap(),
            "--authorized-keys",
            ak.to_str().unwrap(),
        ],
        None,
        &[("USER", "root")],
    );
    assert!(!missing_user.status.success());

    // Stray top-level --user before non-serve subcommand is rejected cleanly.
    let stray_user = run_lored(
        &[
            "--db",
            db.to_str().unwrap(),
            "--user",
            "root",
            "key",
            "list",
            "--authorized-keys",
            ak.to_str().unwrap(),
        ],
        None,
        &[],
    );
    assert!(!stray_user.status.success());
    assert!(stderr_str(&stray_user).contains("only applies to 'serve'"));

    // Dry run modifies nothing and prints diff preview.
    let dry = run_lored(
        &[
            "--db",
            db.to_str().unwrap(),
            "--repos-dir",
            repos.to_str().unwrap(),
            "key",
            "add-dev",
            "--user",
            "alice",
            "--pubkey",
            pub1.to_str().unwrap(),
            "--authorized-keys",
            ak.to_str().unwrap(),
            "--dry-run",
        ],
        None,
        &[],
    );
    assert!(dry.status.success(), "{}", stderr_str(&dry));
    let dry_out = stdout_str(&dry);
    assert!(dry_out.contains("DRY RUN"));
    assert!(dry_out.contains("mode 0700"));
    assert!(dry_out.contains("mode 0600"));
    assert!(dry_out.contains("+restrict,command="));
    assert!(!ak.parent().unwrap().exists());

    // Apply creates .ssh (0700) and authorized_keys (0600) with explicit receipt.
    let apply = run_lored(
        &[
            "--db",
            db.to_str().unwrap(),
            "--repos-dir",
            repos.to_str().unwrap(),
            "key",
            "add-dev",
            "--user",
            "alice",
            "--pubkey",
            pub1.to_str().unwrap(),
            "--authorized-keys",
            ak.to_str().unwrap(),
        ],
        None,
        &[],
    );
    assert!(apply.status.success(), "{}", stderr_str(&apply));
    let receipt = stdout_str(&apply);
    assert!(receipt.contains("created dir"));
    assert!(receipt.contains("created file"));
    assert!(receipt.contains("--repos-dir"));
    assert!(receipt.contains("lore:managed:v1 role=dev user=alice"));
    #[cfg(unix)]
    {
        assert_eq!(file_mode(ak.parent().unwrap()), 0o700);
        assert_eq!(file_mode(&ak), 0o600);
    }

    // Re-running is an idempotent no-op.
    let rerun = run_lored(
        &[
            "--db",
            db.to_str().unwrap(),
            "--repos-dir",
            repos.to_str().unwrap(),
            "key",
            "add-dev",
            "--user",
            "alice",
            "--pubkey",
            pub1.to_str().unwrap(),
            "--authorized-keys",
            ak.to_str().unwrap(),
        ],
        None,
        &[],
    );
    assert!(rerun.status.success(), "{}", stderr_str(&rerun));
    assert!(stdout_str(&rerun).contains("No changes needed"));

    // Second key via stdin with --label and --legacy-ssh-options (no --repos-dir for split-VPS).
    let legacy = run_lored(
        &[
            "--db",
            db.to_str().unwrap(),
            "key",
            "add-dev",
            "--user",
            "alice",
            "--label",
            "desktop",
            "--pubkey-stdin",
            "--legacy-ssh-options",
            "--authorized-keys",
            ak.to_str().unwrap(),
        ],
        Some(KEY_ALICE_2),
        &[],
    );
    assert!(legacy.status.success(), "{}", stderr_str(&legacy));
    let ak_text = fs::read_to_string(&ak).unwrap();
    assert_eq!(ak_text.lines().count(), 2);
    assert!(
        ak_text
            .contains("no-port-forwarding,no-X11-forwarding,no-agent-forwarding,no-pty,command=")
    );
    assert!(ak_text.contains("lore:managed:v1 role=dev user=alice label=desktop"));
    assert_no_bak_or_tmp_files(ak.parent().unwrap());
}

#[test]
fn setup_key_scenario3_multi_hook_and_surgical_rollback() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("lore.db");
    let ssh_dir = tmp.path().join(".ssh");
    fs::create_dir_all(&ssh_dir).unwrap();
    let ak = ssh_dir.join("authorized_keys");

    // Pre-existing shared authorized_keys with comment, blank line, unmanaged entry, NO trailing newline.
    let initial = format!("# Keep this ops key\n\n{KEY_ADMIN}");
    fs::write(&ak, &initial).unwrap();

    // Add 3 independent hook keys (Scenario 3 multi-user + pinned repo).
    let r1 = run_lored(
        &[
            "--db",
            db.to_str().unwrap(),
            "key",
            "add-hook",
            "--label",
            "git-vps-dev1",
            "--pubkey-stdin",
            "--authorized-keys",
            ak.to_str().unwrap(),
        ],
        Some(KEY_HOOK_1),
        &[],
    );
    assert!(r1.status.success(), "{}", stderr_str(&r1));

    let r2 = run_lored(
        &[
            "--db",
            db.to_str().unwrap(),
            "key",
            "add-hook",
            "--label",
            "git-vps-dev2",
            "--pubkey-stdin",
            "--authorized-keys",
            ak.to_str().unwrap(),
        ],
        Some(KEY_HOOK_2),
        &[],
    );
    assert!(r2.status.success(), "{}", stderr_str(&r2));

    let r3 = run_lored(
        &[
            "--db",
            db.to_str().unwrap(),
            "key",
            "add-hook",
            "--label",
            "git-vps-billing",
            "--repo",
            "billing",
            "--pubkey-stdin",
            "--authorized-keys",
            ak.to_str().unwrap(),
        ],
        Some(KEY_HOOK_3),
        &[],
    );
    assert!(r3.status.success(), "{}", stderr_str(&r3));

    // Also add two labeled dev keys for alice.
    for (lbl, key) in [("laptop", KEY_ALICE_1), ("desktop", KEY_ALICE_2)] {
        let out = run_lored(
            &[
                "--db",
                db.to_str().unwrap(),
                "key",
                "add-dev",
                "--user",
                "alice",
                "--label",
                lbl,
                "--pubkey-stdin",
                "--authorized-keys",
                ak.to_str().unwrap(),
            ],
            Some(key),
            &[],
        );
        assert!(out.status.success(), "{}", stderr_str(&out));
    }

    // List displays all entries.
    let list = run_lored(
        &["key", "list", "--authorized-keys", ak.to_str().unwrap()],
        None,
        &[],
    );
    assert!(list.status.success(), "{}", stderr_str(&list));
    let listed = stdout_str(&list);
    assert!(listed.contains("Summary: 2 dev, 3 hook, 1 unmanaged, 0 malformed"));
    assert!(listed.contains("label=git-vps-billing repo=billing"));

    // Dry-run remove preserves disk.
    let dry_rm = run_lored(
        &[
            "key",
            "remove",
            "--hook",
            "git-vps-dev1",
            "--authorized-keys",
            ak.to_str().unwrap(),
            "--dry-run",
        ],
        None,
        &[],
    );
    assert!(dry_rm.status.success(), "{}", stderr_str(&dry_rm));
    assert!(stdout_str(&dry_rm).contains("DRY RUN"));
    assert!(fs::read_to_string(&ak).unwrap().contains("git-vps-dev1"));

    // Remove hook by --hook and another by --pubkey-stdin.
    let rm1 = run_lored(
        &[
            "key",
            "remove",
            "--hook",
            "git-vps-dev1",
            "--authorized-keys",
            ak.to_str().unwrap(),
        ],
        None,
        &[],
    );
    assert!(rm1.status.success(), "{}", stderr_str(&rm1));

    let rm3 = run_lored(
        &[
            "key",
            "remove",
            "--pubkey-stdin",
            "--authorized-keys",
            ak.to_str().unwrap(),
        ],
        Some(KEY_HOOK_3),
        &[],
    );
    assert!(rm3.status.success(), "{}", stderr_str(&rm3));

    // Removing --dev alice without --label or --all must fail.
    let ambig = run_lored(
        &[
            "key",
            "remove",
            "--dev",
            "alice",
            "--authorized-keys",
            ak.to_str().unwrap(),
        ],
        None,
        &[],
    );
    assert!(!ambig.status.success());
    assert!(stderr_str(&ambig).contains("--all"));

    // Remove only laptop, then --all removes remaining desktop.
    let rm_laptop = run_lored(
        &[
            "key",
            "remove",
            "--dev",
            "alice",
            "--label",
            "laptop",
            "--authorized-keys",
            ak.to_str().unwrap(),
        ],
        None,
        &[],
    );
    assert!(rm_laptop.status.success(), "{}", stderr_str(&rm_laptop));
    assert!(fs::read_to_string(&ak).unwrap().contains("label=desktop"));

    let rm_all = run_lored(
        &[
            "key",
            "remove",
            "--dev",
            "alice",
            "--all",
            "--authorized-keys",
            ak.to_str().unwrap(),
        ],
        None,
        &[],
    );
    assert!(rm_all.status.success(), "{}", stderr_str(&rm_all));

    // Verify surrounding comments, blank lines, unmanaged key, and git-vps-dev2 survived intact.
    let final_text = fs::read_to_string(&ak).unwrap();
    assert!(final_text.starts_with(&format!("# Keep this ops key\n\n{KEY_ADMIN}\n")));
    assert!(final_text.contains("label=git-vps-dev2"));
    assert!(!final_text.contains("git-vps-dev1"));
    assert!(!final_text.contains("git-vps-billing"));
    assert!(!final_text.contains("user=alice"));
    assert_no_bak_or_tmp_files(&ssh_dir);
}

#[test]
fn setup_key_injection_and_duplicate_unmanaged_guards() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("lore.db");
    let ssh_dir = tmp.path().join(".ssh");
    fs::create_dir_all(&ssh_dir).unwrap();
    let ak = ssh_dir.join("authorized_keys");
    fs::write(&ak, format!("{KEY_ADMIN}\n")).unwrap();

    // Injection attempts rejected.
    for bad_user in [
        "alice\"bob",
        "alice\nbob",
        "alice;id",
        "alice$(id)",
        "-alice",
    ] {
        let out = run_lored(
            &[
                "--db",
                db.to_str().unwrap(),
                "key",
                "add-dev",
                "--user",
                bad_user,
                "--pubkey-stdin",
                "--authorized-keys",
                ak.to_str().unwrap(),
            ],
            Some(KEY_ALICE_1),
            &[],
        );
        assert!(!out.status.success(), "should reject user {bad_user:?}");
    }

    // Multi-line pubkey injection rejected.
    let multi = run_lored(
        &[
            "--db",
            db.to_str().unwrap(),
            "key",
            "add-dev",
            "--user",
            "alice",
            "--pubkey-stdin",
            "--authorized-keys",
            ak.to_str().unwrap(),
        ],
        Some(&format!("{KEY_ALICE_1}\n{KEY_ALICE_2}")),
        &[],
    );
    assert!(!multi.status.success());

    // Pre-attached OpenSSH options rejected.
    let opts_inj = run_lored(
        &[
            "--db",
            db.to_str().unwrap(),
            "key",
            "add-dev",
            "--user",
            "alice",
            "--pubkey-stdin",
            "--authorized-keys",
            ak.to_str().unwrap(),
        ],
        Some(&format!("command=\"id\" {KEY_ALICE_1}")),
        &[],
    );
    assert!(!opts_inj.status.success());

    // Unmanaged duplicate pubkey refused on add and remove.
    let dup = run_lored(
        &[
            "--db",
            db.to_str().unwrap(),
            "key",
            "add-dev",
            "--user",
            "admin",
            "--pubkey-stdin",
            "--authorized-keys",
            ak.to_str().unwrap(),
        ],
        Some(KEY_ADMIN),
        &[],
    );
    assert!(!dup.status.success());
    assert!(stderr_str(&dup).contains("unmanaged"));

    let rm_unmanaged = run_lored(
        &[
            "key",
            "remove",
            "--pubkey-stdin",
            "--authorized-keys",
            ak.to_str().unwrap(),
        ],
        Some(KEY_ADMIN),
        &[],
    );
    assert!(!rm_unmanaged.status.success());
    assert!(stderr_str(&rm_unmanaged).contains("unmanaged"));
}

#[test]
fn setup_hook_install_uninstall_tamper_preflight_and_real_push() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("lore.db");
    let repos_dir = tmp.path().join("repos");
    let billing_bare = repos_dir.join("billing.git");
    let core_bare = repos_dir.join("core.git");
    fs::create_dir_all(&billing_bare).unwrap();
    fs::create_dir_all(&core_bare).unwrap();
    run_git(&billing_bare, &["init", "--bare"]);
    run_git(&core_bare, &["init", "--bare"]);

    // Dry-run leaves hooks absent.
    let dry = run_lored(
        &[
            "--db",
            db.to_str().unwrap(),
            "--repos-dir",
            repos_dir.to_str().unwrap(),
            "hook",
            "install",
            "--all",
            "--dry-run",
        ],
        None,
        &[],
    );
    assert!(dry.status.success(), "{}", stderr_str(&dry));
    assert!(stdout_str(&dry).contains("DRY RUN"));
    assert!(!billing_bare.join("hooks/post-receive").exists());
    assert!(!core_bare.join("hooks/post-receive").exists());

    // Pre-flight refuses to half-apply if repo #2 has a custom hook.
    let core_hook = core_bare.join("hooks/post-receive");
    fs::write(&core_hook, "#!/bin/sh\necho custom-hook\n").unwrap();
    let refused = run_lored(
        &[
            "--db",
            db.to_str().unwrap(),
            "--repos-dir",
            repos_dir.to_str().unwrap(),
            "hook",
            "install",
            "--all",
        ],
        None,
        &[],
    );
    assert!(!refused.status.success());
    let refused_err = stderr_str(&refused);
    assert!(refused_err.contains("custom"));
    assert!(refused_err.contains("INPUT=\"$(cat)\""));
    assert!(refused_err.contains("--force"));
    // billing.git must remain untouched!
    assert!(!billing_bare.join("hooks/post-receive").exists());

    // Install into billing.git cleanly (0755).
    let install = run_lored(
        &[
            "--db",
            db.to_str().unwrap(),
            "hook",
            "install",
            billing_bare.to_str().unwrap(),
        ],
        None,
        &[],
    );
    assert!(install.status.success(), "{}", stderr_str(&install));
    let billing_hook = billing_bare.join("hooks/post-receive");
    assert!(billing_hook.exists());
    #[cfg(unix)]
    assert_eq!(file_mode(&billing_hook), 0o755);

    // Idempotent re-run skips.
    let rerun = run_lored(
        &[
            "--db",
            db.to_str().unwrap(),
            "hook",
            "install",
            billing_bare.to_str().unwrap(),
        ],
        None,
        &[],
    );
    assert!(rerun.status.success(), "{}", stderr_str(&rerun));
    assert!(stdout_str(&rerun).contains("skipped"));

    // Seed an open issue #1, push a commit with "Fixes #1", verify real hook closes it!
    let mut store = Store::open(&db).unwrap();
    let item = store
        .create_item(
            "alice",
            "billing",
            ItemKind::Issue,
            "Hook test issue",
            "desc",
            None,
            None,
            &[],
            &[],
        )
        .unwrap();
    assert_eq!(item.item.id, 1);
    drop(store);

    let work = tmp.path().join("work");
    fs::create_dir_all(&work).unwrap();
    run_git(&work, &["init"]);
    fs::write(work.join("README.md"), "hello\n").unwrap();
    run_git(&work, &["add", "README.md"]);
    run_git(&work, &["commit", "-m", "Fix retry loop\n\nFixes #1"]);
    run_git(
        &work,
        &["remote", "add", "origin", billing_bare.to_str().unwrap()],
    );
    run_git(&work, &["push", "origin", "HEAD:main"]);

    let store = Store::open(&db).unwrap();
    let detail = store.get_item(1).unwrap();
    assert_eq!(detail.item.status, ItemStatus::Closed);
    assert_eq!(detail.commit_links.len(), 1);
    assert_eq!(detail.commit_links[0].repo, "billing");
    drop(store);

    // Hand-editing the Lore hook blocks uninstall unless --force.
    let orig = fs::read_to_string(&billing_hook).unwrap();
    fs::write(&billing_hook, format!("{orig}\n# local tweak\n")).unwrap();
    let tampered_rm = run_lored(
        &["hook", "uninstall", billing_bare.to_str().unwrap()],
        None,
        &[],
    );
    assert!(!tampered_rm.status.success());
    assert!(stderr_str(&tampered_rm).contains("checksum mismatch"));
    assert!(billing_hook.exists());

    // Force-install restores clean Lore hook; then clean uninstall removes it.
    let force_reinstall = run_lored(
        &[
            "--db",
            db.to_str().unwrap(),
            "hook",
            "install",
            "--force",
            billing_bare.to_str().unwrap(),
        ],
        None,
        &[],
    );
    assert!(
        force_reinstall.status.success(),
        "{}",
        stderr_str(&force_reinstall)
    );

    let rm = run_lored(
        &["hook", "uninstall", billing_bare.to_str().unwrap()],
        None,
        &[],
    );
    assert!(rm.status.success(), "{}", stderr_str(&rm));
    assert!(!billing_hook.exists());

    // Custom hook in core.git is still intact and refused on uninstall without --force.
    let custom_rm = run_lored(
        &["hook", "uninstall", core_bare.to_str().unwrap()],
        None,
        &[],
    );
    assert!(!custom_rm.status.success());
    assert!(core_hook.exists());
    assert_no_bak_or_tmp_files(&billing_bare.join("hooks"));
    assert_no_bak_or_tmp_files(&core_bare.join("hooks"));
}

#[test]
fn setup_doctor_pass_warn_fail_matrix() {
    let tmp = TempDir::new().unwrap();
    let missing_db = tmp.path().join("does-not-exist.db");

    // Split-VPS mode with missing DB warns and does NOT create the DB file.
    let warn_out = run_lored(&["--db", missing_db.to_str().unwrap(), "doctor"], None, &[]);
    assert!(warn_out.status.success(), "{}", stdout_str(&warn_out));
    assert!(!missing_db.exists());
    let warn_text = stdout_str(&warn_out);
    assert!(warn_text.contains("[WARN] db"));
    assert!(warn_text.contains("split-VPS"));

    // Healthy single-VPS setup passes all checks cleanly.
    let db = tmp.path().join("lore.db");
    let _store = Store::open(&db).unwrap();
    drop(_store);
    let repos_dir = tmp.path().join("repos");
    let bare = repos_dir.join("billing.git");
    fs::create_dir_all(&bare).unwrap();
    run_git(&bare, &["init", "--bare"]);
    assert!(
        run_lored(
            &[
                "--db",
                db.to_str().unwrap(),
                "--repos-dir",
                repos_dir.to_str().unwrap(),
                "hook",
                "install",
                "--all",
            ],
            None,
            &[],
        )
        .status
        .success()
    );

    let ak = tmp.path().join(".ssh").join("authorized_keys");
    assert!(
        run_lored(
            &[
                "--db",
                db.to_str().unwrap(),
                "--repos-dir",
                repos_dir.to_str().unwrap(),
                "key",
                "add-dev",
                "--user",
                "alice",
                "--pubkey-stdin",
                "--authorized-keys",
                ak.to_str().unwrap(),
            ],
            Some(KEY_ALICE_1),
            &[],
        )
        .status
        .success()
    );

    let healthy = run_lored(
        &[
            "--db",
            db.to_str().unwrap(),
            "--repos-dir",
            repos_dir.to_str().unwrap(),
            "doctor",
            "--authorized-keys",
            ak.to_str().unwrap(),
        ],
        None,
        &[],
    );
    assert!(healthy.status.success(), "{}", stdout_str(&healthy));
    assert!(stdout_str(&healthy).contains("[PASS] config"));
    assert!(stdout_str(&healthy).contains("0 warnings, 0 failed"));

    // Valid lored.toml passes cleanly; malformed host warns; bad TOML / unknown key / missing explicit fail.
    let cfg_path = tmp.path().join("lored.toml");
    fs::write(&cfg_path, "allowed_origin_hosts = [\"git.example.com\"]\n").unwrap();
    let cfg_ok = run_lored(&["--db", db.to_str().unwrap(), "doctor"], None, &[]);
    assert!(cfg_ok.status.success(), "{}", stdout_str(&cfg_ok));
    assert!(stdout_str(&cfg_ok).contains("[PASS] config"));
    assert!(stdout_str(&cfg_ok).contains("git.example.com"));

    fs::write(
        &cfg_path,
        "allowed_origin_hosts = [\"https://git.example.com\"]\n",
    )
    .unwrap();
    let cfg_warn = run_lored(&["--db", db.to_str().unwrap(), "doctor"], None, &[]);
    assert!(cfg_warn.status.success(), "{}", stdout_str(&cfg_warn));
    assert!(stdout_str(&cfg_warn).contains("[WARN] config"));

    fs::write(&cfg_path, "allowed_origin_host = [\"git.example.com\"]\n").unwrap();
    let cfg_unknown = run_lored(&["--db", db.to_str().unwrap(), "doctor"], None, &[]);
    assert!(!cfg_unknown.status.success());
    assert!(stdout_str(&cfg_unknown).contains("[FAIL] config"));

    let missing_explicit = tmp.path().join("missing-explicit.toml");
    let cfg_missing = run_lored(
        &[
            "--db",
            db.to_str().unwrap(),
            "doctor",
            "--config",
            missing_explicit.to_str().unwrap(),
        ],
        None,
        &[],
    );
    assert!(!cfg_missing.status.success());
    assert!(stdout_str(&cfg_missing).contains("[FAIL] config"));
    fs::remove_file(&cfg_path).unwrap();

    // Missing --repos-dir fails cleanly.
    let bad_repos = run_lored(
        &[
            "--db",
            db.to_str().unwrap(),
            "--repos-dir",
            tmp.path().join("nope").to_str().unwrap(),
            "doctor",
        ],
        None,
        &[],
    );
    assert!(!bad_repos.status.success());
    assert!(stdout_str(&bad_repos).contains("[FAIL] repos-dir"));

    // Duplicate pubkey and missing binary fail in authorized_keys check.
    let bad_ak = tmp.path().join("bad_ssh").join("authorized_keys");
    fs::create_dir_all(bad_ak.parent().unwrap()).unwrap();
    fs::write(
        &bad_ak,
        format!(
            "restrict,command=\"/nonexistent/lored --db {} --user alice\" {KEY_ALICE_1} lore:managed:v1 role=dev user=alice\n{KEY_ALICE_1}\n",
            db.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(bad_ak.parent().unwrap(), fs::Permissions::from_mode(0o777)).unwrap();
        fs::set_permissions(&bad_ak, fs::Permissions::from_mode(0o666)).unwrap();
    }
    let bad_doc = run_lored(
        &[
            "--db",
            db.to_str().unwrap(),
            "doctor",
            "--authorized-keys",
            bad_ak.to_str().unwrap(),
        ],
        None,
        &[],
    );
    assert!(!bad_doc.status.success());
    let bad_text = stdout_str(&bad_doc);
    assert!(bad_text.contains("[FAIL] ssh-dir"));
    assert!(bad_text.contains("[FAIL] authorized-keys"));
    assert!(bad_text.contains("duplicate public key"));
    assert!(bad_text.contains("does not exist"));
}

#[test]
fn serve_user_flag_backward_compatibility_and_strict_ndjson() {
    let tmp = TempDir::new().unwrap();
    let db = tmp.path().join("lore.db");

    for (args, env_user) in [
        (vec!["--db", db.to_str().unwrap(), "--user", "alice"], None),
        (
            vec!["serve", "--db", db.to_str().unwrap(), "--user", "bob"],
            None,
        ),
        (vec!["--db", db.to_str().unwrap()], Some("carol")),
    ] {
        let mut cmd = lored_cmd();
        cmd.args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(u) = env_user {
            cmd.env("USER", u);
        } else {
            cmd.env_remove("USER");
        }
        let mut child = cmd.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());

        let hello = encode_ndjson_line(&RequestEnvelope::new(
            1,
            Request::Hello {
                protocol_version: PROTOCOL_VERSION,
            },
        ))
        .unwrap();
        stdin.write_all(hello.as_bytes()).unwrap();
        stdin.flush().unwrap();

        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        let resp: ResponseEnvelope = decode_ndjson_line(&line).unwrap();
        let expected_user = env_user.unwrap_or_else(|| args[args.len() - 1]);
        assert_eq!(
            resp.payload,
            Response::HelloOk {
                server_version: PROTOCOL_VERSION,
                user: expected_user.to_string(),
                allowed_origin_hosts: vec![],
            }
        );

        drop(stdin);
        assert!(child.wait().unwrap().success());
    }
}
