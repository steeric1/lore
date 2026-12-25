//! Pure TUI state machine with zero terminal I/O.
//!
//! All keybindings, inline input editing (with char-indexed UTF-8 cursor), filter/scope
//! cycling, stale-response suppression, preview debouncing, disconnect preservation, and
//! mutation auto-refresh live here so they are deterministically unit-testable.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use lore_protocol::{
    ItemKind, ItemStatus, ItemSummary, ListItemsFilter, ThreadDetail, normalize_tag, normalize_tags,
};

use crate::git::GitContext;
use crate::tui::worker::{LoadTarget, MutationKind, WorkerEvent, WorkerRequest};

/// Minimum terminal width (columns) to show the List + Thread Preview split pane.
pub const WIDE_SPLIT_THRESHOLD: u16 = 120;

/// Delay before fetching the Thread Preview pane while moving selection in wide mode.
pub const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(100);

/// Current transport session state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting,
    Connected { user: String, server_version: u32 },
    Disconnected { reason: String },
}

/// Active repository scope filter in List View.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoScope {
    CurrentRepo(String),
    AllRepos,
}

/// Status filter cycle order: Open -> Closed -> All.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatusFilter {
    #[default]
    Open,
    Closed,
    All,
}

impl StatusFilter {
    pub const fn next(self) -> Self {
        match self {
            Self::Open => Self::Closed,
            Self::Closed => Self::All,
            Self::All => Self::Open,
        }
    }

    pub const fn as_option(self) -> Option<ItemStatus> {
        match self {
            Self::Open => Some(ItemStatus::Open),
            Self::Closed => Some(ItemStatus::Closed),
            Self::All => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::All => "all status",
        }
    }
}

/// Kind filter cycle order: All -> Issues -> Discussions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KindFilter {
    #[default]
    All,
    Issues,
    Discussions,
}

impl KindFilter {
    pub const fn next(self) -> Self {
        match self {
            Self::All => Self::Issues,
            Self::Issues => Self::Discussions,
            Self::Discussions => Self::All,
        }
    }

    pub const fn as_option(self) -> Option<ItemKind> {
        match self {
            Self::All => None,
            Self::Issues => Some(ItemKind::Issue),
            Self::Discussions => Some(ItemKind::Discussion),
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "all kinds",
            Self::Issues => "issues",
            Self::Discussions => "discussions",
        }
    }
}

/// Combined filter state for List View queries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListFilterState {
    pub scope: RepoScope,
    pub status: StatusFilter,
    pub kind: KindFilter,
    pub tag: Option<String>,
    pub search: Option<String>,
}

impl ListFilterState {
    pub fn to_protocol_filter(&self) -> ListItemsFilter {
        let repo = match &self.scope {
            RepoScope::CurrentRepo(name) => Some(name.clone()),
            RepoScope::AllRepos => None,
        };
        ListItemsFilter {
            repo,
            status: self.status.as_option(),
            kind: self.kind.as_option(),
            tag: self.tag.clone(),
            search: self.search.clone(),
            limit: None,
        }
    }
}

/// Inline single-line prompt mode (`cursor` is a Unicode scalar / char index).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum InputMode {
    #[default]
    None,
    Search {
        buffer: String,
        cursor: usize,
        previous: Option<String>,
    },
    TagFilter {
        buffer: String,
        cursor: usize,
    },
    EditTags {
        item_id: i64,
        buffer: String,
        cursor: usize,
    },
}

/// Primary active view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    List,
    Thread,
}

/// Transient footer status or error message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusMessage {
    pub text: String,
    pub is_error: bool,
}

impl StatusMessage {
    pub fn info(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: false,
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
        }
    }
}

/// State for the full-screen Thread View.
#[derive(Debug, Clone)]
pub struct ThreadState {
    pub item_id: i64,
    pub detail: Option<ThreadDetail>,
    pub loading: bool,
    pub scroll: u16,
    pub focused_ref: Option<usize>,
    pub ref_count: usize,
    pub ref_spans: Vec<(u16, u16)>,
    pub total_lines: u16,
    pub viewport_height: u16,
}

impl ThreadState {
    pub fn loading(item_id: i64) -> Self {
        Self {
            item_id,
            detail: None,
            loading: true,
            scroll: 0,
            focused_ref: None,
            ref_count: 0,
            ref_spans: Vec::new(),
            total_lines: 0,
            viewport_height: 0,
        }
    }

    pub fn from_cached(detail: ThreadDetail) -> Self {
        Self {
            item_id: detail.item.id,
            detail: Some(detail),
            loading: true,
            scroll: 0,
            focused_ref: None,
            ref_count: 0,
            ref_spans: Vec::new(),
            total_lines: 0,
            viewport_height: 0,
        }
    }

    pub fn max_scroll(&self) -> u16 {
        self.total_lines.saturating_sub(self.viewport_height)
    }

    pub fn clamp_scroll(&mut self) {
        self.scroll = self.scroll.min(self.max_scroll());
    }

