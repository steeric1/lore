//! Interactive Ratatui TUI for `lore`.

pub mod highlight;
pub mod render;
pub mod search;
pub mod state;
pub mod worker;

use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::Utc;
use crossterm::cursor;
use crossterm::event::{self, DisableMouseCapture, EnableMouseCapture, Event};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};

use crate::clipboard;
use crate::config::TransportTarget;
use crate::editor::{
    DraftFile, NewItemDraftResult, create_draft_file, format_edit_comment_template,
    format_edit_item_template, format_new_item_template, format_reply_template,
    open_file_at_line_in_editor, parse_edit_item_draft, parse_new_item_draft,
    prepend_error_comment, resolve_editor_with_source, spawn_editor_on_file, strip_html_comments,
};
use crate::git::GitContext;
use crate::refs::{RefResolutionOutput, resolve_refs_for_body_with_log};
use crate::transport::CreateItemParams;
use crate::tui::highlight::ThreadRenderCache;
use crate::tui::state::{
    App, DraftKind, DraftSubmission, EditorOutcome, PendingDraft, TuiTiming, UiAction,
};
use crate::tui::worker::{TuiWorker, WorkerRequest};
use crate::verbose::{LogKind, VerboseLogEntry, VerboseSink, stderr_sink, write_entry_to_stderr};

const IDLE_POLL_INTERVAL: Duration = Duration::from_millis(250);
const INPUT_READER_POLL: Duration = Duration::from_millis(20);
const MAX_EVENTS_PER_FRAME: usize = 64;

enum LoopEvent {
    Terminal(Event),
    TerminalError(std::io::Error),
    Wake,
}

struct InputReader {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl InputReader {
    fn spawn(tx: Sender<LoopEvent>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match event::poll(INPUT_READER_POLL) {
                    Ok(true) => match event::read() {
                        Ok(ev) => {
                            if tx.send(LoopEvent::Terminal(ev)).is_err() {
                                break;
                            }
                        }
                        Err(err) => {
                            let _ = tx.send(LoopEvent::TerminalError(err));
                            break;
                        }
                    },
                    Ok(false) => {}
                    Err(err) => {
                        let _ = tx.send(LoopEvent::TerminalError(err));
                        break;
                    }
                }
            }
        });
        Self {
            stop,
            handle: Some(handle),
        }
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for InputReader {
    fn drop(&mut self) {
        self.stop();
    }
}

fn needs_terminal_suspend(action: &UiAction) -> bool {
    matches!(
        action,
        UiAction::OpenEditor { .. }
            | UiAction::ReopenDraft { .. }
            | UiAction::OpenCodeRefInEditor { .. }
    )
}

struct MouseCaptureGuard;

impl MouseCaptureGuard {
    fn enable() -> Result<Self> {
        execute!(std::io::stdout(), EnableMouseCapture)?;
        Ok(Self)
    }
}

impl Drop for MouseCaptureGuard {
    fn drop(&mut self) {
        let _ = execute!(std::io::stdout(), DisableMouseCapture);
    }
}

fn dispatch_all(worker: &TuiWorker, reqs: Vec<WorkerRequest>) {
    for req in reqs {
        worker.send(req);
    }
}

/// Temporarily suspends Ratatui raw mode and alternate screen, executes `f`, and always restores.
fn suspend_and_run<F, T>(terminal: &mut ratatui::DefaultTerminal, f: F) -> Result<T>
where
    F: FnOnce() -> T,
{
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        DisableMouseCapture,
        LeaveAlternateScreen,
        cursor::Show
    )?;

    let out = f();

    let enter_res = execute!(
        terminal.backend_mut(),
        EnterAlternateScreen,
        EnableMouseCapture
    );
    let raw_res = enable_raw_mode();
    let clear_res = terminal.clear();
    enter_res?;
    raw_res?;
    clear_res?;

    Ok(out)
}

fn template_for_draft(kind: &DraftKind) -> String {
    match kind {
        DraftKind::NewItem {
            default_repo,
            branch,
            commit_sha,
        } => format_new_item_template(default_repo, branch.as_deref(), commit_sha.as_deref()),
        DraftKind::Reply {
            item_id,
            item_title,
            ..
        } => format_reply_template(*item_id, item_title),
        DraftKind::EditItem {
            original_title,
            original_kind,
            original_tags,
            original_body,
            ..
        } => {
            format_edit_item_template(original_title, *original_kind, original_tags, original_body)
        }
        DraftKind::EditComment {
            comment_id,
            item_id,
            original_body,
            ..
        } => format_edit_comment_template(*comment_id, *item_id, original_body),
    }
}

