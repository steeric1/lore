#![cfg(unix)]

mod common;

use std::ffi::OsString;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use termlens::{Color, Key, MouseMode, Scroll, Terminal};

use common::{SmokeEnv, quote_shell_arg};

const PTY_TIMEOUT: Duration = Duration::from_secs(10);

fn spawn_lore_pty_with_options(
    env: &SmokeEnv,
    cols: u16,
    rows: u16,
    editor: Option<&Path>,
    args: &[&str],
    extra_env: &[(&str, OsString)],
    scrollback: Option<usize>,
) -> termlens::Result<Terminal> {
    let mut builder = Terminal::builder()
        .size(cols, rows)
        .current_dir(&env.work_repo)
        .env_clear()
        .timeout(PTY_TIMEOUT)
        .args(args);

    if let Some(lines) = scrollback {
        builder = builder.scrollback(lines);
    }

    for (key, val) in env.isolated_env() {
        builder = builder.env(key, val);
    }
    if let Some(editor_path) = editor {
        builder = builder
            .env("EDITOR", editor_path)
            .env("VISUAL", editor_path);
    }
    for (key, val) in extra_env {
        builder = builder.env(key, val);
    }

    builder.spawn(env!("CARGO_BIN_EXE_lore"))
}

fn spawn_lore_pty_with_args(
    env: &SmokeEnv,
    cols: u16,
    rows: u16,
    editor: Option<&Path>,
    args: &[&str],
) -> termlens::Result<Terminal> {
    spawn_lore_pty_with_options(env, cols, rows, editor, args, &[], None)
}

fn spawn_lore_pty(
    env: &SmokeEnv,
    cols: u16,
    rows: u16,
    editor: Option<&Path>,
) -> termlens::Result<Terminal> {
    spawn_lore_pty_with_args(env, cols, rows, editor, &[])
}

fn seed_item_with_body(env: &SmokeEnv, title: &str, body: &str) {
    let body_file = env.tmp_dir.join("seed-body.md");
    std::fs::write(&body_file, body).expect("write seed body file");
    let body_arg = quote_shell_arg(&body_file.to_string_lossy());
    let editor = env.write_executable_script(
        "seed-editor.sh",
        &format!("#!/bin/sh\ncat {body_arg} >> \"$1\"\n"),
    );
    env.lore_cmd()
        .env("EDITOR", &editor)
        .env("VISUAL", &editor)
        .args(["new", "-e", title])
        .assert()
        .success();
}

fn assert_terminal_suspended(screen: &termlens::Screen) {
    assert!(
        !screen.alternate_screen(),
        "expected alternate screen disabled while editor is active:\n{screen}"
    );
    assert!(
        screen.cursor_visible(),
        "expected cursor visible while editor is active:\n{screen}"
    );
    assert_eq!(
        screen.mouse_mode(),
        MouseMode::None,
        "expected mouse tracking disabled while editor is active:\n{screen}"
    );
}

fn assert_terminal_resumed(screen: &termlens::Screen) {
    assert!(
        screen.alternate_screen(),
        "expected alternate screen restored after editor exit:\n{screen}"
    );
    assert!(
        !screen.cursor_visible(),
        "expected cursor hidden after editor exit:\n{screen}"
    );
    assert_ne!(
        screen.mouse_mode(),
        MouseMode::None,
        "expected mouse tracking restored after editor exit:\n{screen}"
    );
    let pill = screen.cell(0, 1).expect("header pill cell (0, 1)");
    assert_eq!(
        pill.style().bg,
        Color::Indexed(6),
        "expected cyan header pill bg restored (got {:?}):\n{screen}",
        pill.style().bg
    );
    let bar = screen.cell(0, 10).expect("header bar cell (0, 10)");
    assert_eq!(
        bar.style().bg,
        Color::Rgb(30, 34, 42),
        "expected dark header bar bg restored (got {:?}):\n{screen}",
        bar.style().bg
    );
}

fn max_mouse_line_visible(screen: &termlens::Screen) -> u32 {
    let text = screen.text();
    let mut max_line = 0u32;
    let mut rest = text.as_str();
    while let Some(idx) = rest.find("MOUSE_LINE_") {
        let after = &rest[idx + "MOUSE_LINE_".len()..];
        let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse::<u32>() {
            max_line = max_line.max(n);
        }
        rest = after;
    }
    max_line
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

    for i in 1..=4 {
        env.lore_cmd()
            .args(["new", &format!("Verbose item {i}")])
            .assert()
            .success();
    }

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

    // Verbose PTY renders L:logs, follows live entries while open, scrolls with g/G,
    // and dumps buffered logs to stderr after leaving alternate screen on exit.
    let mut t = spawn_lore_pty_with_options(&env, 130, 18, None, &["--verbose"], &[], Some(500))?;
    t.wait_until(|s| {
        s.contains("Issues & Discussions")
            && s.contains("● smoke")
            && s.contains("L:logs")
            && s.contains("Verbose item 4")
    })?;

    // Trigger refreshes so modal overflows its 12-row viewport, then trigger 3 rapid `j`
    // presses (engaging the 100ms PREVIEW_DEBOUNCE) and immediately open `L`.
    t.send(Key::Char('R'))?;
    t.send(Key::Char('j'))?;
    t.send(Key::Char('j'))?;
    t.send(Key::Char('j'))?;
    t.send(Key::Char('L'))?;

    t.wait_until(|s| {
        s.contains("Verbose Log")
            && s.contains("following")
            && s.contains("get_item")
            && !s.contains("config:")
    })?;

    // Jump to top: pauses follow mode and reveals early startup entries.
    t.send(Key::Char('g'))?;
    t.wait_until(|s| {
        s.contains("Verbose Log")
            && !s.contains("following")
            && s.contains("config:")
            && s.contains("git:")
    })?;

    // Jump to bottom: resumes follow mode and shows latest entries.
    t.send(Key::Char('G'))?;
    t.wait_until(|s| {
        s.contains("Verbose Log") && s.contains("following") && s.contains("get_item")
    })?;

    t.send(Key::Esc)?;
    t.wait_until(|s| !s.contains("Verbose Log") && s.contains("Issues & Discussions"))?;

    t.send(Key::Char('q'))?;
    let status = t.wait_exit()?;
    assert!(status.success(), "unexpected exit status: {status:?}");
    assert_eq!(status.code(), Some(0));

    let post_exit = t.screen();
    assert!(
        !post_exit.alternate_screen(),
        "lore must leave alternate screen on exit"
    );
    let dumped = post_exit.full_text();
    for needle in ["config:", "git:", "hello", "list_items", "get_item"] {
        assert!(
            dumped.contains(needle),
            "expected post-exit stderr dump to contain '{needle}':\n{dumped}"
        );
    }
    Ok(())
}