    pub fn ensure_focused_ref_visible(&mut self) {
        let Some(idx) = self.focused_ref else {
            return;
        };
        let Some(&(start, end)) = self.ref_spans.get(idx) else {
            return;
        };
        if self.viewport_height == 0 {
            self.scroll = start;
            return;
        }
        let view_top = self.scroll;
        let view_bottom = self.scroll.saturating_add(self.viewport_height);
        if start < view_top {
            self.scroll = start;
        } else if end >= view_bottom {
            let card_height = end.saturating_sub(start).saturating_add(1);
            if card_height >= self.viewport_height {
                self.scroll = start;
            } else {
                self.scroll = end.saturating_add(1).saturating_sub(self.viewport_height);
            }
        }
        self.clamp_scroll();
    }
}

/// State for the wide-terminal Thread Preview pane inside List View.
#[derive(Debug, Clone, Default)]
pub struct PreviewState {
    pub item_id: Option<i64>,
    pub detail: Option<ThreadDetail>,
    pub loading: bool,
    pub pending_fetch: Option<(i64, Instant)>,
}

/// Complete application state for the `lore` Ratatui TUI.
#[derive(Debug, Clone)]
pub struct App {
    pub git_ctx: Option<GitContext>,
    pub local_repo: Option<String>,
    pub connection: ConnectionState,
    pub view: View,
    pub filter: ListFilterState,
    pub items: Vec<ItemSummary>,
    pub items_loaded: bool,
    pub list_loading: bool,
    pub selected_idx: Option<usize>,
    pub thread: Option<ThreadState>,
    pub preview: PreviewState,
    pub input: InputMode,
    pub status: Option<StatusMessage>,
    pub show_help: bool,
    pub should_quit: bool,
    pub terminal_width: u16,
    next_seq: u64,
    list_seq: u64,
    thread_seq: u64,
    preview_seq: u64,
}

impl App {
    /// Initializes TUI state, optionally opening directly in Thread View for `initial_item_id`.
    pub fn new(git_ctx: Option<GitContext>, initial_item_id: Option<i64>) -> Self {
        let local_repo = git_ctx.as_ref().map(|ctx| ctx.repo_name.clone());
        let scope = match &local_repo {
            Some(repo) => RepoScope::CurrentRepo(repo.clone()),
            None => RepoScope::AllRepos,
        };
        let (view, thread) = match initial_item_id {
            Some(id) => (View::Thread, Some(ThreadState::loading(id))),
            None => (View::List, None),
        };

        Self {
            git_ctx,
            local_repo,
            connection: ConnectionState::Connecting,
            view,
            filter: ListFilterState {
                scope,
                status: StatusFilter::Open,
                kind: KindFilter::All,
                tag: None,
                search: None,
            },
            items: Vec::new(),
            items_loaded: false,
            list_loading: false,
            selected_idx: None,
            thread,
            preview: PreviewState::default(),
            input: InputMode::None,
            status: None,
            show_help: false,
            should_quit: false,
            terminal_width: 0,
            next_seq: 1,
            list_seq: 0,
            thread_seq: 0,
            preview_seq: 0,
        }
    }

    pub fn is_wide(&self) -> bool {
        self.terminal_width >= WIDE_SPLIT_THRESHOLD
    }

