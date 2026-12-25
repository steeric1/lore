#![cfg(unix)]

mod common;

use std::path::Path;
use std::time::Duration;

use termlens::{Key, Terminal};

use common::{SmokeEnv, quote_shell_arg};

const PTY_TIMEOUT: Duration = Duration::from_secs(10);

fn spawn_lore_pty_with_args(
    env: &SmokeEnv,
    cols: u16,
    rows: u16,
    editor: Option<&Path>,
    args: &[&str],
) -> termlens::Result<Terminal> {
    let mut builder = Terminal::builder()
        .size(cols, rows)
        .current_dir(&env.work_repo)
        .env_clear()
        .timeout(PTY_TIMEOUT)
        .args(args);

    for (key, val) in env.isolated_env() {
        builder = builder.env(key, val);
    }
    if let Some(editor_path) = editor {
        builder = builder
            .env("EDITOR", editor_path)
            .env("VISUAL", editor_path);
    }

    builder.spawn(env!("CARGO_BIN_EXE_lore"))
}

fn spawn_lore_pty(
    env: &SmokeEnv,
    cols: u16,
    rows: u16,
    editor: Option<&Path>,
) -> termlens::Result<Terminal> {
    spawn_lore_pty_with_args(env, cols, rows, editor, &[])
}

#[test]
fn tui_create_ref_reply_close_and_quit() -> termlens::Result<()> {
    let env = SmokeEnv::new("billing");
    env.init_bare_and_clone(false);

    let fake_editor = env.write_executable_script(
        "fake-editor-create-reply.sh",
        "#!/bin/sh\n\
         if grep -q '^title: \"\"' \"$1\"; then\n\
           cat > \"$1\" <<'EOF'\n\
---\n\
title: \"PTY Created Issue\"\n\
kind: issue\n\
tags: [pty]\n\
repo: billing\n\
---\n\
\n\
Created from fake editor.\n\
\n\
@ref src/lib.rs:2-4\n\
EOF\n\
         else\n\
           printf '\\nPTY reply body verified\\n' >> \"$1\"\n\
         fi\n",
    );

    let mut t = spawn_lore_pty(&env, 100, 30, Some(&fake_editor))?;

    // Wait for connected List View.
    t.wait_until(|s| s.contains("Issues & Discussions") && s.contains("● smoke"))?;

    // Create item via `$EDITOR`; `lore` auto-opens the created thread view.
    t.send(Key::Char('n'))?;
    t.wait_until(|s| {
        s.contains("repo: billing > #1")
            && s.contains("PTY Created Issue")
            && s.contains("0 replies")
    })?;

    // Return to List View to confirm the new item is listed with its tag.
    t.send(Key::Char('q'))?;
    t.wait_until(|s| {
        s.contains("Issues & Discussions") && s.contains("PTY Created Issue") && s.contains("#pty")
    })?;

    // Open Thread View and verify snapshotted `@ref` header and code lines.
    t.send(Key::Enter)?;
    t.wait_until(|s| {
        s.contains("Created from fake editor.")
            && s.contains("src/lib.rs:2-4")
            && s.contains("step_2")
            && s.contains("step_3")
            && s.contains("step_4")
    })?;

    // Append a reply via `$EDITOR` and verify it renders with updated "1 reply" heading.
    t.send(Key::Char('r'))?;
    t.wait_until(|s| s.contains("PTY reply body verified") && s.contains("1 reply"))?;

    // Close the item.
    t.send(Key::Char('x'))?;
    t.wait_until(|s| s.contains("[closed]"))?;

    // Back to List View, then quit cleanly.
    t.send(Key::Char('q'))?;
    t.wait_until(|s| s.contains("Issues & Discussions"))?;
    t.send(Key::Char('q'))?;

    let status = t.wait_exit()?;
    assert!(status.success(), "unexpected exit status: {status:?}");
    assert_eq!(status.code(), Some(0));
    Ok(())
}