fn failed_draft(kind: DraftKind, draft_path: PathBuf, error_message: String) -> EditorOutcome {
    EditorOutcome::Failed {
        draft: PendingDraft {
            kind,
            draft_path,
            error_message,
        },
    }
}

fn resolve_refs_collecting(
    app: &mut App,
    body: &str,
    repo: &str,
) -> Result<RefResolutionOutput, crate::error::RefError> {
    if !app.verbose {
        return resolve_refs_for_body_with_log(body, repo, app.git_ctx.as_ref(), None);
    }
    let collected = Arc::new(Mutex::new(Vec::new()));
    let collected_clone = Arc::clone(&collected);
    let sink: VerboseSink = Arc::new(move |entry| {
        if let Ok(mut guard) = collected_clone.lock() {
            guard.push(entry);
        }
    });
    let res = resolve_refs_for_body_with_log(body, repo, app.git_ctx.as_ref(), Some(&sink));
    if let Ok(entries) = collected.lock() {
        for entry in entries.iter() {
            app.log_verbose(entry.kind, entry.message.clone());
        }
    }
    res
}

fn parse_and_resolve_draft(app: &mut App, kind: DraftKind, draft_path: PathBuf) -> EditorOutcome {
    let raw = match std::fs::read_to_string(&draft_path) {
        Ok(text) => text,
        Err(err) => {
            return failed_draft(
                kind,
                draft_path,
                format!("failed to read draft file: {err}"),
            );
        }
    };

    match &kind {
        DraftKind::NewItem { default_repo, .. } => {
            let parsed = match parse_new_item_draft(&raw, default_repo) {
                Ok(NewItemDraftResult::AbortedEmpty) => {
                    let _ = DraftFile::from_path(draft_path).cleanup_after_success();
                    app.log_verbose(LogKind::Info, "draft: aborted empty new item (cleaned up)");
                    return EditorOutcome::Aborted {
                        message: "Aborted new item (empty title)".to_string(),
                    };
                }
                Ok(NewItemDraftResult::AbortedWithBody) => {
                    return failed_draft(
                        kind,
                        draft_path,
                        "Title is empty — add a title or clear the body to abort".to_string(),
                    );
                }
                Ok(NewItemDraftResult::Submitted(item)) => item,
                Err(err) => return failed_draft(kind, draft_path, err),
            };

            let resolved = match resolve_refs_collecting(app, &parsed.body, &parsed.repo) {
                Ok(res) => res,
                Err(err) => return failed_draft(kind, draft_path, err.to_string()),
            };

            EditorOutcome::Ready {
                kind,
                submission: DraftSubmission::CreateItem(CreateItemParams {
                    repo: parsed.repo,
                    kind: parsed.kind,
                    title: parsed.title,
                    body: parsed.body,
                    branch: parsed.branch,
                    commit_sha: parsed.commit_sha,
                    tags: parsed.tags,
                    code_refs: resolved.code_refs,
                }),
                draft_path,
                warnings: resolved.warnings,
            }
        }
        DraftKind::Reply { item_id, repo, .. } => {
            let body = strip_html_comments(&raw);
            if body.is_empty() {
                let _ = DraftFile::from_path(draft_path).cleanup_after_success();
                app.log_verbose(LogKind::Info, "draft: aborted empty reply (cleaned up)");
                return EditorOutcome::Aborted {
                    message: "Aborted reply (empty body)".to_string(),
                };
            }

            let resolved = match resolve_refs_collecting(app, &body, repo) {
                Ok(res) => res,
                Err(err) => return failed_draft(kind, draft_path, err.to_string()),
            };

            EditorOutcome::Ready {
                submission: DraftSubmission::AddComment {
                    item_id: *item_id,
                    body,
                    code_refs: resolved.code_refs,
                },
                kind,
                draft_path,
                warnings: resolved.warnings,
            }
        }
        DraftKind::EditItem {
            item_id,
            repo,
            original_title,
            original_kind,
            original_tags,
            original_body,
        } => {
            let parsed = match parse_edit_item_draft(&raw) {
                Ok(p) => p,
                Err(err) => return failed_draft(kind, draft_path, err),
            };

            let title_changed = parsed.title != *original_title;
            let kind_changed = parsed.kind != *original_kind;
            let tags_changed = parsed.tags != *original_tags;
            let body_changed = parsed.body != *original_body;

            if !title_changed && !kind_changed && !tags_changed && !body_changed {
                let _ = DraftFile::from_path(draft_path).cleanup_after_success();
                app.log_verbose(LogKind::Info, "draft: no changes in edit item (cleaned up)");
                return EditorOutcome::Aborted {
                    message: "No changes made".to_string(),
                };
            }

            let (code_refs, warnings) = if body_changed {
                match resolve_refs_collecting(app, &parsed.body, repo) {
                    Ok(res) => (Some(res.code_refs), res.warnings),
                    Err(err) => return failed_draft(kind, draft_path, err.to_string()),
                }
            } else {
                (None, Vec::new())
            };

            EditorOutcome::Ready {
                submission: DraftSubmission::UpdateItem {
                    id: *item_id,
                    title: Some(parsed.title),
                    body: Some(parsed.body),
                    kind: Some(parsed.kind),
                    code_refs,
                    tags: tags_changed.then_some(parsed.tags),
                },
                kind,
                draft_path,
                warnings,
            }
        }
        DraftKind::EditComment {
            comment_id,
            item_id,
            repo,
            original_body,
        } => {
            let body = strip_html_comments(&raw);
            if body.is_empty() {
                return failed_draft(kind, draft_path, "comment body cannot be empty".to_string());
            }
            if body == *original_body {
                let _ = DraftFile::from_path(draft_path).cleanup_after_success();
                app.log_verbose(
                    LogKind::Info,
                    "draft: no changes in edit comment (cleaned up)",
                );
                return EditorOutcome::Aborted {
                    message: "No changes made".to_string(),
                };
            }

            let resolved = match resolve_refs_collecting(app, &body, repo) {
                Ok(res) => res,
                Err(err) => return failed_draft(kind, draft_path, err.to_string()),
            };

            EditorOutcome::Ready {
                submission: DraftSubmission::UpdateComment {
                    id: *comment_id,
                    item_id: *item_id,
                    body,
                    code_refs: Some(resolved.code_refs),
                },
                kind,
                draft_path,
                warnings: resolved.warnings,
            }
        }
    }
}

