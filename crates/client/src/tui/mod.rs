//! Interactive Ratatui TUI for `lore`.

pub mod highlight;
pub mod render;
pub mod search;
pub mod state;
pub mod worker;

use std::path::PathBuf;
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
    prepend_error_comment, spawn_editor_on_file, strip_html_comments,
};
use crate::git::GitContext;
use crate::refs::resolve_refs_for_body;
use crate::transport::CreateItemParams;
use crate::tui::highlight::ThreadRenderCache;
use crate::tui::state::{App, DraftKind, DraftSubmission, EditorOutcome, PendingDraft, UiAction};
use crate::tui::worker::{TuiWorker, WorkerRequest};

const POLL_INTERVAL: Duration = Duration::from_millis(50);
const MAX_EVENTS_PER_FRAME: usize = 64;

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

fn parse_and_resolve_draft(
    kind: DraftKind,
    draft_path: PathBuf,
    git_ctx: Option<&GitContext>,
) -> EditorOutcome {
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

            let resolved = match resolve_refs_for_body(&parsed.body, &parsed.repo, git_ctx) {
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
                return EditorOutcome::Aborted {
                    message: "Aborted reply (empty body)".to_string(),
                };
            }

            let resolved = match resolve_refs_for_body(&body, repo, git_ctx) {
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
                return EditorOutcome::Aborted {
                    message: "No changes made".to_string(),
                };
            }

            let (code_refs, warnings) = if body_changed {
                match resolve_refs_for_body(&parsed.body, repo, git_ctx) {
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
                return EditorOutcome::Aborted {
                    message: "No changes made".to_string(),
                };
            }

            let resolved = match resolve_refs_for_body(&body, repo, git_ctx) {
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

fn execute_ui_action(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    action: UiAction,
) -> Result<Vec<WorkerRequest>> {
    match action {
        UiAction::CopyToClipboard { text } => {
            let mut stdout = std::io::stdout();
            let result =
                clipboard::copy_to_clipboard(&mut stdout, &text).map_err(|err| err.to_string());
            app.on_clipboard_result(&text, result);
            Ok(Vec::new())
        }
        UiAction::OpenCodeRefInEditor {
            repo_root,
            path,
            line,
        } => {
            let ed_res = suspend_and_run(terminal, || {
                open_file_at_line_in_editor(&repo_root, &path, line)
            })?;
            if let Ok(size) = terminal.size() {
                app.terminal_width = size.width;
            }
            if let Err(err) = ed_res {
                app.on_open_ref_error(err.to_string());
            }
            Ok(Vec::new())
        }
        UiAction::OpenEditor { kind } => {
            let template = template_for_draft(&kind);
            let draft = match create_draft_file(&template) {
                Ok(draft) => draft,
                Err(err) => {
                    app.on_open_ref_error(err.to_string());
                    return Ok(Vec::new());
                }
            };
            let draft_path = draft.path().to_path_buf();
            let ed_res = suspend_and_run(terminal, || spawn_editor_on_file(&draft_path))?;
            if let Ok(size) = terminal.size() {
                app.terminal_width = size.width;
            }
            let outcome = match ed_res {
                Ok(()) => parse_and_resolve_draft(kind, draft_path, app.git_ctx.as_ref()),
                Err(err) => failed_draft(kind, draft_path, err.to_string()),
            };
            Ok(app.on_editor_finished(outcome))
        }
        UiAction::ReopenDraft { draft } => {
            if let Err(err) = prepend_error_comment(&draft.draft_path, &draft.error_message) {
                let outcome = failed_draft(
                    draft.kind,
                    draft.draft_path,
                    format!("failed to update draft file: {err}"),
                );
                return Ok(app.on_editor_finished(outcome));
            }
            let draft_path = draft.draft_path;
            let kind = draft.kind;
            let ed_res = suspend_and_run(terminal, || spawn_editor_on_file(&draft_path))?;
            if let Ok(size) = terminal.size() {
                app.terminal_width = size.width;
            }
            let outcome = match ed_res {
                Ok(()) => parse_and_resolve_draft(kind, draft_path, app.git_ctx.as_ref()),
                Err(err) => failed_draft(kind, draft_path, err.to_string()),
            };
            Ok(app.on_editor_finished(outcome))
        }
    }
}

/// Launches the interactive TUI loop, connecting to `lored` on a background worker thread.
pub fn run_tui(
    target: TransportTarget,
    git_ctx: Option<GitContext>,
    initial_item_id: Option<i64>,
) -> Result<()> {
    let worker = TuiWorker::spawn(target);
    let mut app = App::new(git_ctx, initial_item_id);
    let mut cache = ThreadRenderCache::with_background_highlighter();

    let result = ratatui::run(|terminal| -> Result<()> {
        let _mouse_guard = MouseCaptureGuard::enable()?;
        if let Ok(size) = terminal.size() {
            app.terminal_width = size.width;
        }

        loop {
            while let Some(ev) = worker.try_recv() {
                let reqs = app.handle_worker_event(ev);
                dispatch_all(&worker, reqs);
            }

            let tick_reqs = app.tick(Instant::now());
            dispatch_all(&worker, tick_reqs);

            cache.poll_highlights();

            terminal.draw(|frame| render::draw(frame, &mut app, &mut cache, Utc::now()))?;

            if event::poll(POLL_INTERVAL)? {
                let mut processed = 0usize;
                loop {
                    let mut ran_ui_action = false;
                    match event::read()? {
                        Event::Key(key) => {
                            let reqs = app.handle_key(key);
                            dispatch_all(&worker, reqs);
                            while let Some(action) = app.take_ui_action() {
                                ran_ui_action = true;
                                let action_reqs = execute_ui_action(terminal, &mut app, action)?;
                                dispatch_all(&worker, action_reqs);
                            }
                        }
                        Event::Mouse(mouse) => {
                            let reqs = app.handle_mouse(mouse, Instant::now());
                            dispatch_all(&worker, reqs);
                        }
                        Event::Resize(width, _) => {
                            let reqs = app.on_resize(width);
                            dispatch_all(&worker, reqs);
                        }
                        _ => {}
                    }
                    processed += 1;
                    if ran_ui_action
                        || app.should_quit
                        || processed >= MAX_EVENTS_PER_FRAME
                        || !event::poll(Duration::ZERO)?
                    {
                        break;
                    }
                }
            }

            if app.should_quit {
                break;
            }
        }
        Ok(())
    });

    worker.shutdown();
    result
}