#[test]
fn tui_fts5_search_and_wide_split_pane() -> termlens::Result<()> {
    let env = SmokeEnv::new("billing");
    env.init_bare_and_clone(false);

    env.lore_cmd()
        .args(["new", "-t", "alpha", "Quasar retry timeout"])
        .assert()
        .success();
    env.lore_cmd()
        .args(["new", "-t", "beta", "Nebula schema plan"])
        .assert()
        .success();

    let mut t = spawn_lore_pty(&env, 130, 30, None)?;

    // Wide terminal (>= 120 cols) renders List + Preview split pane.
    t.wait_until(|s| {
        s.contains("Issues & Discussions")
            && s.contains("Preview — Enter to open")
            && s.contains("Quasar retry timeout")
            && s.contains("Nebula schema plan")
    })?;

    // Activate FTS5 search bar and filter to the unique term.
    t.send(Key::Char('/'))?;
    t.wait_until(|s| s.contains("Search:"))?;

    t.send_str("quasar")?;
    t.send(Key::Enter)?;
    t.wait_until(|s| {
        s.contains("/quasar")
            && s.contains("1 item")
            && s.contains("Quasar retry timeout")
            && !s.contains("Nebula schema plan")
    })?;

    // Open matched thread, confirm search indicator on separator badge, then return to List View.
    t.send(Key::Enter)?;
    t.wait_until(|s| {
        s.contains("/quasar") && s.contains("0 replies") && s.contains("Quasar retry timeout")
    })?;

    t.send(Key::Char('q'))?;
    t.wait_until(|s| {
        s.contains("Issues & Discussions")
            && s.contains("/quasar")
            && s.contains("1 item")
            && !s.contains("Nebula schema plan")
    })?;

    // Pressing `q` in List View clears the active search instead of quitting.
    t.send(Key::Char('q'))?;
    t.wait_until(|s| {
        !s.contains("/quasar")
            && s.contains("2 items")
            && s.contains("Quasar retry timeout")
            && s.contains("Nebula schema plan")
    })?;

    // Subsequent `q` with no active search quits cleanly.
    t.send(Key::Char('q'))?;
    let status = t.wait_exit()?;
    assert!(status.success(), "unexpected exit status: {status:?}");
    assert_eq!(status.code(), Some(0));
    Ok(())
}

#[test]
fn tui_draft_preserved_on_invalid_ref() -> termlens::Result<()> {
    let env = SmokeEnv::new("billing");
    env.init_bare_and_clone(false);

    let marker = env.tmp_dir.join("draft_path.txt");
    let marker_arg = quote_shell_arg(&marker.to_string_lossy());
    let fake_editor = env.write_executable_script(
        "fake-editor-bad-ref.sh",
        &format!(
            "#!/bin/sh\n\
             printf '%s' \"$1\" > {marker_arg}\n\
             cat > \"$1\" <<'EOF'\n\
---\n\
title: \"Broken Ref Issue\"\n\
kind: issue\n\
tags: []\n\
repo: billing\n\
---\n\
\n\
Draft content that must survive.\n\
\n\
@ref nonexistent/file.rs:1-5\n\
EOF\n"
        ),
    );

    let mut t = spawn_lore_pty(&env, 100, 30, Some(&fake_editor))?;

    t.wait_until(|s| s.contains("Issues & Discussions") && s.contains("● smoke"))?;

    t.send(Key::Char('n'))?;
    t.wait_until(|s| s.contains("Draft Preserved") && s.contains("nonexistent/file.rs"))?;

    let recorded = std::fs::read_to_string(&marker).expect("read recorded draft path");
    let draft_path = Path::new(recorded.trim());
    assert!(
        draft_path.is_file(),
        "draft file should exist at '{}'",
        draft_path.display()
    );
    let draft_contents = std::fs::read_to_string(draft_path).expect("read preserved draft");
    assert!(draft_contents.contains("Broken Ref Issue"));
    assert!(draft_contents.contains("@ref nonexistent/file.rs:1-5"));

    // Dismiss recovery overlay keeping the draft file intact on disk.
    t.send(Key::Esc)?;
    t.wait_until(|s| !s.contains("Draft Preserved") && s.contains("Draft preserved at"))?;
    assert!(
        draft_path.is_file(),
        "draft file must remain after dismissing recovery modal: '{}'",
        draft_path.display()
    );

    t.send(Key::Char('q'))?;
    let status = t.wait_exit()?;
    assert!(status.success(), "unexpected exit status: {status:?}");
    assert_eq!(status.code(), Some(0));
    Ok(())
}