#[test]
fn tui_editor_suspend_resume_and_open_ref() -> termlens::Result<()> {
    let env = SmokeEnv::new("billing");
    env.init_bare_and_clone(false);

    let args_log = env.tmp_dir.join("editor_args.log");
    let args_log_arg = quote_shell_arg(&args_log.to_string_lossy());
    let fake_editor = env.write_executable_script(
        "fake-tty-editor.sh",
        &format!(
            "#!/bin/sh\n\
             set -eu\n\
             printf '%s\\n' \"$*\" >> {args_log_arg}\n\
             STTY_OUT=\"$(stty -a)\"\n\
             case \" $STTY_OUT \" in\n\
               *\" -icanon \"*|*\" -echo \"*)\n\
                 printf 'RAW_MODE_LEAKED: %s\\n' \"$STTY_OUT\" >&2\n\
                 exit 42\n\
                 ;;\n\
             esac\n\
             printf '\\033[45;33mFAKE_TTY_EDITOR_READY\\033[0m\\n'\n\
             IFS= read -r _line\n\
             case \"$1\" in\n\
               +*)\n\
                 exit 0\n\
                 ;;\n\
             esac\n\
             if grep -q '^title: \"\"' \"$1\"; then\n\
               cat > \"$1\" <<'EOF'\n\
---\n\
title: \"TTY Editor Issue\"\n\
kind: issue\n\
tags: [tty]\n\
repo: billing\n\
---\n\
\n\
Created via TTY editor.\n\
\n\
@ref src/lib.rs:5\n\
EOF\n\
             elif grep -q '^title: .*TTY Editor Issue' \"$1\"; then\n\
               cat > \"$1\" <<'EOF'\n\
---\n\
title: \"TTY Editor Issue Edited\"\n\
kind: issue\n\
tags: [tty]\n\
---\n\
\n\
Created via TTY editor.\n\
\n\
@ref src/lib.rs:5\n\
EOF\n\
             else\n\
               printf '\\nTTY_EDITOR_REPLY_OK\\n' >> \"$1\"\n\
             fi\n"
        ),
    );

    let mut t = spawn_lore_pty(&env, 100, 30, Some(&fake_editor))?;
    t.wait_until(|s| s.contains("Issues & Discussions") && s.contains("● smoke"))?;

    // `n`: create item with single-line @ref src/lib.rs:5.
    t.send(Key::Char('n'))?;
    t.wait_until(|s| !s.alternate_screen() && s.contains("FAKE_TTY_EDITOR_READY"))?;
    assert_terminal_suspended(&t.screen());
    t.send(Key::Enter)?;
    t.wait_until(|s| {
        s.alternate_screen()
            && !s.cursor_visible()
            && s.contains("repo: billing > #1")
            && s.contains("TTY Editor Issue")
            && s.contains("src/lib.rs:2-8")
    })?;
    assert_terminal_resumed(&t.screen());

    // `r`: reply.
    t.send(Key::Char('r'))?;
    t.wait_until(|s| !s.alternate_screen() && s.contains("FAKE_TTY_EDITOR_READY"))?;
    assert_terminal_suspended(&t.screen());
    t.send(Key::Enter)?;
    t.wait_until(|s| {
        s.alternate_screen()
            && !s.cursor_visible()
            && s.contains("TTY_EDITOR_REPLY_OK")
            && s.contains("1 reply")
    })?;
    assert_terminal_resumed(&t.screen());

    // `e`: edit item via picker.
    t.send(Key::Char('e'))?;
    t.wait_until(|s| s.contains("Select target to edit"))?;
    t.send(Key::Enter)?;
    t.wait_until(|s| !s.alternate_screen() && s.contains("FAKE_TTY_EDITOR_READY"))?;
    assert_terminal_suspended(&t.screen());
    t.send(Key::Enter)?;
    t.wait_until(|s| {
        s.alternate_screen() && !s.cursor_visible() && s.contains("TTY Editor Issue Edited")
    })?;
    assert_terminal_resumed(&t.screen());

    // `o`: open focused @ref at line in $EDITOR (+5 <work_repo>/src/lib.rs).
    t.send(Key::Char('o'))?;
    t.wait_until(|s| !s.alternate_screen() && s.contains("FAKE_TTY_EDITOR_READY"))?;
    assert_terminal_suspended(&t.screen());
    t.send(Key::Enter)?;
    t.wait_until(|s| {
        s.alternate_screen() && !s.cursor_visible() && s.contains("TTY Editor Issue Edited")
    })?;
    assert_terminal_resumed(&t.screen());

    let recorded = std::fs::read_to_string(&args_log).expect("read editor args log");
    let last_line = recorded.lines().last().expect("at least one editor call");
    let expected_path = env.work_repo.join("src/lib.rs");
    assert!(
        last_line.contains("+5")
            && last_line.contains(&expected_path.to_string_lossy().to_string()),
        "expected last editor call to open +5 {}, got: {last_line}",
        expected_path.display()
    );

    t.send(Key::Char('q'))?;
    t.wait_until(|s| s.contains("Issues & Discussions"))?;
    t.send(Key::Char('q'))?;
    let status = t.wait_exit()?;
    assert!(status.success(), "unexpected exit status: {status:?}");
    assert_eq!(status.code(), Some(0));
    Ok(())
}

