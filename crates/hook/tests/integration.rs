#![cfg(unix)]

mod common;

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{HookEnv, LoredClient, quote_shell_arg, set_executable};
use lore_protocol::{CommitAction, ItemStatus};

#[test]
fn git_push_end_to_end_refs_fixes_unknown_and_special_chars() {
    let env = HookEnv::new("billing");
    let mut client = LoredClient::connect(&env.db_path, "alice");
    let item1 = client.create_issue("billing", "Track retry behavior");
    let item2 = client.create_issue("billing", "Crash on empty queue");
    let initial_updated_1 = item1.item.updated_at.clone();
    client.finish();

    env.init_repo_and_initial_push(&env.local_ingest_cmd(""));

    std::fs::write(env.work_repo.join("retry.rs"), "fn retry() {}\n").unwrap();
    env.git(&env.work_repo, &["add", "retry.rs"]);
    let refs_summary = r#"Handle "quoted" \backslash\ {"json":true} ÅÄÖ 🦀"#;
    let refs_msg = format!(
        "{refs_summary}\n\nMultiline details with \"quotes\", \\slash\\, and JSON.\n\nRefs #{}, also see #9999\n",
        item1.item.id
    );
    env.git(&env.work_repo, &["commit", "-m", &refs_msg]);
    let refs_sha = env.git(&env.work_repo, &["rev-parse", "HEAD"]);

    std::fs::write(env.work_repo.join("queue.rs"), "fn pop() {}\n").unwrap();
    env.git(&env.work_repo, &["add", "queue.rs"]);
    env.git(
        &env.work_repo,
        &[
            "commit",
            "-m",
            &format!("Fix empty queue (Fixes #{})", item2.item.id),
        ],
    );
    let fixes_sha = env.git(&env.work_repo, &["rev-parse", "HEAD"]);

    std::thread::sleep(Duration::from_millis(20));
    env.git(&env.work_repo, &["push", "origin", "main"]);

    let mut client = LoredClient::connect(&env.db_path, "alice");
    let d1 = client.get_item(item1.item.id);
    assert_eq!(d1.item.status, ItemStatus::Open);
    assert!(d1.item.updated_at > initial_updated_1);
    assert_eq!(d1.commit_links.len(), 1);
    assert_eq!(d1.commit_links[0].commit_sha, refs_sha);
    assert_eq!(d1.commit_links[0].author, "Alice Å");
    assert_eq!(d1.commit_links[0].summary, refs_summary);
    assert_eq!(d1.commit_links[0].action, CommitAction::Refs);

    let d2 = client.get_item(item2.item.id);
    assert_eq!(d2.item.status, ItemStatus::Closed);
    assert_eq!(d2.commit_links.len(), 1);
    assert_eq!(d2.commit_links[0].commit_sha, fixes_sha);
    assert_eq!(d2.commit_links[0].action, CommitAction::Fixes);
    client.finish();
}

#[test]
fn new_branch_push_and_delete_only_skips_transport() {
    let env = HookEnv::new("billing");
    let mut client = LoredClient::connect(&env.db_path, "alice");
    let item1 = client.create_issue("billing", "Branch tracking");
    client.finish();

    env.init_repo_and_initial_push(&env.local_ingest_cmd(""));

    // Push a brand new branch with one new commit referencing #1 (oldrev = 0000...).
    env.git(&env.work_repo, &["checkout", "-b", "feat/split"]);
    std::fs::write(env.work_repo.join("feat.rs"), "fn feat() {}\n").unwrap();
    env.git(&env.work_repo, &["add", "feat.rs"]);
    env.git(
        &env.work_repo,
        &[
            "commit",
            "-m",
            &format!("Split hook work\n\nSee #{}", item1.item.id),
        ],
    );
    let feat_sha = env.git(&env.work_repo, &["rev-parse", "HEAD"]);
    env.git(&env.work_repo, &["push", "origin", "feat/split"]);

    let mut client = LoredClient::connect(&env.db_path, "alice");
    let d1 = client.get_item(item1.item.id);
    assert_eq!(d1.commit_links.len(), 1);
    assert_eq!(d1.commit_links[0].commit_sha, feat_sha);
    client.finish();

    // Swap in a sentinel transport command that records if it was ever spawned.
    let sentinel = env.root_dir.join("transport-was-called");
    let sentinel_script = env.root_dir.join("sentinel.sh");
    std::fs::write(
        &sentinel_script,
        format!(
            "#!/bin/sh\necho called > {}\nexit 1\n",
            quote_shell_arg(&sentinel.to_string_lossy())
        ),
    )
    .unwrap();
    set_executable(&sentinel_script);
    let sentinel_cmd = quote_shell_arg(&sentinel_script.to_string_lossy());
    env.install_post_receive_hook(&sentinel_cmd, "");

    // 1. New branch pointing at existing main commit (0 new commits).
    env.git(&env.work_repo, &["checkout", "main"]);
    env.git(&env.work_repo, &["branch", "chore/same-commit"]);
    env.git(&env.work_repo, &["push", "origin", "chore/same-commit"]);

    // 2. Branch deletion (newrev = 0000...).
    env.git(
        &env.work_repo,
        &["push", "origin", "--delete", "feat/split"],
    );

    // 3. Empty stdin invocation directly.
    let empty_out = env.run_lore_hook(
        Some(&sentinel_cmd),
        &[
            "--repo",
            "billing",
            "--git-dir",
            env.bare_repo.to_str().unwrap(),
        ],
        "",
    );
    assert!(empty_out.status.success());
    assert!(empty_out.stdout.is_empty());

    assert!(
        !sentinel.exists(),
        "transport must NOT be spawned on empty, zero-commit, or delete-only pushes"
    );
}