    pub fn selected_item(&self) -> Option<&ItemSummary> {
        self.selected_idx.and_then(|idx| self.items.get(idx))
    }

    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        seq
    }

    fn request_list(&mut self) -> WorkerRequest {
        let seq = self.alloc_seq();
        self.list_seq = seq;
        self.list_loading = true;
        WorkerRequest::ListItems {
            seq,
            filter: self.filter.to_protocol_filter(),
        }
    }

    fn request_thread(&mut self, id: i64) -> WorkerRequest {
        let seq = self.alloc_seq();
        self.thread_seq = seq;
        if let Some(thread) = &mut self.thread {
            thread.loading = true;
        }
        WorkerRequest::GetItem {
            seq,
            id,
            target: LoadTarget::ThreadView,
        }
    }

    fn request_preview(&mut self, id: i64) -> WorkerRequest {
        let seq = self.alloc_seq();
        self.preview_seq = seq;
        self.preview.pending_fetch = None;
        self.preview.item_id = Some(id);
        self.preview.loading = true;
        WorkerRequest::GetItem {
            seq,
            id,
            target: LoadTarget::PreviewPane,
        }
    }

    fn schedule_preview_for_selection(&mut self) {
        if !self.is_wide() || self.view != View::List {
            return;
        }
        let Some(selected_id) = self.selected_item().map(|it| it.id) else {
            self.preview.item_id = None;
            self.preview.detail = None;
            self.preview.loading = false;
            self.preview.pending_fetch = None;
            return;
        };
        if self.preview.item_id == Some(selected_id)
            && (self.preview.detail.is_some() || self.preview.loading)
        {
            self.preview.pending_fetch = None;
            return;
        }
        self.preview.pending_fetch = Some((selected_id, Instant::now() + PREVIEW_DEBOUNCE));
    }

    /// Handles terminal resize events, fetching a preview if entering wide split mode.
    pub fn on_resize(&mut self, width: u16) -> Vec<WorkerRequest> {
        let was_wide = self.is_wide();
        self.terminal_width = width;
        if !was_wide && self.is_wide() && self.view == View::List {
            if let Some(id) = self.selected_item().map(|it| it.id)
                && (self.preview.item_id != Some(id) || self.preview.detail.is_none())
                && matches!(self.connection, ConnectionState::Connected { .. })
            {
                return vec![self.request_preview(id)];
            }
            self.schedule_preview_for_selection();
        }
        Vec::new()
    }

    /// Fires due debounced preview fetches.
    pub fn tick(&mut self, now: Instant) -> Vec<WorkerRequest> {
        if !self.is_wide() || self.view != View::List {
            self.preview.pending_fetch = None;
            return Vec::new();
        }
        let Some((id, due_at)) = self.preview.pending_fetch else {
            return Vec::new();
        };
        if now >= due_at {
            if matches!(self.connection, ConnectionState::Connected { .. }) {
                return vec![self.request_preview(id)];
            }
            self.preview.pending_fetch = None;
        }
        Vec::new()
    }

    /// Immediately dispatches any pending debounced preview fetch (used by deterministic tests).
    pub fn flush_preview_debounce(&mut self) -> Vec<WorkerRequest> {
        let Some((id, _)) = self.preview.pending_fetch.take() else {
            return Vec::new();
        };
        vec![self.request_preview(id)]
    }

    /// Handles a single Crossterm key event and returns any worker requests to dispatch.
    pub fn handle_key(&mut self, key: KeyEvent) -> Vec<WorkerRequest> {
        if key.kind == KeyEventKind::Release {
            return Vec::new();
        }

        // Ctrl+c always exits immediately from any view or modal.
        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c')) {
            self.should_quit = true;
            return Vec::new();
        }

        if self.show_help {
            if matches!(
                key.code,
                KeyCode::Char('?') | KeyCode::Esc | KeyCode::Char('q')
            ) {
                self.show_help = false;
            }
            return Vec::new();
        }

        if !matches!(self.input, InputMode::None) {
            return self.handle_input_key(key);
        }

        // Global non-modal shortcuts.
        match key.code {
            KeyCode::Char('?') => {
                self.show_help = true;
                return Vec::new();
            }
            KeyCode::Char('R') => {
                return self.handle_refresh_or_reconnect();
            }
            _ => {}
        }

        match self.view {
            View::List => self.handle_list_key(key),
            View::Thread => self.handle_thread_key(key),
        }
    }

    fn handle_refresh_or_reconnect(&mut self) -> Vec<WorkerRequest> {
        if matches!(self.connection, ConnectionState::Disconnected { .. }) {
            self.connection = ConnectionState::Connecting;
            self.status = Some(StatusMessage::info("Reconnecting…"));
            return vec![WorkerRequest::Reconnect];
        }
        if matches!(self.connection, ConnectionState::Connecting) {
            self.status = Some(StatusMessage::info("Connecting…"));
            return Vec::new();
        }

        self.status = Some(StatusMessage::info("Refreshing…"));
        let mut reqs = vec![self.request_list()];
        match self.view {
            View::Thread => {
                if let Some(id) = self.thread.as_ref().map(|t| t.item_id) {
                    reqs.push(self.request_thread(id));
                }
            }
            View::List => {
                if self.is_wide()
                    && let Some(id) = self.selected_item().map(|it| it.id)
                {
                    reqs.push(self.request_preview(id));
                }
            }
        }
        reqs
    }

    fn handle_input_key(&mut self, key: KeyEvent) -> Vec<WorkerRequest> {
        match key.code {
            KeyCode::Esc => {
                if let InputMode::Search { previous, .. } =
                    std::mem::replace(&mut self.input, InputMode::None)
                {
                    self.filter.search = previous;
                }
                self.status = None;
                Vec::new()
            }
            KeyCode::Enter => self.commit_input(),
            KeyCode::Backspace => {
                let (buf, cursor) = input_buffer_mut(&mut self.input);
                if *cursor > 0 {
                    *cursor -= 1;
                    remove_char_at(buf, *cursor);
                }
                Vec::new()
            }
            KeyCode::Delete => {
                let (buf, cursor) = input_buffer_mut(&mut self.input);
                let len = buf.chars().count();
                if *cursor < len {
                    remove_char_at(buf, *cursor);
                }
                Vec::new()
            }
            KeyCode::Left => {
                let (_, cursor) = input_buffer_mut(&mut self.input);
                *cursor = cursor.saturating_sub(1);
                Vec::new()
            }
            KeyCode::Right => {
                let (buf, cursor) = input_buffer_mut(&mut self.input);
                let len = buf.chars().count();
                if *cursor < len {
                    *cursor += 1;
                }
                Vec::new()
            }
            KeyCode::Home => {
                let (_, cursor) = input_buffer_mut(&mut self.input);
                *cursor = 0;
                Vec::new()
            }
            KeyCode::End => {
                let (buf, cursor) = input_buffer_mut(&mut self.input);
                *cursor = buf.chars().count();
                Vec::new()
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let (buf, cursor) = input_buffer_mut(&mut self.input);
                buf.clear();
                *cursor = 0;
                Vec::new()
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                let (buf, cursor) = input_buffer_mut(&mut self.input);
                insert_char_at(buf, *cursor, c);
                *cursor += 1;
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn commit_input(&mut self) -> Vec<WorkerRequest> {
        let mode = std::mem::replace(&mut self.input, InputMode::None);
        match mode {
            InputMode::None => Vec::new(),
            InputMode::Search { buffer, .. } => {
                let trimmed = buffer.trim();
                self.filter.search = (!trimmed.is_empty()).then(|| trimmed.to_string());
                self.status = match &self.filter.search {
                    Some(q) => Some(StatusMessage::info(format!("Search: {q}"))),
                    None => Some(StatusMessage::info("Search cleared")),
                };
                vec![self.request_list()]
            }
            InputMode::TagFilter { buffer, cursor } => {
                let trimmed = buffer.trim();
                if trimmed.is_empty() {
                    self.filter.tag = None;
                    self.status = Some(StatusMessage::info("Tag filter cleared"));
                    return vec![self.request_list()];
                }
                match normalize_tag(trimmed) {
                    Ok(tag) => {
                        self.filter.tag = Some(tag.clone());
                        self.status = Some(StatusMessage::info(format!("Tag filter: {tag}")));
                        vec![self.request_list()]
                    }
                    Err(err) => {
                        self.status = Some(StatusMessage::error(err.to_string()));
                        self.input = InputMode::TagFilter { buffer, cursor };
                        Vec::new()
                    }
                }
            }
            InputMode::EditTags {
                item_id,
                buffer,
                cursor,
            } => {
                let raw_tags: Vec<&str> = buffer
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                match normalize_tags(raw_tags) {
                    Ok(tags) => {
                        let seq = self.alloc_seq();
                        self.status = Some(StatusMessage::info("Updating tags…"));
                        vec![WorkerRequest::SetItemTags {
                            seq,
                            id: item_id,
                            tags,
                        }]
                    }
                    Err(err) => {
                        self.status = Some(StatusMessage::error(err.to_string()));
                        self.input = InputMode::EditTags {
                            item_id,
                            buffer,
                            cursor,
                        };
                        Vec::new()
                    }
                }
            }
        }
    }

    fn handle_list_key(&mut self, key: KeyEvent) -> Vec<WorkerRequest> {
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                self.should_quit = true;
                Vec::new()
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if !self.items.is_empty() {
                    let next = self
                        .selected_idx
                        .map_or(0, |i| (i + 1).min(self.items.len() - 1));
                    self.selected_idx = Some(next);
                    self.schedule_preview_for_selection();
                }
                Vec::new()
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if !self.items.is_empty() {
                    let next = self.selected_idx.map_or(0, |i| i.saturating_sub(1));
                    self.selected_idx = Some(next);
                    self.schedule_preview_for_selection();
                }
                Vec::new()
            }
            KeyCode::Home => {
                if !self.items.is_empty() {
                    self.selected_idx = Some(0);
                    self.schedule_preview_for_selection();
                }
                Vec::new()
            }
            KeyCode::End => {
                if !self.items.is_empty() {
                    self.selected_idx = Some(self.items.len() - 1);
                    self.schedule_preview_for_selection();
                }
                Vec::new()
            }
            KeyCode::Enter => {
                let Some(id) = self.selected_item().map(|it| it.id) else {
                    return Vec::new();
                };
                self.preview.pending_fetch = None;
                let thread = if self.preview.item_id == Some(id)
                    && let Some(detail) = self.preview.detail.clone()
                {
                    ThreadState::from_cached(detail)
                } else {
                    ThreadState::loading(id)
                };
                self.thread = Some(thread);
                self.view = View::Thread;
                self.status = None;
                vec![self.request_thread(id)]
            }
            KeyCode::Char('/') => {
                let buf = self.filter.search.clone().unwrap_or_default();
                let cursor = buf.chars().count();
                self.input = InputMode::Search {
                    buffer: buf,
                    cursor,
                    previous: self.filter.search.clone(),
                };
                self.status = None;
                Vec::new()
            }
            KeyCode::Char('a') => {
                match (&self.filter.scope, &self.local_repo) {
                    (RepoScope::CurrentRepo(_), _) => {
                        self.filter.scope = RepoScope::AllRepos;
                        self.status = Some(StatusMessage::info("Scope: All Repos"));
                    }
                    (RepoScope::AllRepos, Some(repo)) => {
                        self.filter.scope = RepoScope::CurrentRepo(repo.clone());
                        self.status = Some(StatusMessage::info(format!("Scope: repo {repo}")));
                    }
                    (RepoScope::AllRepos, None) => {
                        self.status = Some(StatusMessage::info(
                            "Not inside a Git repository; showing All Repos",
                        ));
                        return Vec::new();
                    }
                }
                vec![self.request_list()]
            }
            KeyCode::Tab => {
                self.filter.kind = self.filter.kind.next();
                self.status = Some(StatusMessage::info(format!(
                    "Kind: {}",
                    self.filter.kind.label()
                )));
                vec![self.request_list()]
            }
            KeyCode::Char('s') => {
                self.filter.status = self.filter.status.next();
                self.status = Some(StatusMessage::info(format!(
                    "Status: {}",
                    self.filter.status.label()
                )));
                vec![self.request_list()]
            }
            KeyCode::Char('t') => {
                let buf = self.filter.tag.clone().unwrap_or_default();
                let cursor = buf.chars().count();
                self.input = InputMode::TagFilter {
                    buffer: buf,
                    cursor,
                };
                self.status = None;
                Vec::new()
            }
            KeyCode::Char('p') => {
                let Some(item) = self.selected_item() else {
                    return Vec::new();
                };
                let id = item.id;
                let pinned = !item.pinned;
                let seq = self.alloc_seq();
                vec![WorkerRequest::SetItemPinned { seq, id, pinned }]
            }
            KeyCode::Char('n') => {
                self.status = Some(StatusMessage::info(
                    "$EDITOR compose ('n') is planned for Slice 4; use 'lore new' for now",
                ));
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn handle_thread_key(&mut self, key: KeyEvent) -> Vec<WorkerRequest> {
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                self.view = View::List;
                self.status = None;
                if !self.items_loaded
                    && matches!(self.connection, ConnectionState::Connected { .. })
                {
                    return vec![self.request_list()];
                }
                Vec::new()
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if let Some(thread) = &mut self.thread {
                    thread.scroll = thread.scroll.saturating_add(1);
                    thread.clamp_scroll();
                }
                Vec::new()
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if let Some(thread) = &mut self.thread {
                    thread.scroll = thread.scroll.saturating_sub(1);
                }
                Vec::new()
            }
            KeyCode::PageDown => {
                if let Some(thread) = &mut self.thread {
                    let step = thread.viewport_height.saturating_sub(2).max(1);
                    thread.scroll = thread.scroll.saturating_add(step);
                    thread.clamp_scroll();
                }
                Vec::new()
            }
            KeyCode::PageUp => {
                if let Some(thread) = &mut self.thread {
                    let step = thread.viewport_height.saturating_sub(2).max(1);
                    thread.scroll = thread.scroll.saturating_sub(step);
                }
                Vec::new()
            }
            KeyCode::Home => {
                if let Some(thread) = &mut self.thread {
                    thread.scroll = 0;
                }
                Vec::new()
            }
            KeyCode::End => {
                if let Some(thread) = &mut self.thread {
                    thread.scroll = thread.max_scroll();
                }
                Vec::new()
            }
            KeyCode::Char('x') => {
                let Some(detail) = self.thread.as_ref().and_then(|t| t.detail.as_ref()) else {
                    return Vec::new();
                };
                let id = detail.item.id;
                let next_status = match detail.item.status {
                    ItemStatus::Open => ItemStatus::Closed,
                    ItemStatus::Closed => ItemStatus::Open,
                };
                let seq = self.alloc_seq();
                vec![WorkerRequest::SetItemStatus {
                    seq,
                    id,
                    status: next_status,
                }]
            }
            KeyCode::Char('p') => {
                let Some(detail) = self.thread.as_ref().and_then(|t| t.detail.as_ref()) else {
                    return Vec::new();
                };
                let id = detail.item.id;
                let pinned = !detail.item.pinned;
                let seq = self.alloc_seq();
                vec![WorkerRequest::SetItemPinned { seq, id, pinned }]
            }
            KeyCode::Char('t') => {
                let Some(detail) = self.thread.as_ref().and_then(|t| t.detail.as_ref()) else {
                    return Vec::new();
                };
                let item_id = detail.item.id;
                let buffer = detail.tags.join(", ");
                let cursor = buffer.chars().count();
                self.input = InputMode::EditTags {
                    item_id,
                    buffer,
                    cursor,
                };
                self.status = None;
                Vec::new()
            }
            KeyCode::Char(']') => {
                self.cycle_focused_ref(true);
                Vec::new()
            }
            KeyCode::Char('[') => {
                self.cycle_focused_ref(false);
                Vec::new()
            }
            KeyCode::Char('r') => {
                self.status = Some(StatusMessage::info(
                    "$EDITOR reply ('r') is planned for Slice 4",
                ));
                Vec::new()
            }
            KeyCode::Char('e') => {
                self.status = Some(StatusMessage::info(
                    "$EDITOR edit ('e') is planned for Slice 4",
                ));
                Vec::new()
            }
            KeyCode::Char('o') => {
                self.status = Some(StatusMessage::info(
                    "Open @ref in $EDITOR ('o') is planned for Slice 4",
                ));
                Vec::new()
            }
            KeyCode::Char('y') => {
                self.status = Some(StatusMessage::info(
                    "Clipboard copy ('y') is planned for Slice 4",
                ));
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn cycle_focused_ref(&mut self, forward: bool) {
        let Some(thread) = &mut self.thread else {
            return;
        };
        if thread.ref_count == 0 {
            self.status = Some(StatusMessage::info("No @ref code snippets in this thread"));
            return;
        }
        let next = match (thread.focused_ref, forward) {
            (None, true) => 0,
            (None, false) => thread.ref_count - 1,
            (Some(i), true) => (i + 1) % thread.ref_count,
            (Some(i), false) => {
                if i == 0 {
                    thread.ref_count - 1
                } else {
                    i - 1
                }
            }
        };
        thread.focused_ref = Some(next);
        thread.ensure_focused_ref_visible();
        self.status = Some(StatusMessage::info(format!(
            "@ref {}/{}",
            next + 1,
            thread.ref_count
        )));
    }

    /// Reduces a worker event into state updates and optional follow-up requests.
    pub fn handle_worker_event(&mut self, event: WorkerEvent) -> Vec<WorkerRequest> {
        match event {
            WorkerEvent::Connected {
                user,
                server_version,
            } => {
                self.connection = ConnectionState::Connected {
                    user,
                    server_version,
                };
                self.status = None;
                let mut reqs = Vec::new();
                if self.view == View::Thread
                    && let Some(id) = self.thread.as_ref().map(|t| t.item_id)
                {
                    reqs.push(self.request_thread(id));
                }
                reqs.push(self.request_list());
                reqs
            }
            WorkerEvent::Disconnected { message } => {
                self.connection = ConnectionState::Disconnected { reason: message };
                self.list_loading = false;
                if let Some(thread) = &mut self.thread {
                    thread.loading = false;
                }
                self.preview.loading = false;
                self.preview.pending_fetch = None;
                // Preserve items, filters, selected_idx, thread.detail, and preview.detail.
                Vec::new()
            }
            WorkerEvent::ItemsLoaded { seq, items } => {
                if seq < self.list_seq {
                    return Vec::new();
                }
                let prev_id = self.selected_item().map(|it| it.id);
                self.items = items;
                self.items_loaded = true;
                self.list_loading = false;

                if self.items.is_empty() {
                    self.selected_idx = None;
                    self.preview.item_id = None;
                    self.preview.detail = None;
                    self.preview.loading = false;
                    self.preview.pending_fetch = None;
                    return Vec::new();
                }

                let new_idx = prev_id
                    .and_then(|id| self.items.iter().position(|it| it.id == id))
                    .or_else(|| self.selected_idx.map(|i| i.min(self.items.len() - 1)))
                    .unwrap_or(0);
                self.selected_idx = Some(new_idx);
                let new_id = self.items[new_idx].id;

                if self.is_wide()
                    && self.view == View::List
                    && (self.preview.item_id != Some(new_id) || self.preview.detail.is_none())
                {
                    return vec![self.request_preview(new_id)];
                }
                Vec::new()
            }
            WorkerEvent::ItemLoaded {
                seq,
                target,
                detail,
            } => {
                match target {
                    LoadTarget::ThreadView => {
                        if seq < self.thread_seq {
                            return Vec::new();
                        }
                        if let Some(thread) = &mut self.thread
                            && thread.item_id == detail.item.id
                        {
                            thread.detail = Some(detail);
                            thread.loading = false;
                        }
                    }
                    LoadTarget::PreviewPane => {
                        if seq < self.preview_seq {
                            return Vec::new();
                        }
                        self.preview.item_id = Some(detail.item.id);
                        self.preview.detail = Some(detail);
                        self.preview.loading = false;
                    }
                }
                Vec::new()
            }
            WorkerEvent::ItemMutated {
                seq: _,
                action,
                detail,
            } => {
                let id = detail.item.id;
                if let Some(thread) = &mut self.thread
                    && thread.item_id == id
                {
                    thread.detail = Some(detail.clone());
                    thread.loading = false;
                }
                if self.preview.item_id == Some(id) {
                    self.preview.detail = Some(detail);
                    self.preview.loading = false;
                }
                let msg = match action {
                    MutationKind::Pinned(true) => format!("Pinned #{id}"),
                    MutationKind::Pinned(false) => format!("Unpinned #{id}"),
                    MutationKind::Status(ItemStatus::Closed) => format!("Closed #{id}"),
                    MutationKind::Status(ItemStatus::Open) => format!("Reopened #{id}"),
                    MutationKind::Tags => format!("Updated tags on #{id}"),
                };
                self.status = Some(StatusMessage::info(msg));
                vec![self.request_list()]
            }
            WorkerEvent::RequestError { seq, message } => {
                if seq == self.list_seq {
                    self.list_loading = false;
                }
                if seq == self.thread_seq
                    && let Some(thread) = &mut self.thread
                {
                    thread.loading = false;
                }
                if seq == self.preview_seq {
                    self.preview.loading = false;
                }
                self.status = Some(StatusMessage::error(message));
                Vec::new()
            }
        }
    }
}

fn input_buffer_mut(mode: &mut InputMode) -> (&mut String, &mut usize) {
    match mode {
        InputMode::Search { buffer, cursor, .. }
        | InputMode::TagFilter { buffer, cursor }
        | InputMode::EditTags { buffer, cursor, .. } => (buffer, cursor),
        InputMode::None => unreachable!("caller checks InputMode != None"),
    }
}

fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map_or(s.len(), |(byte_idx, _)| byte_idx)
}

fn insert_char_at(s: &mut String, char_idx: usize, ch: char) {
    let byte_idx = char_to_byte_idx(s, char_idx);
    s.insert(byte_idx, ch);
}

fn remove_char_at(s: &mut String, char_idx: usize) {
    let byte_idx = char_to_byte_idx(s, char_idx);
    if byte_idx < s.len() {
        s.remove(byte_idx);
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use lore_protocol::Item;

    use super::*;

    fn sample_git_ctx(repo: &str) -> GitContext {
        GitContext {
            repo_root: PathBuf::from("/tmp/fake"),
            repo_name: repo.to_string(),
            branch: Some("main".to_string()),
            short_sha: Some("abcdef123456".to_string()),
            full_sha: Some("abcdef1234567890abcdef1234567890abcdef12".to_string()),
        }
    }

    fn sample_summary(id: i64, pinned: bool) -> ItemSummary {
        ItemSummary {
            id,
            repo: "billing".to_string(),
            kind: ItemKind::Issue,
            status: ItemStatus::Open,
            pinned,
            title: format!("Item {id}"),
            author: "alice".to_string(),
            branch: Some("main".to_string()),
            commit_sha: Some("abcdef123456".to_string()),
            tags: vec!["bug".to_string()],
            comment_count: 1,
            created_at: "2026-12-25T10:00:00Z".to_string(),
            updated_at: "2026-12-25T11:00:00Z".to_string(),
        }
    }

    fn sample_detail(id: i64, status: ItemStatus, pinned: bool, tags: Vec<&str>) -> ThreadDetail {
        ThreadDetail {
            item: Item {
                id,
                repo: "billing".to_string(),
                kind: ItemKind::Issue,
                status,
                pinned,
                title: format!("Item {id}"),
                body: "Body text".to_string(),
                author: "alice".to_string(),
                branch: Some("main".to_string()),
                commit_sha: Some("abcdef123456".to_string()),
                created_at: "2026-12-25T10:00:00Z".to_string(),
                updated_at: "2026-12-25T11:00:00Z".to_string(),
            },
            tags: tags.into_iter().map(str::to_string).collect(),
            code_refs: vec![],
            comments: vec![],
            commit_links: vec![],
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[test]
    fn scope_and_filter_cycling_and_search_input() {
        let mut app = App::new(Some(sample_git_ctx("billing")), None);
        assert_eq!(app.filter.scope, RepoScope::CurrentRepo("billing".into()));

        // Toggle repo scope.
        let reqs = app.handle_key(key(KeyCode::Char('a')));
        assert_eq!(app.filter.scope, RepoScope::AllRepos);
        assert!(matches!(
            reqs.as_slice(),
            [WorkerRequest::ListItems { filter, .. }] if filter.repo.is_none()
        ));
        let _ = app.handle_key(key(KeyCode::Char('a')));
        assert_eq!(app.filter.scope, RepoScope::CurrentRepo("billing".into()));

        // Cycle kind: All -> Issues -> Discussions -> All.
        let _ = app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.filter.kind, KindFilter::Issues);
        let _ = app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.filter.kind, KindFilter::Discussions);
        let _ = app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.filter.kind, KindFilter::All);

        // Cycle status: Open -> Closed -> All -> Open.
        let _ = app.handle_key(key(KeyCode::Char('s')));
        assert_eq!(app.filter.status, StatusFilter::Closed);
        let _ = app.handle_key(key(KeyCode::Char('s')));
        assert_eq!(app.filter.status, StatusFilter::All);
        let _ = app.handle_key(key(KeyCode::Char('s')));
        assert_eq!(app.filter.status, StatusFilter::Open);

        // Search with UTF-8 characters and cursor movement.
        let _ = app.handle_key(key(KeyCode::Char('/')));
        let _ = app.handle_key(key(KeyCode::Char('é')));
        let _ = app.handle_key(key(KeyCode::Char('a')));
        let _ = app.handle_key(key(KeyCode::Left));
        let _ = app.handle_key(key(KeyCode::Char('b')));
        let reqs = app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.filter.search.as_deref(), Some("éba"));
        assert!(matches!(reqs.as_slice(), [WorkerRequest::ListItems { .. }]));

        // Esc restores previous search query.
        let _ = app.handle_key(key(KeyCode::Char('/')));
        let _ = app.handle_key(ctrl('u'));
        let _ = app.handle_key(key(KeyCode::Char('x')));
        let _ = app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.filter.search.as_deref(), Some("éba"));

        // Outside Git repo, 'a' stays on AllRepos.
        let mut outside = App::new(None, None);
        assert_eq!(outside.filter.scope, RepoScope::AllRepos);
        assert!(outside.handle_key(key(KeyCode::Char('a'))).is_empty());
        assert_eq!(outside.filter.scope, RepoScope::AllRepos);
        assert!(outside.status.as_ref().unwrap().text.contains("All Repos"));
    }

    #[test]
    fn tag_validation_and_edit_tags_in_thread() {
        let mut app = App::new(Some(sample_git_ctx("billing")), Some(7));
        let _ = app.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: app.thread_seq,
            target: LoadTarget::ThreadView,
            detail: sample_detail(7, ItemStatus::Open, false, vec!["api"]),
        });

        // Open EditTags, type an invalid tag -> stays open with error.
        let _ = app.handle_key(key(KeyCode::Char('t')));
        let _ = app.handle_key(ctrl('u'));
        for ch in "bad tag!".chars() {
            let _ = app.handle_key(key(KeyCode::Char(ch)));
        }
        assert!(app.handle_key(key(KeyCode::Enter)).is_empty());
        assert!(matches!(app.input, InputMode::EditTags { .. }));
        assert!(app.status.as_ref().unwrap().is_error);

        // Fix tag input -> commits normalized tags.
        let _ = app.handle_key(ctrl('u'));
        for ch in " Ops, API , core-1 ".chars() {
            let _ = app.handle_key(key(KeyCode::Char(ch)));
        }
        let reqs = app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.input, InputMode::None);
        assert!(matches!(
            reqs.as_slice(),
            [WorkerRequest::SetItemTags { id: 7, tags, .. }]
                if tags == &vec!["ops".to_string(), "api".to_string(), "core-1".to_string()]
        ));
    }

    #[test]
    fn stale_seq_ignored_and_mutations_refresh_list() {
        let mut app = App::new(Some(sample_git_ctx("billing")), None);
        let init_reqs = app.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let first_seq = match &init_reqs[0] {
            WorkerRequest::ListItems { seq, .. } => *seq,
            other => panic!("expected ListItems, got {other:?}"),
        };

        // Trigger newer list request.
        let newer_reqs = app.handle_key(key(KeyCode::Tab));
        let newer_seq = match &newer_reqs[0] {
            WorkerRequest::ListItems { seq, .. } => *seq,
            other => panic!("expected ListItems, got {other:?}"),
        };

        // Stale response with older seq is ignored.
        let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: first_seq,
            items: vec![sample_summary(99, false)],
        });
        assert!(app.items.is_empty());

        // Newer response applies.
        let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: newer_seq,
            items: vec![sample_summary(1, false), sample_summary(2, true)],
        });
        assert_eq!(app.items.len(), 2);
        assert_eq!(app.selected_idx, Some(0));

        // Mutation updates status and triggers auto-refresh ListItems.
        let refresh = app.handle_worker_event(WorkerEvent::ItemMutated {
            seq: 99,
            action: MutationKind::Pinned(true),
            detail: sample_detail(1, ItemStatus::Open, true, vec!["bug"]),
        });
        assert!(matches!(
            refresh.as_slice(),
            [WorkerRequest::ListItems { .. }]
        ));
        assert!(app.status.as_ref().unwrap().text.contains("Pinned #1"));
    }

    #[test]
    fn disconnect_preserves_state_and_r_reconnects() {
        let mut app = App::new(Some(sample_git_ctx("billing")), None);
        app.terminal_width = 140;
        let _ = app.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: app.list_seq,
            items: vec![sample_summary(1, false), sample_summary(2, false)],
        });
        let _ = app.handle_key(key(KeyCode::Down));
        let flushed = app.flush_preview_debounce();
        assert!(matches!(
            flushed.as_slice(),
            [WorkerRequest::GetItem {
                id: 2,
                target: LoadTarget::PreviewPane,
                ..
            }]
        ));

        // Disconnect preserves items and selection.
        let _ = app.handle_worker_event(WorkerEvent::Disconnected {
            message: "EOF".into(),
        });
        assert!(matches!(
            app.connection,
            ConnectionState::Disconnected { .. }
        ));
        assert_eq!(app.items.len(), 2);
        assert_eq!(app.selected_idx, Some(1));

        // 'R' issues Reconnect.
        let reqs = app.handle_key(key(KeyCode::Char('R')));
        assert_eq!(app.connection, ConnectionState::Connecting);
        assert!(matches!(reqs.as_slice(), [WorkerRequest::Reconnect]));
    }

    #[test]
    fn ref_focus_cycling_and_scroll_and_slice4_notices() {
        let mut app = App::new(Some(sample_git_ctx("billing")), Some(5));
        let thread = app.thread.as_mut().unwrap();
        thread.viewport_height = 10;
        thread.total_lines = 60;
        thread.ref_count = 3;
        thread.ref_spans = vec![(5, 10), (20, 26), (40, 48)];

        let _ = app.handle_key(key(KeyCode::Char(']')));
        assert_eq!(app.thread.as_ref().unwrap().focused_ref, Some(0));
        let _ = app.handle_key(key(KeyCode::Char(']')));
        assert_eq!(app.thread.as_ref().unwrap().focused_ref, Some(1));
        assert!(app.thread.as_ref().unwrap().scroll >= 17);
        let _ = app.handle_key(key(KeyCode::Char(']')));
        assert_eq!(app.thread.as_ref().unwrap().focused_ref, Some(2));
        let _ = app.handle_key(key(KeyCode::Char(']')));
        assert_eq!(app.thread.as_ref().unwrap().focused_ref, Some(0));
        let _ = app.handle_key(key(KeyCode::Char('[')));
        assert_eq!(app.thread.as_ref().unwrap().focused_ref, Some(2));

        // Slice 4 placeholders emit non-fatal status hints.
        for ch in ['r', 'e', 'o', 'y'] {
            assert!(app.handle_key(key(KeyCode::Char(ch))).is_empty());
            assert!(app.status.as_ref().unwrap().text.contains("Slice 4"));
        }

        // Help modal captures keys until dismissed.
        let _ = app.handle_key(key(KeyCode::Char('?')));
        assert!(app.show_help);
        let _ = app.handle_key(key(KeyCode::Char('q')));
        assert!(!app.show_help);
        assert_eq!(app.view, View::Thread);

        // 'q' from Thread View returns to List View and fetches list if not loaded yet.
        let _ = app.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        app.items_loaded = false;
        let back = app.handle_key(key(KeyCode::Char('q')));
        assert_eq!(app.view, View::List);
        assert!(matches!(back.as_slice(), [WorkerRequest::ListItems { .. }]));

        // Ctrl+c quits immediately.
        let _ = app.handle_key(ctrl('c'));
        assert!(app.should_quit);
    }
}