fn log_resolved_editor(app: &mut App, action: &str) {
    if !app.verbose {
        return;
    }
    match resolve_editor_with_source() {
        Ok(ed) => app.log_verbose(
            LogKind::Info,
            format!(
                "editor: {} ({}) -> {action}",
                ed.display(),
                ed.source.label()
            ),
        ),
        Err(err) => app.log_verbose(LogKind::Error, format!("editor: {err}")),
    }
}

fn execute_ui_action(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    action: UiAction,
) -> Result<Vec<WorkerRequest>> {
    match action {
        UiAction::CopyToClipboard { text } => {
            let mut stdout = std::io::stdout();
            let result = match clipboard::copy_to_clipboard_with_trace(&mut stdout, &text) {
                Ok(trace) => {
                    app.log_verbose(LogKind::Info, format!("clipboard: {}", trace.detail));
                    Ok(trace.method)
                }
                Err(err) => {
                    app.log_verbose(LogKind::Error, format!("clipboard: {err}"));
                    Err(err.to_string())
                }
            };
            app.on_clipboard_result(&text, result);
            Ok(Vec::new())
        }
        UiAction::OpenCodeRefInEditor {
            repo_root,
            path,
            line,
        } => {
            log_resolved_editor(app, &format!("opening {path}:{line}"));
            let ed_res = suspend_and_run(terminal, || {
                open_file_at_line_in_editor(&repo_root, &path, line)
            })?;
            if let Ok(size) = terminal.size() {
                app.terminal_width = size.width;
            }
            if let Err(err) = ed_res {
                app.log_verbose(LogKind::Error, format!("editor: {err}"));
                app.on_open_ref_error(err.to_string());
            } else {
                app.log_verbose(LogKind::Info, format!("editor: exited ok ({path}:{line})"));
            }
            Ok(Vec::new())
        }
        UiAction::OpenEditor { kind } => {
            let template = template_for_draft(&kind);
            let draft = match create_draft_file(&template) {
                Ok(draft) => draft,
                Err(err) => {
                    app.log_verbose(LogKind::Error, format!("draft: create failed: {err}"));
                    app.on_open_ref_error(err.to_string());
                    return Ok(Vec::new());
                }
            };
            let draft_path = draft.path().to_path_buf();
            log_resolved_editor(app, &format!("{} '{}'", kind.label(), draft_path.display()));
            let ed_res = suspend_and_run(terminal, || spawn_editor_on_file(&draft_path))?;
            if let Ok(size) = terminal.size() {
                app.terminal_width = size.width;
            }
            let outcome = match ed_res {
                Ok(()) => {
                    app.log_verbose(
                        LogKind::Info,
                        format!("editor: exited ok ('{}')", draft_path.display()),
                    );
                    parse_and_resolve_draft(app, kind, draft_path)
                }
                Err(err) => {
                    app.log_verbose(LogKind::Error, format!("editor: {err}"));
                    failed_draft(kind, draft_path, err.to_string())
                }
            };
            Ok(app.on_editor_finished(outcome))
        }
        UiAction::ReopenDraft { draft } => {
            if let Err(err) = prepend_error_comment(&draft.draft_path, &draft.error_message) {
                app.log_verbose(
                    LogKind::Error,
                    format!(
                        "draft: failed to prepend error comment to '{}': {err}",
                        draft.draft_path.display()
                    ),
                );
                let outcome = failed_draft(
                    draft.kind,
                    draft.draft_path,
                    format!("failed to update draft file: {err}"),
                );
                return Ok(app.on_editor_finished(outcome));
            }
            let draft_path = draft.draft_path;
            let kind = draft.kind;
            log_resolved_editor(
                app,
                &format!("reopen {} '{}'", kind.label(), draft_path.display()),
            );
            let ed_res = suspend_and_run(terminal, || spawn_editor_on_file(&draft_path))?;
            if let Ok(size) = terminal.size() {
                app.terminal_width = size.width;
            }
            let outcome = match ed_res {
                Ok(()) => {
                    app.log_verbose(
                        LogKind::Info,
                        format!("editor: exited ok ('{}')", draft_path.display()),
                    );
                    parse_and_resolve_draft(app, kind, draft_path)
                }
                Err(err) => {
                    app.log_verbose(LogKind::Error, format!("editor: {err}"));
                    failed_draft(kind, draft_path, err.to_string())
                }
            };
            Ok(app.on_editor_finished(outcome))
        }
    }
}