#[test]
fn tui_clipboard_osc52_and_native_fallback() -> termlens::Result<()> {
    let env = SmokeEnv::new("billing");
    env.init_bare_and_clone(false);
    env.lore_cmd()
        .args(["new", "Clipboard target"])
        .assert()
        .success();

    // Sub-case A: headless/SSH-like env (no DISPLAY or WAYLAND_DISPLAY) -> OSC 52 only.
    let mut osc_only = spawn_lore_pty(&env, 100, 30, None)?;
    osc_only.wait_until(|s| s.contains("Clipboard target"))?;
    osc_only.send(Key::Enter)?;
    osc_only.wait_until(|s| s.contains("r:reply") && s.contains("Clipboard target"))?;
    osc_only.send(Key::Char('y'))?;
    osc_only.wait_until(|s| {
        s.clipboard()
            .is_some_and(|c| c.text() == Some("Refs #1") && c.targets() == "c")
            && s.contains("Sent 'Refs #1' via OSC 52 clipboard")
    })?;
    osc_only.send(Key::Char('q'))?;
    osc_only.wait_until(|s| s.contains("Issues & Discussions"))?;
    osc_only.send(Key::Char('q'))?;
    assert!(osc_only.wait_exit()?.success());

    // Sub-case B: fake wl-copy on PATH with WAYLAND_DISPLAY -> native + OSC 52.
    let clip_bin = env.tmp_dir.join("clip-bin");
    std::fs::create_dir_all(&clip_bin).expect("create clip-bin dir");
    let capture_file = env.tmp_dir.join("wl-copy-capture.txt");
    let capture_arg = quote_shell_arg(&capture_file.to_string_lossy());
    let wl_copy_script = clip_bin.join("wl-copy");
    std::fs::write(&wl_copy_script, format!("#!/bin/sh\ncat > {capture_arg}\n"))
        .expect("write fake wl-copy");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&wl_copy_script)
            .expect("stat wl-copy")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&wl_copy_script, perms).expect("chmod wl-copy");
    }

    let inherited_path =
        std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));
    let mut new_path = OsString::from(&clip_bin);
    new_path.push(":");
    new_path.push(inherited_path);

    let extra_env = [
        ("PATH", new_path),
        ("WAYLAND_DISPLAY", OsString::from("wayland-test")),
    ];
    let mut native = spawn_lore_pty_with_options(&env, 100, 30, None, &[], &extra_env, None)?;
    native.wait_until(|s| s.contains("Clipboard target"))?;
    native.send(Key::Enter)?;
    native.wait_until(|s| s.contains("r:reply") && s.contains("Clipboard target"))?;
    native.send(Key::Char('y'))?;
    native.wait_until(|s| {
        s.clipboard()
            .is_some_and(|c| c.text() == Some("Refs #1") && c.targets() == "c")
            && s.contains("Copied 'Refs #1' to clipboard")
    })?;
    assert_eq!(
        std::fs::read_to_string(&capture_file).expect("read wl-copy capture"),
        "Refs #1"
    );
    native.send(Key::Char('q'))?;
    native.wait_until(|s| s.contains("Issues & Discussions"))?;
    native.send(Key::Char('q'))?;
    assert!(native.wait_exit()?.success());
    Ok(())
}

#[test]
fn tui_live_window_resize_across_split_threshold() -> termlens::Result<()> {
    let env = SmokeEnv::new("billing");
    env.init_bare_and_clone(false);
    seed_item_with_body(&env, "Resize Alpha", "ALPHA_PREVIEW_TOKEN_101\n");
    seed_item_with_body(&env, "Resize Beta", "BETA_PREVIEW_TOKEN_202\n");

    let mut t = spawn_lore_pty(&env, 100, 30, None)?;
    t.wait_until(|s| s.contains("Issues & Discussions") && s.contains("Resize Beta"))?;
    assert!(
        !t.screen().contains("Preview — Enter to open"),
        "expected single-pane at 100 cols"
    );

    // 119 cols remains single-pane.
    let s119 = t.resize_and_wait(119, 30, |s| {
        s.contains("Issues & Discussions") && !s.contains("Preview — Enter to open")
    })?;
    assert!(!s119.contains("Preview — Enter to open"));

    // 120 cols crosses WIDE_SPLIT_THRESHOLD and fetches Preview live.
    t.resize_and_wait(120, 30, |s| {
        s.contains("Preview — Enter to open") && s.contains("BETA_PREVIEW_TOKEN_202")
    })?;

    // 130 cols renders balanced rounded borders for both panes.
    let s130 = t.resize_and_wait(130, 30, |s| {
        let top = s.row_text(1);
        let bot = s.row_text(28);
        s.contains("Preview — Enter to open")
            && s.contains("BETA_PREVIEW_TOKEN_202")
            && top.matches('╭').count() == 2
            && top.matches('╮').count() == 2
            && bot.matches('╰').count() == 2
            && bot.matches('╯').count() == 2
    })?;
    assert_eq!(s130.row_text(1).matches('╭').count(), 2);
    assert_eq!(s130.row_text(28).matches('╰').count(), 2);

    // Back down to 100 cols collapses cleanly to single pane.
    let s100 = t.resize_and_wait(100, 30, |s| {
        let top = s.row_text(1);
        let bot = s.row_text(28);
        s.contains("Issues & Discussions")
            && !s.contains("Preview — Enter to open")
            && top.matches('╭').count() == 1
            && top.matches('╮').count() == 1
            && bot.matches('╰').count() == 1
            && bot.matches('╯').count() == 1
    })?;
    assert_eq!(s100.row_text(1).matches('╭').count(), 1);
    assert_eq!(s100.row_text(28).matches('╰').count(), 1);

    // Thread View reflows cleanly across live resizes.
    t.send(Key::Enter)?;
    t.wait_until(|s| s.contains("r:reply") && s.contains("BETA_PREVIEW_TOKEN_202"))?;
    t.resize_and_wait(130, 30, |s| {
        s.contains("Resize Beta") && s.contains("BETA_PREVIEW_TOKEN_202")
    })?;
    t.resize_and_wait(90, 30, |s| {
        s.contains("Resize Beta") && s.contains("BETA_PREVIEW_TOKEN_202")
    })?;

    t.send(Key::Char('q'))?;
    t.wait_until(|s| s.contains("Issues & Discussions"))?;
    t.send(Key::Char('q'))?;
    let status = t.wait_exit()?;
    assert!(status.success(), "unexpected exit status: {status:?}");
    assert_eq!(status.code(), Some(0));
    Ok(())
}

