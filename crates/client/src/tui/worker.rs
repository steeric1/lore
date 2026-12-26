//! Background transport worker thread for the Ratatui TUI.
//!
//! # Hard Invariant #4
//! All `SshClient` calls and local Git staleness checks run strictly on this dedicated
//! `std::thread`, communicating with the UI render loop over `std::sync::mpsc` channels
//! (no `tokio`, no blocking calls on the UI loop).

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use lore_protocol::{
    CodeRef, CodeRefInput, CommentDetail, ItemKind, ItemStatus, ItemSummary, ListItemsFilter,
    ThreadDetail,
};

use crate::config::{DEFAULT_TIMEOUT, TransportTarget};
use crate::error::TransportError;
use crate::refs::check_code_refs_staleness;
use crate::transport::{CreateItemParams, SshClient};
use crate::verbose::{LogKind, VerboseLogEntry, VerboseSink, emit_log};

/// Origin of a disconnect or timeout reported by [`WorkerEvent::Disconnected`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisconnectSource {
    Connect,
    Read,
    Write,
}

/// Callback invoked immediately after a background thread enqueues an event for the UI loop.
pub type WakeCallback = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
struct EventEmitter {
    tx: Sender<WorkerEvent>,
    wake: Option<WakeCallback>,
}

impl EventEmitter {
    fn send(&self, event: WorkerEvent) {
        if self.tx.send(event).is_ok()
            && let Some(wake) = &self.wake
        {
            wake();
        }
    }
}

/// Destination for an item detail or staleness fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadTarget {
    ThreadView,
    PreviewPane,
}

/// Kind of mutation acknowledged by the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationKind {
    Pinned(bool),
    Status(ItemStatus),
    Tags,
    Created,
    EditedItem,
    AddedComment,
    EditedComment,
}

/// Requests sent from the UI thread to the background worker.
#[derive(Debug, Clone)]
pub enum WorkerRequest {
    Reconnect,
    ListItems {
        seq: u64,
        filter: ListItemsFilter,
    },
    GetItem {
        seq: u64,
        id: i64,
        target: LoadTarget,
    },
    CreateItem {
        seq: u64,
        params: CreateItemParams,
    },
    UpdateItem {
        seq: u64,
        id: i64,
        title: Option<String>,
        body: Option<String>,
        kind: Option<ItemKind>,
        code_refs: Option<Vec<CodeRefInput>>,
        tags: Option<Vec<String>>,
    },
    SetItemStatus {
        seq: u64,
        id: i64,
        status: ItemStatus,
    },
    SetItemPinned {
        seq: u64,
        id: i64,
        pinned: bool,
    },
    SetItemTags {
        seq: u64,
        id: i64,
        tags: Vec<String>,
    },
    AddComment {
        seq: u64,
        item_id: i64,
        body: String,
        code_refs: Vec<CodeRefInput>,
    },
    UpdateComment {
        seq: u64,
        id: i64,
        item_id: i64,
        body: String,
        code_refs: Option<Vec<CodeRefInput>>,
    },
    CheckStaleness {
        seq: u64,
        item_id: i64,
        target: LoadTarget,
        repo_root: PathBuf,
        code_refs: Vec<CodeRef>,
    },
    Shutdown,
}

/// Events emitted by the background worker back to the UI thread.
#[derive(Debug, Clone)]
pub enum WorkerEvent {
    ServerAllowedOriginHosts(Vec<String>),
    Connected {
        user: String,
        server_version: u32,
    },
    Disconnected {
        message: String,
        timed_out: bool,
        source: DisconnectSource,
    },
    ItemsLoaded {
        seq: u64,
        items: Vec<ItemSummary>,
    },
    ItemLoaded {
        seq: u64,
        target: LoadTarget,
        detail: ThreadDetail,
    },
    ItemMutated {
        seq: u64,
        action: MutationKind,
        detail: ThreadDetail,
    },
    CommentMutated {
        seq: u64,
        item_id: i64,
        action: MutationKind,
        comment: CommentDetail,
    },
    StalenessChecked {
        seq: u64,
        item_id: i64,
        target: LoadTarget,
        badges: HashMap<i64, String>,
    },
    RequestError {
        seq: u64,
        message: String,
    },
    VerboseLog(VerboseLogEntry),
}