fn flush_app_mirror(app: &mut App, mirror_sink: Option<&VerboseSink>) {
    let entries = app.drain_verbose_mirror();
    if let Some(sink) = mirror_sink {
        for entry in entries {
            sink(entry);
        }
    }
}

/// Client-side origin metadata and allow-list passed to the TUI for auto-detection filtering.
#[derive(Debug, Clone, Default)]
pub struct TuiOriginPolicy {
    pub origin_host: Option<String>,
    pub canonical_origin_host: Option<String>,
    pub client_allowed_origin_hosts: Vec<String>,
}

/// Launches the interactive TUI loop, connecting to `lored` on a background worker thread.
#[allow(clippy::too_many_arguments)]
pub fn run_tui(
    target: TransportTarget,
    timeout: Duration,
    timing: TuiTiming,
    git_ctx: Option<GitContext>,
    initial_item_id: Option<i64>,
    verbose: bool,
    initial_logs: Vec<VerboseLogEntry>,
    origin_policy: TuiOriginPolicy,
) -> Result<()> {
    let tty_buf: Option<Arc<Mutex<Vec<VerboseLogEntry>>>>;
    let mirror_sink: Option<VerboseSink>;

    if verbose {
        if std::io::stderr().is_terminal() {
            let buf = Arc::new(Mutex::new(initial_logs.clone()));
            let buf_clone = Arc::clone(&buf);
            tty_buf = Some(buf);
            mirror_sink = Some(Arc::new(move |entry| {
                if let Ok(mut guard) = buf_clone.lock() {
                    guard.push(entry);
                }
            }));
        } else {
            for entry in &initial_logs {
                write_entry_to_stderr(entry);
            }
            tty_buf = None;
            mirror_sink = Some(stderr_sink());
        }
    } else {
        tty_buf = None;
        mirror_sink = None;
    }

    let (loop_tx, loop_rx) = mpsc::channel::<LoopEvent>();
    let wake: Arc<dyn Fn() + Send + Sync> = {
        let tx = loop_tx.clone();
        Arc::new(move || {
            let _ = tx.send(LoopEvent::Wake);
        })
    };

    let worker = TuiWorker::spawn_with_options(
        target,
        timeout,
        verbose,
        mirror_sink.clone(),
        Some(Arc::clone(&wake)),
    );
    let mut app = App::new(git_ctx, initial_item_id)
        .with_verbose(verbose)
        .with_timing(timing)
        .with_origin_policy(
            origin_policy.origin_host,
            origin_policy.canonical_origin_host,
            origin_policy.client_allowed_origin_hosts,
        );
    app.seed_verbose_logs(initial_logs);
    let mut cache = ThreadRenderCache::with_background_highlighter_and_wake(Some(wake));

    let result = ratatui::run(|terminal| -> Result<()> {
        let _mouse_guard = MouseCaptureGuard::enable()?;
        if let Ok(size) = terminal.size() {
            app.terminal_width = size.width;
        }
        let mut input_reader = InputReader::spawn(loop_tx.clone());

        loop {
            let now = Instant::now();
            while let Some(ev) = worker.try_recv() {
                let reqs = app.handle_worker_event_at(ev, now);
                dispatch_all(&worker, reqs);
            }

            let tick_reqs = app.tick(now);
            dispatch_all(&worker, tick_reqs);
            flush_app_mirror(&mut app, mirror_sink.as_ref());

            cache.poll_highlights();

            terminal.draw(|frame| render::draw_at(frame, &mut app, &mut cache, Utc::now(), now))?;

            let wait = app
                .next_deadline_from(Instant::now())
                .map_or(IDLE_POLL_INTERVAL, |due| {
                    due.saturating_duration_since(Instant::now())
                });
            let first_ev = match loop_rx.recv_timeout(wait) {
                Ok(ev) => Some(ev),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            };

            if let Some(first_ev) = first_ev {
                let mut next_ev = Some(first_ev);
                let mut processed = 0usize;
                while let Some(ev) = next_ev.take() {
                    let mut ran_ui_action = false;
                    match ev {
                        LoopEvent::Wake => {}
                        LoopEvent::TerminalError(err) => return Err(err.into()),
                        LoopEvent::Terminal(Event::Key(key)) => {
                            let reqs = app.handle_key(key);
                            dispatch_all(&worker, reqs);
                            while let Some(action) = app.take_ui_action() {
                                ran_ui_action = true;
                                let suspend = needs_terminal_suspend(&action);
                                if suspend {
                                    // Release stdin before suspending raw mode for $EDITOR.
                                    input_reader.stop();
                                }
                                let action_res = execute_ui_action(terminal, &mut app, action);
                                if suspend {
                                    input_reader = InputReader::spawn(loop_tx.clone());
                                }
                                let action_reqs = action_res?;
                                dispatch_all(&worker, action_reqs);
                            }
                        }
                        LoopEvent::Terminal(Event::Mouse(mouse)) => {
                            let reqs = app.handle_mouse(mouse, Instant::now());
                            dispatch_all(&worker, reqs);
                        }
                        LoopEvent::Terminal(Event::Resize(width, _)) => {
                            let reqs = app.on_resize(width);
                            dispatch_all(&worker, reqs);
                        }
                        LoopEvent::Terminal(_) => {}
                    }
                    flush_app_mirror(&mut app, mirror_sink.as_ref());
                    processed += 1;
                    if ran_ui_action || app.should_quit || processed >= MAX_EVENTS_PER_FRAME {
                        break;
                    }
                    next_ev = loop_rx.try_recv().ok();
                }
            }

            if app.should_quit {
                break;
            }
        }
        input_reader.stop();
        Ok(())
    });

    worker.shutdown();
    flush_app_mirror(&mut app, mirror_sink.as_ref());

    if let Some(buf) = tty_buf
        && let Ok(entries) = buf.lock()
    {
        for entry in entries.iter() {
            write_entry_to_stderr(entry);
        }
    }

    result
}
