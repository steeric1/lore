//! Interactive Ratatui TUI for `lore`.

pub mod highlight;
pub mod render;
pub mod state;
pub mod worker;

use std::time::{Duration, Instant};

use anyhow::Result;
use chrono::Utc;
use crossterm::event::{self, Event};

use crate::config::TransportTarget;
use crate::git::GitContext;
use crate::tui::highlight::ThreadRenderCache;
use crate::tui::state::App;
use crate::tui::worker::{TuiWorker, WorkerRequest};

const POLL_INTERVAL: Duration = Duration::from_millis(50);

fn dispatch_all(worker: &TuiWorker, reqs: Vec<WorkerRequest>) {
    for req in reqs {
        worker.send(req);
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
    let mut cache = ThreadRenderCache::default();

    let result = ratatui::run(|terminal| -> Result<()> {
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

            terminal.draw(|frame| render::draw(frame, &mut app, &mut cache, Utc::now()))?;

            if event::poll(POLL_INTERVAL)? {
                match event::read()? {
                    Event::Key(key) => {
                        let reqs = app.handle_key(key);
                        dispatch_all(&worker, reqs);
                    }
                    Event::Resize(width, _) => {
                        let reqs = app.on_resize(width);
                        dispatch_all(&worker, reqs);
                    }
                    _ => {}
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