#[test]
fn idempotent_replay_preserves_reopened_item() {
    let env = HookEnv::new("billing");
    let mut client = LoredClient::connect(&env.db_path, "alice");
    let item = client.create_issue("billing", "Replay safety");
    client.finish();

    let local_cmd = env.local_ingest_cmd("");
    env.init_repo_and_initial_push(&local_cmd);

    std::fs::write(env.work_repo.join("fix.rs"), "fn fix() {}\n").unwrap();
    env.git(&env.work_repo, &["add", "fix.rs"]);
    env.git(
        &env.work_repo,
        &["commit", "-m", &format!("Fixes #{}", item.item.id)],
    );
    let fix_sha = env.git(&env.work_repo, &["rev-parse", "HEAD"]);
    env.git(&env.work_repo, &["push", "origin", "main"]);

    let mut client = LoredClient::connect(&env.db_path, "alice");
    assert_eq!(
        client.get_item(item.item.id).item.status,
        ItemStatus::Closed
    );
    let reopened = client.set_status(item.item.id, ItemStatus::Open);
    let reopened_updated_at = reopened.item.updated_at.clone();
    client.finish();

    // Replay the same commit as a new branch ref update.
    let replay_stdin = format!("{} {} refs/heads/replay\n", "0".repeat(40), fix_sha);
    let out = env.run_lore_hook(
        Some(&local_cmd),
        &[
            "--repo",
            "billing",
            "--git-dir",
            env.bare_repo.to_str().unwrap(),
        ],
        &replay_stdin,
    );
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
    assert!(
        out.stderr.is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let mut client = LoredClient::connect(&env.db_path, "alice");
    let after = client.get_item(item.item.id);
    assert_eq!(after.item.status, ItemStatus::Open);
    assert_eq!(after.item.updated_at, reopened_updated_at);
    assert_eq!(after.commit_links.len(), 1);
    client.finish();
}

#[test]
fn large_multi_batch_push_streams_over_single_session() {
    let env = HookEnv::new("billing");
    let mut client = LoredClient::connect(&env.db_path, "alice");
    let item1 = client.create_issue("billing", "Batch 1 target");
    let item2 = client.create_issue("billing", "Batch 2 target");
    client.finish();

    env.init_repo_and_initial_push(&env.local_ingest_cmd(""));

    // Generate 210 commits via git fast-import (exceeds MAX_HOOK_COMMITS_PER_BATCH = 200).
    let mut stream = String::new();
    for i in 1..=210usize {
        let msg = if i == 1 {
            format!("Commit {i}\n\nRefs #{}\n", item1.item.id)
        } else if i == 210 {
            format!("Commit {i}\n\nFixes #{}\n", item2.item.id)
        } else {
            format!("Commit {i}\n")
        };
        let content = format!("step {i}\n");
        stream.push_str("commit refs/heads/bulk\n");
        stream.push_str(&format!("mark :{i}\n"));
        stream.push_str(&format!(
            "committer Bulk Bot <bulk@example.test> {} +0000\n",
            1_700_000_000 + i
        ));
        stream.push_str(&format!("data {}\n{msg}", msg.len()));
        if i == 1 {
            stream.push_str("from refs/heads/main^0\n");
        }
        stream.push_str("M 100644 inline counter.txt\n");
        stream.push_str(&format!("data {}\n{content}\n", content.len()));
    }
    stream.push_str("done\n");

    let mut fi = Command::new("git")
        .current_dir(&env.work_repo)
        .env_clear()
        .envs(env.base_env())
        .args(["fast-import", "--quiet"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git fast-import");
    fi.stdin
        .take()
        .unwrap()
        .write_all(stream.as_bytes())
        .unwrap();
    let fi_out = fi.wait_with_output().unwrap();
    assert!(
        fi_out.status.success(),
        "git fast-import failed: {}",
        String::from_utf8_lossy(&fi_out.stderr)
    );

    env.git(&env.work_repo, &["push", "origin", "bulk"]);

    let mut client = LoredClient::connect(&env.db_path, "alice");
    let d1 = client.get_item(item1.item.id);
    assert_eq!(d1.commit_links.len(), 1);
    assert_eq!(d1.commit_links[0].action, CommitAction::Refs);

    let d2 = client.get_item(item2.item.id);
    assert_eq!(d2.item.status, ItemStatus::Closed);
    assert_eq!(d2.commit_links.len(), 1);
    assert_eq!(d2.commit_links[0].action, CommitAction::Fixes);
    client.finish();
}

#[test]
fn graceful_exit_zero_on_remote_failure_timeout_forbidden_and_missing_config() {
    let env = HookEnv::new("billing");
    let mut client = LoredClient::connect(&env.db_path, "alice");
    let item = client.create_issue("billing", "Failure resilience");
    client.finish();

    env.init_repo_and_initial_push(&env.local_ingest_cmd(""));
    std::fs::write(env.work_repo.join("a.rs"), "fn a() {}\n").unwrap();
    env.git(&env.work_repo, &["add", "a.rs"]);
    env.git(
        &env.work_repo,
        &["commit", "-m", &format!("Refs #{}", item.item.id)],
    );
    let head_sha = env.git(&env.work_repo, &["rev-parse", "HEAD"]);
    let update_stdin = format!("{} {} refs/heads/main\n", "0".repeat(40), head_sha);

    // 1. Missing binary in LORE_HOOK_LOCAL_CMD: git push still succeeds.
    let missing_bin = env.root_dir.join("does-not-exist-lored");
    env.install_post_receive_hook(&quote_shell_arg(&missing_bin.to_string_lossy()), "");
    let push_out = env.git_output(&env.work_repo, &["push", "origin", "main"]);
    assert!(
        push_out.status.success(),
        "git push must never be blocked: {}",
        String::from_utf8_lossy(&push_out.stderr)
    );
    let push_stderr = String::from_utf8_lossy(&push_out.stderr);
    assert!(
        push_stderr.contains("lore-hook: warning:"),
        "expected warning on stderr, got: {push_stderr}"
    );

    // 2. Remote lored ingest-push restricted to a different repo -> Forbidden, exit 0.
    let restricted_cmd = env.local_ingest_cmd("--repo other");
    let forbidden_out = env.run_lore_hook(
        Some(&restricted_cmd),
        &[
            "--repo",
            "billing",
            "--git-dir",
            env.bare_repo.to_str().unwrap(),
        ],
        &update_stdin,
    );
    assert!(forbidden_out.status.success());
    assert!(forbidden_out.stdout.is_empty());
    let f_err = String::from_utf8_lossy(&forbidden_out.stderr).to_ascii_lowercase();
    assert!(
        f_err.contains("forbidden") || f_err.contains("not permitted"),
        "stderr={f_err}"
    );

    // 3. Hanging transport hits --timeout 1 cleanly and exits 0.
    let start = Instant::now();
    let timeout_out = env.run_lore_hook(
        Some("sh -c 'exec sleep 30'"),
        &[
            "--repo",
            "billing",
            "--git-dir",
            env.bare_repo.to_str().unwrap(),
            "--timeout",
            "1",
        ],
        &update_stdin,
    );
    assert!(timeout_out.status.success());
    assert!(timeout_out.stdout.is_empty());
    assert!(start.elapsed() < Duration::from_secs(5));
    let t_err = String::from_utf8_lossy(&timeout_out.stderr).to_ascii_lowercase();
    assert!(t_err.contains("timed out"), "stderr={t_err}");

    // 4. Missing --host and unset LORE_HOOK_LOCAL_CMD -> exit 0 with warning.
    let uncfg_out = env.run_lore_hook(
        None,
        &[
            "--repo",
            "billing",
            "--git-dir",
            env.bare_repo.to_str().unwrap(),
        ],
        &update_stdin,
    );
    assert!(uncfg_out.status.success());
    assert!(uncfg_out.stdout.is_empty());
    let u_err = String::from_utf8_lossy(&uncfg_out.stderr).to_ascii_lowercase();
    assert!(u_err.contains("missing ssh target host"), "stderr={u_err}");

    // 5. Honors LORE_HOOK_HOST and LORE_SSH_CONFIG from environment, validates path, and exits 0.
    let missing_ssh_cfg = env.root_dir.join("missing_ssh_config");
    let mut env_cmd = Command::new(env!("CARGO_BIN_EXE_lore-hook"));
    env_cmd.current_dir(&env.bare_repo).env_clear();
    for (k, v) in env.base_env() {
        env_cmd.env(k, v);
    }
    env_cmd
        .env("LORE_HOOK_HOST", "lore@lore-vps.example")
        .env("LORE_SSH_CONFIG", &missing_ssh_cfg)
        .args([
            "--repo",
            "billing",
            "--git-dir",
            env.bare_repo.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut env_child = env_cmd.spawn().expect("spawn lore-hook with env vars");
    env_child
        .stdin
        .take()
        .unwrap()
        .write_all(update_stdin.as_bytes())
        .unwrap();
    let env_out = env_child.wait_with_output().unwrap();
    assert!(env_out.status.success());
    assert!(env_out.stdout.is_empty());
    let e_err = String::from_utf8_lossy(&env_out.stderr).to_ascii_lowercase();
    assert!(e_err.contains("invalid ssh config file"), "stderr={e_err}");
}