#[test]
fn tui_disconnect_banner_preserves_state_and_reconnects() -> termlens::Result<()> {
    let env = SmokeEnv::new("billing");
    env.init_bare_and_clone(false);
    seed_item_with_body(&env, "Survives disconnect", "DISCONNECT_BODY_MARKER_88\n");

    let pid_file = env.tmp_dir.join("lored.pids");
    let pid_file_arg = quote_shell_arg(&pid_file.to_string_lossy());
    let wrapper = env.write_executable_script(
        "lored-pid-wrapper.sh",
        &format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$$\" >> {pid_file_arg}\n\
             exec {}\n",
            env.local_cmd()
        ),
    );
    let extra_env = [(
        "LORE_LOCAL_CMD",
        OsString::from(quote_shell_arg(&wrapper.to_string_lossy())),
    )];

    let mut t = spawn_lore_pty_with_options(&env, 100, 30, None, &[], &extra_env, None)?;
    t.wait_until(|s| s.contains("● smoke") && s.contains("Survives disconnect"))?;

    t.send(Key::Enter)?;
    t.wait_until(|s| s.contains("r:reply") && s.contains("DISCONNECT_BODY_MARKER_88"))?;

    let pids_before = std::fs::read_to_string(&pid_file).expect("read initial pid file");
    let pid_lines_before: Vec<&str> = pids_before.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(
        pid_lines_before.len(),
        1,
        "expected exactly 1 lored pid before kill, got: {pid_lines_before:?}"
    );
    let pid1 = pid_lines_before[0];

    let kill_status = Command::new("kill")
        .args(["-9", pid1])
        .status()
        .expect("run kill -9");
    assert!(kill_status.success(), "kill -9 {pid1} failed");

    // Idle TuiWorker waits on req_rx.recv(); triggering `R` surfaces the broken pipe
    // and enters the sticky-red backoff cooldown.
    t.send(Key::Char('R'))?;
    t.wait_until(|s| s.contains("Disconnected — retry 1/5 in"))?;

    let disc_screen = t.screen();
    let banner_cell = disc_screen.cell(1, 2).expect("banner cell (1, 2)");
    assert_eq!(
        banner_cell.style().bg,
        Color::Indexed(1),
        "expected red background on disconnect banner (got {:?}):\n{disc_screen}",
        banner_cell.style().bg
    );
    assert!(
        banner_cell.style().bold,
        "expected bold text on disconnect banner:\n{disc_screen}"
    );
    assert!(
        disc_screen.contains("Survives disconnect")
            && disc_screen.contains("DISCONNECT_BODY_MARKER_88"),
        "expected thread state preserved during disconnect:\n{disc_screen}"
    );

    // Either automatic backoff fires within ~2s or double-R forces it immediately.
    t.wait_until(|s| {
        !s.contains("Disconnected — retry")
            && s.contains("● smoke")
            && s.contains("DISCONNECT_BODY_MARKER_88")
    })?;

    let pids_after = std::fs::read_to_string(&pid_file).expect("read pid file after reconnect");
    let pid_lines_after: Vec<&str> = pids_after.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(
        pid_lines_after.len(),
        2,
        "expected 2 lored pids after reconnect, got: {pid_lines_after:?}"
    );
    assert_ne!(
        pid_lines_after[0], pid_lines_after[1],
        "expected a new lored PID after reconnect"
    );

    // Confirm mutations work over the reconnected session.
    t.send(Key::Char('p'))?;
    t.wait_until(|s| s.contains("*pinned") || s.contains("Pinned #1"))?;

    t.send(Key::Char('q'))?;
    t.wait_until(|s| s.contains("Issues & Discussions"))?;
    t.send(Key::Char('q'))?;
    let status = t.wait_exit()?;
    assert!(status.success(), "unexpected exit status: {status:?}");
    assert_eq!(status.code(), Some(0));
    Ok(())
}