/// Handle to the dedicated background worker thread owning `Option<SshClient>`.
pub struct TuiWorker {
    tx: Option<Sender<WorkerRequest>>,
    rx: Receiver<WorkerEvent>,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl TuiWorker {
    /// Spawns the background worker thread and immediately attempts to connect to `target`.
    pub fn spawn(target: TransportTarget) -> Self {
        Self::spawn_with_options(target, DEFAULT_TIMEOUT, false, None, None)
    }

    /// Spawns the background worker thread, optionally emitting timestamped verbose diagnostics
    /// over the event channel and mirroring them to `mirror_sink`.
    pub fn spawn_with_verbose(
        target: TransportTarget,
        verbose: bool,
        mirror_sink: Option<VerboseSink>,
    ) -> Self {
        Self::spawn_with_options(target, DEFAULT_TIMEOUT, verbose, mirror_sink, None)
    }

    /// Spawns the background worker thread with explicit timeout, optional verbose logging, and an
    /// immediate UI wakeup callback invoked after every enqueued [`WorkerEvent`].
    pub fn spawn_with_options(
        target: TransportTarget,
        timeout: Duration,
        verbose: bool,
        mirror_sink: Option<VerboseSink>,
        wake: Option<WakeCallback>,
    ) -> Self {
        let (req_tx, req_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel);

        let handle = thread::spawn(move || {
            worker_loop(
                target,
                timeout,
                req_rx,
                ev_tx,
                cancel_worker,
                verbose,
                mirror_sink,
                wake,
            );
        });

        Self {
            tx: Some(req_tx),
            rx: ev_rx,
            cancel,
            handle: Some(handle),
        }
    }

    /// Queues a request for the worker thread (no-op if the worker has stopped).
    pub fn send(&self, req: WorkerRequest) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(req);
        }
    }

    /// Non-blocking poll for the next worker event.
    pub fn try_recv(&self) -> Option<WorkerEvent> {
        self.rx.try_recv().ok()
    }

    /// Waits up to `timeout` for the next worker event (primarily for tests).
    pub fn recv_timeout(&self, timeout: Duration) -> Result<WorkerEvent, RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }

    /// Requests a clean worker shutdown and joins the thread.
    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(WorkerRequest::Shutdown);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for TuiWorker {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn is_disconnect_error(err: &TransportError) -> bool {
    matches!(
        err,
        TransportError::Disconnected { .. }
            | TransportError::TimedOut { .. }
            | TransportError::Io(_)
            | TransportError::Spawn(_)
    )
}

fn connect_into(
    target: &TransportTarget,
    timeout: Duration,
    cancel: &Arc<AtomicBool>,
    emitter: &EventEmitter,
    sink: Option<VerboseSink>,
    had_server_hosts: &mut bool,
) -> Option<SshClient> {
    match SshClient::connect_with_options(target, timeout, sink, Some(Arc::clone(cancel))) {
        Ok(client) => {
            let server_hosts = client.allowed_origin_hosts().to_vec();
            if !server_hosts.is_empty() || *had_server_hosts {
                *had_server_hosts = !server_hosts.is_empty();
                emitter.send(WorkerEvent::ServerAllowedOriginHosts(server_hosts));
            }
            emitter.send(WorkerEvent::Connected {
                user: client.user().to_string(),
                server_version: client.server_version(),
            });
            Some(client)
        }
        Err(err) => {
            if !cancel.load(Ordering::Acquire) {
                emitter.send(WorkerEvent::Disconnected {
                    message: err.to_string(),
                    timed_out: matches!(err, TransportError::TimedOut { .. }),
                    source: DisconnectSource::Connect,
                });
            }
            None
        }
    }
}

fn emit_transport_error(
    client: &mut Option<SshClient>,
    emitter: &EventEmitter,
    seq: u64,
    source: DisconnectSource,
    err: TransportError,
) {
    if is_disconnect_error(&err) {
        *client = None;
        emitter.send(WorkerEvent::Disconnected {
            message: err.to_string(),
            timed_out: matches!(err, TransportError::TimedOut { .. }),
            source,
        });
    } else {
        emitter.send(WorkerEvent::RequestError {
            seq,
            message: err.to_string(),
        });
    }
}

fn drop_disconnected_read(sink: Option<&VerboseSink>, seq: u64, label: &str) {
    emit_log(sink, LogKind::Info, || {
        format!("worker: dropped queued {label} while disconnected (seq={seq})")
    });
}

fn reject_disconnected_write(emitter: &EventEmitter, seq: u64) {
    emitter.send(WorkerEvent::RequestError {
        seq,
        message: "not connected — reconnect and verify before retrying".to_string(),
    });
}

#[allow(clippy::too_many_arguments)]
fn worker_loop(
    target: TransportTarget,
    timeout: Duration,
    req_rx: Receiver<WorkerRequest>,
    ev_tx: Sender<WorkerEvent>,
    cancel: Arc<AtomicBool>,
    verbose: bool,
    mirror_sink: Option<VerboseSink>,
    wake: Option<WakeCallback>,
) {
    let emitter = EventEmitter { tx: ev_tx, wake };
    let sink: Option<VerboseSink> = verbose.then(|| {
        let emitter = emitter.clone();
        Arc::new(move |entry: VerboseLogEntry| {
            if let Some(mirror) = &mirror_sink {
                mirror(entry.clone());
            }
            emitter.send(WorkerEvent::VerboseLog(entry));
        }) as VerboseSink
    });

    let mut had_server_hosts = false;
    let mut client = connect_into(
        &target,
        timeout,
        &cancel,
        &emitter,
        sink.clone(),
        &mut had_server_hosts,
    );
    let mut backlog: VecDeque<WorkerRequest> = VecDeque::new();

    loop {
        if cancel.load(Ordering::Acquire) {
            break;
        }
        let req = match backlog.pop_front() {
            Some(req) => req,
            None => match req_rx.recv() {
                Ok(req) => req,
                Err(_) => break,
            },
        };
        while let Ok(more) = req_rx.try_recv() {
            backlog.push_back(more);
        }

        if let WorkerRequest::GetItem {
            seq,
            id,
            target: LoadTarget::PreviewPane,
        } = &req
            && backlog.iter().any(|queued| {
                matches!(
                    queued,
                    WorkerRequest::GetItem {
                        target: LoadTarget::PreviewPane,
                        ..
                    } | WorkerRequest::Reconnect
                        | WorkerRequest::Shutdown
                )
            })
        {
            let skipped_id = *id;
            let skipped_seq = *seq;
            emit_log(sink.as_ref(), LogKind::Info, || {
                format!(
                    "worker: skipped superseded preview fetch #{skipped_id} (seq={skipped_seq})"
                )
            });
            continue;
        }

        match req {
            WorkerRequest::Shutdown => break,
            WorkerRequest::Reconnect => {
                // Drop any stale session before establishing a new connection.
                drop(client.take());
                emit_log(sink.as_ref(), LogKind::Info, || {
                    "transport: reconnecting".to_string()
                });
                client = connect_into(
                    &target,
                    timeout,
                    &cancel,
                    &emitter,
                    sink.clone(),
                    &mut had_server_hosts,
                );
            }
            WorkerRequest::CheckStaleness {
                seq,
                item_id,
                target,
                repo_root,
                code_refs,
            } => {
                let ref_count = code_refs.len();
                let started = Instant::now();
                let badges = check_code_refs_staleness(&repo_root, &code_refs);
                let elapsed_ms = started.elapsed().as_millis();
                emit_log(sink.as_ref(), LogKind::Info, || {
                    format!(
                        "staleness: item #{item_id} ({target:?}) checked {ref_count} refs in {elapsed_ms}ms ({} stale)",
                        badges.len()
                    )
                });
                emitter.send(WorkerEvent::StalenessChecked {
                    seq,
                    item_id,
                    target,
                    badges,
                });
            }
            WorkerRequest::ListItems { seq, filter } => {
                let Some(sess) = client.as_mut() else {
                    drop_disconnected_read(sink.as_ref(), seq, "list_items");
                    continue;
                };
                match sess.list_items(filter) {
                    Ok(items) => {
                        emitter.send(WorkerEvent::ItemsLoaded { seq, items });
                    }
                    Err(err) => emit_transport_error(
                        &mut client,
                        &emitter,
                        seq,
                        DisconnectSource::Read,
                        err,
                    ),
                }
            }
            WorkerRequest::GetItem { seq, id, target } => {
                let Some(sess) = client.as_mut() else {
                    drop_disconnected_read(sink.as_ref(), seq, "get_item");
                    continue;
                };
                match sess.get_item(id) {
                    Ok(detail) => {
                        emitter.send(WorkerEvent::ItemLoaded {
                            seq,
                            target,
                            detail,
                        });
                    }
                    Err(err) => emit_transport_error(
                        &mut client,
                        &emitter,
                        seq,
                        DisconnectSource::Read,
                        err,
                    ),
                }
            }
            WorkerRequest::CreateItem { seq, params } => {
                let Some(sess) = client.as_mut() else {
                    reject_disconnected_write(&emitter, seq);
                    continue;
                };
                match sess.create_item(params) {
                    Ok(detail) => {
                        emitter.send(WorkerEvent::ItemMutated {
                            seq,
                            action: MutationKind::Created,
                            detail,
                        });
                    }
                    Err(err) => emit_transport_error(
                        &mut client,
                        &emitter,
                        seq,
                        DisconnectSource::Write,
                        err,
                    ),
                }
            }
            WorkerRequest::UpdateItem {
                seq,
                id,
                title,
                body,
                kind,
                code_refs,
                tags,
            } => {
                let Some(sess) = client.as_mut() else {
                    reject_disconnected_write(&emitter, seq);
                    continue;
                };
                let updated = match sess.update_item(id, title, body, kind, code_refs) {
                    Ok(detail) => detail,
                    Err(err) => {
                        emit_transport_error(
                            &mut client,
                            &emitter,
                            seq,
                            DisconnectSource::Write,
                            err,
                        );
                        continue;
                    }
                };
                let final_detail = match tags {
                    Some(new_tags) => match sess.set_item_tags(id, new_tags) {
                        Ok(detail) => detail,
                        Err(err) => {
                            emit_transport_error(
                                &mut client,
                                &emitter,
                                seq,
                                DisconnectSource::Write,
                                err,
                            );
                            continue;
                        }
                    },
                    None => updated,
                };
                emitter.send(WorkerEvent::ItemMutated {
                    seq,
                    action: MutationKind::EditedItem,
                    detail: final_detail,
                });
            }
            WorkerRequest::SetItemStatus { seq, id, status } => {
                let Some(sess) = client.as_mut() else {
                    reject_disconnected_write(&emitter, seq);
                    continue;
                };
                match sess.set_item_status(id, status) {
                    Ok(detail) => {
                        emitter.send(WorkerEvent::ItemMutated {
                            seq,
                            action: MutationKind::Status(status),
                            detail,
                        });
                    }
                    Err(err) => emit_transport_error(
                        &mut client,
                        &emitter,
                        seq,
                        DisconnectSource::Write,
                        err,
                    ),
                }
            }
            WorkerRequest::SetItemPinned { seq, id, pinned } => {
                let Some(sess) = client.as_mut() else {
                    reject_disconnected_write(&emitter, seq);
                    continue;
                };
                match sess.set_item_pinned(id, pinned) {
                    Ok(detail) => {
                        emitter.send(WorkerEvent::ItemMutated {
                            seq,
                            action: MutationKind::Pinned(pinned),
                            detail,
                        });
                    }
                    Err(err) => emit_transport_error(
                        &mut client,
                        &emitter,
                        seq,
                        DisconnectSource::Write,
                        err,
                    ),
                }
            }
            WorkerRequest::SetItemTags { seq, id, tags } => {
                let Some(sess) = client.as_mut() else {
                    reject_disconnected_write(&emitter, seq);
                    continue;
                };
                match sess.set_item_tags(id, tags) {
                    Ok(detail) => {
                        emitter.send(WorkerEvent::ItemMutated {
                            seq,
                            action: MutationKind::Tags,
                            detail,
                        });
                    }
                    Err(err) => emit_transport_error(
                        &mut client,
                        &emitter,
                        seq,
                        DisconnectSource::Write,
                        err,
                    ),
                }
            }
            WorkerRequest::AddComment {
                seq,
                item_id,
                body,
                code_refs,
            } => {
                let Some(sess) = client.as_mut() else {
                    reject_disconnected_write(&emitter, seq);
                    continue;
                };
                match sess.add_comment(item_id, body, code_refs) {
                    Ok(comment) => {
                        emitter.send(WorkerEvent::CommentMutated {
                            seq,
                            item_id,
                            action: MutationKind::AddedComment,
                            comment,
                        });
                    }
                    Err(err) => emit_transport_error(
                        &mut client,
                        &emitter,
                        seq,
                        DisconnectSource::Write,
                        err,
                    ),
                }
            }
            WorkerRequest::UpdateComment {
                seq,
                id,
                item_id,
                body,
                code_refs,
            } => {
                let Some(sess) = client.as_mut() else {
                    reject_disconnected_write(&emitter, seq);
                    continue;
                };
                match sess.update_comment(id, body, code_refs) {
                    Ok(comment) => {
                        emitter.send(WorkerEvent::CommentMutated {
                            seq,
                            item_id,
                            action: MutationKind::EditedComment,
                            comment,
                        });
                    }
                    Err(err) => emit_transport_error(
                        &mut client,
                        &emitter,
                        seq,
                        DisconnectSource::Write,
                        err,
                    ),
                }
            }
        }
    }
}