#[test]
fn tui_wide_preview_updates_after_reply_and_return() -> termlens::Result<()> {
    let env = SmokeEnv::new("billing");
    env.init_bare_and_clone(false);

    env.lore_cmd()
        .args(["new", "-t", "alpha", "Older issue"])
        .assert()
        .success();
    env.lore_cmd()
        .args(["new", "-t", "beta", "Latest preview issue"])
        .assert()
        .success();

    let fake_editor = env.write_executable_script(
        "fake-editor-preview-reply.sh",
        "#!/bin/sh\n\
         printf '\\nPTY_PREVIEW_REPLY_731\\n' >> \"$1\"\n",
    );

    let mut t = spawn_lore_pty(&env, 130, 30, Some(&fake_editor))?;

    // Wait for wide split-pane preview showing the selected (latest) issue #2.
    t.wait_until(|s| {
        s.contains("Issues & Discussions")
            && s.contains("Preview — Enter to open")
            && s.contains("Latest preview issue")
    })?;

    // Open thread #2, reply via `$EDITOR`, confirm reply appears in Thread View.
    t.send(Key::Enter)?;
    t.wait_until(|s| s.contains("r:reply") && s.contains("Latest preview issue"))?;

    t.send(Key::Char('r'))?;
    t.wait_until(|s| s.contains("PTY_PREVIEW_REPLY_731"))?;

    // Return to dual-pane List View and verify the reply is immediately visible in Preview
    // without moving selection.
    t.send(Key::Char('q'))?;
    t.wait_until(|s| {
        s.contains("Issues & Discussions")
            && s.contains("Preview — Enter to open")
            && s.contains("PTY_PREVIEW_REPLY_731")
    })?;

    t.send(Key::Char('q'))?;
    let status = t.wait_exit()?;
    assert!(status.success(), "unexpected exit status: {status:?}");
    assert_eq!(status.code(), Some(0));
    Ok(())
}

#[test]
fn tui_verbose_footer_hint_and_log_modal() -> termlens::Result<()> {
    let env = SmokeEnv::new("billing");
    env.init_bare_and_clone(false);

    // Non-verbose PTY omits L:logs in footer.
    let mut quiet = spawn_lore_pty(&env, 130, 30, None)?;
    quiet.wait_until(|s| s.contains("Issues & Discussions") && s.contains("● smoke"))?;
    let quiet_snap = quiet.screen();
    assert!(
        !quiet_snap.contains("L:logs"),
        "non-verbose footer should not show L:logs:\n{quiet_snap}"
    );
    quiet.send(Key::Char('q'))?;
    assert!(quiet.wait_exit()?.success());

    // Verbose PTY renders L:logs and opens the live log modal with `L`.
    let mut t = spawn_lore_pty_with_args(&env, 130, 30, None, &["--verbose"])?;
    t.wait_until(|s| {
        s.contains("Issues & Discussions") && s.contains("● smoke") && s.contains("L:logs")
    })?;

    t.send(Key::Char('L'))?;
    t.wait_until(|s| {
        s.contains("Verbose Log")
            && s.contains("config:")
            && s.contains("git:")
            && s.contains("-->")
            && s.contains("<--")
            && s.contains("hello")
            && s.contains("list_items")
    })?;

    t.send(Key::Esc)?;
    t.wait_until(|s| !s.contains("Verbose Log") && s.contains("L:logs"))?;

    t.send(Key::Char('q'))?;
    let status = t.wait_exit()?;
    assert!(status.success(), "unexpected exit status: {status:?}");
    assert_eq!(status.code(), Some(0));
    Ok(())
}
