//! Background transport worker thread for the Ratatui TUI.
//!
//! # Hard Invariant #4
//! All `SshClient` calls and local Git staleness checks run strictly on this dedicated
//! `std::thread`, communicating with the UI render loop over `std::sync::mpsc` channels
//! (no `tokio`, no blocking calls on the UI loop).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use lore_protocol::{
    CodeRef, CodeRefInput, CommentDetail, ItemKind, ItemStatus, ItemSummary, ListItemsFilter,
    ThreadDetail,
};

use crate::config::TransportTarget;
use crate::error::TransportError;
use crate::refs::check_code_refs_staleness;
use crate::transport::{CreateItemParams, SshClient};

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
    Connected {
        user: String,
        server_version: u32,
    },
    Disconnected {
        message: String,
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
}

/// Handle to the dedicated background worker thread owning `Option<SshClient>`.
pub struct TuiWorker {
    tx: Option<Sender<WorkerRequest>>,
    rx: Receiver<WorkerEvent>,
    handle: Option<JoinHandle<()>>,
}

impl TuiWorker {
    /// Spawns the background worker thread and immediately attempts to connect to `target`.
    pub fn spawn(target: TransportTarget) -> Self {
        let (req_tx, req_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();

        let handle = thread::spawn(move || {
            worker_loop(target, req_rx, ev_tx);
        });

        Self {
            tx: Some(req_tx),
            rx: ev_rx,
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
        TransportError::Disconnected { .. } | TransportError::Io(_) | TransportError::Spawn(_)
    )
}

fn connect_into(target: &TransportTarget, ev_tx: &Sender<WorkerEvent>) -> Option<SshClient> {
    match SshClient::connect(target) {
        Ok(client) => {
            let _ = ev_tx.send(WorkerEvent::Connected {
                user: client.user().to_string(),
                server_version: client.server_version(),
            });
            Some(client)
        }
        Err(err) => {
            let _ = ev_tx.send(WorkerEvent::Disconnected {
                message: err.to_string(),
            });
            None
        }
    }
}

fn emit_transport_error(
    client: &mut Option<SshClient>,
    ev_tx: &Sender<WorkerEvent>,
    seq: u64,
    err: TransportError,
) {
    if is_disconnect_error(&err) {
        *client = None;
        let _ = ev_tx.send(WorkerEvent::Disconnected {
            message: err.to_string(),
        });
    } else {
        let _ = ev_tx.send(WorkerEvent::RequestError {
            seq,
            message: err.to_string(),
        });
    }
}

fn worker_loop(
    target: TransportTarget,
    req_rx: Receiver<WorkerRequest>,
    ev_tx: Sender<WorkerEvent>,
) {
    let mut client = connect_into(&target, &ev_tx);

    while let Ok(req) = req_rx.recv() {
        match req {
            WorkerRequest::Shutdown => break,
            WorkerRequest::Reconnect => {
                // Drop any stale session before establishing a new connection.
                drop(client.take());
                client = connect_into(&target, &ev_tx);
            }
            WorkerRequest::CheckStaleness {
                seq,
                item_id,
                target,
                repo_root,
                code_refs,
            } => {
                let badges = check_code_refs_staleness(&repo_root, &code_refs);
                let _ = ev_tx.send(WorkerEvent::StalenessChecked {
                    seq,
                    item_id,
                    target,
                    badges,
                });
            }
            WorkerRequest::ListItems { seq, filter } => {
                let Some(sess) = client.as_mut() else {
                    let _ = ev_tx.send(WorkerEvent::Disconnected {
                        message: "not connected".to_string(),
                    });
                    continue;
                };
                match sess.list_items(filter) {
                    Ok(items) => {
                        let _ = ev_tx.send(WorkerEvent::ItemsLoaded { seq, items });
                    }
                    Err(err) => emit_transport_error(&mut client, &ev_tx, seq, err),
                }
            }
            WorkerRequest::GetItem { seq, id, target } => {
                let Some(sess) = client.as_mut() else {
                    let _ = ev_tx.send(WorkerEvent::Disconnected {
                        message: "not connected".to_string(),
                    });
                    continue;
                };
                match sess.get_item(id) {
                    Ok(detail) => {
                        let _ = ev_tx.send(WorkerEvent::ItemLoaded {
                            seq,
                            target,
                            detail,
                        });
                    }
                    Err(err) => emit_transport_error(&mut client, &ev_tx, seq, err),
                }
            }
            WorkerRequest::CreateItem { seq, params } => {
                let Some(sess) = client.as_mut() else {
                    let _ = ev_tx.send(WorkerEvent::Disconnected {
                        message: "not connected".to_string(),
                    });
                    continue;
                };
                match sess.create_item(params) {
                    Ok(detail) => {
                        let _ = ev_tx.send(WorkerEvent::ItemMutated {
                            seq,
                            action: MutationKind::Created,
                            detail,
                        });
                    }
                    Err(err) => emit_transport_error(&mut client, &ev_tx, seq, err),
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
                    let _ = ev_tx.send(WorkerEvent::Disconnected {
                        message: "not connected".to_string(),
                    });
                    continue;
                };
                let updated = match sess.update_item(id, title, body, kind, code_refs) {
                    Ok(detail) => detail,
                    Err(err) => {
                        emit_transport_error(&mut client, &ev_tx, seq, err);
                        continue;
                    }
                };
                let final_detail = match tags {
                    Some(new_tags) => match sess.set_item_tags(id, new_tags) {
                        Ok(detail) => detail,
                        Err(err) => {
                            emit_transport_error(&mut client, &ev_tx, seq, err);
                            continue;
                        }
                    },
                    None => updated,
                };
                let _ = ev_tx.send(WorkerEvent::ItemMutated {
                    seq,
                    action: MutationKind::EditedItem,
                    detail: final_detail,
                });
            }
            WorkerRequest::SetItemStatus { seq, id, status } => {
                let Some(sess) = client.as_mut() else {
                    let _ = ev_tx.send(WorkerEvent::Disconnected {
                        message: "not connected".to_string(),
                    });
                    continue;
                };
                match sess.set_item_status(id, status) {
                    Ok(detail) => {
                        let _ = ev_tx.send(WorkerEvent::ItemMutated {
                            seq,
                            action: MutationKind::Status(status),
                            detail,
                        });
                    }
                    Err(err) => emit_transport_error(&mut client, &ev_tx, seq, err),
                }
            }
            WorkerRequest::SetItemPinned { seq, id, pinned } => {
                let Some(sess) = client.as_mut() else {
                    let _ = ev_tx.send(WorkerEvent::Disconnected {
                        message: "not connected".to_string(),
                    });
                    continue;
                };
                match sess.set_item_pinned(id, pinned) {
                    Ok(detail) => {
                        let _ = ev_tx.send(WorkerEvent::ItemMutated {
                            seq,
                            action: MutationKind::Pinned(pinned),
                            detail,
                        });
                    }
                    Err(err) => emit_transport_error(&mut client, &ev_tx, seq, err),
                }
            }
            WorkerRequest::SetItemTags { seq, id, tags } => {
                let Some(sess) = client.as_mut() else {
                    let _ = ev_tx.send(WorkerEvent::Disconnected {
                        message: "not connected".to_string(),
                    });
                    continue;
                };
                match sess.set_item_tags(id, tags) {
                    Ok(detail) => {
                        let _ = ev_tx.send(WorkerEvent::ItemMutated {
                            seq,
                            action: MutationKind::Tags,
                            detail,
                        });
                    }
                    Err(err) => emit_transport_error(&mut client, &ev_tx, seq, err),
                }
            }
            WorkerRequest::AddComment {
                seq,
                item_id,
                body,
                code_refs,
            } => {
                let Some(sess) = client.as_mut() else {
                    let _ = ev_tx.send(WorkerEvent::Disconnected {
                        message: "not connected".to_string(),
                    });
                    continue;
                };
                match sess.add_comment(item_id, body, code_refs) {
                    Ok(comment) => {
                        let _ = ev_tx.send(WorkerEvent::CommentMutated {
                            seq,
                            item_id,
                            action: MutationKind::AddedComment,
                            comment,
                        });
                    }
                    Err(err) => emit_transport_error(&mut client, &ev_tx, seq, err),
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
                    let _ = ev_tx.send(WorkerEvent::Disconnected {
                        message: "not connected".to_string(),
                    });
                    continue;
                };
                match sess.update_comment(id, body, code_refs) {
                    Ok(comment) => {
                        let _ = ev_tx.send(WorkerEvent::CommentMutated {
                            seq,
                            item_id,
                            action: MutationKind::EditedComment,
                            comment,
                        });
                    }
                    Err(err) => emit_transport_error(&mut client, &ev_tx, seq, err),
                }
            }
        }
    }
}
