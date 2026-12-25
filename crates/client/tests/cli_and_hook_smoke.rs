#![cfg(unix)]

mod common;

use predicates::prelude::*;

use common::SmokeEnv;

#[test]
fn cli_ref_hook_and_digest_smoke() {
    let env = SmokeEnv::new("billing");
    env.init_bare_and_clone(true);

    // 1. Create issue #1 with a ranged @ref and tag.
    env.lore_cmd()
        .args(["new", "--ref", "src/lib.rs:2-4", "-t", "bug", "Fix retry"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Created issue #1 in billing: Fix retry",
        ));

    // 2. Verify `lore ls` (repo-scoped) and `lore ls --all-repos` (includes repo name).
    env.lore_cmd().args(["ls"]).assert().success().stdout(
        predicate::str::contains("#1")
            .and(predicate::str::contains("bug"))
            .and(predicate::str::contains("Fix retry")),
    );

    env.lore_cmd()
        .args(["ls", "--all-repos"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("REPO")
                .and(predicate::str::contains("billing"))
                .and(predicate::str::contains("#1"))
                .and(predicate::str::contains("bug"))
                .and(predicate::str::contains("Fix retry")),
        );

    // 3. Piped (non-TTY) `lore 1` renders snapshotted source lines in Markdown.
    env.lore_cmd().args(["1"]).assert().success().stdout(
        predicate::str::contains("# #1 Fix retry")
            .and(predicate::str::contains("src/lib.rs:2-4"))
            .and(predicate::str::contains("pub fn step_2() -> u32 { 2 }"))
            .and(predicate::str::contains("pub fn step_3() -> u32 { 3 }"))
            .and(predicate::str::contains("pub fn step_4() -> u32 { 4 }")),
    );

    // 4. Real git commit + push triggers bare-repo post-receive hook, closes #1, links SHA.
    std::fs::write(env.work_repo.join("README.md"), "retry fix landed\n").expect("write README.md");
    env.git(&env.work_repo, &["add", "README.md"]);
    env.git(&env.work_repo, &["commit", "-m", "Fixes #1"]);
    let short_sha = env.git(&env.work_repo, &["rev-parse", "--short=7", "HEAD"]);

    let push_fix = env.git_output(&env.work_repo, &["push", "origin", "main"]);
    assert!(
        push_fix.status.success(),
        "git push fixing #1 failed:\nstderr: {}",
        String::from_utf8_lossy(&push_fix.stderr)
    );

    env.lore_cmd()
        .args(["ls"])
        .assert()
        .success()
        .stdout(predicate::str::contains("#1").not());

    env.lore_cmd()
        .args(["ls", "--closed"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("#1")
                .and(predicate::str::contains("closed"))
                .and(predicate::str::contains("Fix retry")),
        );

    env.lore_cmd().args(["1"]).assert().success().stdout(
        predicate::str::contains("status: closed")
            .and(predicate::str::contains(format!("commit `{short_sha}`")))
            .and(predicate::str::contains("Fixes #1")),
    );

    // 5. Referencing non-existent #9999 never blocks `git push`.
    std::fs::write(env.work_repo.join("README.md"), "retry fix + followup\n")
        .expect("update README.md");
    env.git(&env.work_repo, &["add", "README.md"]);
    env.git(&env.work_repo, &["commit", "-m", "Fixes #9999"]);

    let push_missing = env.git_output(&env.work_repo, &["push", "origin", "main"]);
    assert!(
        push_missing.status.success(),
        "git push referencing #9999 failed:\nstderr: {}",
        String::from_utf8_lossy(&push_missing.stderr)
    );

    // 6. Slack mrkdwn digest summarizes #1 and the repo name.
    env.lore_cmd()
        .args(["digest", "--since", "24h", "--format", "slack-mrkdwn"])
        .assert()
        .success()
        .stdout(
            predicate::str::is_empty().not().and(
                predicate::str::contains("*billing*")
                    .and(predicate::str::contains("`#1`"))
                    .and(predicate::str::contains("Fix retry"))
                    .and(predicate::str::contains("opened & closed")),
            ),
        );
}