#[test]
fn tui_mouse_wheel_scrolling_and_burst_coalescing() -> termlens::Result<()> {
    let env = SmokeEnv::new("billing");
    env.init_bare_and_clone(false);

    for i in 1..=3 {
        env.lore_cmd()
            .args(["new", &format!("Mouse item {i}")])
            .assert()
            .success();
    }
    seed_item_with_body(&env, "Mouse item 4", "ITEM_FOUR_PREVIEW_MARKER\n");
    let long_body = (1..=45)
        .map(|i| format!("- MOUSE_LINE_{i:02}"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    seed_item_with_body(&env, "Mouse item 5", &long_body);

    let mut t = spawn_lore_pty_with_args(&env, 130, 30, None, &["--verbose"])?;
    t.wait_until(|s| {
        s.contains("Issues & Discussions")
            && s.contains("Preview — Enter to open")
            && s.contains("MOUSE_LINE_01")
    })?;

    // 1. Wide Preview pane scroll down & up (right 60%: col 90, row 8).
    let max_preview = max_mouse_line_visible(&t.screen());
    assert!(
        max_preview > 0 && max_preview < 45,
        "expected partial preview body initially, max_preview={max_preview}"
    );
    let next_preview_marker = format!("MOUSE_LINE_{:02}", max_preview + 1);
    t.scroll(90, 8, Scroll::Down)?;
    t.wait_until(|s| s.contains(&next_preview_marker))?;

    t.scroll(90, 8, Scroll::Up)?;
    t.wait_until(|s| s.contains("MOUSE_LINE_01") && !s.contains(&next_preview_marker))?;

    // 2. List pane SGR burst coalescing: 3 wheel-down events in a single write()
    //    must coalesce within MOUSE_SCROLL_COALESCE (25ms) into 1 step (#5 -> #4, not #2).
    t.send_str("\x1b[<65;11;6M\x1b[<65;11;6M\x1b[<65;11;6M")?;
    t.wait_until(|s| s.contains("ITEM_FOUR_PREVIEW_MARKER"))?;

    // Scroll back up one notch to #5 (opposite direction is never coalesced).
    t.scroll(10, 5, Scroll::Up)?;
    t.wait_until(|s| s.contains("MOUSE_LINE_01"))?;

    // 3. Thread View feed scroll down & up.
    t.send(Key::Enter)?;
    t.wait_until(|s| s.contains("r:reply") && s.contains("MOUSE_LINE_01"))?;
    let max_thread = max_mouse_line_visible(&t.screen());
    assert!(
        max_thread > 0 && max_thread < 45,
        "expected partial thread body initially, max_thread={max_thread}"
    );
    let next_thread_marker = format!("MOUSE_LINE_{:02}", max_thread + 1);
    t.scroll(40, 10, Scroll::Down)?;
    t.wait_until(|s| s.contains(&next_thread_marker))?;

    t.scroll(40, 10, Scroll::Up)?;
    t.wait_until(|s| s.contains("MOUSE_LINE_01") && !s.contains(&next_thread_marker))?;

    // 4. `L` Verbose Log modal mouse wheel scroll toggles `following` off & back on.
    t.resize_and_wait(130, 16, |s| s.contains("r:reply"))?;
    t.send(Key::Char('L'))?;
    t.wait_until(|s| s.contains("Verbose Log") && s.contains("following"))?;
    t.scroll(65, 8, Scroll::Up)?;
    t.wait_until(|s| s.contains("Verbose Log") && !s.contains("following"))?;
    t.scroll(65, 8, Scroll::Down)?;
    t.wait_until(|s| s.contains("Verbose Log") && s.contains("following"))?;

    t.send(Key::Esc)?;
    t.wait_until(|s| !s.contains("Verbose Log"))?;
    t.send(Key::Char('q'))?;
    t.wait_until(|s| s.contains("Issues & Discussions"))?;
    t.send(Key::Char('q'))?;
    let status = t.wait_exit()?;
    assert!(status.success(), "unexpected exit status: {status:?}");
    assert_eq!(status.code(), Some(0));
    Ok(())
}

#[test]
fn tui_hung_server_slow_grace_timeout_double_r_and_reconnect() -> termlens::Result<()> {
    let env = SmokeEnv::new("billing");
    env.init_bare_and_clone(false);
    env.lore_cmd()
        .args(["new", "Timeout recovery item"])
        .assert()
        .success();

    let recover_flag = env.tmp_dir.join("recover");
    let recover_flag_arg = quote_shell_arg(&recover_flag.to_string_lossy());
    let wrapper = env.write_executable_script(
        "hang-then-recover.sh",
        &format!(
            "#!/bin/sh\n\
             if [ -f {recover_flag_arg} ]; then\n\
               exec {}\n\
             fi\n\
             IFS= read -r _hello\n\
             printf '{{\"req_id\":1,\"type\":\"hello_ok\",\"server_version\":1,\"user\":\"smoke\"}}\\n'\n\
             exec sleep 30\n",
            env.local_cmd()
        ),
    );
    let extra_env = [
        (
            "LORE_LOCAL_CMD",
            OsString::from(quote_shell_arg(&wrapper.to_string_lossy())),
        ),
        ("LORE_LOCAL_TIMEOUT_MS", OsString::from("600")),
        ("LORE_LOCAL_SLOW_GRACE_MS", OsString::from("150")),
        (
            "LORE_LOCAL_BACKOFF_MS",
            OsString::from("5000,5000,5000,5000,5000"),
        ),
    ];

    let mut t = spawn_lore_pty_with_options(&env, 100, 24, None, &[], &extra_env, None)?;

    // Slow-grace yellow badge appears while initial list_items hangs.
    t.wait_until(|s| s.contains("◌ waiting…"))?;

    // Timeout trips -> sticky-red cooldown banner and header indicator.
    t.wait_until(|s| s.contains("✕ retry in") && s.contains("Disconnected — retry 1/5 in"))?;

    // Server recovers; pressing R once arms confirmation, pressing R again forces immediate retry.
    std::fs::write(&recover_flag, "ok").expect("create recover flag");
    t.send(Key::Char('R'))?;
    t.wait_until(|s| s.contains("press R again to force retry"))?;

    t.send(Key::Char('R'))?;
    t.wait_until(|s| s.contains("● smoke") && s.contains("Timeout recovery item"))?;

    t.send(Key::Char('q'))?;
    let status = t.wait_exit()?;
    assert!(status.success(), "unexpected exit status: {status:?}");
    Ok(())
}

#[test]
fn tui_five_failed_retries_enter_manual_only_then_single_r_recovers() -> termlens::Result<()> {
    let env = SmokeEnv::new("billing");
    env.init_bare_and_clone(false);
    env.lore_cmd()
        .args(["new", "Manual recovery item"])
        .assert()
        .success();

    let recover_flag = env.tmp_dir.join("manual_recover");
    let recover_flag_arg = quote_shell_arg(&recover_flag.to_string_lossy());
    let attempts_file = env.tmp_dir.join("attempts.log");
    let attempts_arg = quote_shell_arg(&attempts_file.to_string_lossy());
    let wrapper = env.write_executable_script(
        "fail-until-recovered.sh",
        &format!(
            "#!/bin/sh\n\
             printf 'x\\n' >> {attempts_arg}\n\
             if [ -f {recover_flag_arg} ]; then\n\
               exec {}\n\
             fi\n\
             echo 'simulated outage' >&2\n\
             exit 255\n",
            env.local_cmd()
        ),
    );
    let extra_env = [
        (
            "LORE_LOCAL_CMD",
            OsString::from(quote_shell_arg(&wrapper.to_string_lossy())),
        ),
        ("LORE_LOCAL_TIMEOUT_MS", OsString::from("500")),
        ("LORE_LOCAL_BACKOFF_MS", OsString::from("40,40,40,40,40")),
    ];

    let mut t = spawn_lore_pty_with_options(&env, 100, 24, None, &[], &extra_env, None)?;

    // Wait until all 5 automatic retries fail and TUI settles into manual-only mode.
    t.wait_until(|s| {
        s.contains("✕ disconnected — press R to reconnect")
            && s.contains("Reconnect failed after 5 attempts")
    })?;

    // Wait briefly and verify no further automatic connection attempts are spawned.
    std::thread::sleep(Duration::from_millis(250));
    let attempts = std::fs::read_to_string(&attempts_file).expect("read attempts");
    let count = attempts.lines().count();
    assert_eq!(
        count, 6,
        "expected 1 initial + 5 auto retries = 6 attempts, got {count}"
    );

    // Enable recovery; a single R reconnects immediately (no double-R prompt).
    std::fs::write(&recover_flag, "ok").expect("create recover flag");
    t.send(Key::Char('R'))?;
    t.wait_until(|s| s.contains("● smoke") && s.contains("Manual recovery item"))?;

    t.send(Key::Char('q'))?;
    let status = t.wait_exit()?;
    assert!(status.success(), "unexpected exit status: {status:?}");
    Ok(())
}

#[test]
fn tui_draft_recovery_reopen_prepend_error_fix_and_submit() -> termlens::Result<()> {
    let env = SmokeEnv::new("billing");
    env.init_bare_and_clone(false);

    let draft_record = env.tmp_dir.join("recovered_draft_path.txt");
    let saw_banner = env.tmp_dir.join("saw_error_banner.txt");
    let draft_record_arg = quote_shell_arg(&draft_record.to_string_lossy());
    let saw_banner_arg = quote_shell_arg(&saw_banner.to_string_lossy());

    let fake_editor = env.write_executable_script(
        "fake-editor-recover.sh",
        &format!(
            "#!/bin/sh\n\
             set -eu\n\
             if grep -q '<!-- LORE ERROR:' \"$1\"; then\n\
               printf 'OK' > {saw_banner_arg}\n\
               cat > \"$1\" <<'EOF'\n\
---\n\
title: \"Recovered PTY Issue\"\n\
kind: issue\n\
tags: [recovered]\n\
repo: billing\n\
---\n\
\n\
Fixed ref body.\n\
\n\
@ref src/lib.rs:2-4\n\
EOF\n\
             else\n\
               printf '%s' \"$1\" > {draft_record_arg}\n\
               cat > \"$1\" <<'EOF'\n\
---\n\
title: \"Recovered PTY Issue\"\n\
kind: issue\n\
tags: [recovered]\n\
repo: billing\n\
---\n\
\n\
Initial broken draft.\n\
\n\
@ref nonexistent/file.rs:1-2\n\
EOF\n\
             fi\n"
        ),
    );

    let mut t = spawn_lore_pty(&env, 100, 30, Some(&fake_editor))?;
    t.wait_until(|s| s.contains("Issues & Discussions") && s.contains("● smoke"))?;

    t.send(Key::Char('n'))?;
    t.wait_until(|s| s.contains("Draft Preserved") && s.contains("nonexistent/file.rs"))?;

    let recorded = std::fs::read_to_string(&draft_record).expect("read recorded draft path");
    let draft_path = Path::new(recorded.trim());
    assert!(draft_path.is_file(), "draft should exist before reopen");

    // Reopen draft with Enter, verify error banner was prepended, fix @ref, and submit.
    t.send(Key::Enter)?;
    t.wait_until(|s| {
        s.contains("repo: billing > #1")
            && s.contains("Recovered PTY Issue")
            && s.contains("step_2")
            && s.contains("step_3")
            && s.contains("step_4")
    })?;

    assert_eq!(
        std::fs::read_to_string(&saw_banner).expect("saw_error_banner written"),
        "OK"
    );
    assert!(
        !draft_path.exists(),
        "draft file should be cleaned up after successful recovery submit: '{}'",
        draft_path.display()
    );

    t.send(Key::Char('q'))?;
    t.wait_until(|s| s.contains("Issues & Discussions"))?;
    t.send(Key::Char('q'))?;
    let status = t.wait_exit()?;
    assert!(status.success(), "unexpected exit status: {status:?}");
    assert_eq!(status.code(), Some(0));
    Ok(())
}

#[test]
fn tui_aborted_editor_flows_and_nonzero_exit() -> termlens::Result<()> {
    let env = SmokeEnv::new("billing");
    env.init_bare_and_clone(false);

    let mode_file = env.tmp_dir.join("editor_mode.txt");
    let last_draft = env.tmp_dir.join("last_draft.txt");
    let mode_arg = quote_shell_arg(&mode_file.to_string_lossy());
    let last_draft_arg = quote_shell_arg(&last_draft.to_string_lossy());

    let fake_editor = env.write_executable_script(
        "fake-editor-abort-modes.sh",
        &format!(
            "#!/bin/sh\n\
             set -eu\n\
             printf '%s' \"$1\" > {last_draft_arg}\n\
             MODE=\"$(cat {mode_arg})\"\n\
             case \"$MODE\" in\n\
               empty_new|empty_reply|noop_edit)\n\
                 exit 0\n\
                 ;;\n\
               empty_title_with_body)\n\
                 printf '\\nNotes without title\\n' >> \"$1\"\n\
                 exit 0\n\
                 ;;\n\
               nonzero_exit)\n\
                 printf '\\nSurvives nonzero exit\\n' >> \"$1\"\n\
                 exit 1\n\
                 ;;\n\
               *)\n\
                 exit 99\n\
                 ;;\n\
             esac\n"
        ),
    );

    let mut t = spawn_lore_pty(&env, 100, 30, Some(&fake_editor))?;
    t.wait_until(|s| s.contains("Issues & Discussions") && s.contains("● smoke"))?;

    // 1. Empty new item -> aborted and draft cleaned up.
    std::fs::write(&mode_file, "empty_new").expect("write mode");
    let _ = std::fs::remove_file(&last_draft);
    t.send(Key::Char('n'))?;
    t.wait_until(|s| s.contains("Aborted new item (empty title)"))?;
    let p1 = std::fs::read_to_string(&last_draft).expect("read draft 1");
    assert!(
        !Path::new(p1.trim()).exists(),
        "empty new draft should be deleted"
    );

    // 2. Empty title with non-empty body -> Draft Preserved modal, kept after Esc.
    std::fs::write(&mode_file, "empty_title_with_body").expect("write mode");
    let _ = std::fs::remove_file(&last_draft);
    t.send(Key::Char('n'))?;
    t.wait_until(|s| s.contains("Draft Preserved") && s.contains("Title is empty"))?;
    let p2 = std::fs::read_to_string(&last_draft).expect("read draft 2");
    assert!(
        Path::new(p2.trim()).is_file(),
        "body draft must be preserved"
    );
    t.send(Key::Esc)?;
    t.wait_until(|s| !s.contains("Draft Preserved") && s.contains("Draft preserved at"))?;
    assert!(
        Path::new(p2.trim()).is_file(),
        "body draft must stay on disk after Esc"
    );

    // Seed #1, refresh, and open it.
    env.lore_cmd()
        .args(["new", "Abort flow target"])
        .assert()
        .success();
    t.send(Key::Char('R'))?;
    t.wait_until(|s| s.contains("Abort flow target"))?;
    t.send(Key::Enter)?;
    t.wait_until(|s| s.contains("r:reply") && s.contains("Abort flow target"))?;

    // 3. Empty reply -> aborted and draft cleaned up.
    std::fs::write(&mode_file, "empty_reply").expect("write mode");
    let _ = std::fs::remove_file(&last_draft);
    t.send(Key::Char('r'))?;
    t.wait_until(|s| s.contains("Aborted reply (empty body)"))?;
    let p3 = std::fs::read_to_string(&last_draft).expect("read draft 3");
    assert!(
        !Path::new(p3.trim()).exists(),
        "empty reply draft should be deleted"
    );

    // 4. Unchanged edit -> "No changes made" and draft cleaned up.
    std::fs::write(&mode_file, "noop_edit").expect("write mode");
    let _ = std::fs::remove_file(&last_draft);
    t.send(Key::Char('e'))?;
    t.wait_until(|s| s.contains("No changes made"))?;
    let p4 = std::fs::read_to_string(&last_draft).expect("read draft 4");
    assert!(
        !Path::new(p4.trim()).exists(),
        "noop edit draft should be deleted"
    );

    // 5. Non-zero editor exit -> Draft Preserved modal and file kept on disk.
    std::fs::write(&mode_file, "nonzero_exit").expect("write mode");
    let _ = std::fs::remove_file(&last_draft);
    t.send(Key::Char('r'))?;
    t.wait_until(|s| s.contains("Draft Preserved"))?;
    let p5 = std::fs::read_to_string(&last_draft).expect("read draft 5");
    assert!(Path::new(p5.trim()).is_file(), "nonzero draft must survive");
    t.send(Key::Esc)?;
    t.wait_until(|s| !s.contains("Draft Preserved") && s.contains("Draft preserved at"))?;
    assert!(
        Path::new(p5.trim()).is_file(),
        "nonzero draft must stay on disk after Esc"
    );

    t.send(Key::Char('q'))?;
    t.wait_until(|s| s.contains("Issues & Discussions"))?;
    t.send(Key::Char('q'))?;
    let status = t.wait_exit()?;
    assert!(status.success(), "unexpected exit status: {status:?}");
    assert_eq!(status.code(), Some(0));
    Ok(())
}

#[test]
fn tui_edit_comment_via_picker_and_non_author_rejection() -> termlens::Result<()> {
    let env = SmokeEnv::new("billing");
    env.init_bare_and_clone(false);

    // Seed #1 owned by `alice`, not `smoke`.
    let alice_local_cmd = [
        quote_shell_arg(&common::lored_bin().to_string_lossy()),
        "--db".to_string(),
        quote_shell_arg(&env.db_path.to_string_lossy()),
        "--user".to_string(),
        quote_shell_arg("alice"),
        "--repos-dir".to_string(),
        quote_shell_arg(&env.repos_dir.to_string_lossy()),
    ]
    .join(" ");
    env.lore_cmd()
        .env("LORE_LOCAL_CMD", alice_local_cmd)
        .args(["new", "Alice owned item"])
        .assert()
        .success();

    let count_file = env.tmp_dir.join("reply_count.txt");
    let count_arg = quote_shell_arg(&count_file.to_string_lossy());
    let fake_editor = env.write_executable_script(
        "fake-editor-edit-comment.sh",
        &format!(
            "#!/bin/sh\n\
             set -eu\n\
             if grep -q 'SMOKE_REPLY_TWO' \"$1\"; then\n\
               printf 'SMOKE_REPLY_TWO_EDITED\\n' > \"$1\"\n\
             else\n\
               if [ -f {count_arg} ]; then\n\
                 printf '2' > {count_arg}\n\
                 printf '\\nSMOKE_REPLY_TWO\\n' >> \"$1\"\n\
               else\n\
                 printf '1' > {count_arg}\n\
                 printf '\\nSMOKE_REPLY_ONE\\n' >> \"$1\"\n\
               fi\n\
             fi\n"
        ),
    );

    let mut t = spawn_lore_pty(&env, 100, 30, Some(&fake_editor))?;
    t.wait_until(|s| s.contains("Issues & Discussions") && s.contains("Alice owned item"))?;

    t.send(Key::Enter)?;
    t.wait_until(|s| s.contains("r:reply") && s.contains("Alice owned item"))?;

    // Non-author with 0 own targets gets rejection notice.
    t.send(Key::Char('e'))?;
    t.wait_until(|s| s.contains("Nothing editable (only the original author may edit)"))?;

    // Post two replies as `smoke`.
    t.send(Key::Char('r'))?;
    t.wait_until(|s| s.contains("SMOKE_REPLY_ONE") && s.contains("1 reply"))?;

    t.send(Key::Char('r'))?;
    t.wait_until(|s| s.contains("SMOKE_REPLY_TWO") && s.contains("2 replies"))?;

    // Open Edit Picker, select second comment with `j`, edit it, confirm first reply intact.
    t.send(Key::Char('e'))?;
    t.wait_until(|s| s.contains("Select target to edit") && s.contains("SMOKE_REPLY_TWO"))?;
    t.send(Key::Char('j'))?;
    t.send(Key::Enter)?;
    t.wait_until(|s| s.contains("SMOKE_REPLY_TWO_EDITED") && s.contains("SMOKE_REPLY_ONE"))?;

    t.send(Key::Char('q'))?;
    t.wait_until(|s| s.contains("Issues & Discussions"))?;
    t.send(Key::Char('q'))?;
    let status = t.wait_exit()?;
    assert!(status.success(), "unexpected exit status: {status:?}");
    assert_eq!(status.code(), Some(0));
    Ok(())
}

#[test]
fn tui_list_filters_tag_edit_direct_open_and_cursor_position() -> termlens::Result<()> {
    let env = SmokeEnv::new("billing");
    env.init_bare_and_clone(false);

    env.lore_cmd()
        .args(["new", "-t", "alpha", "Filter alpha issue"])
        .assert()
        .success();
    env.lore_cmd()
        .args(["new", "-d", "-t", "beta", "Filter beta discussion"])
        .assert()
        .success();
    env.lore_cmd()
        .args(["new", "--repo", "ops", "Cross repo ops issue"])
        .assert()
        .success();

    let mut t = spawn_lore_pty_with_args(&env, 100, 24, None, &["--verbose"])?;
    t.wait_until(|s| {
        s.contains("Issues & Discussions")
            && s.contains("Filter alpha issue")
            && s.contains("Filter beta discussion")
            && !s.contains("Cross repo ops issue")
    })?;

    // Kind filter cycling with Tab.
    t.send(Key::Tab)?;
    t.wait_until(|s| {
        s.contains("issues")
            && s.contains("Filter alpha issue")
            && !s.contains("Filter beta discussion")
    })?;
    t.send(Key::Tab)?;
    t.wait_until(|s| {
        s.contains("discussions")
            && s.contains("Filter beta discussion")
            && !s.contains("Filter alpha issue")
    })?;
    t.send(Key::Tab)?;
    t.wait_until(|s| {
        s.contains("all kinds")
            && s.contains("Filter alpha issue")
            && s.contains("Filter beta discussion")
    })?;

    // Repo scope toggle with `a`.
    t.send(Key::Char('a'))?;
    t.wait_until(|s| s.contains("ALL REPOS") && s.contains("Cross repo ops issue"))?;
    t.send(Key::Char('a'))?;
    t.wait_until(|s| s.contains("repo: billing") && !s.contains("Cross repo ops issue"))?;

    // Pin toggle with `p` in List View (newest item #2 is selected initially).
    t.send(Key::Char('p'))?;
    t.wait_until(|s| s.contains("* #2"))?;
    t.send(Key::Char('p'))?;
    t.wait_until(|s| !s.contains("* #2") && s.contains("Unpinned #2"))?;

    // Tag filter (`t`): invalid tag rejected & kept open, valid tag filters, empty clears.
    t.send(Key::Char('t'))?;
    t.wait_until(|s| s.contains("Filter tag:"))?;
    t.send_str("bad tag!")?;
    t.send(Key::Enter)?;
    t.wait_until(|s| {
        s.contains("Filter tag: bad tag!") && !s.row_text(23).contains("Enter:apply tag")
    })?;
    t.send(Key::Ctrl('u'))?;
    t.send_str("beta")?;
    t.send(Key::Enter)?;
    t.wait_until(|s| {
        s.contains("tag:beta")
            && s.contains("Filter beta discussion")
            && !s.contains("Filter alpha issue")
    })?;
    t.send(Key::Char('t'))?;
    t.wait_until(|s| s.contains("Filter tag: beta"))?;
    t.send(Key::Ctrl('u'))?;
    t.send(Key::Enter)?;
    t.wait_until(|s| !s.contains("tag:beta") && s.contains("Filter alpha issue"))?;

    // UTF-8 cursor movement inside `/` search prompt.
    t.send(Key::Char('/'))?;
    t.wait_until(|s| s.contains("Search:"))?;
    t.send_str("éa")?;
    t.wait_until(|s| s.contains("Search: éa"))?;
    let (r1, c1, vis1) = t.screen().cursor();
    assert!(vis1, "cursor should be visible in search prompt");
    t.send(Key::Left)?;
    t.wait_until(|s| s.cursor() == (r1, c1 - 1, true))?;
    t.send(Key::Char('b'))?;
    t.wait_until(|s| s.contains("Search: éba"))?;
    t.send(Key::Esc)?;
    t.wait_until(|s| !s.contains("Search: éba") && s.contains("Issues & Discussions"))?;

    // Select #1 (bottom item in billing) and open Thread View.
    t.send(Key::End)?;
    t.send(Key::Enter)?;
    t.wait_until(|s| s.contains("repo: billing > #1") && s.contains("Filter alpha issue"))?;

    // Edit tags (`t`) in Thread View: invalid rejected, valid saved.
    t.send(Key::Char('t'))?;
    t.wait_until(|s| s.contains("Edit tags (comma-separated):"))?;
    t.send(Key::Ctrl('u'))?;
    t.send_str("bad tag!")?;
    t.send(Key::Enter)?;
    t.wait_until(|s| {
        s.contains("Edit tags (comma-separated): bad tag!")
            && !s.row_text(23).contains("Enter:save tags")
    })?;
    t.send(Key::Ctrl('u'))?;
    t.send_str("ops, core")?;
    t.send(Key::Enter)?;
    t.wait_until(|s| s.contains("tags: core, ops"))?;

    // Close #1 and cycle status filter (`s`) in List View.
    t.send(Key::Char('x'))?;
    t.wait_until(|s| s.contains("[closed]"))?;
    t.send(Key::Char('q'))?;
    t.wait_until(|s| {
        s.contains("Issues & Discussions")
            && !s.contains("Filter alpha issue")
            && s.contains("Filter beta discussion")
    })?;
    t.send(Key::Char('s'))?;
    t.wait_until(|s| {
        s.contains("closed")
            && s.contains("Filter alpha issue")
            && !s.contains("Filter beta discussion")
    })?;
    t.send(Key::Char('s'))?;
    t.wait_until(|s| {
        s.contains("all status")
            && s.contains("Filter alpha issue")
            && s.contains("Filter beta discussion")
    })?;
    t.send(Key::Char('s'))?;
    t.wait_until(|s| s.row_text(0).contains("open"))?;

    // Scrollable Help overlay on 100x24.
    t.send(Key::Char('?'))?;
    t.wait_until(|s| {
        s.contains("Keybindings") && s.contains("j/k:scroll") && !s.contains("Open focused @ref")
    })?;
    t.send(Key::Char('G'))?;
    t.wait_until(|s| s.contains("Open focused @ref") && s.contains("] / ["))?;
    t.send(Key::Esc)?;
    t.wait_until(|s| !s.contains("Keybindings") && s.contains("Issues & Discussions"))?;

    // Clear Verbose Log modal with `c`.
    t.send(Key::Char('L'))?;
    t.wait_until(|s| s.contains("Verbose Log") && !s.contains("0 entries"))?;
    t.send(Key::Char('c'))?;
    t.wait_until(|s| {
        s.contains("Verbose Log (0 entries)") && s.contains("No verbose output recorded yet.")
    })?;
    t.send(Key::Esc)?;
    t.wait_until(|s| !s.contains("Verbose Log") && s.contains("Issues & Discussions"))?;

    t.send(Key::Char('q'))?;
    let status = t.wait_exit()?;
    assert!(status.success(), "unexpected exit status: {status:?}");
    assert_eq!(status.code(), Some(0));

    // Direct `lore 1` launch opens directly into Thread View.
    let mut direct = spawn_lore_pty_with_args(&env, 100, 24, None, &["1"])?;
    direct.wait_until(|s| {
        s.contains("repo: billing > #1")
            && s.contains("Filter alpha issue")
            && s.contains("r:reply")
    })?;
    direct.send(Key::Char('q'))?;
    direct.wait_until(|s| s.contains("Issues & Discussions"))?;
    direct.send(Key::Char('q'))?;
    let status2 = direct.wait_exit()?;
    assert!(status2.success(), "unexpected exit status: {status2:?}");
    assert_eq!(status2.code(), Some(0));
    Ok(())
}

#[test]
fn tui_multi_ref_cycling_scrolls_and_opens_comment_ref() -> termlens::Result<()> {
    let env = SmokeEnv::new("billing");
    env.init_bare_and_clone(false);

    let mut body = String::from("Body intro\n\n@ref src/lib.rs:2\n\n");
    for i in 1..=30 {
        body.push_str(&format!("FILLER_{i:02}\n\n"));
    }
    seed_item_with_body(&env, "Multi ref thread", &body);

    let open_args_log = env.tmp_dir.join("open_ref_args.log");
    let open_args_arg = quote_shell_arg(&open_args_log.to_string_lossy());
    let fake_editor = env.write_executable_script(
        "fake-editor-multi-ref.sh",
        &format!(
            "#!/bin/sh\n\
             set -eu\n\
             case \"$1\" in\n\
               +*)\n\
                 printf '%s\\n' \"$*\" >> {open_args_arg}\n\
                 exit 0\n\
                 ;;\n\
             esac\n\
             printf '\\nReply with ref:\\n\\n@ref src/lib.rs:10\\n' >> \"$1\"\n"
        ),
    );

    let mut t = spawn_lore_pty(&env, 100, 24, Some(&fake_editor))?;
    t.wait_until(|s| s.contains("Issues & Discussions") && s.contains("Multi ref thread"))?;

    t.send(Key::Enter)?;
    t.wait_until(|s| s.contains("repo: billing > #1") && s.contains("src/lib.rs:1-5"))?;

    // Reply with @ref src/lib.rs:10 (below the 30 filler lines, so wait on footer notice).
    t.send(Key::Char('r'))?;
    t.wait_until(|s| s.contains("Posted reply on #1"))?;

    // Scroll to top so comment @ref is off-screen, then cycle `]` twice.
    t.send(Key::Home)?;
    t.wait_until(|s| s.contains("src/lib.rs:1-5") && !s.contains("src/lib.rs:7-12"))?;

    t.send(Key::Char(']'))?;
    t.wait_until(|s| s.contains("▶ src/lib.rs:1-5"))?;

    t.send(Key::Char(']'))?;
    t.wait_until(|s| s.contains("▶ src/lib.rs:7-12") && s.contains("1 reply"))?;

    // Open focused comment @ref via `o` and assert editor got +10 <work_repo>/src/lib.rs.
    t.send(Key::Char('o'))?;
    let expected_path = env.work_repo.join("src/lib.rs");
    let deadline = std::time::Instant::now() + PTY_TIMEOUT;
    let recorded = loop {
        if let Ok(content) = std::fs::read_to_string(&open_args_log)
            && !content.trim().is_empty()
        {
            break content;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for open_ref_args.log"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    t.wait_until(|s| s.alternate_screen() && s.contains("▶ src/lib.rs:7-12"))?;
    assert!(
        recorded.contains("+10") && recorded.contains(&expected_path.to_string_lossy().to_string()),
        "expected editor args to contain +10 {}, got: {recorded:?}",
        expected_path.display()
    );

    t.send(Key::Char('q'))?;
    t.wait_until(|s| s.contains("Issues & Discussions"))?;
    t.send(Key::Char('q'))?;
    let status = t.wait_exit()?;
    assert!(status.success(), "unexpected exit status: {status:?}");
    assert_eq!(status.code(), Some(0));
    Ok(())
}
