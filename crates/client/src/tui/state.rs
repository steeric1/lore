//! Pure TUI state machine with zero terminal I/O.
//!
//! All keybindings, inline input editing (with char-indexed UTF-8 cursor), filter/scope
//! cycling, stale-response suppression, preview debouncing, disconnect preservation, and
//! mutation auto-refresh live here so they are deterministically unit-testable.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind};
use lore_protocol::{
    CodeRef, CodeRefInput, CommentDetail, ItemKind, ItemStatus, ItemSummary, ListItemsFilter,
    ThreadDetail, normalize_tag, normalize_tags, validate_repo_relative_path,
};
use ratatui::layout::{Position, Rect};

use crate::clipboard::CopyMethod;
use crate::config::effective_allowed_origin_hosts;
use crate::editor::DraftFile;
use crate::git::{GitContext, IgnoredGitRepo, origin_matches_allowed_hosts};
use crate::transport::CreateItemParams;
use crate::tui::highlight::collect_ordered_code_refs;
use crate::tui::search::{has_any_match, parse_search_terms};
use crate::tui::worker::{DisconnectSource, LoadTarget, MutationKind, WorkerEvent, WorkerRequest};
use crate::verbose::{LogKind, VerboseLogEntry};

/// Minimum terminal width (columns) to show the List + Thread Preview split pane.
pub const WIDE_SPLIT_THRESHOLD: u16 = 120;

/// Delay before fetching the Thread Preview pane when selections change rapidly.
pub const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(100);

/// Window within which consecutive selection changes count as a rapid burst, regardless of
/// which navigation control triggered them.
pub const PREVIEW_BURST_WINDOW: Duration = Duration::from_millis(250);

/// Number of consecutive rapid selection changes fetched immediately before engaging
/// [`PREVIEW_DEBOUNCE`].
pub const PREVIEW_IMMEDIATE_BURST_LIMIT: u8 = 2;

/// Lines scrolled per mouse wheel notch in Preview and Thread views.
pub const MOUSE_SCROLL_LINES: u16 = 3;

/// Coalescing window to collapse multi-event wheel bursts from terminal scroll multipliers
/// (e.g. Zed / Alacritty default 3x) into a single logical wheel tick.
pub const MOUSE_SCROLL_COALESCE: Duration = Duration::from_millis(25);

/// Maximum number of entries retained in the TUI verbose log ring buffer.
pub const MAX_VERBOSE_LOG_ENTRIES: usize = 1000;

/// Scrollable ring-buffer state for the toggleable verbose log modal (`L`).
#[derive(Debug, Clone)]
pub struct VerboseLogState {
    pub open: bool,
    pub entries: VecDeque<VerboseLogEntry>,
    pub dropped_count: usize,
    pub scroll: u16,
    pub follow: bool,
    pub total_lines: u16,
    pub viewport_height: u16,
    pub area: Option<Rect>,
}

impl Default for VerboseLogState {
    fn default() -> Self {
        Self {
            open: false,
            entries: VecDeque::new(),
            dropped_count: 0,
            scroll: 0,
            follow: true,
            total_lines: 0,
            viewport_height: 0,
            area: None,
        }
    }
}

impl VerboseLogState {
    pub fn push_entry(&mut self, entry: VerboseLogEntry) {
        if self.entries.len() >= MAX_VERBOSE_LOG_ENTRIES {
            self.entries.pop_front();
            self.dropped_count = self.dropped_count.saturating_add(1);
        }
        self.entries.push_back(entry);
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.dropped_count = 0;
        self.scroll = 0;
        self.total_lines = 0;
        self.follow = true;
    }

    pub fn max_scroll(&self) -> u16 {
        self.total_lines.saturating_sub(self.viewport_height)
    }

    pub fn clamp_scroll(&mut self) {
        self.scroll = self.scroll.min(self.max_scroll());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MouseScrollTarget {
    List,
    Preview,
    Thread,
    VerboseLog,
    Help,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MouseScrollDir {
    Up,
    Down,
}

/// Delay before switching the connected header indicator to yellow while awaiting an RPC.
pub const DEFAULT_SLOW_GRACE: Duration = Duration::from_millis(1500);

/// Exponential-backoff retry cooldowns after disconnect or timeout (5 automatic attempts).
pub const DEFAULT_BACKOFF_STEPS: [Duration; 5] = [
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
    Duration::from_secs(30),
];

/// Time window during which pressing `R` a second time skips an active retry cooldown.
pub const FORCE_RETRY_ARM_TTL: Duration = Duration::from_secs(5);

/// Configurable TUI timing parameters (test-overridable via `LORE_LOCAL_*` under `LORE_LOCAL_CMD`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TuiTiming {
    pub slow_grace: Duration,
    pub backoff_steps: [Duration; 5],
    pub force_retry_arm_ttl: Duration,
}

impl Default for TuiTiming {
    fn default() -> Self {
        Self {
            slow_grace: DEFAULT_SLOW_GRACE,
            backoff_steps: DEFAULT_BACKOFF_STEPS,
            force_retry_arm_ttl: FORCE_RETRY_ARM_TTL,
        }
    }
}

/// Phase within the sticky-red disconnected state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisconnectPhase {
    BackoffCooldown {
        next_attempt: u8,
        retry_at: Instant,
        force_armed_until: Option<Instant>,
    },
    Retrying {
        attempt: Option<u8>,
    },
    ManualOnly,
}

/// Current transport session state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting,
    Connected {
        user: String,
        server_version: u32,
    },
    Disconnected {
        reason: String,
        phase: DisconnectPhase,
    },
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

/// Per-thread override for the active search query highlighted inside Thread View.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ThreadSearchOverride {
    /// Inherit the active List View search query (`filter.search`).
    #[default]
    Inherit,
    /// Use a thread-local query entered via `/` inside Thread View.
    Local(String),
    /// Explicitly cleared inside Thread View while List View search remains intact.
    Cleared,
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
    ThreadSearch {
        buffer: String,
        cursor: usize,
        previous: ThreadSearchOverride,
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

/// Duration transient informational footer notices remain visible before returning to key hints.
pub const STATUS_INFO_TTL: Duration = Duration::from_secs(3);

/// Duration transient error footer notices remain visible before returning to key hints.
pub const STATUS_ERROR_TTL: Duration = Duration::from_secs(5);

/// Transient (or in-progress) footer status or error message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusMessage {
    pub text: String,
    pub is_error: bool,
    pub expires_at: Option<Instant>,
}

impl StatusMessage {
    pub fn info(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: false,
            expires_at: Some(Instant::now() + STATUS_INFO_TTL),
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
            expires_at: Some(Instant::now() + STATUS_ERROR_TTL),
        }
    }

    /// Persistent status message for in-flight operations (e.g., `"Refreshing…"`).
    /// Remains visible until replaced by a completion/error notice or cleared explicitly.
    pub fn persistent(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: false,
            expires_at: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PendingRefresh {
    pending_seqs: Vec<u64>,
    error: Option<String>,
}

/// Draft flavor being composed or edited in `$EDITOR`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftKind {
    NewItem {
        default_repo: String,
        branch: Option<String>,
        commit_sha: Option<String>,
    },
    Reply {
        item_id: i64,
        item_title: String,
        repo: String,
    },
    EditItem {
        item_id: i64,
        repo: String,
        original_title: String,
        original_kind: ItemKind,
        original_tags: Vec<String>,
        original_body: String,
    },
    EditComment {
        comment_id: i64,
        item_id: i64,
        repo: String,
        original_body: String,
    },
}

impl DraftKind {
    pub fn repo(&self) -> &str {
        match self {
            Self::NewItem { default_repo, .. } => default_repo,
            Self::Reply { repo, .. }
            | Self::EditItem { repo, .. }
            | Self::EditComment { repo, .. } => repo,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::NewItem { .. } => "new item",
            Self::Reply { .. } => "reply",
            Self::EditItem { .. } => "edit item",
            Self::EditComment { .. } => "edit comment",
        }
    }
}

/// Preserved draft awaiting user recovery (re-open in `$EDITOR` or dismiss keeping file on disk).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingDraft {
    pub kind: DraftKind,
    pub draft_path: PathBuf,
    pub error_message: String,
}

/// Draft currently being submitted to `lored` on the background worker thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InFlightDraft {
    pub seq: u64,
    pub kind: DraftKind,
    pub draft_path: PathBuf,
    pub warnings: Vec<String>,
}

/// One selectable target in the `e` edit picker modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditTarget {
    pub label: String,
    pub kind: DraftKind,
}

/// Modal state for picking which own item/comment to edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditPickerState {
    pub targets: Vec<EditTarget>,
    pub selected: usize,
}

/// Terminal side effect requested by the pure state machine and executed by `tui/mod.rs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiAction {
    OpenEditor {
        kind: DraftKind,
    },
    ReopenDraft {
        draft: PendingDraft,
    },
    OpenCodeRefInEditor {
        repo_root: PathBuf,
        path: String,
        line: u32,
    },
    CopyToClipboard {
        text: String,
    },
}

/// Parsed and locally `@ref`-resolved payload ready to send over the worker channel.
#[derive(Debug, Clone)]
pub enum DraftSubmission {
    CreateItem(CreateItemParams),
    UpdateItem {
        id: i64,
        title: Option<String>,
        body: Option<String>,
        kind: Option<ItemKind>,
        code_refs: Option<Vec<CodeRefInput>>,
        tags: Option<Vec<String>>,
    },
    AddComment {
        item_id: i64,
        body: String,
        code_refs: Vec<CodeRefInput>,
    },
    UpdateComment {
        id: i64,
        item_id: i64,
        body: String,
        code_refs: Option<Vec<CodeRefInput>>,
    },
}

/// Result of running `$EDITOR` and validating/resolving the draft after resuming Ratatui.
#[derive(Debug, Clone)]
pub enum EditorOutcome {
    Aborted {
        message: String,
    },
    Ready {
        kind: DraftKind,
        submission: DraftSubmission,
        draft_path: PathBuf,
        warnings: Vec<String>,
    },
    Failed {
        draft: PendingDraft,
    },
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
    pub search_override: ThreadSearchOverride,
    pub active_match: Option<usize>,
    pub match_spans: Vec<(u16, u16)>,
    pub pending_jump_to_first_match: bool,
    pub stale_badges: HashMap<i64, String>,
    pub stale_rev: u64,
    pub total_lines: u16,
    pub viewport_height: u16,
    pub feed_area: Option<Rect>,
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
            search_override: ThreadSearchOverride::Inherit,
            active_match: None,
            match_spans: Vec::new(),
            pending_jump_to_first_match: false,
            stale_badges: HashMap::new(),
            stale_rev: 0,
            total_lines: 0,
            viewport_height: 0,
            feed_area: None,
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
            search_override: ThreadSearchOverride::Inherit,
            active_match: None,
            match_spans: Vec::new(),
            pending_jump_to_first_match: false,
            stale_badges: HashMap::new(),
            stale_rev: 0,
            total_lines: 0,
            viewport_height: 0,
            feed_area: None,
        }
    }

    pub fn from_loaded(detail: ThreadDetail) -> Self {
        Self {
            item_id: detail.item.id,
            detail: Some(detail),
            loading: false,
            scroll: 0,
            focused_ref: None,
            ref_count: 0,
            ref_spans: Vec::new(),
            search_override: ThreadSearchOverride::Inherit,
            active_match: None,
            match_spans: Vec::new(),
            pending_jump_to_first_match: false,
            stale_badges: HashMap::new(),
            stale_rev: 0,
            total_lines: 0,
            viewport_height: 0,
            feed_area: None,
        }
    }

    pub fn max_scroll(&self) -> u16 {
        self.total_lines.saturating_sub(self.viewport_height)
    }

    pub fn clamp_scroll(&mut self) {
        self.scroll = self.scroll.min(self.max_scroll());
    }

    pub fn ensure_active_match_visible(&mut self) {
        let Some(idx) = self.active_match else {
            return;
        };
        let Some(&(start, end)) = self.match_spans.get(idx) else {
            return;
        };
        if self.viewport_height == 0 {
            self.scroll = start;
            return;
        }
        let view_top = self.scroll;
        let view_bottom = self.scroll.saturating_add(self.viewport_height);
        if start < view_top || end >= view_bottom {
            let context = self.viewport_height / 3;
            self.scroll = start.saturating_sub(context);
        }
        self.clamp_scroll();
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
    pub stale_badges: HashMap<i64, String>,
    pub stale_rev: u64,
    pub pending_fetch: Option<(i64, Instant)>,
    pub scroll: u16,
    pub total_lines: u16,
    pub viewport_height: u16,
    pub area: Option<Rect>,
}

impl PreviewState {
    pub fn max_scroll(&self) -> u16 {
        self.total_lines.saturating_sub(self.viewport_height)
    }

    pub fn clamp_scroll(&mut self) {
        self.scroll = self.scroll.min(self.max_scroll());
    }

    pub fn reset_scroll(&mut self) {
        self.scroll = 0;
        self.total_lines = 0;
        self.viewport_height = 0;
    }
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
    pub edit_picker: Option<EditPickerState>,
    pub draft_recovery: Option<PendingDraft>,
    pub in_flight_draft: Option<InFlightDraft>,
    pub pending_ui_action: Option<UiAction>,
    pub status: Option<StatusMessage>,
    pub show_help: bool,
    pub help_scroll: u16,
    pub help_total_lines: u16,
    pub help_viewport_height: u16,
    pub help_area: Option<Rect>,
    pub verbose: bool,
    pub verbose_log: VerboseLogState,
    pub should_quit: bool,
    pub terminal_width: u16,
    pub list_area: Option<Rect>,
    pub timing: TuiTiming,
    in_flight_rpcs: HashMap<u64, Instant>,
    pending_refresh: Option<PendingRefresh>,
    pending_verbose_mirror: Vec<VerboseLogEntry>,
    unfiltered_git_ctx: Option<GitContext>,
    origin_host: Option<String>,
    canonical_origin_host: Option<String>,
    client_allowed_origin_hosts: Vec<String>,
    server_allowed_origin_hosts: Vec<String>,
    last_preview_burst: Option<(u8, Instant)>,
    last_mouse_scroll: Option<(MouseScrollTarget, MouseScrollDir, Instant)>,
    next_seq: u64,
    list_seq: u64,
    list_loaded_seq: u64,
    thread_seq: u64,
    preview_seq: u64,
    staleness_thread_seq: u64,
    staleness_preview_seq: u64,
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

        let unfiltered_git_ctx = git_ctx.clone();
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
            edit_picker: None,
            draft_recovery: None,
            in_flight_draft: None,
            pending_ui_action: None,
            status: None,
            show_help: false,
            help_scroll: 0,
            help_total_lines: 0,
            help_viewport_height: 0,
            help_area: None,
            verbose: false,
            verbose_log: VerboseLogState::default(),
            should_quit: false,
            terminal_width: 0,
            list_area: None,
            timing: TuiTiming::default(),
            in_flight_rpcs: HashMap::new(),
            pending_refresh: None,
            pending_verbose_mirror: Vec::new(),
            unfiltered_git_ctx,
            origin_host: None,
            canonical_origin_host: None,
            client_allowed_origin_hosts: Vec::new(),
            server_allowed_origin_hosts: Vec::new(),
            last_preview_burst: None,
            last_mouse_scroll: None,
            next_seq: 1,
            list_seq: 0,
            list_loaded_seq: 0,
            thread_seq: 0,
            preview_seq: 0,
            staleness_thread_seq: 0,
            staleness_preview_seq: 0,
        }
    }

    pub fn with_verbose(mut self, verbose: bool) -> Self {
        self.verbose = verbose;
        self
    }

    pub fn with_timing(mut self, timing: TuiTiming) -> Self {
        self.timing = timing;
        self
    }

    /// Configures client-side `allowed_origin_hosts` and the detected repo's origin metadata.
    pub fn with_origin_policy(
        mut self,
        origin_host: Option<String>,
        canonical_origin_host: Option<String>,
        client_allowed_origin_hosts: Vec<String>,
    ) -> Self {
        self.origin_host = origin_host;
        self.canonical_origin_host = canonical_origin_host;
        self.client_allowed_origin_hosts = client_allowed_origin_hosts;
        self.apply_origin_policy(false);
        self
    }

    fn apply_origin_policy(&mut self, log_change: bool) {
        let Some(unfiltered) = self.unfiltered_git_ctx.clone() else {
            return;
        };
        let (effective_hosts, source) = effective_allowed_origin_hosts(
            &self.server_allowed_origin_hosts,
            &self.client_allowed_origin_hosts,
        );
        let allowed = origin_matches_allowed_hosts(
            self.origin_host.as_deref(),
            self.canonical_origin_host.as_deref(),
            effective_hosts,
        );

        if allowed {
            if self.git_ctx.is_none() && !self.items_loaded {
                let repo_name = unfiltered.repo_name.clone();
                self.git_ctx = Some(unfiltered);
                self.local_repo = Some(repo_name.clone());
                self.filter.scope = RepoScope::CurrentRepo(repo_name);
            }
        } else {
            let was_active = self.git_ctx.is_some();
            self.git_ctx = None;
            self.local_repo = None;
            self.filter.scope = RepoScope::AllRepos;
            if log_change && was_active {
                let ignored = IgnoredGitRepo {
                    repo_name: unfiltered.repo_name,
                    origin_host: self.origin_host.clone(),
                    canonical_host: self.canonical_origin_host.clone(),
                    source,
                };
                self.log_verbose(
                    LogKind::Info,
                    format!("git: {}", ignored.format_ignored_log()),
                );
            }
        }
    }

    /// Seeds pre-collected startup log entries into the modal without queuing them for mirroring.
    pub fn seed_verbose_logs(&mut self, entries: Vec<VerboseLogEntry>) {
        if !self.verbose {
            return;
        }
        for entry in entries {
            self.verbose_log.push_entry(entry);
        }
    }

    /// Records a UI-side verbose diagnostic entry in both the modal and the mirror queue.
    pub fn log_verbose(&mut self, kind: LogKind, message: impl Into<String>) {
        if !self.verbose {
            return;
        }
        let entry = VerboseLogEntry::now(kind, message);
        self.verbose_log.push_entry(entry.clone());
        self.pending_verbose_mirror.push(entry);
    }

    /// Drains UI-side verbose entries queued for mirroring to `stderr` or the TTY exit buffer.
    pub fn drain_verbose_mirror(&mut self) -> Vec<VerboseLogEntry> {
        std::mem::take(&mut self.pending_verbose_mirror)
    }

    pub fn take_ui_action(&mut self) -> Option<UiAction> {
        self.pending_ui_action.take()
    }

    pub fn is_wide(&self) -> bool {
        self.terminal_width >= WIDE_SPLIT_THRESHOLD
    }

    pub fn selected_item(&self) -> Option<&ItemSummary> {
        self.selected_idx.and_then(|idx| self.items.get(idx))
    }

    /// Returns the effective search query currently active in Thread View, if any.
    pub fn active_thread_search(&self) -> Option<&str> {
        let Some(thread) = &self.thread else {
            return self.filter.search.as_deref();
        };
        match &thread.search_override {
            ThreadSearchOverride::Inherit => self.filter.search.as_deref(),
            ThreadSearchOverride::Local(q) => Some(q.as_str()),
            ThreadSearchOverride::Cleared => None,
        }
    }

    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        seq
    }

    fn track_rpc(&mut self, seq: u64, now: Instant) {
        if matches!(self.connection, ConnectionState::Connected { .. }) {
            self.in_flight_rpcs.insert(seq, now);
        }
    }

    /// Returns true when connected and at least one in-flight RPC has exceeded `slow_grace`.
    pub fn is_slow_waiting(&self, now: Instant) -> bool {
        if !matches!(self.connection, ConnectionState::Connected { .. }) {
            return false;
        }
        self.in_flight_rpcs.values().min().is_some_and(|&started| {
            now.saturating_duration_since(started) >= self.timing.slow_grace
        })
    }

    /// Returns the rounded-up seconds remaining during an automatic retry cooldown.
    pub fn retry_countdown_secs(&self, now: Instant) -> Option<u64> {
        let ConnectionState::Disconnected {
            phase: DisconnectPhase::BackoffCooldown { retry_at, .. },
            ..
        } = &self.connection
        else {
            return None;
        };
        Some(ceil_secs(retry_at.saturating_duration_since(now)).max(1))
    }

    /// Returns the remaining cooldown seconds while double-`R` force-retry confirmation is armed.
    pub fn force_retry_armed_secs(&self, now: Instant) -> Option<u64> {
        let ConnectionState::Disconnected {
            phase:
                DisconnectPhase::BackoffCooldown {
                    retry_at,
                    force_armed_until: Some(armed_until),
                    ..
                },
            ..
        } = &self.connection
        else {
            return None;
        };
        if now >= *armed_until {
            return None;
        }
        Some(ceil_secs(retry_at.saturating_duration_since(now)).max(1))
    }

    fn disarm_force_retry(&mut self) {
        if let ConnectionState::Disconnected {
            phase:
                DisconnectPhase::BackoffCooldown {
                    force_armed_until, ..
                },
            ..
        } = &mut self.connection
        {
            *force_armed_until = None;
        }
    }

    fn disconnected_action_error(&self, verb: &str) -> StatusMessage {
        match &self.connection {
            ConnectionState::Disconnected {
                phase: DisconnectPhase::ManualOnly,
                ..
            } => StatusMessage::error(format!(
                "Cannot {verb} while disconnected — press R to reconnect"
            )),
            ConnectionState::Disconnected { .. } => {
                StatusMessage::error(format!("Cannot {verb} while disconnected (reconnecting…)"))
            }
            _ => StatusMessage::error(format!("Cannot {verb} while connecting…")),
        }
    }

    fn request_list(&mut self) -> WorkerRequest {
        self.request_list_at(Instant::now())
    }

    fn request_list_at(&mut self, now: Instant) -> WorkerRequest {
        self.pending_refresh = None;
        let seq = self.alloc_seq();
        self.list_seq = seq;
        self.list_loading = true;
        self.track_rpc(seq, now);
        WorkerRequest::ListItems {
            seq,
            filter: self.filter.to_protocol_filter(),
        }
    }

    fn settle_refresh_seq(&mut self, seq: u64, error: Option<String>) -> bool {
        let Some(refresh) = &mut self.pending_refresh else {
            return false;
        };
        let Some(pos) = refresh.pending_seqs.iter().position(|&s| s == seq) else {
            return false;
        };
        refresh.pending_seqs.swap_remove(pos);
        if refresh.error.is_none() && error.is_some() {
            refresh.error = error;
        }
        if refresh.pending_seqs.is_empty() {
            let refresh = self.pending_refresh.take().expect("checked Some");
            self.status = match refresh.error {
                None => Some(StatusMessage::info("Refreshed")),
                Some(err) => Some(StatusMessage::error(format!("Refresh failed: {err}"))),
            };
        }
        true
    }

    fn request_thread(&mut self, id: i64) -> WorkerRequest {
        self.request_thread_at(id, Instant::now())
    }

    fn request_thread_at(&mut self, id: i64, now: Instant) -> WorkerRequest {
        let seq = self.alloc_seq();
        self.thread_seq = seq;
        if let Some(thread) = &mut self.thread {
            thread.loading = true;
        }
        self.track_rpc(seq, now);
        WorkerRequest::GetItem {
            seq,
            id,
            target: LoadTarget::ThreadView,
        }
    }

    fn request_preview(&mut self, id: i64) -> WorkerRequest {
        self.request_preview_at(id, Instant::now())
    }

    fn request_preview_at(&mut self, id: i64, now: Instant) -> WorkerRequest {
        let superseded_seq = self.preview_seq;
        if superseded_seq != 0 {
            self.in_flight_rpcs.remove(&superseded_seq);
            self.settle_refresh_seq(superseded_seq, None);
        }
        let seq = self.alloc_seq();
        self.preview_seq = seq;
        let switching = self.preview.item_id != Some(id);
        self.preview.pending_fetch = None;
        self.preview.item_id = Some(id);
        self.preview.loading = true;
        if switching {
            self.preview.reset_scroll();
        }
        self.track_rpc(seq, now);
        WorkerRequest::GetItem {
            seq,
            id,
            target: LoadTarget::PreviewPane,
        }
    }

    fn preview_matches_summary(detail: &ThreadDetail, summary: &ItemSummary) -> bool {
        detail.item.id == summary.id
            && detail.item.updated_at == summary.updated_at
            && detail.comments.len() == usize::try_from(summary.comment_count).unwrap_or(usize::MAX)
            && detail.item.status == summary.status
            && detail.item.pinned == summary.pinned
            && detail.item.title == summary.title
            && detail.item.kind == summary.kind
            && detail.tags == summary.tags
    }

    fn preview_needs_refresh(&self, summary: &ItemSummary) -> bool {
        if self.preview.item_id != Some(summary.id) {
            return true;
        }
        match &self.preview.detail {
            None => true,
            Some(detail) => !Self::preview_matches_summary(detail, summary),
        }
    }

    fn sync_preview_on_enter_list(&mut self, connected: bool) -> Vec<WorkerRequest> {
        if !self.is_wide() {
            return Vec::new();
        }
        let Some(selected) = self.selected_item().cloned() else {
            self.preview.item_id = None;
            self.preview.detail = None;
            self.preview.loading = false;
            self.preview.stale_badges.clear();
            self.preview.stale_rev = self.preview.stale_rev.wrapping_add(1);
            self.preview.pending_fetch = None;
            self.preview.reset_scroll();
            return Vec::new();
        };

        let mut thread_loading_same_item = false;
        if let Some(thread) = &self.thread
            && thread.item_id == selected.id
        {
            thread_loading_same_item = thread.loading;
            if let Some(detail) = &thread.detail
                && (self.preview.item_id != Some(selected.id)
                    || self.preview.detail.as_ref() != Some(detail)
                    || self.preview.stale_badges != thread.stale_badges)
            {
                if self.preview.item_id != Some(selected.id) {
                    self.preview.reset_scroll();
                }
                self.preview.item_id = Some(selected.id);
                self.preview.detail = Some(detail.clone());
                self.preview.loading = false;
                self.preview.pending_fetch = None;
                self.last_preview_burst = None;
                self.preview.stale_badges = thread.stale_badges.clone();
                self.preview.stale_rev = self.preview.stale_rev.wrapping_add(1);
                self.preview_seq = self.preview_seq.max(self.thread_seq);
                self.staleness_preview_seq =
                    self.staleness_preview_seq.max(self.staleness_thread_seq);
            }
        }

        if self.preview.item_id != Some(selected.id) {
            self.preview.detail = None;
            self.preview.stale_badges.clear();
            self.preview.stale_rev = self.preview.stale_rev.wrapping_add(1);
            self.preview.pending_fetch = None;
            self.preview.reset_scroll();
            if connected {
                return vec![self.request_preview(selected.id)];
            }
            self.preview.item_id = None;
            self.preview.loading = false;
            return Vec::new();
        }

        if connected
            && !thread_loading_same_item
            && self.list_loaded_seq > self.preview_seq
            && self.preview_needs_refresh(&selected)
            && !(self.preview.loading && self.preview_seq >= self.list_loaded_seq)
        {
            return vec![self.request_preview(selected.id)];
        }

        Vec::new()
    }

    /// Moves List View selection to `next` and updates the wide preview pane through the shared
    /// burst-debounce policy. All List View navigation controls should route through this helper.
    fn select_list_index(&mut self, next: usize, now: Instant) -> Vec<WorkerRequest> {
        if self.selected_idx == Some(next) {
            return Vec::new();
        }
        self.selected_idx = Some(next);
        self.update_preview_for_selection(now)
    }

    fn update_preview_for_selection(&mut self, now: Instant) -> Vec<WorkerRequest> {
        if !self.is_wide() || self.view != View::List {
            return Vec::new();
        }
        let Some(selected) = self.selected_item().cloned() else {
            self.preview.item_id = None;
            self.preview.detail = None;
            self.preview.loading = false;
            self.preview.pending_fetch = None;
            self.preview.reset_scroll();
            return Vec::new();
        };
        if !self.preview_needs_refresh(&selected)
            || (self.preview.item_id == Some(selected.id) && self.preview.loading)
        {
            self.preview.pending_fetch = None;
            return Vec::new();
        }
        if !matches!(self.connection, ConnectionState::Connected { .. }) {
            self.preview.pending_fetch = None;
            return Vec::new();
        }
        let streak = match self.last_preview_burst {
            Some((count, prev_at))
                if now.saturating_duration_since(prev_at) <= PREVIEW_BURST_WINDOW =>
            {
                count.saturating_add(1)
            }
            _ => 1,
        };
        self.last_preview_burst = Some((streak, now));

        if streak > PREVIEW_IMMEDIATE_BURST_LIMIT {
            self.preview.pending_fetch = Some((selected.id, now + PREVIEW_DEBOUNCE));
            Vec::new()
        } else {
            vec![self.request_preview_at(selected.id, now)]
        }
    }

    /// Handles terminal resize events, fetching a preview if entering wide split mode.
    pub fn on_resize(&mut self, width: u16) -> Vec<WorkerRequest> {
        let was_wide = self.is_wide();
        self.terminal_width = width;
        if !was_wide && self.is_wide() && self.view == View::List {
            self.last_preview_burst = None;
            let Some(selected) = self.selected_item().cloned() else {
                self.preview.item_id = None;
                self.preview.detail = None;
                self.preview.loading = false;
                self.preview.pending_fetch = None;
                self.preview.reset_scroll();
                return Vec::new();
            };
            if self.preview_needs_refresh(&selected)
                && matches!(self.connection, ConnectionState::Connected { .. })
            {
                return vec![self.request_preview(selected.id)];
            }
        }
        Vec::new()
    }

    /// Returns the earliest pending timer deadline (preview debounce, status TTL, slow-grace
    /// yellow transition, backoff countdown tick, or force-retry disarm).
    pub fn next_deadline(&self) -> Option<Instant> {
        self.next_deadline_from(Instant::now())
    }

    /// Returns the earliest pending timer deadline relative to `now`.
    pub fn next_deadline_from(&self, now: Instant) -> Option<Instant> {
        let mut earliest: Option<Instant> = None;
        let mut consider = |due: Instant| {
            earliest = Some(match earliest {
                Some(cur) => cur.min(due),
                None => due,
            });
        };

        if self.is_wide()
            && self.view == View::List
            && let Some((_, due_at)) = self.preview.pending_fetch
        {
            consider(due_at);
        }
        if let Some(expires_at) = self.status.as_ref().and_then(|s| s.expires_at) {
            consider(expires_at);
        }

        match &self.connection {
            ConnectionState::Connected { .. } => {
                if let Some(&oldest) = self.in_flight_rpcs.values().min() {
                    let due = oldest + self.timing.slow_grace;
                    if due > now {
                        consider(due);
                    }
                }
            }
            ConnectionState::Disconnected {
                phase:
                    DisconnectPhase::BackoffCooldown {
                        retry_at,
                        force_armed_until,
                        ..
                    },
                ..
            } => {
                consider(next_countdown_tick(now, *retry_at));
                if let Some(armed_until) = *force_armed_until
                    && armed_until > now
                {
                    consider(armed_until);
                }
            }
            ConnectionState::Connecting
            | ConnectionState::Disconnected {
                phase: DisconnectPhase::Retrying { .. } | DisconnectPhase::ManualOnly,
                ..
            } => {}
        }

        earliest
    }

    /// Expires due transient status notices, advances automatic retry cooldowns, and fires due
    /// debounced preview fetches.
    pub fn tick(&mut self, now: Instant) -> Vec<WorkerRequest> {
        if self
            .status
            .as_ref()
            .and_then(|s| s.expires_at)
            .is_some_and(|expires_at| now >= expires_at)
        {
            self.status = None;
        }

        let fire_retry = match &mut self.connection {
            ConnectionState::Disconnected {
                phase:
                    DisconnectPhase::BackoffCooldown {
                        next_attempt,
                        retry_at,
                        force_armed_until,
                    },
                ..
            } => {
                if force_armed_until.is_some_and(|u| now >= u) {
                    *force_armed_until = None;
                }
                if now >= *retry_at {
                    Some(*next_attempt)
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(attempt) = fire_retry {
            if let ConnectionState::Disconnected { phase, .. } = &mut self.connection {
                *phase = DisconnectPhase::Retrying {
                    attempt: Some(attempt),
                };
            }
            self.status = Some(StatusMessage::persistent(format!(
                "Retrying (attempt {attempt}/5)…"
            )));
            self.log_verbose(LogKind::Info, format!("transport: auto-retry {attempt}/5"));
            return vec![WorkerRequest::Reconnect];
        }

        if !self.is_wide() || self.view != View::List {
            self.preview.pending_fetch = None;
            return Vec::new();
        }
        let Some((id, due_at)) = self.preview.pending_fetch else {
            return Vec::new();
        };
        if now >= due_at {
            if matches!(self.connection, ConnectionState::Connected { .. }) {
                return vec![self.request_preview_at(id, now)];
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

    pub fn help_max_scroll(&self) -> u16 {
        self.help_total_lines
            .saturating_sub(self.help_viewport_height)
    }

    pub fn clamp_help_scroll(&mut self) {
        self.help_scroll = self.help_scroll.min(self.help_max_scroll());
    }

    /// Handles a single Crossterm key event and returns any worker requests to dispatch.
    pub fn handle_key(&mut self, key: KeyEvent) -> Vec<WorkerRequest> {
        self.handle_key_at(key, Instant::now())
    }

    /// Handles a single Crossterm key event at an explicit `now` timestamp for deterministic tests.
    pub fn handle_key_at(&mut self, key: KeyEvent, now: Instant) -> Vec<WorkerRequest> {
        if key.kind == KeyEventKind::Release {
            return Vec::new();
        }

        // Ctrl+c always exits immediately from any view or modal.
        if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c')) {
            self.should_quit = true;
            return Vec::new();
        }

        if self.show_help {
            match key.code {
                KeyCode::Char('?') | KeyCode::Esc | KeyCode::Char('q') => {
                    self.show_help = false;
                    self.help_scroll = 0;
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    self.help_scroll = self.help_scroll.saturating_add(1);
                    self.clamp_help_scroll();
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    self.help_scroll = self.help_scroll.saturating_sub(1);
                }
                KeyCode::PageDown => {
                    let step = self.help_viewport_height.saturating_sub(2).max(1);
                    self.help_scroll = self.help_scroll.saturating_add(step);
                    self.clamp_help_scroll();
                }
                KeyCode::PageUp => {
                    let step = self.help_viewport_height.saturating_sub(2).max(1);
                    self.help_scroll = self.help_scroll.saturating_sub(step);
                }
                KeyCode::Home | KeyCode::Char('g') => {
                    self.help_scroll = 0;
                }
                KeyCode::End | KeyCode::Char('G') => {
                    self.help_scroll = self.help_max_scroll();
                }
                _ => {}
            }
            return Vec::new();
        }

        if self.draft_recovery.is_some() {
            return self.handle_draft_recovery_key(key);
        }

        if self.edit_picker.is_some() {
            return self.handle_edit_picker_key(key);
        }

        if self.verbose_log.open {
            return self.handle_verbose_log_key(key);
        }

        if !matches!(self.input, InputMode::None) {
            return self.handle_input_key(key);
        }

        // Global non-modal shortcuts.
        if !matches!(key.code, KeyCode::Char('R')) {
            self.disarm_force_retry();
        }
        match key.code {
            KeyCode::Char('?') => {
                self.show_help = true;
                self.help_scroll = 0;
                return Vec::new();
            }
            KeyCode::Char('L') if self.verbose => {
                self.verbose_log.open = true;
                return Vec::new();
            }
            KeyCode::Char('R') => {
                return self.handle_refresh_or_reconnect(now);
            }
            _ => {}
        }

        match self.view {
            View::List => self.handle_list_key(key, now),
            View::Thread => self.handle_thread_key(key),
        }
    }

    fn accept_mouse_scroll(
        &mut self,
        target: MouseScrollTarget,
        dir: MouseScrollDir,
        now: Instant,
    ) -> bool {
        if let Some((prev_target, prev_dir, prev_at)) = self.last_mouse_scroll
            && prev_target == target
            && prev_dir == dir
            && now.saturating_duration_since(prev_at) < MOUSE_SCROLL_COALESCE
        {
            return false;
        }
        self.last_mouse_scroll = Some((target, dir, now));
        true
    }

    /// Handles a mouse event, scrolling the hovered pane when wheel events occur.
    ///
    /// Coalesces rapid same-pane, same-direction wheel bursts within [`MOUSE_SCROLL_COALESCE`]
    /// so terminals with wheel multipliers (e.g. Zed / Alacritty) match single-event terminals.
    pub fn handle_mouse(&mut self, mouse: MouseEvent, now: Instant) -> Vec<WorkerRequest> {
        if self.draft_recovery.is_some() || self.edit_picker.is_some() {
            return Vec::new();
        }
        let dir = match mouse.kind {
            MouseEventKind::ScrollDown => MouseScrollDir::Down,
            MouseEventKind::ScrollUp => MouseScrollDir::Up,
            _ => return Vec::new(),
        };
        let pos = Position::new(mouse.column, mouse.row);

        if self.show_help {
            if self.help_area.is_some_and(|r| r.contains(pos))
                && self.accept_mouse_scroll(MouseScrollTarget::Help, dir, now)
            {
                if dir == MouseScrollDir::Down {
                    self.help_scroll = self.help_scroll.saturating_add(MOUSE_SCROLL_LINES);
                    self.clamp_help_scroll();
                } else {
                    self.help_scroll = self.help_scroll.saturating_sub(MOUSE_SCROLL_LINES);
                }
            }
            return Vec::new();
        }

        if self.verbose_log.open {
            if self.verbose_log.area.is_some_and(|r| r.contains(pos))
                && self.accept_mouse_scroll(MouseScrollTarget::VerboseLog, dir, now)
            {
                if dir == MouseScrollDir::Down {
                    self.verbose_log.scroll =
                        self.verbose_log.scroll.saturating_add(MOUSE_SCROLL_LINES);
                    self.verbose_log.clamp_scroll();
                    if self.verbose_log.scroll >= self.verbose_log.max_scroll() {
                        self.verbose_log.follow = true;
                    }
                } else {
                    self.verbose_log.scroll =
                        self.verbose_log.scroll.saturating_sub(MOUSE_SCROLL_LINES);
                    self.verbose_log.follow = false;
                }
            }
            return Vec::new();
        }

        match self.view {
            View::List => {
                if self.preview.area.is_some_and(|r| r.contains(pos))
                    && self.preview.detail.is_some()
                {
                    if !self.accept_mouse_scroll(MouseScrollTarget::Preview, dir, now) {
                        return Vec::new();
                    }
                    if dir == MouseScrollDir::Down {
                        self.preview.scroll =
                            self.preview.scroll.saturating_add(MOUSE_SCROLL_LINES);
                        self.preview.clamp_scroll();
                    } else {
                        self.preview.scroll =
                            self.preview.scroll.saturating_sub(MOUSE_SCROLL_LINES);
                    }
                } else if self.list_area.is_some_and(|r| r.contains(pos)) && !self.items.is_empty()
                {
                    if !self.accept_mouse_scroll(MouseScrollTarget::List, dir, now) {
                        return Vec::new();
                    }
                    let next = if dir == MouseScrollDir::Down {
                        self.selected_idx
                            .map_or(0, |i| (i + 1).min(self.items.len() - 1))
                    } else {
                        self.selected_idx.map_or(0, |i| i.saturating_sub(1))
                    };
                    return self.select_list_index(next, now);
                }
            }
            View::Thread => {
                let hit_feed = self.thread.as_ref().is_some_and(|t| {
                    t.detail.is_some() && t.feed_area.is_some_and(|r| r.contains(pos))
                });
                if hit_feed
                    && self.accept_mouse_scroll(MouseScrollTarget::Thread, dir, now)
                    && let Some(thread) = &mut self.thread
                {
                    if dir == MouseScrollDir::Down {
                        thread.scroll = thread.scroll.saturating_add(MOUSE_SCROLL_LINES);
                        thread.clamp_scroll();
                    } else {
                        thread.scroll = thread.scroll.saturating_sub(MOUSE_SCROLL_LINES);
                    }
                }
            }
        }

        Vec::new()
    }

    fn handle_draft_recovery_key(&mut self, key: KeyEvent) -> Vec<WorkerRequest> {
        match key.code {
            KeyCode::Enter | KeyCode::Char('e') => {
                if let Some(draft) = self.draft_recovery.take() {
                    self.pending_ui_action = Some(UiAction::ReopenDraft { draft });
                }
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                if let Some(draft) = self.draft_recovery.take() {
                    self.status = Some(StatusMessage::error(format!(
                        "Draft preserved at {}",
                        draft.draft_path.display()
                    )));
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn handle_edit_picker_key(&mut self, key: KeyEvent) -> Vec<WorkerRequest> {
        let Some(picker) = &mut self.edit_picker else {
            return Vec::new();
        };
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => {
                if !picker.targets.is_empty() {
                    picker.selected = (picker.selected + 1).min(picker.targets.len() - 1);
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                picker.selected = picker.selected.saturating_sub(1);
            }
            KeyCode::Enter => {
                let Some(picker) = self.edit_picker.take() else {
                    return Vec::new();
                };
                if let Some(target) = picker.targets.into_iter().nth(picker.selected) {
                    self.pending_ui_action = Some(UiAction::OpenEditor { kind: target.kind });
                }
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                self.edit_picker = None;
            }
            _ => {}
        }
        Vec::new()
    }

    fn handle_verbose_log_key(&mut self, key: KeyEvent) -> Vec<WorkerRequest> {
        match key.code {
            KeyCode::Char('L') | KeyCode::Esc | KeyCode::Char('q') => {
                self.verbose_log.open = false;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.verbose_log.scroll = self.verbose_log.scroll.saturating_add(1);
                self.verbose_log.clamp_scroll();
                if self.verbose_log.scroll >= self.verbose_log.max_scroll() {
                    self.verbose_log.follow = true;
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.verbose_log.scroll = self.verbose_log.scroll.saturating_sub(1);
                self.verbose_log.follow = false;
            }
            KeyCode::PageDown => {
                let step = self.verbose_log.viewport_height.saturating_sub(2).max(1);
                self.verbose_log.scroll = self.verbose_log.scroll.saturating_add(step);
                self.verbose_log.clamp_scroll();
                if self.verbose_log.scroll >= self.verbose_log.max_scroll() {
                    self.verbose_log.follow = true;
                }
            }
            KeyCode::PageUp => {
                let step = self.verbose_log.viewport_height.saturating_sub(2).max(1);
                self.verbose_log.scroll = self.verbose_log.scroll.saturating_sub(step);
                self.verbose_log.follow = false;
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.verbose_log.scroll = 0;
                self.verbose_log.follow = false;
            }
            KeyCode::End | KeyCode::Char('G') => {
                self.verbose_log.scroll = self.verbose_log.max_scroll();
                self.verbose_log.follow = true;
            }
            KeyCode::Char('c') => {
                self.verbose_log.clear();
            }
            _ => {}
        }
        Vec::new()
    }

    fn handle_refresh_or_reconnect(&mut self, now: Instant) -> Vec<WorkerRequest> {
        match &mut self.connection {
            ConnectionState::Disconnected { phase, .. } => match phase {
                DisconnectPhase::BackoffCooldown {
                    next_attempt,
                    retry_at,
                    force_armed_until,
                } => {
                    if force_armed_until.is_some_and(|u| now < u) {
                        let attempt = *next_attempt;
                        *phase = DisconnectPhase::Retrying {
                            attempt: Some(attempt),
                        };
                        self.pending_refresh = None;
                        self.status = Some(StatusMessage::persistent(format!(
                            "Retrying (attempt {attempt}/5)…"
                        )));
                        self.log_verbose(
                            LogKind::Info,
                            format!("transport: forced retry {attempt}/5 (skipped cooldown)"),
                        );
                        return vec![WorkerRequest::Reconnect];
                    }
                    *force_armed_until =
                        Some((now + self.timing.force_retry_arm_ttl).min(*retry_at));
                    return Vec::new();
                }
                DisconnectPhase::Retrying { .. } => {
                    return Vec::new();
                }
                DisconnectPhase::ManualOnly => {
                    *phase = DisconnectPhase::Retrying { attempt: None };
                    self.pending_refresh = None;
                    self.status = Some(StatusMessage::persistent("Reconnecting…"));
                    self.log_verbose(LogKind::Info, "transport: manual reconnect");
                    return vec![WorkerRequest::Reconnect];
                }
            },
            ConnectionState::Connecting => {
                self.status = Some(StatusMessage::persistent("Connecting…"));
                return Vec::new();
            }
            ConnectionState::Connected { .. } => {}
        }

        self.status = Some(StatusMessage::persistent("Refreshing…"));
        let mut reqs = vec![self.request_list_at(now)];
        let mut pending_seqs = vec![self.list_seq];
        match self.view {
            View::Thread => {
                if let Some(id) = self.thread.as_ref().map(|t| t.item_id) {
                    reqs.push(self.request_thread_at(id, now));
                    pending_seqs.push(self.thread_seq);
                }
            }
            View::List => {
                if self.is_wide()
                    && let Some(id) = self.selected_item().map(|it| it.id)
                {
                    reqs.push(self.request_preview_at(id, now));
                    pending_seqs.push(self.preview_seq);
                }
            }
        }
        self.pending_refresh = Some(PendingRefresh {
            pending_seqs,
            error: None,
        });
        reqs
    }

    fn handle_input_key(&mut self, key: KeyEvent) -> Vec<WorkerRequest> {
        match key.code {
            KeyCode::Esc => {
                match std::mem::replace(&mut self.input, InputMode::None) {
                    InputMode::Search { previous, .. } => {
                        self.filter.search = previous;
                    }
                    InputMode::ThreadSearch { previous, .. } => {
                        if let Some(thread) = &mut self.thread {
                            thread.search_override = previous;
                        }
                    }
                    InputMode::TagFilter { .. } | InputMode::EditTags { .. } | InputMode::None => {}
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
            InputMode::ThreadSearch { buffer, .. } => {
                let trimmed = buffer.trim();
                if let Some(thread) = &mut self.thread {
                    if !trimmed.is_empty() {
                        let q = trimmed.to_string();
                        thread.search_override = ThreadSearchOverride::Local(q.clone());
                        thread.active_match = Some(0);
                        thread.pending_jump_to_first_match = true;
                        self.status = Some(StatusMessage::info(format!("Find: {q}")));
                    } else {
                        thread.search_override = if self.filter.search.is_some() {
                            ThreadSearchOverride::Cleared
                        } else {
                            ThreadSearchOverride::Inherit
                        };
                        thread.active_match = None;
                        thread.pending_jump_to_first_match = false;
                        self.status = Some(StatusMessage::info("Search cleared"));
                    }
                }
                Vec::new()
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
                        if !matches!(self.connection, ConnectionState::Connected { .. }) {
                            self.status = Some(self.disconnected_action_error("edit tags"));
                            return Vec::new();
                        }
                        let seq = self.alloc_seq();
                        self.track_rpc(seq, Instant::now());
                        self.status = Some(StatusMessage::persistent("Updating tags…"));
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

    fn handle_list_key(&mut self, key: KeyEvent, now: Instant) -> Vec<WorkerRequest> {
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                if self.filter.search.is_some() {
                    self.filter.search = None;
                    self.status = Some(StatusMessage::info("Search cleared"));
                    return vec![self.request_list()];
                }
                self.should_quit = true;
                Vec::new()
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if !self.items.is_empty() {
                    let next = self
                        .selected_idx
                        .map_or(0, |i| (i + 1).min(self.items.len() - 1));
                    return self.select_list_index(next, now);
                }
                Vec::new()
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if !self.items.is_empty() {
                    let next = self.selected_idx.map_or(0, |i| i.saturating_sub(1));
                    return self.select_list_index(next, now);
                }
                Vec::new()
            }
            KeyCode::Home => {
                if !self.items.is_empty() {
                    return self.select_list_index(0, now);
                }
                Vec::new()
            }
            KeyCode::End => {
                if !self.items.is_empty() {
                    let next = self.items.len() - 1;
                    return self.select_list_index(next, now);
                }
                Vec::new()
            }
            KeyCode::Enter => {
                let Some(id) = self.selected_item().map(|it| it.id) else {
                    return Vec::new();
                };
                self.preview.pending_fetch = None;
                self.last_preview_burst = None;
                let mut thread = if self.preview.item_id == Some(id)
                    && let Some(detail) = self.preview.detail.clone()
                {
                    ThreadState::from_cached(detail)
                } else {
                    ThreadState::loading(id)
                };
                if self.filter.search.is_some() {
                    thread.active_match = Some(0);
                    thread.pending_jump_to_first_match = true;
                }
                self.thread = Some(thread);
                self.view = View::Thread;
                self.pending_refresh = None;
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
                if !matches!(self.connection, ConnectionState::Connected { .. }) {
                    self.status = Some(self.disconnected_action_error("pin/unpin"));
                    return Vec::new();
                }
                let Some(item) = self.selected_item() else {
                    return Vec::new();
                };
                let id = item.id;
                let pinned = !item.pinned;
                let seq = self.alloc_seq();
                self.track_rpc(seq, now);
                vec![WorkerRequest::SetItemPinned { seq, id, pinned }]
            }
            KeyCode::Char('n') => {
                if !matches!(self.connection, ConnectionState::Connected { .. }) {
                    self.status = Some(self.disconnected_action_error("create item"));
                    return Vec::new();
                }
                if self.in_flight_draft.is_some() {
                    self.status = Some(StatusMessage::info("Submitting previous draft…"));
                    return Vec::new();
                }
                let default_repo = match &self.filter.scope {
                    RepoScope::CurrentRepo(repo) => repo.clone(),
                    RepoScope::AllRepos => self.local_repo.clone().unwrap_or_default(),
                };
                let (branch, commit_sha) = match &self.git_ctx {
                    Some(ctx) if ctx.repo_name == default_repo => {
                        (ctx.branch.clone(), ctx.short_sha.clone())
                    }
                    _ => (None, None),
                };
                self.pending_ui_action = Some(UiAction::OpenEditor {
                    kind: DraftKind::NewItem {
                        default_repo,
                        branch,
                        commit_sha,
                    },
                });
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn handle_thread_key(&mut self, key: KeyEvent) -> Vec<WorkerRequest> {
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                if self
                    .thread
                    .as_ref()
                    .is_some_and(|t| matches!(t.search_override, ThreadSearchOverride::Local(_)))
                {
                    if let Some(thread) = &mut self.thread {
                        thread.search_override = if self.filter.search.is_some() {
                            ThreadSearchOverride::Cleared
                        } else {
                            ThreadSearchOverride::Inherit
                        };
                        thread.active_match = None;
                        thread.pending_jump_to_first_match = false;
                    }
                    self.status = Some(StatusMessage::info("Search cleared"));
                    return Vec::new();
                }
                self.view = View::List;
                self.pending_refresh = None;
                self.status = None;
                let connected = matches!(self.connection, ConnectionState::Connected { .. });
                if !self.items_loaded {
                    if connected {
                        return vec![self.request_list()];
                    }
                    return Vec::new();
                }
                self.sync_preview_on_enter_list(connected)
            }
            KeyCode::Char('/') => {
                if let Some(previous) = self.thread.as_ref().map(|t| t.search_override.clone()) {
                    let buf = self.active_thread_search().unwrap_or_default().to_string();
                    let cursor = buf.chars().count();
                    self.input = InputMode::ThreadSearch {
                        buffer: buf,
                        cursor,
                        previous,
                    };
                    self.status = None;
                }
                Vec::new()
            }
            KeyCode::Char('n') => {
                self.cycle_search_match(true);
                Vec::new()
            }
            KeyCode::Char('N') => {
                self.cycle_search_match(false);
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
                if !matches!(self.connection, ConnectionState::Connected { .. }) {
                    self.status = Some(self.disconnected_action_error("change status"));
                    return Vec::new();
                }
                let Some(detail) = self.thread.as_ref().and_then(|t| t.detail.as_ref()) else {
                    return Vec::new();
                };
                let id = detail.item.id;
                let next_status = match detail.item.status {
                    ItemStatus::Open => ItemStatus::Closed,
                    ItemStatus::Closed => ItemStatus::Open,
                };
                let seq = self.alloc_seq();
                self.track_rpc(seq, Instant::now());
                vec![WorkerRequest::SetItemStatus {
                    seq,
                    id,
                    status: next_status,
                }]
            }
            KeyCode::Char('p') => {
                if !matches!(self.connection, ConnectionState::Connected { .. }) {
                    self.status = Some(self.disconnected_action_error("pin/unpin"));
                    return Vec::new();
                }
                let Some(detail) = self.thread.as_ref().and_then(|t| t.detail.as_ref()) else {
                    return Vec::new();
                };
                let id = detail.item.id;
                let pinned = !detail.item.pinned;
                let seq = self.alloc_seq();
                self.track_rpc(seq, Instant::now());
                vec![WorkerRequest::SetItemPinned { seq, id, pinned }]
            }
            KeyCode::Char('t') => {
                if !matches!(self.connection, ConnectionState::Connected { .. }) {
                    self.status = Some(self.disconnected_action_error("edit tags"));
                    return Vec::new();
                }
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
                if !matches!(self.connection, ConnectionState::Connected { .. }) {
                    self.status = Some(self.disconnected_action_error("reply"));
                    return Vec::new();
                }
                if self.in_flight_draft.is_some() {
                    self.status = Some(StatusMessage::info("Submitting previous draft…"));
                    return Vec::new();
                }
                let Some(detail) = self.thread.as_ref().and_then(|t| t.detail.as_ref()) else {
                    return Vec::new();
                };
                self.pending_ui_action = Some(UiAction::OpenEditor {
                    kind: DraftKind::Reply {
                        item_id: detail.item.id,
                        item_title: detail.item.title.clone(),
                        repo: detail.item.repo.clone(),
                    },
                });
                Vec::new()
            }
            KeyCode::Char('e') => {
                let ConnectionState::Connected { user, .. } = &self.connection else {
                    self.status = Some(self.disconnected_action_error("edit"));
                    return Vec::new();
                };
                if self.in_flight_draft.is_some() {
                    self.status = Some(StatusMessage::info("Submitting previous draft…"));
                    return Vec::new();
                }
                let Some(detail) = self.thread.as_ref().and_then(|t| t.detail.as_ref()) else {
                    return Vec::new();
                };
                let mut targets = Vec::new();
                if detail.item.author == *user {
                    targets.push(EditTarget {
                        label: format!("Item #{}: {}", detail.item.id, detail.item.title),
                        kind: DraftKind::EditItem {
                            item_id: detail.item.id,
                            repo: detail.item.repo.clone(),
                            original_title: detail.item.title.clone(),
                            original_kind: detail.item.kind,
                            original_tags: detail.tags.clone(),
                            original_body: detail.item.body.clone(),
                        },
                    });
                }
                let mut own_comments: Vec<_> = detail
                    .comments
                    .iter()
                    .filter(|c| c.comment.author == *user)
                    .collect();
                own_comments.sort_by(|a, b| {
                    a.comment
                        .created_at
                        .cmp(&b.comment.created_at)
                        .then(a.comment.id.cmp(&b.comment.id))
                });
                for c in own_comments {
                    let preview = c
                        .comment
                        .body
                        .lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty())
                        .unwrap_or("(empty)");
                    targets.push(EditTarget {
                        label: format!("Comment #{}: {}", c.comment.id, preview),
                        kind: DraftKind::EditComment {
                            comment_id: c.comment.id,
                            item_id: detail.item.id,
                            repo: detail.item.repo.clone(),
                            original_body: c.comment.body.clone(),
                        },
                    });
                }
                match targets.len() {
                    0 => {
                        self.status = Some(StatusMessage::error(
                            "Nothing editable (only the original author may edit)",
                        ));
                    }
                    1 => {
                        let target = targets.into_iter().next().expect("len == 1");
                        self.pending_ui_action = Some(UiAction::OpenEditor { kind: target.kind });
                    }
                    _ => {
                        self.edit_picker = Some(EditPickerState {
                            targets,
                            selected: 0,
                        });
                    }
                }
                Vec::new()
            }
            KeyCode::Char('o') => {
                let Some(thread) = &mut self.thread else {
                    return Vec::new();
                };
                let Some(detail) = &thread.detail else {
                    return Vec::new();
                };
                let refs = collect_ordered_code_refs(detail);
                if refs.is_empty() {
                    self.status = Some(StatusMessage::info("No @ref code snippets in this thread"));
                    return Vec::new();
                }
                let idx = thread.focused_ref.unwrap_or(0).min(refs.len() - 1);
                thread.focused_ref = Some(idx);
                let code_ref = &refs[idx];
                let Some(ctx) = self
                    .git_ctx
                    .as_ref()
                    .filter(|c| c.repo_name == detail.item.repo)
                else {
                    self.status = Some(StatusMessage::error(format!(
                        "Not inside local repo '{}'; cannot open file",
                        detail.item.repo
                    )));
                    return Vec::new();
                };
                if let Err(err) = validate_repo_relative_path(&code_ref.path) {
                    self.status = Some(StatusMessage::error(err.to_string()));
                    return Vec::new();
                }
                let line = code_ref.highlight_line.unwrap_or(code_ref.start_line);
                self.pending_ui_action = Some(UiAction::OpenCodeRefInEditor {
                    repo_root: ctx.repo_root.clone(),
                    path: code_ref.path.clone(),
                    line,
                });
                Vec::new()
            }
            KeyCode::Char('y') => {
                let Some(id) = self.thread.as_ref().map(|t| t.item_id) else {
                    return Vec::new();
                };
                self.pending_ui_action = Some(UiAction::CopyToClipboard {
                    text: format!("Refs #{id}"),
                });
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn cycle_search_match(&mut self, forward: bool) {
        let Some(query) = self.active_thread_search().map(str::to_string) else {
            self.status = Some(StatusMessage::info("No active search (press / to search)"));
            return;
        };
        let Some(thread) = &mut self.thread else {
            return;
        };
        if thread.match_spans.is_empty() {
            let terms = parse_search_terms(&query);
            let meta_match = thread.detail.as_ref().is_some_and(|d| {
                has_any_match(&d.item.title, &terms) || has_any_match(&d.item.repo, &terms)
            });
            self.status = Some(StatusMessage::info(if meta_match {
                "Match in title only".to_string()
            } else {
                format!("No matches for '{query}'")
            }));
            return;
        }
        let len = thread.match_spans.len();
        let (next, wrapped) = match (thread.active_match, forward) {
            (None, true) => (0, false),
            (None, false) => (len - 1, false),
            (Some(i), true) => {
                if i + 1 >= len {
                    (0, len > 1)
                } else {
                    (i + 1, false)
                }
            }
            (Some(i), false) => {
                if i == 0 {
                    (len - 1, len > 1)
                } else {
                    (i - 1, false)
                }
            }
        };
        thread.active_match = Some(next);
        thread.pending_jump_to_first_match = false;
        thread.ensure_active_match_visible();
        self.status = Some(StatusMessage::info(if wrapped {
            format!("Match {}/{} (wrapped)", next + 1, len)
        } else {
            format!("Match {}/{}", next + 1, len)
        }));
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

    fn maybe_request_staleness(
        &mut self,
        detail: &ThreadDetail,
        target: LoadTarget,
    ) -> Option<WorkerRequest> {
        let repo_root = self
            .git_ctx
            .as_ref()
            .filter(|c| c.repo_name == detail.item.repo)?
            .repo_root
            .clone();
        let mut all_refs: Vec<CodeRef> = detail.code_refs.clone();
        for c in &detail.comments {
            all_refs.extend(c.code_refs.iter().cloned());
        }
        if all_refs.is_empty() {
            return None;
        }
        let seq = self.alloc_seq();
        match target {
            LoadTarget::ThreadView => self.staleness_thread_seq = seq,
            LoadTarget::PreviewPane => self.staleness_preview_seq = seq,
        }
        Some(WorkerRequest::CheckStaleness {
            seq,
            item_id: detail.item.id,
            target,
            repo_root,
            code_refs: all_refs,
        })
    }

    fn take_matching_in_flight(&mut self, seq: u64) -> Option<InFlightDraft> {
        if self.in_flight_draft.as_ref().is_some_and(|d| d.seq == seq) {
            self.in_flight_draft.take()
        } else {
            None
        }
    }

    /// Processes the result of a completed `$EDITOR` session (after resuming Ratatui).
    pub fn on_editor_finished(&mut self, outcome: EditorOutcome) -> Vec<WorkerRequest> {
        match outcome {
            EditorOutcome::Aborted { message } => {
                self.status = Some(StatusMessage::info(message));
                Vec::new()
            }
            EditorOutcome::Failed { draft } => {
                self.log_verbose(
                    LogKind::Warning,
                    format!(
                        "draft: preserved {} at '{}' ({})",
                        draft.kind.label(),
                        draft.draft_path.display(),
                        draft.error_message
                    ),
                );
                self.status = Some(StatusMessage::error(format!(
                    "{} (draft preserved at {})",
                    draft.error_message,
                    draft.draft_path.display()
                )));
                self.draft_recovery = Some(draft);
                Vec::new()
            }
            EditorOutcome::Ready {
                kind,
                submission,
                draft_path,
                warnings,
            } => {
                let seq = self.alloc_seq();
                self.track_rpc(seq, Instant::now());
                self.in_flight_draft = Some(InFlightDraft {
                    seq,
                    kind,
                    draft_path,
                    warnings,
                });
                self.status = Some(StatusMessage::persistent("Submitting…"));
                let req = match submission {
                    DraftSubmission::CreateItem(params) => {
                        WorkerRequest::CreateItem { seq, params }
                    }
                    DraftSubmission::UpdateItem {
                        id,
                        title,
                        body,
                        kind,
                        code_refs,
                        tags,
                    } => WorkerRequest::UpdateItem {
                        seq,
                        id,
                        title,
                        body,
                        kind,
                        code_refs,
                        tags,
                    },
                    DraftSubmission::AddComment {
                        item_id,
                        body,
                        code_refs,
                    } => WorkerRequest::AddComment {
                        seq,
                        item_id,
                        body,
                        code_refs,
                    },
                    DraftSubmission::UpdateComment {
                        id,
                        item_id,
                        body,
                        code_refs,
                    } => WorkerRequest::UpdateComment {
                        seq,
                        id,
                        item_id,
                        body,
                        code_refs,
                    },
                };
                vec![req]
            }
        }
    }

    /// Updates footer status after a clipboard copy attempt.
    pub fn on_clipboard_result(&mut self, text: &str, result: Result<CopyMethod, String>) {
        self.status = match result {
            Ok(CopyMethod::NativeAndOsc52) => {
                Some(StatusMessage::info(format!("Copied '{text}' to clipboard")))
            }
            Ok(CopyMethod::Osc52Only) => Some(StatusMessage::info(format!(
                "Sent '{text}' via OSC 52 clipboard"
            ))),
            Err(err) => Some(StatusMessage::error(format!(
                "Clipboard copy failed: {err}"
            ))),
        };
    }

    /// Updates footer status when jumping to an `@ref` in `$EDITOR` fails.
    pub fn on_open_ref_error(&mut self, message: String) {
        self.status = Some(StatusMessage::error(message));
    }

    /// Reduces a worker event into state updates and optional follow-up requests.
    pub fn handle_worker_event(&mut self, event: WorkerEvent) -> Vec<WorkerRequest> {
        self.handle_worker_event_at(event, Instant::now())
    }

    /// Reduces a worker event at an explicit `now` timestamp for deterministic tests.
    pub fn handle_worker_event_at(
        &mut self,
        event: WorkerEvent,
        now: Instant,
    ) -> Vec<WorkerRequest> {
        match event {
            WorkerEvent::VerboseLog(entry) => {
                if self.verbose {
                    self.verbose_log.push_entry(entry);
                }
                Vec::new()
            }
            WorkerEvent::ServerAllowedOriginHosts(hosts) => {
                self.server_allowed_origin_hosts = hosts;
                self.apply_origin_policy(true);
                Vec::new()
            }
            WorkerEvent::Connected {
                user,
                server_version,
            } => {
                let was_disconnected =
                    matches!(self.connection, ConnectionState::Disconnected { .. });
                self.connection = ConnectionState::Connected {
                    user,
                    server_version,
                };
                self.in_flight_rpcs.clear();
                self.pending_refresh = None;
                self.status = was_disconnected.then(|| StatusMessage::info("Reconnected"));
                let mut reqs = Vec::new();
                if self.view == View::Thread
                    && let Some(id) = self.thread.as_ref().map(|t| t.item_id)
                {
                    reqs.push(self.request_thread_at(id, now));
                }
                reqs.push(self.request_list_at(now));
                reqs
            }
            WorkerEvent::Disconnected {
                message,
                timed_out,
                source,
            } => {
                self.in_flight_rpcs.clear();
                self.list_loading = false;
                if let Some(thread) = &mut self.thread {
                    thread.loading = false;
                }
                self.preview.loading = false;
                self.preview.pending_fetch = None;
                self.last_preview_burst = None;
                self.pending_refresh = None;

                let (next_phase, status_msg) = match &self.connection {
                    ConnectionState::Connecting | ConnectionState::Connected { .. } => {
                        let delay = self.timing.backoff_steps[0];
                        let secs = ceil_secs(delay).max(1);
                        let msg = if timed_out {
                            format!("Timed out — retrying in {secs}s")
                        } else {
                            format!("Disconnected — retrying in {secs}s")
                        };
                        (
                            DisconnectPhase::BackoffCooldown {
                                next_attempt: 1,
                                retry_at: now + delay,
                                force_armed_until: None,
                            },
                            Some(StatusMessage::error(msg)),
                        )
                    }
                    ConnectionState::Disconnected {
                        phase:
                            DisconnectPhase::Retrying {
                                attempt: Some(attempt),
                            },
                        ..
                    } => {
                        let attempt = *attempt;
                        if attempt < 5 {
                            let delay = self.timing.backoff_steps[usize::from(attempt)];
                            let secs = ceil_secs(delay).max(1);
                            (
                                DisconnectPhase::BackoffCooldown {
                                    next_attempt: attempt + 1,
                                    retry_at: now + delay,
                                    force_armed_until: None,
                                },
                                Some(StatusMessage::error(format!(
                                    "Retry {attempt}/5 failed — next in {secs}s"
                                ))),
                            )
                        } else {
                            (
                                DisconnectPhase::ManualOnly,
                                Some(StatusMessage::error(
                                    "Reconnect failed after 5 attempts — press R to reconnect",
                                )),
                            )
                        }
                    }
                    ConnectionState::Disconnected {
                        phase: DisconnectPhase::Retrying { attempt: None },
                        ..
                    } => (
                        DisconnectPhase::ManualOnly,
                        Some(StatusMessage::error(format!("Reconnect failed: {message}"))),
                    ),
                    ConnectionState::Disconnected {
                        phase: DisconnectPhase::BackoffCooldown { .. } | DisconnectPhase::ManualOnly,
                        ..
                    } => {
                        // Duplicate disconnect event while already waiting/manual — preserve phase.
                        return Vec::new();
                    }
                };

                self.connection = ConnectionState::Disconnected {
                    reason: message.clone(),
                    phase: next_phase,
                };

                // Hard Invariant #7: preserve any in-flight draft on disconnect/timeout.
                // Never auto-replay write RPCs.
                if let Some(draft) = self.in_flight_draft.take() {
                    let error_message = if timed_out {
                        format!(
                            "Write timed out ({message}) — server may have already committed; reconnect and verify before resubmitting"
                        )
                    } else {
                        format!(
                            "Disconnected while submitting ({message}) — reconnect and verify before resubmitting"
                        )
                    };
                    let pending = PendingDraft {
                        kind: draft.kind,
                        draft_path: draft.draft_path,
                        error_message,
                    };
                    self.log_verbose(
                        LogKind::Warning,
                        format!(
                            "draft: preserved {} at '{}' ({})",
                            pending.kind.label(),
                            pending.draft_path.display(),
                            if timed_out { "timeout" } else { "disconnected" }
                        ),
                    );
                    self.status = Some(StatusMessage::error(format!(
                        "{} (draft preserved at {})",
                        pending.error_message,
                        pending.draft_path.display()
                    )));
                    self.draft_recovery = Some(pending);
                } else if source == DisconnectSource::Write {
                    self.status = Some(StatusMessage::error(if timed_out {
                        "Write timed out — verify changes after reconnecting"
                    } else {
                        "Disconnected during write — verify changes after reconnecting"
                    }));
                } else {
                    self.status = status_msg;
                }
                // Preserve items, filters, selected_idx, thread.detail, and preview.detail.
                Vec::new()
            }
            WorkerEvent::ItemsLoaded { seq, items } => {
                self.in_flight_rpcs.remove(&seq);
                self.settle_refresh_seq(seq, None);
                if seq < self.list_seq {
                    self.log_verbose(
                        LogKind::Info,
                        format!(
                            "state: dropped stale ItemsLoaded (seq={seq} < list_seq={})",
                            self.list_seq
                        ),
                    );
                    return Vec::new();
                }
                let prev_id = self.selected_item().map(|it| it.id);
                self.items = items;
                self.items_loaded = true;
                self.list_loaded_seq = seq;
                self.list_loading = false;

                if self.items.is_empty() {
                    self.selected_idx = None;
                    self.preview.item_id = None;
                    self.preview.detail = None;
                    self.preview.loading = false;
                    self.preview.pending_fetch = None;
                    self.preview.reset_scroll();
                    return Vec::new();
                }

                let new_idx = prev_id
                    .and_then(|id| self.items.iter().position(|it| it.id == id))
                    .or_else(|| self.selected_idx.map(|i| i.min(self.items.len() - 1)))
                    .unwrap_or(0);
                self.selected_idx = Some(new_idx);
                let selected = self.items[new_idx].clone();

                if self.is_wide()
                    && self.view == View::List
                    && self.preview_needs_refresh(&selected)
                    && !(self.preview.loading && self.preview_seq >= self.list_seq)
                {
                    return vec![self.request_preview_at(selected.id, now)];
                }
                Vec::new()
            }
            WorkerEvent::ItemLoaded {
                seq,
                target,
                detail,
            } => {
                self.in_flight_rpcs.remove(&seq);
                self.settle_refresh_seq(seq, None);
                let stale_req = match target {
                    LoadTarget::ThreadView => {
                        if seq < self.thread_seq {
                            self.log_verbose(
                                LogKind::Info,
                                format!(
                                    "state: dropped stale ThreadView ItemLoaded (seq={seq} < thread_seq={})",
                                    self.thread_seq
                                ),
                            );
                            return Vec::new();
                        }
                        let mut updated_thread = false;
                        let mut updated_preview = false;
                        if let Some(thread) = &mut self.thread
                            && thread.item_id == detail.item.id
                        {
                            thread.detail = Some(detail.clone());
                            thread.loading = false;
                            thread.stale_badges.clear();
                            thread.stale_rev = thread.stale_rev.wrapping_add(1);
                            updated_thread = true;
                        }
                        if self.preview.item_id == Some(detail.item.id) && seq >= self.preview_seq {
                            self.preview.detail = Some(detail.clone());
                            self.preview.loading = false;
                            self.preview.stale_badges.clear();
                            self.preview.stale_rev = self.preview.stale_rev.wrapping_add(1);
                            self.preview_seq = seq;
                            updated_preview = true;
                        }
                        if updated_thread {
                            self.maybe_request_staleness(&detail, LoadTarget::ThreadView)
                        } else if updated_preview {
                            self.maybe_request_staleness(&detail, LoadTarget::PreviewPane)
                        } else {
                            None
                        }
                    }
                    LoadTarget::PreviewPane => {
                        if seq < self.preview_seq {
                            self.log_verbose(
                                LogKind::Info,
                                format!(
                                    "state: dropped stale PreviewPane ItemLoaded (seq={seq} < preview_seq={})",
                                    self.preview_seq
                                ),
                            );
                            return Vec::new();
                        }
                        let switching =
                            self.preview.detail.as_ref().map(|d| d.item.id) != Some(detail.item.id);
                        if switching {
                            self.preview.reset_scroll();
                        }
                        self.preview.item_id = Some(detail.item.id);
                        self.preview.detail = Some(detail.clone());
                        self.preview.loading = false;
                        self.preview.stale_badges.clear();
                        self.preview.stale_rev = self.preview.stale_rev.wrapping_add(1);
                        self.maybe_request_staleness(&detail, LoadTarget::PreviewPane)
                    }
                };
                stale_req.into_iter().collect()
            }
            WorkerEvent::ItemMutated {
                seq,
                action,
                detail,
            } => {
                self.in_flight_rpcs.remove(&seq);
                let warnings = if let Some(draft) = self.take_matching_in_flight(seq) {
                    let draft_path = draft.draft_path.clone();
                    let label = draft.kind.label();
                    match DraftFile::from_path(draft.draft_path).cleanup_after_success() {
                        Ok(()) => self.log_verbose(
                            LogKind::Info,
                            format!(
                                "draft: removed {label} temp file '{}' after submit",
                                draft_path.display()
                            ),
                        ),
                        Err(err) => self.log_verbose(
                            LogKind::Warning,
                            format!(
                                "draft: failed to remove {label} temp file '{}': {err}",
                                draft_path.display()
                            ),
                        ),
                    }
                    draft.warnings
                } else {
                    Vec::new()
                };

                let id = detail.item.id;
                let mut reqs = Vec::new();

                if action == MutationKind::Created {
                    self.thread = Some(ThreadState::from_loaded(detail.clone()));
                    self.view = View::Thread;
                    if let Some(stale) =
                        self.maybe_request_staleness(&detail, LoadTarget::ThreadView)
                    {
                        reqs.push(stale);
                    }
                } else {
                    let mut requested_thread_staleness = false;
                    if let Some(thread) = &mut self.thread
                        && thread.item_id == id
                    {
                        thread.detail = Some(detail.clone());
                        thread.loading = false;
                        if action == MutationKind::EditedItem {
                            thread.stale_badges.clear();
                            thread.stale_rev = thread.stale_rev.wrapping_add(1);
                            if let Some(stale) =
                                self.maybe_request_staleness(&detail, LoadTarget::ThreadView)
                            {
                                reqs.push(stale);
                                requested_thread_staleness = true;
                            }
                        }
                    }
                    if self.preview.item_id == Some(id) {
                        self.preview.detail = Some(detail.clone());
                        self.preview.loading = false;
                        self.preview_seq = self.preview_seq.max(seq);
                        if action == MutationKind::EditedItem {
                            self.preview.stale_badges.clear();
                            self.preview.stale_rev = self.preview.stale_rev.wrapping_add(1);
                            if !requested_thread_staleness
                                && let Some(stale) =
                                    self.maybe_request_staleness(&detail, LoadTarget::PreviewPane)
                            {
                                reqs.push(stale);
                            }
                        }
                    }
                }

                let mut msg = match action {
                    MutationKind::Pinned(true) => format!("Pinned #{id}"),
                    MutationKind::Pinned(false) => format!("Unpinned #{id}"),
                    MutationKind::Status(ItemStatus::Closed) => format!("Closed #{id}"),
                    MutationKind::Status(ItemStatus::Open) => format!("Reopened #{id}"),
                    MutationKind::Tags => format!("Updated tags on #{id}"),
                    MutationKind::Created => format!("Created #{id}"),
                    MutationKind::EditedItem => format!("Updated #{id}"),
                    MutationKind::AddedComment => format!("Added reply on #{id}"),
                    MutationKind::EditedComment => format!("Updated comment on #{id}"),
                };
                if !warnings.is_empty() {
                    msg.push_str(&format!(" ({})", warnings.join("; ")));
                }
                self.status = Some(StatusMessage::info(msg));
                reqs.push(self.request_list());
                reqs
            }
            WorkerEvent::CommentMutated {
                seq,
                item_id,
                action,
                comment,
            } => {
                self.in_flight_rpcs.remove(&seq);
                let warnings = if let Some(draft) = self.take_matching_in_flight(seq) {
                    let draft_path = draft.draft_path.clone();
                    let label = draft.kind.label();
                    match DraftFile::from_path(draft.draft_path).cleanup_after_success() {
                        Ok(()) => self.log_verbose(
                            LogKind::Info,
                            format!(
                                "draft: removed {label} temp file '{}' after submit",
                                draft_path.display()
                            ),
                        ),
                        Err(err) => self.log_verbose(
                            LogKind::Warning,
                            format!(
                                "draft: failed to remove {label} temp file '{}': {err}",
                                draft_path.display()
                            ),
                        ),
                    }
                    draft.warnings
                } else {
                    Vec::new()
                };

                if let Some(thread) = &mut self.thread
                    && thread.item_id == item_id
                    && let Some(detail) = &mut thread.detail
                {
                    upsert_comment(detail, comment.clone());
                }
                if self.preview.item_id == Some(item_id)
                    && let Some(detail) = &mut self.preview.detail
                {
                    upsert_comment(detail, comment);
                }

                let mut msg = match action {
                    MutationKind::EditedComment => format!("Updated comment on #{item_id}"),
                    _ => format!("Posted reply on #{item_id}"),
                };
                if !warnings.is_empty() {
                    msg.push_str(&format!(" ({})", warnings.join("; ")));
                }
                self.status = Some(StatusMessage::info(msg));
                vec![self.request_thread(item_id), self.request_list()]
            }
            WorkerEvent::StalenessChecked {
                seq,
                item_id,
                target,
                badges,
            } => {
                match target {
                    LoadTarget::ThreadView => {
                        if seq >= self.staleness_thread_seq {
                            if let Some(thread) = &mut self.thread
                                && thread.item_id == item_id
                            {
                                thread.stale_badges = badges.clone();
                                thread.stale_rev = thread.stale_rev.wrapping_add(1);
                            }
                            if self.preview.item_id == Some(item_id)
                                && seq >= self.staleness_preview_seq
                            {
                                self.preview.stale_badges = badges;
                                self.preview.stale_rev = self.preview.stale_rev.wrapping_add(1);
                                self.staleness_preview_seq = self.staleness_preview_seq.max(seq);
                            }
                        } else {
                            self.log_verbose(
                                LogKind::Info,
                                format!(
                                    "state: dropped stale ThreadView StalenessChecked (seq={seq} < {})",
                                    self.staleness_thread_seq
                                ),
                            );
                        }
                    }
                    LoadTarget::PreviewPane => {
                        if seq >= self.staleness_preview_seq {
                            if self.preview.item_id == Some(item_id) {
                                self.preview.stale_badges = badges.clone();
                                self.preview.stale_rev = self.preview.stale_rev.wrapping_add(1);
                            }
                            if let Some(thread) = &mut self.thread
                                && thread.item_id == item_id
                                && seq >= self.staleness_thread_seq
                            {
                                thread.stale_badges = badges;
                                thread.stale_rev = thread.stale_rev.wrapping_add(1);
                                self.staleness_thread_seq = self.staleness_thread_seq.max(seq);
                            }
                        } else {
                            self.log_verbose(
                                LogKind::Info,
                                format!(
                                    "state: dropped stale PreviewPane StalenessChecked (seq={seq} < {})",
                                    self.staleness_preview_seq
                                ),
                            );
                        }
                    }
                }
                Vec::new()
            }
            WorkerEvent::RequestError { seq, message } => {
                self.in_flight_rpcs.remove(&seq);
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
                // Hard Invariant #7: preserve any failed draft submission for recovery.
                if let Some(draft) = self.take_matching_in_flight(seq) {
                    let pending = PendingDraft {
                        kind: draft.kind,
                        draft_path: draft.draft_path,
                        error_message: message.clone(),
                    };
                    self.log_verbose(
                        LogKind::Warning,
                        format!(
                            "draft: preserved {} at '{}' ({message})",
                            pending.kind.label(),
                            pending.draft_path.display()
                        ),
                    );
                    self.status = Some(StatusMessage::error(format!(
                        "{message} (draft preserved at {})",
                        pending.draft_path.display()
                    )));
                    self.draft_recovery = Some(pending);
                } else if !self.settle_refresh_seq(seq, Some(message.clone())) {
                    self.status = Some(StatusMessage::error(message));
                }
                Vec::new()
            }
        }
    }
}

fn ceil_secs(d: Duration) -> u64 {
    if d.subsec_nanos() == 0 {
        d.as_secs()
    } else {
        d.as_secs().saturating_add(1)
    }
}

fn next_countdown_tick(now: Instant, target: Instant) -> Instant {
    let rem = target.saturating_duration_since(now);
    if rem <= Duration::from_secs(1) {
        return target;
    }
    let step = if rem.subsec_nanos() == 0 {
        Duration::from_secs(1)
    } else {
        Duration::from_nanos(u64::from(rem.subsec_nanos()))
    };
    now + step
}

fn upsert_comment(detail: &mut ThreadDetail, comment: CommentDetail) {
    if detail.item.updated_at.is_empty() || comment.comment.updated_at > detail.item.updated_at {
        detail.item.updated_at = comment.comment.updated_at.clone();
    }
    if let Some(existing) = detail
        .comments
        .iter_mut()
        .find(|c| c.comment.id == comment.comment.id)
    {
        *existing = comment;
    } else {
        detail.comments.push(comment);
    }
}

fn input_buffer_mut(mode: &mut InputMode) -> (&mut String, &mut usize) {
    match mode {
        InputMode::Search { buffer, cursor, .. }
        | InputMode::ThreadSearch { buffer, cursor, .. }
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
        let moved = app.handle_key(key(KeyCode::Down));
        assert!(matches!(
            moved.as_slice(),
            [WorkerRequest::GetItem {
                id: 2,
                target: LoadTarget::PreviewPane,
                ..
            }]
        ));
        assert!(app.preview.pending_fetch.is_none());

        // Disconnect preserves items and selection and enters 1/5 backoff cooldown.
        let t0 = Instant::now();
        let _ = app.handle_worker_event_at(
            WorkerEvent::Disconnected {
                message: "EOF".into(),
                timed_out: false,
                source: DisconnectSource::Read,
            },
            t0,
        );
        assert!(matches!(
            app.connection,
            ConnectionState::Disconnected {
                phase: DisconnectPhase::BackoffCooldown {
                    next_attempt: 1,
                    ..
                },
                ..
            }
        ));
        assert_eq!(app.items.len(), 2);
        assert_eq!(app.selected_idx, Some(1));

        // First 'R' arms force-retry confirmation; second 'R' skips cooldown and reconnects.
        let first_r = app.handle_key_at(key(KeyCode::Char('R')), t0);
        assert!(first_r.is_empty());
        assert!(app.force_retry_armed_secs(t0).is_some());
        let second_r = app.handle_key_at(key(KeyCode::Char('R')), t0);
        assert!(matches!(
            app.connection,
            ConnectionState::Disconnected {
                phase: DisconnectPhase::Retrying { attempt: Some(1) },
                ..
            }
        ));
        assert!(matches!(second_r.as_slice(), [WorkerRequest::Reconnect]));
    }

    #[test]
    fn ref_focus_cycling_scroll_and_help_modal() {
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

        // 'y' always emits CopyToClipboard for the active thread.
        let _ = app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(
            app.take_ui_action(),
            Some(UiAction::CopyToClipboard {
                text: "Refs #5".into()
            })
        );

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

    #[test]
    fn editor_actions_edit_picker_and_open_ref() {
        use lore_protocol::{Comment, CommentDetail};

        // 'n' blocked when disconnected.
        let mut app = App::new(Some(sample_git_ctx("billing")), None);
        let _ = app.handle_key(key(KeyCode::Char('n')));
        assert!(app.take_ui_action().is_none());
        assert!(app.status.as_ref().unwrap().is_error);

        // 'n' emits OpenEditor NewItem when connected.
        let _ = app.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let _ = app.handle_key(key(KeyCode::Char('n')));
        assert!(matches!(
            app.take_ui_action(),
            Some(UiAction::OpenEditor {
                kind: DraftKind::NewItem { ref default_repo, .. }
            }) if default_repo == "billing"
        ));

        // Open thread #7 owned by alice with one own comment and one bob comment.
        let mut detail = sample_detail(7, ItemStatus::Open, false, vec!["bug"]);
        detail.item.body = "Intro\n@ref src/lib.rs:10".into();
        detail.code_refs = vec![CodeRef {
            id: 1,
            item_id: 7,
            comment_id: None,
            ref_key: "src/lib.rs:10".into(),
            commit_sha: "abcdef1234567890".into(),
            path: "src/lib.rs".into(),
            start_line: 7,
            end_line: 13,
            highlight_line: Some(10),
            content: "fn a() {}".into(),
        }];
        detail.comments = vec![
            CommentDetail {
                comment: Comment {
                    id: 1,
                    item_id: 7,
                    author: "bob".into(),
                    body: "Bob comment".into(),
                    created_at: "2026-12-25T10:01:00Z".into(),
                    updated_at: "2026-12-25T10:01:00Z".into(),
                },
                code_refs: vec![],
            },
            CommentDetail {
                comment: Comment {
                    id: 2,
                    item_id: 7,
                    author: "alice".into(),
                    body: "Alice reply".into(),
                    created_at: "2026-12-25T10:02:00Z".into(),
                    updated_at: "2026-12-25T10:02:00Z".into(),
                },
                code_refs: vec![],
            },
        ];

        app.view = View::Thread;
        app.thread = Some(ThreadState::loading(7));
        let stale_reqs = app.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: app.thread_seq,
            target: LoadTarget::ThreadView,
            detail: detail.clone(),
        });
        assert!(matches!(
            stale_reqs.as_slice(),
            [WorkerRequest::CheckStaleness { item_id: 7, .. }]
        ));

        // 'r' emits Reply.
        let _ = app.handle_key(key(KeyCode::Char('r')));
        assert!(matches!(
            app.take_ui_action(),
            Some(UiAction::OpenEditor {
                kind: DraftKind::Reply { item_id: 7, .. }
            })
        ));

        // 'e' with 2 own targets (item + comment #2) opens picker.
        let _ = app.handle_key(key(KeyCode::Char('e')));
        assert_eq!(app.edit_picker.as_ref().unwrap().targets.len(), 2);
        let _ = app.handle_key(key(KeyCode::Down));
        let _ = app.handle_key(key(KeyCode::Enter));
        assert!(app.edit_picker.is_none());
        assert!(matches!(
            app.take_ui_action(),
            Some(UiAction::OpenEditor {
                kind: DraftKind::EditComment { comment_id: 2, .. }
            })
        ));

        // 'e' as carol (0 targets) shows error.
        app.connection = ConnectionState::Connected {
            user: "carol".into(),
            server_version: 1,
        };
        let _ = app.handle_key(key(KeyCode::Char('e')));
        assert!(app.take_ui_action().is_none());
        assert!(app.status.as_ref().unwrap().is_error);

        // 'o' auto-focuses ref 0 and uses highlight_line.
        let _ = app.handle_key(key(KeyCode::Char('o')));
        assert_eq!(app.thread.as_ref().unwrap().focused_ref, Some(0));
        assert_eq!(
            app.take_ui_action(),
            Some(UiAction::OpenCodeRefInEditor {
                repo_root: PathBuf::from("/tmp/fake"),
                path: "src/lib.rs".into(),
                line: 10,
            })
        );

        // 'o' outside matching repo shows error.
        app.git_ctx = Some(sample_git_ctx("other-repo"));
        let _ = app.handle_key(key(KeyCode::Char('o')));
        assert!(app.take_ui_action().is_none());
        assert!(app.status.as_ref().unwrap().is_error);
    }

    #[test]
    fn draft_preserved_on_error_and_disconnect_cleaned_on_success() {
        let dir = tempfile::TempDir::new().unwrap();
        let draft_path = dir.path().join("draft.md");
        std::fs::write(&draft_path, "keep me safe").unwrap();

        let mut app = App::new(Some(sample_git_ctx("billing")), None);
        let _ = app.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });

        let kind = DraftKind::NewItem {
            default_repo: "billing".into(),
            branch: Some("main".into()),
            commit_sha: None,
        };
        let reqs = app.on_editor_finished(EditorOutcome::Ready {
            kind: kind.clone(),
            submission: DraftSubmission::CreateItem(CreateItemParams {
                repo: "billing".into(),
                kind: ItemKind::Issue,
                title: "New".into(),
                body: "Body".into(),
                branch: Some("main".into()),
                commit_sha: None,
                tags: vec![],
                code_refs: vec![],
            }),
            draft_path: draft_path.clone(),
            warnings: vec![],
        });
        let seq = match &reqs[0] {
            WorkerRequest::CreateItem { seq, .. } => *seq,
            other => panic!("expected CreateItem, got {other:?}"),
        };

        // Server error preserves draft and opens recovery modal.
        let _ = app.handle_worker_event(WorkerEvent::RequestError {
            seq,
            message: "boom".into(),
        });
        assert!(draft_path.exists(), "draft must stay on disk on error");
        assert!(app.draft_recovery.is_some());

        // Enter in recovery modal emits ReopenDraft.
        let _ = app.handle_key(key(KeyCode::Enter));
        assert!(app.draft_recovery.is_none());
        assert!(matches!(
            app.take_ui_action(),
            Some(UiAction::ReopenDraft { .. })
        ));

        // Disconnect while in-flight also preserves draft.
        let reqs2 = app.on_editor_finished(EditorOutcome::Ready {
            kind,
            submission: DraftSubmission::CreateItem(CreateItemParams {
                repo: "billing".into(),
                kind: ItemKind::Issue,
                title: "New".into(),
                body: "Body".into(),
                branch: Some("main".into()),
                commit_sha: None,
                tags: vec![],
                code_refs: vec![],
            }),
            draft_path: draft_path.clone(),
            warnings: vec!["dirty file warning".into()],
        });
        let seq2 = match &reqs2[0] {
            WorkerRequest::CreateItem { seq, .. } => *seq,
            other => panic!("expected CreateItem, got {other:?}"),
        };
        let _ = app.handle_worker_event(WorkerEvent::Disconnected {
            message: "EOF".into(),
            timed_out: false,
            source: DisconnectSource::Write,
        });
        assert!(draft_path.exists(), "draft must stay on disk on disconnect");
        assert!(app.draft_recovery.is_some());

        // Dismissing recovery modal keeps file intact.
        let _ = app.handle_key(key(KeyCode::Esc));
        assert!(app.draft_recovery.is_none());
        assert!(draft_path.exists());

        // Only worker success removes the draft file and opens the created thread.
        app.in_flight_draft = Some(InFlightDraft {
            seq: seq2,
            kind: DraftKind::NewItem {
                default_repo: "billing".into(),
                branch: None,
                commit_sha: None,
            },
            draft_path: draft_path.clone(),
            warnings: vec![],
        });
        let follow = app.handle_worker_event(WorkerEvent::ItemMutated {
            seq: seq2,
            action: MutationKind::Created,
            detail: sample_detail(42, ItemStatus::Open, false, vec![]),
        });
        assert!(!draft_path.exists(), "draft cleaned up on success");
        assert_eq!(app.view, View::Thread);
        assert_eq!(app.thread.as_ref().unwrap().item_id, 42);
        assert!(matches!(
            follow.as_slice(),
            [WorkerRequest::ListItems { .. }]
        ));
    }

    fn sample_comment(id: i64, item_id: i64, body: &str, ts: &str) -> CommentDetail {
        use lore_protocol::Comment;
        CommentDetail {
            comment: Comment {
                id,
                item_id,
                author: "alice".to_string(),
                body: body.to_string(),
                created_at: ts.to_string(),
                updated_at: ts.to_string(),
            },
            code_refs: vec![],
        }
    }

    #[test]
    fn comment_mutation_and_thread_load_sync_preview() {
        let mut app = App::new(Some(sample_git_ctx("billing")), None);
        app.terminal_width = 140;
        let _ = app.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let list_seq = app.list_seq;
        let mut summary = sample_summary(1, false);
        summary.comment_count = 0;
        summary.updated_at = "2026-12-25T10:00:00Z".into();

        let preview_reqs = app.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: list_seq,
            items: vec![summary],
        });
        let stale_preview_seq = match preview_reqs.as_slice() {
            [
                WorkerRequest::GetItem {
                    seq,
                    id: 1,
                    target: LoadTarget::PreviewPane,
                },
            ] => *seq,
            other => panic!("expected PreviewPane fetch, got {other:?}"),
        };

        let mut initial = sample_detail(1, ItemStatus::Open, false, vec!["bug"]);
        initial.item.updated_at = "2026-12-25T10:00:00Z".into();
        let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: stale_preview_seq,
            target: LoadTarget::PreviewPane,
            detail: initial.clone(),
        });

        // Open thread #1.
        let open_reqs = app.handle_key(key(KeyCode::Enter));
        let thread_seq = match open_reqs.as_slice() {
            [
                WorkerRequest::GetItem {
                    seq,
                    id: 1,
                    target: LoadTarget::ThreadView,
                },
            ] => *seq,
            other => panic!("expected ThreadView fetch, got {other:?}"),
        };
        assert_eq!(app.view, View::Thread);
        let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: thread_seq,
            target: LoadTarget::ThreadView,
            detail: initial.clone(),
        });

        // Optimistic reply updates BOTH thread and preview immediately.
        let reply = sample_comment(10, 1, "New reply optimistic", "2026-12-25T11:30:00Z");
        let after_comment = app.handle_worker_event(WorkerEvent::CommentMutated {
            seq: 50,
            item_id: 1,
            action: MutationKind::AddedComment,
            comment: reply.clone(),
        });
        assert!(matches!(
            after_comment.as_slice(),
            [
                WorkerRequest::GetItem {
                    id: 1,
                    target: LoadTarget::ThreadView,
                    ..
                },
                WorkerRequest::ListItems { .. }
            ]
        ));
        let thread_get_seq = app.thread_seq;
        assert_eq!(
            app.thread
                .as_ref()
                .unwrap()
                .detail
                .as_ref()
                .unwrap()
                .comments
                .len(),
            1
        );
        assert_eq!(app.preview.detail.as_ref().unwrap().comments.len(), 1);
        assert_eq!(
            app.preview.detail.as_ref().unwrap().comments[0]
                .comment
                .body,
            "New reply optimistic"
        );
        assert_eq!(
            app.preview.detail.as_ref().unwrap().item.updated_at,
            "2026-12-25T11:30:00Z"
        );

        // Authoritative ItemLoaded(ThreadView) syncs preview and advances preview_seq.
        let mut authoritative = initial.clone();
        authoritative.item.updated_at = "2026-12-25T11:30:05Z".into();
        authoritative.comments.push(sample_comment(
            10,
            1,
            "New reply authoritative",
            "2026-12-25T11:30:05Z",
        ));
        let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: thread_get_seq,
            target: LoadTarget::ThreadView,
            detail: authoritative,
        });
        assert_eq!(
            app.preview.detail.as_ref().unwrap().comments[0]
                .comment
                .body,
            "New reply authoritative"
        );
        assert_eq!(app.preview_seq, thread_get_seq);

        // Older PreviewPane response cannot clobber the synced preview.
        let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: stale_preview_seq,
            target: LoadTarget::PreviewPane,
            detail: initial,
        });
        assert_eq!(
            app.preview.detail.as_ref().unwrap().comments[0]
                .comment
                .body,
            "New reply authoritative"
        );

        // StalenessChecked(ThreadView) mirrors badges and bumps stale_rev in preview.
        let prev_rev = app.preview.stale_rev;
        let mut badges = HashMap::new();
        badges.insert(1, "changed since abcdef1".to_string());
        let _ = app.handle_worker_event(WorkerEvent::StalenessChecked {
            seq: app.staleness_thread_seq.max(1),
            item_id: 1,
            target: LoadTarget::ThreadView,
            badges: badges.clone(),
        });
        assert_eq!(app.preview.stale_badges, badges);
        assert!(app.preview.stale_rev > prev_rev);

        // Returning to List View keeps the synced preview with zero redundant RPCs.
        let back = app.handle_key(key(KeyCode::Char('q')));
        assert_eq!(app.view, View::List);
        assert!(back.is_empty(), "expected no redundant RPC, got {back:?}");
        assert_eq!(
            app.preview.detail.as_ref().unwrap().comments[0]
                .comment
                .body,
            "New reply authoritative"
        );
    }

    #[test]
    fn return_from_thread_syncs_or_refreshes_preview_on_selection_change_and_list_drift() {
        // (a) Closing #1 under `open` filter selects #2 while in Thread View; `q` clears #1
        //     preview and fetches #2.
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
        let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: app.preview_seq,
            target: LoadTarget::PreviewPane,
            detail: sample_detail(1, ItemStatus::Open, false, vec!["bug"]),
        });
        let _ = app.handle_key(key(KeyCode::Enter));
        let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: app.thread_seq,
            target: LoadTarget::ThreadView,
            detail: sample_detail(1, ItemStatus::Open, false, vec!["bug"]),
        });
        let close_reqs = app.handle_worker_event(WorkerEvent::ItemMutated {
            seq: 20,
            action: MutationKind::Status(ItemStatus::Closed),
            detail: sample_detail(1, ItemStatus::Closed, false, vec!["bug"]),
        });
        assert!(matches!(
            close_reqs.as_slice(),
            [WorkerRequest::ListItems { .. }]
        ));
        let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: app.list_seq,
            items: vec![sample_summary(2, false)],
        });
        assert_eq!(app.selected_item().unwrap().id, 2);

        let back = app.handle_key(key(KeyCode::Char('q')));
        assert_eq!(app.view, View::List);
        assert!(app.preview.detail.is_none());
        assert!(matches!(
            back.as_slice(),
            [WorkerRequest::GetItem {
                id: 2,
                target: LoadTarget::PreviewPane,
                ..
            }]
        ));

        // (b) Launching directly via `lore <id>` in wide mode where ItemsLoaded arrives in
        //     Thread View: pressing `q` syncs preview from thread without refetching.
        let mut direct = App::new(Some(sample_git_ctx("billing")), Some(42));
        direct.terminal_width = 140;
        let _ = direct.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let mut d42 = sample_detail(42, ItemStatus::Open, false, vec!["bug"]);
        d42.item.updated_at = "2026-12-25T11:00:00Z".into();
        d42.comments.push(sample_comment(
            1,
            42,
            "Loaded in direct thread view",
            "2026-12-25T11:00:00Z",
        ));
        let mut s42 = sample_summary(42, false);
        s42.updated_at = "2026-12-25T11:00:00Z".into();
        s42.comment_count = 1;
        let _ = direct.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: direct.list_seq,
            items: vec![s42],
        });
        let _ = direct.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: direct.thread_seq,
            target: LoadTarget::ThreadView,
            detail: d42,
        });
        let back_direct = direct.handle_key(key(KeyCode::Char('q')));
        assert_eq!(direct.view, View::List);
        assert!(back_direct.is_empty());
        assert_eq!(direct.preview.item_id, Some(42));
        assert_eq!(
            direct.preview.detail.as_ref().unwrap().comments[0]
                .comment
                .body,
            "Loaded in direct thread view"
        );

        // (c) CommentMutated(EditedComment) updates both thread and preview in place.
        let _ = direct.handle_key(key(KeyCode::Enter));
        let _ = direct.handle_worker_event(WorkerEvent::CommentMutated {
            seq: 80,
            item_id: 42,
            action: MutationKind::EditedComment,
            comment: sample_comment(1, 42, "Edited reply text", "2026-12-25T11:05:00Z"),
        });
        assert_eq!(
            direct
                .thread
                .as_ref()
                .unwrap()
                .detail
                .as_ref()
                .unwrap()
                .comments[0]
                .comment
                .body,
            "Edited reply text"
        );
        assert_eq!(
            direct.preview.detail.as_ref().unwrap().comments[0]
                .comment
                .body,
            "Edited reply text"
        );

        // (d) In List View, ItemsLoaded refreshes preview on summary drift, but skips duplicate
        //     fetch when `R` already dispatched an in-flight preview fetch at >= list_seq.
        let _ = direct.handle_key(key(KeyCode::Char('q')));
        let refresh_reqs = direct.handle_key(key(KeyCode::Char('R')));
        assert_eq!(refresh_reqs.len(), 2);
        assert!(direct.preview.loading);
        assert!(direct.preview_seq >= direct.list_seq);

        let mut drifted = sample_summary(42, false);
        drifted.comment_count = 2;
        drifted.updated_at = "2026-12-25T11:10:00Z".into();
        let after_r_list = direct.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: direct.list_seq,
            items: vec![drifted.clone()],
        });
        assert!(
            after_r_list.is_empty(),
            "should not duplicate R's in-flight preview fetch"
        );

        // Complete that preview fetch with older content, then simulate another drifted list.
        let _ = direct.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: direct.preview_seq,
            target: LoadTarget::PreviewPane,
            detail: sample_detail(42, ItemStatus::Open, false, vec!["bug"]),
        });
        let list_reqs = direct.handle_key(key(KeyCode::Char('s')));
        let new_list_seq = match &list_reqs[0] {
            WorkerRequest::ListItems { seq, .. } => *seq,
            other => panic!("expected ListItems, got {other:?}"),
        };
        let drift_reqs = direct.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: new_list_seq,
            items: vec![drifted],
        });
        assert!(matches!(
            drift_reqs.as_slice(),
            [WorkerRequest::GetItem {
                id: 42,
                target: LoadTarget::PreviewPane,
                ..
            }]
        ));
    }

    fn mouse_scroll(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn mouse_wheel_scrolls_preview_list_and_thread_with_clamping() {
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
        let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: app.preview_seq,
            target: LoadTarget::PreviewPane,
            detail: sample_detail(1, ItemStatus::Open, false, vec!["bug"]),
        });

        app.list_area = Some(Rect::new(0, 1, 56, 30));
        app.preview.area = Some(Rect::new(56, 1, 84, 30));
        app.preview.total_lines = 10;
        app.preview.viewport_height = 5;

        let mut now = Instant::now();
        let mut tick = || {
            now += MOUSE_SCROLL_COALESCE;
            now
        };

        // Scroll down/up over preview clamps at [0, max_scroll].
        app.handle_mouse(mouse_scroll(MouseEventKind::ScrollDown, 60, 5), tick());
        assert_eq!(app.preview.scroll, MOUSE_SCROLL_LINES);
        app.handle_mouse(mouse_scroll(MouseEventKind::ScrollDown, 60, 5), tick());
        assert_eq!(app.preview.scroll, 5);
        app.handle_mouse(mouse_scroll(MouseEventKind::ScrollUp, 60, 5), tick());
        assert_eq!(app.preview.scroll, 2);
        app.handle_mouse(mouse_scroll(MouseEventKind::ScrollUp, 60, 5), tick());
        assert_eq!(app.preview.scroll, 0);

        // Non-scroll events and events outside hit-test rects are ignored.
        app.handle_mouse(mouse_scroll(MouseEventKind::Moved, 60, 5), tick());
        app.handle_mouse(
            mouse_scroll(
                MouseEventKind::Down(crossterm::event::MouseButton::Left),
                60,
                5,
            ),
            tick(),
        );
        app.handle_mouse(mouse_scroll(MouseEventKind::ScrollDown, 60, 0), tick());
        assert_eq!(app.preview.scroll, 0);
        assert_eq!(app.selected_idx, Some(0));

        // Modals block wheel scrolling.
        app.show_help = true;
        app.handle_mouse(mouse_scroll(MouseEventKind::ScrollDown, 60, 5), tick());
        assert_eq!(app.preview.scroll, 0);
        app.show_help = false;

        app.edit_picker = Some(EditPickerState {
            targets: vec![],
            selected: 0,
        });
        app.handle_mouse(mouse_scroll(MouseEventKind::ScrollDown, 60, 5), tick());
        assert_eq!(app.preview.scroll, 0);
        app.edit_picker = None;

        app.draft_recovery = Some(PendingDraft {
            kind: DraftKind::Reply {
                item_id: 1,
                item_title: "Item 1".into(),
                repo: "billing".into(),
            },
            draft_path: PathBuf::from("/tmp/draft.md"),
            error_message: "err".into(),
        });
        app.handle_mouse(mouse_scroll(MouseEventKind::ScrollDown, 60, 5), tick());
        assert_eq!(app.preview.scroll, 0);
        app.draft_recovery = None;

        // Scroll over list moves selection by 1 and fetches preview immediately on first move.
        let wheel_reqs = app.handle_mouse(mouse_scroll(MouseEventKind::ScrollDown, 10, 5), tick());
        assert_eq!(app.selected_idx, Some(1));
        assert!(matches!(
            wheel_reqs.as_slice(),
            [WorkerRequest::GetItem {
                id: 2,
                target: LoadTarget::PreviewPane,
                ..
            }]
        ));
        assert!(app.preview.pending_fetch.is_none());
        // At bottom bound: no change and no new request or debounce scheduled.
        let bottom_reqs = app.handle_mouse(mouse_scroll(MouseEventKind::ScrollDown, 10, 5), tick());
        assert_eq!(app.selected_idx, Some(1));
        assert!(bottom_reqs.is_empty());
        assert!(app.preview.pending_fetch.is_none());
        app.handle_mouse(mouse_scroll(MouseEventKind::ScrollUp, 10, 5), tick());
        assert_eq!(app.selected_idx, Some(0));

        // Full-screen Thread View wheel scrolling over feed_area.
        app.view = View::Thread;
        let mut thread =
            ThreadState::from_loaded(sample_detail(1, ItemStatus::Open, false, vec!["bug"]));
        thread.feed_area = Some(Rect::new(0, 6, 100, 20));
        thread.total_lines = 10;
        thread.viewport_height = 5;
        app.thread = Some(thread);

        app.handle_mouse(mouse_scroll(MouseEventKind::ScrollDown, 10, 10), tick());
        assert_eq!(app.thread.as_ref().unwrap().scroll, MOUSE_SCROLL_LINES);
        app.handle_mouse(mouse_scroll(MouseEventKind::ScrollDown, 10, 10), tick());
        assert_eq!(app.thread.as_ref().unwrap().scroll, 5);
        app.handle_mouse(mouse_scroll(MouseEventKind::ScrollUp, 10, 10), tick());
        assert_eq!(app.thread.as_ref().unwrap().scroll, 2);
        // Outside feed_area is ignored.
        app.handle_mouse(mouse_scroll(MouseEventKind::ScrollDown, 10, 2), tick());
        assert_eq!(app.thread.as_ref().unwrap().scroll, 2);
    }

    #[test]
    fn mouse_wheel_coalesces_terminal_bursts_across_all_panes() {
        let mut app = App::new(Some(sample_git_ctx("billing")), None);
        app.terminal_width = 140;
        let _ = app.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: app.list_seq,
            items: (1..=10).map(|id| sample_summary(id, false)).collect(),
        });
        let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: app.preview_seq,
            target: LoadTarget::PreviewPane,
            detail: sample_detail(1, ItemStatus::Open, false, vec!["bug"]),
        });

        app.list_area = Some(Rect::new(0, 1, 56, 30));
        app.preview.area = Some(Rect::new(56, 1, 84, 30));
        app.preview.total_lines = 40;
        app.preview.viewport_height = 5;

        let t0 = Instant::now();

        // 3 back-to-back ScrollDown events within 1 ms on List move by exactly 1 item.
        for ms in [0, 0, 1] {
            app.handle_mouse(
                mouse_scroll(MouseEventKind::ScrollDown, 10, 5),
                t0 + Duration::from_millis(ms),
            );
        }
        assert_eq!(app.selected_idx, Some(1));
        let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: app.preview_seq,
            target: LoadTarget::PreviewPane,
            detail: sample_detail(2, ItemStatus::Open, false, vec!["bug"]),
        });
        app.preview.total_lines = 40;
        app.preview.viewport_height = 5;

        // Switching to Preview within 1 ms is accepted immediately, and its 3-event burst
        // scrolls by exactly MOUSE_SCROLL_LINES (3).
        for ms in [2, 2, 3] {
            app.handle_mouse(
                mouse_scroll(MouseEventKind::ScrollDown, 60, 5),
                t0 + Duration::from_millis(ms),
            );
        }
        assert_eq!(app.preview.scroll, MOUSE_SCROLL_LINES);

        // Reversing direction within 1 ms is accepted immediately.
        app.handle_mouse(
            mouse_scroll(MouseEventKind::ScrollUp, 60, 5),
            t0 + Duration::from_millis(4),
        );
        assert_eq!(app.preview.scroll, 0);

        // Distinct wheel notch after MOUSE_SCROLL_COALESCE advances normally.
        app.handle_mouse(
            mouse_scroll(MouseEventKind::ScrollDown, 10, 5),
            t0 + MOUSE_SCROLL_COALESCE,
        );
        assert_eq!(app.selected_idx, Some(2));
        let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: app.preview_seq,
            target: LoadTarget::PreviewPane,
            detail: sample_detail(3, ItemStatus::Open, false, vec!["bug"]),
        });
        app.preview.total_lines = 40;
        app.preview.viewport_height = 5;

        // Continuous events every 10 ms advance at accepted timestamps (0 ms, 30 ms) without stalling.
        let t1 = t0 + Duration::from_secs(1);
        for ms in [0, 10, 20, 30] {
            app.handle_mouse(
                mouse_scroll(MouseEventKind::ScrollDown, 60, 5),
                t1 + Duration::from_millis(ms),
            );
        }
        assert_eq!(app.preview.scroll, MOUSE_SCROLL_LINES * 2);

        // Thread View also collapses a 3-event burst into 1 logical step, then advances after window.
        app.view = View::Thread;
        let mut thread =
            ThreadState::from_loaded(sample_detail(1, ItemStatus::Open, false, vec!["bug"]));
        thread.feed_area = Some(Rect::new(0, 6, 100, 20));
        thread.total_lines = 40;
        thread.viewport_height = 5;
        app.thread = Some(thread);

        let t2 = t1 + Duration::from_secs(1);
        for ms in [0, 0, 1] {
            app.handle_mouse(
                mouse_scroll(MouseEventKind::ScrollDown, 10, 10),
                t2 + Duration::from_millis(ms),
            );
        }
        assert_eq!(app.thread.as_ref().unwrap().scroll, MOUSE_SCROLL_LINES);
        app.handle_mouse(
            mouse_scroll(MouseEventKind::ScrollDown, 10, 10),
            t2 + MOUSE_SCROLL_COALESCE,
        );
        assert_eq!(app.thread.as_ref().unwrap().scroll, MOUSE_SCROLL_LINES * 2);
    }

    #[test]
    fn mouse_preview_scroll_resets_on_item_switch_and_preserves_on_same_item_refresh() {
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
        let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: app.preview_seq,
            target: LoadTarget::PreviewPane,
            detail: sample_detail(1, ItemStatus::Open, false, vec!["bug"]),
        });

        app.preview.area = Some(Rect::new(56, 1, 84, 30));
        app.preview.total_lines = 20;
        app.preview.viewport_height = 5;
        app.preview.scroll = 6;

        // Refresh (`R`) on the same item preserves preview.scroll.
        let reqs = app.handle_key(key(KeyCode::Char('R')));
        assert!(reqs.iter().any(|r| matches!(
            r,
            WorkerRequest::GetItem {
                id: 1,
                target: LoadTarget::PreviewPane,
                ..
            }
        )));
        assert_eq!(app.preview.scroll, 6);

        let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: app.preview_seq,
            target: LoadTarget::PreviewPane,
            detail: sample_detail(1, ItemStatus::Open, false, vec!["bug"]),
        });
        assert_eq!(app.preview.scroll, 6);

        let _ = app.handle_worker_event(WorkerEvent::StalenessChecked {
            seq: app.staleness_preview_seq,
            item_id: 1,
            target: LoadTarget::PreviewPane,
            badges: HashMap::new(),
        });
        assert_eq!(app.preview.scroll, 6);

        // Switching to a different item resets preview.scroll to 0.
        let switched = app.handle_key(key(KeyCode::Char('j')));
        assert!(matches!(
            switched.as_slice(),
            [WorkerRequest::GetItem {
                id: 2,
                target: LoadTarget::PreviewPane,
                ..
            }]
        ));
        assert_eq!(app.preview.scroll, 0);
    }

    #[test]
    fn list_search_exit_with_q_and_esc_and_ctrl_c_quits() {
        let mut app = App::new(Some(sample_git_ctx("billing")), None);
        let _ = app.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });

        // Submit search query.
        let _ = app.handle_key(key(KeyCode::Char('/')));
        for ch in "backoff".chars() {
            let _ = app.handle_key(key(KeyCode::Char(ch)));
        }
        let reqs = app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.filter.search.as_deref(), Some("backoff"));
        assert!(matches!(
            reqs.as_slice(),
            [WorkerRequest::ListItems { filter, .. }] if filter.search.as_deref() == Some("backoff")
        ));

        // Pressing `q` clears active search instead of quitting.
        let clear_reqs = app.handle_key(key(KeyCode::Char('q')));
        assert!(!app.should_quit);
        assert_eq!(app.filter.search, None);
        assert!(matches!(
            clear_reqs.as_slice(),
            [WorkerRequest::ListItems { filter, .. }] if filter.search.is_none()
        ));
        assert_eq!(app.status.as_ref().unwrap().text, "Search cleared");

        // Second `q` with no active search quits.
        let _ = app.handle_key(key(KeyCode::Char('q')));
        assert!(app.should_quit);

        // Repeat with `Esc` clearing search, and verify `Ctrl+c` quits immediately.
        let mut app2 = App::new(Some(sample_git_ctx("billing")), None);
        let _ = app2.handle_key(key(KeyCode::Char('/')));
        for ch in "retry".chars() {
            let _ = app2.handle_key(key(KeyCode::Char(ch)));
        }
        let _ = app2.handle_key(key(KeyCode::Enter));
        let esc_reqs = app2.handle_key(key(KeyCode::Esc));
        assert!(!app2.should_quit);
        assert_eq!(app2.filter.search, None);
        assert!(matches!(
            esc_reqs.as_slice(),
            [WorkerRequest::ListItems { filter, .. }] if filter.search.is_none()
        ));

        let _ = app2.handle_key(key(KeyCode::Char('/')));
        let _ = app2.handle_key(key(KeyCode::Char('x')));
        let _ = app2.handle_key(key(KeyCode::Enter));
        let _ = app2.handle_key(ctrl('c'));
        assert!(app2.should_quit);
    }

    #[test]
    fn thread_search_inherit_local_find_jump_wrap_and_exit() {
        let mut app = App::new(Some(sample_git_ctx("billing")), None);
        let _ = app.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: app.list_seq,
            items: vec![sample_summary(1, false)],
        });

        // Submit list search and open thread #1.
        let _ = app.handle_key(key(KeyCode::Char('/')));
        for ch in "backoff".chars() {
            let _ = app.handle_key(key(KeyCode::Char(ch)));
        }
        let _ = app.handle_key(key(KeyCode::Enter));
        let _ = app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.view, View::Thread);
        assert_eq!(app.active_thread_search(), Some("backoff"));
        let thread = app.thread.as_mut().unwrap();
        assert_eq!(thread.active_match, Some(0));
        assert!(thread.pending_jump_to_first_match);

        // Simulate rendered match spans across a tall thread.
        thread.viewport_height = 10;
        thread.total_lines = 60;
        thread.match_spans = vec![(5, 5), (25, 25), (45, 45)];
        thread.scroll = 0;

        // `n` advances to Match 2/3 and scrolls it into view with context.
        let _ = app.handle_key(key(KeyCode::Char('n')));
        let t = app.thread.as_ref().unwrap();
        assert_eq!(t.active_match, Some(1));
        assert_eq!(t.scroll, 22); // 25 - (10 / 3)
        assert_eq!(app.status.as_ref().unwrap().text, "Match 2/3");

        // `n` -> 3/3, then wraps -> 1/3.
        let _ = app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(app.thread.as_ref().unwrap().active_match, Some(2));
        assert_eq!(app.status.as_ref().unwrap().text, "Match 3/3");

        let _ = app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(app.thread.as_ref().unwrap().active_match, Some(0));
        assert_eq!(app.status.as_ref().unwrap().text, "Match 1/3 (wrapped)");

        // `N` wraps backward -> 3/3.
        let _ = app.handle_key(key(KeyCode::Char('N')));
        assert_eq!(app.thread.as_ref().unwrap().active_match, Some(2));
        assert_eq!(app.status.as_ref().unwrap().text, "Match 3/3 (wrapped)");

        // Open thread-local `/` find, test Esc restoring previous, then commit local query.
        let _ = app.handle_key(key(KeyCode::Char('/')));
        assert!(matches!(app.input, InputMode::ThreadSearch { .. }));
        let _ = app.handle_key(ctrl('u'));
        for ch in "temp".chars() {
            let _ = app.handle_key(key(KeyCode::Char(ch)));
        }
        let _ = app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.active_thread_search(), Some("backoff"));

        let _ = app.handle_key(key(KeyCode::Char('/')));
        let _ = app.handle_key(ctrl('u'));
        for ch in "local".chars() {
            let _ = app.handle_key(key(KeyCode::Char(ch)));
        }
        assert!(app.handle_key(key(KeyCode::Enter)).is_empty());
        assert_eq!(app.active_thread_search(), Some("local"));
        assert_eq!(
            app.thread.as_ref().unwrap().search_override,
            ThreadSearchOverride::Local("local".into())
        );
        assert_eq!(app.thread.as_ref().unwrap().active_match, Some(0));
        assert!(app.thread.as_ref().unwrap().pending_jump_to_first_match);

        // `q` clears local search first without leaving Thread View.
        let _ = app.handle_key(key(KeyCode::Char('q')));
        assert_eq!(app.view, View::Thread);
        assert_eq!(app.active_thread_search(), None);
        assert_eq!(
            app.thread.as_ref().unwrap().search_override,
            ThreadSearchOverride::Cleared
        );
        assert_eq!(app.filter.search.as_deref(), Some("backoff"));

        // Second `q` returns to List View with List View search still intact.
        let _ = app.handle_key(key(KeyCode::Char('q')));
        assert_eq!(app.view, View::List);
        assert_eq!(app.filter.search.as_deref(), Some("backoff"));
    }

    #[test]
    fn thread_search_no_match_and_title_only_status_messages() {
        let mut app = App::new(Some(sample_git_ctx("billing")), Some(7));
        let mut detail = sample_detail(7, ItemStatus::Open, false, vec![]);
        detail.item.title = "SpecialTitleToken".into();
        let _ = app.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: app.thread_seq,
            target: LoadTarget::ThreadView,
            detail,
        });

        // No active search message.
        let _ = app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(
            app.status.as_ref().unwrap().text,
            "No active search (press / to search)"
        );

        // Title-only match message.
        let _ = app.handle_key(key(KeyCode::Char('/')));
        for ch in "specialtitle".chars() {
            let _ = app.handle_key(key(KeyCode::Char(ch)));
        }
        let _ = app.handle_key(key(KeyCode::Enter));
        let _ = app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(app.status.as_ref().unwrap().text, "Match in title only");

        // No match anywhere message.
        let _ = app.handle_key(key(KeyCode::Char('/')));
        let _ = app.handle_key(ctrl('u'));
        for ch in "nonexistent_xyz".chars() {
            let _ = app.handle_key(key(KeyCode::Char(ch)));
        }
        let _ = app.handle_key(key(KeyCode::Enter));
        let _ = app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(
            app.status.as_ref().unwrap().text,
            "No matches for 'nonexistent_xyz'"
        );
    }

    #[test]
    fn transient_status_messages_expire_across_views_and_reset_on_new_action() {
        // Narrow List View: info notice expires at STATUS_INFO_TTL.
        let mut app = App::new(Some(sample_git_ctx("billing")), None);
        app.terminal_width = 80;
        let _ = app.handle_key(key(KeyCode::Tab));
        let first_status = app.status.clone().expect("kind notice");
        assert_eq!(first_status.text, "Kind: issues");
        let first_exp = first_status.expires_at.expect("info notice has TTL");
        assert!(first_exp >= Instant::now() + STATUS_INFO_TTL - Duration::from_secs(1));

        let _ = app.tick(first_exp - Duration::from_millis(1));
        assert!(app.status.is_some());

        // Rapid second action replaces text and resets expires_at.
        let _ = app.handle_key(key(KeyCode::Char('s')));
        let second_status = app.status.clone().expect("status notice");
        assert_eq!(second_status.text, "Status: closed");
        let second_exp = second_status.expires_at.expect("info notice has TTL");
        assert!(second_exp >= first_exp);
        let _ = app.tick(second_exp);
        assert!(app.status.is_none());

        // Wide List View: info notice expires cleanly.
        app.terminal_width = 140;
        let _ = app.handle_key(key(KeyCode::Tab));
        let wide_exp = app.status.as_ref().unwrap().expires_at.unwrap();
        let _ = app.tick(wide_exp - Duration::from_millis(1));
        assert!(app.status.is_some());
        let _ = app.tick(wide_exp);
        assert!(app.status.is_none());

        // Thread View: info notice expires even though tick returns early for preview.
        let mut thread_app = App::new(Some(sample_git_ctx("billing")), Some(7));
        let _ = thread_app.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let _ = thread_app.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: thread_app.thread_seq,
            target: LoadTarget::ThreadView,
            detail: sample_detail(7, ItemStatus::Open, false, vec![]),
        });
        let _ = thread_app.handle_key(key(KeyCode::Char('n')));
        let thread_exp = thread_app.status.as_ref().unwrap().expires_at.unwrap();
        let _ = thread_app.tick(thread_exp - Duration::from_millis(1));
        assert!(thread_app.status.is_some());
        let _ = thread_app.tick(thread_exp);
        assert!(thread_app.status.is_none());

        // Error notice outlives STATUS_INFO_TTL and expires at STATUS_ERROR_TTL.
        let before = Instant::now();
        app.on_open_ref_error("boom".into());
        let err_status = app.status.as_ref().unwrap();
        assert!(err_status.is_error);
        let err_exp = err_status.expires_at.unwrap();
        assert!(err_exp >= before + STATUS_ERROR_TTL);
        let _ = app.tick(before + STATUS_INFO_TTL);
        assert!(app.status.is_some());
        let _ = app.tick(err_exp);
        assert!(app.status.is_none());
    }

    #[test]
    fn persistent_in_flight_notices_do_not_expire_on_tick() {
        let mut app = App::new(Some(sample_git_ctx("billing")), Some(7));
        let _ = app.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let _ = app.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: app.thread_seq,
            target: LoadTarget::ThreadView,
            detail: sample_detail(7, ItemStatus::Open, false, vec![]),
        });

        // "Refreshing…" does not expire even far in the future.
        let _ = app.handle_key(key(KeyCode::Char('R')));
        assert_eq!(app.status.as_ref().unwrap().text, "Refreshing…");
        assert!(app.status.as_ref().unwrap().expires_at.is_none());
        let _ = app.tick(Instant::now() + Duration::from_secs(60));
        assert_eq!(app.status.as_ref().unwrap().text, "Refreshing…");

        // "Updating tags…" does not expire.
        let _ = app.handle_key(key(KeyCode::Char('t')));
        let _ = app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.status.as_ref().unwrap().text, "Updating tags…");
        assert!(app.status.as_ref().unwrap().expires_at.is_none());
        let _ = app.tick(Instant::now() + Duration::from_secs(60));
        assert_eq!(app.status.as_ref().unwrap().text, "Updating tags…");

        // "Retrying (attempt 1/5)…" does not expire.
        let t0 = Instant::now();
        let _ = app.handle_worker_event_at(
            WorkerEvent::Disconnected {
                message: "EOF".into(),
                timed_out: false,
                source: DisconnectSource::Read,
            },
            t0,
        );
        let _ = app.handle_key_at(key(KeyCode::Char('R')), t0);
        let _ = app.handle_key_at(key(KeyCode::Char('R')), t0);
        assert_eq!(app.status.as_ref().unwrap().text, "Retrying (attempt 1/5)…");
        assert!(app.status.as_ref().unwrap().expires_at.is_none());
        let _ = app.tick(t0 + Duration::from_secs(60));
        assert_eq!(app.status.as_ref().unwrap().text, "Retrying (attempt 1/5)…");
    }

    #[test]
    fn manual_refresh_tracks_completion_across_views() {
        // Narrow List View (1 request).
        let mut narrow = App::new(Some(sample_git_ctx("billing")), None);
        narrow.terminal_width = 80;
        let _ = narrow.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let _ = narrow.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: narrow.list_seq,
            items: vec![sample_summary(1, false)],
        });
        let _ = narrow.handle_key(key(KeyCode::Char('R')));
        assert_eq!(narrow.status.as_ref().unwrap().text, "Refreshing…");
        let _ = narrow.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: narrow.list_seq,
            items: vec![sample_summary(1, false)],
        });
        let status = narrow.status.as_ref().unwrap();
        assert_eq!(status.text, "Refreshed");
        assert!(!status.is_error);
        let exp = status.expires_at.unwrap();
        let _ = narrow.tick(exp);
        assert!(narrow.status.is_none());

        // Wide List View (2 requests: list + preview).
        let mut wide = App::new(Some(sample_git_ctx("billing")), None);
        wide.terminal_width = 140;
        let _ = wide.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let _ = wide.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: wide.list_seq,
            items: vec![sample_summary(1, false)],
        });
        let _ = wide.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: wide.preview_seq,
            target: LoadTarget::PreviewPane,
            detail: sample_detail(1, ItemStatus::Open, false, vec![]),
        });
        let _ = wide.handle_key(key(KeyCode::Char('R')));
        let (list_seq, preview_seq) = (wide.list_seq, wide.preview_seq);
        assert_eq!(wide.status.as_ref().unwrap().text, "Refreshing…");
        let _ = wide.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: list_seq,
            items: vec![sample_summary(1, false)],
        });
        assert_eq!(wide.status.as_ref().unwrap().text, "Refreshing…");
        let _ = wide.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: preview_seq,
            target: LoadTarget::PreviewPane,
            detail: sample_detail(1, ItemStatus::Open, false, vec![]),
        });
        assert_eq!(wide.status.as_ref().unwrap().text, "Refreshed");
        let exp = wide.status.as_ref().unwrap().expires_at.unwrap();
        let _ = wide.tick(exp);
        assert!(wide.status.is_none());

        // Thread View (2 requests: list + thread).
        let mut thread = App::new(Some(sample_git_ctx("billing")), Some(7));
        let _ = thread.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let _ = thread.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: thread.thread_seq,
            target: LoadTarget::ThreadView,
            detail: sample_detail(7, ItemStatus::Open, false, vec![]),
        });
        let _ = thread.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: thread.list_seq,
            items: vec![sample_summary(7, false)],
        });
        let _ = thread.handle_key(key(KeyCode::Char('R')));
        let (list_seq, thread_seq) = (thread.list_seq, thread.thread_seq);
        assert_eq!(thread.status.as_ref().unwrap().text, "Refreshing…");
        let _ = thread.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: thread_seq,
            target: LoadTarget::ThreadView,
            detail: sample_detail(7, ItemStatus::Open, false, vec![]),
        });
        assert_eq!(thread.status.as_ref().unwrap().text, "Refreshing…");
        let _ = thread.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: list_seq,
            items: vec![sample_summary(7, false)],
        });
        assert_eq!(thread.status.as_ref().unwrap().text, "Refreshed");
        let exp = thread.status.as_ref().unwrap().expires_at.unwrap();
        let _ = thread.tick(exp);
        assert!(thread.status.is_none());
    }

    #[test]
    fn manual_refresh_failure_modes_and_partial_failures() {
        // Single-request RequestError.
        let mut single = App::new(Some(sample_git_ctx("billing")), None);
        single.terminal_width = 80;
        let _ = single.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let _ = single.handle_key(key(KeyCode::Char('R')));
        let _ = single.handle_worker_event(WorkerEvent::RequestError {
            seq: single.list_seq,
            message: "db locked".into(),
        });
        let status = single.status.as_ref().unwrap();
        assert_eq!(status.text, "Refresh failed: db locked");
        assert!(status.is_error);
        let exp = status.expires_at.unwrap();
        let _ = single.tick(exp);
        assert!(single.status.is_none());

        // Partial failure order 1: first fails, second succeeds -> still "Refresh failed".
        let mut p1 = App::new(Some(sample_git_ctx("billing")), Some(7));
        let _ = p1.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let _ = p1.handle_key(key(KeyCode::Char('R')));
        let (list_seq, thread_seq) = (p1.list_seq, p1.thread_seq);
        let _ = p1.handle_worker_event(WorkerEvent::RequestError {
            seq: list_seq,
            message: "list boom".into(),
        });
        assert_eq!(p1.status.as_ref().unwrap().text, "Refreshing…");
        let _ = p1.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: thread_seq,
            target: LoadTarget::ThreadView,
            detail: sample_detail(7, ItemStatus::Open, false, vec![]),
        });
        assert_eq!(
            p1.status.as_ref().unwrap().text,
            "Refresh failed: list boom"
        );
        assert!(p1.status.as_ref().unwrap().is_error);

        // Partial failure order 2: first succeeds, second fails -> still "Refresh failed".
        let mut p2 = App::new(Some(sample_git_ctx("billing")), Some(7));
        let _ = p2.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let _ = p2.handle_key(key(KeyCode::Char('R')));
        let (list_seq, thread_seq) = (p2.list_seq, p2.thread_seq);
        let _ = p2.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: list_seq,
            items: vec![sample_summary(7, false)],
        });
        assert_eq!(p2.status.as_ref().unwrap().text, "Refreshing…");
        let _ = p2.handle_worker_event(WorkerEvent::RequestError {
            seq: thread_seq,
            message: "thread boom".into(),
        });
        assert_eq!(
            p2.status.as_ref().unwrap().text,
            "Refresh failed: thread boom"
        );
        assert!(p2.status.as_ref().unwrap().is_error);

        // Disconnect mid-refresh.
        let mut disc = App::new(Some(sample_git_ctx("billing")), None);
        disc.terminal_width = 80;
        let _ = disc.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let _ = disc.handle_key(key(KeyCode::Char('R')));
        let t0 = Instant::now();
        let _ = disc.handle_worker_event_at(
            WorkerEvent::Disconnected {
                message: "broken pipe".into(),
                timed_out: false,
                source: DisconnectSource::Read,
            },
            t0,
        );
        let status = disc.status.as_ref().unwrap();
        assert_eq!(status.text, "Disconnected — retrying in 2s");
        assert!(status.is_error);
        let exp = status.expires_at.unwrap();
        let retry_reqs = disc.tick(t0 + Duration::from_secs(2));
        assert!(matches!(retry_reqs.as_slice(), [WorkerRequest::Reconnect]));
        assert_eq!(
            disc.status.as_ref().unwrap().text,
            "Retrying (attempt 1/5)…"
        );
        // Verify the original error notice had a finite TTL.
        assert!(exp > t0);
    }

    #[test]
    fn superseded_refresh_and_selection_change_mid_refresh() {
        // Tab supersedes an in-flight manual refresh.
        let mut app = App::new(Some(sample_git_ctx("billing")), None);
        app.terminal_width = 80;
        let _ = app.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let _ = app.handle_key(key(KeyCode::Char('R')));
        let old_refresh_seq = app.list_seq;
        let _ = app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.status.as_ref().unwrap().text, "Kind: issues");
        let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: old_refresh_seq,
            items: vec![],
        });
        assert_eq!(app.status.as_ref().unwrap().text, "Kind: issues");

        // Second R supersedes first R.
        let _ = app.handle_key(key(KeyCode::Char('R')));
        let first_seq = app.list_seq;
        let _ = app.handle_key(key(KeyCode::Char('R')));
        let second_seq = app.list_seq;
        let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: first_seq,
            items: vec![],
        });
        assert_eq!(app.status.as_ref().unwrap().text, "Refreshing…");
        let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: second_seq,
            items: vec![],
        });
        assert_eq!(app.status.as_ref().unwrap().text, "Refreshed");

        // Moving selection in wide List View mid-refresh does not stall "Refreshing…".
        let mut wide = App::new(Some(sample_git_ctx("billing")), None);
        wide.terminal_width = 140;
        let _ = wide.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let _ = wide.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: wide.list_seq,
            items: vec![sample_summary(1, false), sample_summary(2, false)],
        });
        let _ = wide.handle_key(key(KeyCode::Char('R')));
        let (refresh_list_seq, refresh_preview_seq) = (wide.list_seq, wide.preview_seq);
        let move_reqs = wide.handle_key(key(KeyCode::Char('j')));
        assert!(!move_reqs.is_empty());
        assert!(wide.preview_seq > refresh_preview_seq);
        // Even though refresh_preview_seq is now stale relative to wide.preview_seq, it settles.
        let _ = wide.handle_worker_event(WorkerEvent::ItemLoaded {
            seq: refresh_preview_seq,
            target: LoadTarget::PreviewPane,
            detail: sample_detail(1, ItemStatus::Open, false, vec![]),
        });
        assert_eq!(wide.status.as_ref().unwrap().text, "Refreshing…");
        let _ = wide.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: refresh_list_seq,
            items: vec![sample_summary(1, false), sample_summary(2, false)],
        });
        assert_eq!(wide.status.as_ref().unwrap().text, "Refreshed");
    }

    #[test]
    fn refresh_settles_when_worker_drops_superseded_preview_fetch() {
        let mut wide = App::new(Some(sample_git_ctx("billing")), None);
        wide.terminal_width = 140;
        let _ = wide.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let _ = wide.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: wide.list_seq,
            items: vec![sample_summary(1, false), sample_summary(2, false)],
        });

        let _ = wide.handle_key(key(KeyCode::Char('R')));
        let (refresh_list_seq, refresh_preview_seq) = (wide.list_seq, wide.preview_seq);
        assert_eq!(wide.status.as_ref().unwrap().text, "Refreshing…");

        // Moving selection supersedes refresh_preview_seq (which TuiWorker may drop silently).
        let move_reqs = wide.handle_key(key(KeyCode::Char('j')));
        assert!(!move_reqs.is_empty());
        assert!(wide.preview_seq > refresh_preview_seq);
        assert_eq!(wide.status.as_ref().unwrap().text, "Refreshing…");

        // Only ItemsLoaded arrives; Refreshing… must still settle to Refreshed.
        let _ = wide.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: refresh_list_seq,
            items: vec![sample_summary(1, false), sample_summary(2, false)],
        });
        assert_eq!(wide.status.as_ref().unwrap().text, "Refreshed");
    }

    #[test]
    fn reconnect_lifecycle_and_silent_initial_connect() {
        let mut app = App::new(Some(sample_git_ctx("billing")), None);
        // Initial connect stays silent so keybind hints show immediately.
        let _ = app.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        assert!(app.status.is_none());

        // Disconnect + double-R -> Retrying -> Reconnected (expires after STATUS_INFO_TTL).
        let t0 = Instant::now();
        let _ = app.handle_worker_event_at(
            WorkerEvent::Disconnected {
                message: "EOF".into(),
                timed_out: false,
                source: DisconnectSource::Read,
            },
            t0,
        );
        assert!(app.handle_key_at(key(KeyCode::Char('R')), t0).is_empty());
        assert!(matches!(
            app.handle_key_at(key(KeyCode::Char('R')), t0).as_slice(),
            [WorkerRequest::Reconnect]
        ));
        assert_eq!(app.status.as_ref().unwrap().text, "Retrying (attempt 1/5)…");
        assert!(app.status.as_ref().unwrap().expires_at.is_none());
        let _ = app.handle_worker_event_at(
            WorkerEvent::Connected {
                user: "alice".into(),
                server_version: 1,
            },
            t0,
        );
        let ok = app.status.as_ref().unwrap();
        assert_eq!(ok.text, "Reconnected");
        assert!(!ok.is_error);
        let ok_exp = ok.expires_at.unwrap();
        let _ = app.tick(ok_exp);
        assert!(app.status.is_none());

        // Disconnect + double-R -> Retrying (attempt 1/5) -> Retry 1/5 failed (next in 4s).
        let _ = app.handle_worker_event_at(
            WorkerEvent::Disconnected {
                message: "network down".into(),
                timed_out: false,
                source: DisconnectSource::Read,
            },
            t0,
        );
        let _ = app.handle_key_at(key(KeyCode::Char('R')), t0);
        let _ = app.handle_key_at(key(KeyCode::Char('R')), t0);
        assert_eq!(app.status.as_ref().unwrap().text, "Retrying (attempt 1/5)…");
        let _ = app.handle_worker_event_at(
            WorkerEvent::Disconnected {
                message: "still down".into(),
                timed_out: false,
                source: DisconnectSource::Connect,
            },
            t0,
        );
        let err = app.status.as_ref().unwrap();
        assert_eq!(err.text, "Retry 1/5 failed — next in 4s");
        assert!(err.is_error);
        let err_exp = err.expires_at.unwrap();
        assert!(err_exp > t0);
        let retry2 = app.tick(t0 + Duration::from_secs(4));
        assert!(matches!(retry2.as_slice(), [WorkerRequest::Reconnect]));
        assert_eq!(app.status.as_ref().unwrap().text, "Retrying (attempt 2/5)…");

        // ManualOnly failure expires cleanly after STATUS_ERROR_TTL.
        app.connection = ConnectionState::Disconnected {
            reason: "down".into(),
            phase: DisconnectPhase::Retrying { attempt: None },
        };
        let _ = app.handle_worker_event_at(
            WorkerEvent::Disconnected {
                message: "still down".into(),
                timed_out: false,
                source: DisconnectSource::Connect,
            },
            t0,
        );
        let manual_err = app.status.as_ref().unwrap();
        assert_eq!(manual_err.text, "Reconnect failed: still down");
        assert!(manual_err.is_error);
        let manual_exp = manual_err.expires_at.unwrap();
        let _ = app.tick(manual_exp);
        assert!(app.status.is_none());
    }

    #[test]
    fn verbose_log_modal_gating_ring_buffer_scroll_follow_and_precedence() {
        // Non-verbose mode ignores `L` and discards VerboseLog events.
        let mut quiet = App::new(Some(sample_git_ctx("billing")), None);
        let _ = quiet.handle_key(key(KeyCode::Char('L')));
        assert!(!quiet.verbose_log.open);
        let _ = quiet.handle_worker_event(WorkerEvent::VerboseLog(VerboseLogEntry::now(
            LogKind::Info,
            "should be ignored",
        )));
        assert!(quiet.verbose_log.entries.is_empty());

        // Verbose mode opens/closes with `L`, `Esc`, and `q`, and enforces ring-buffer cap.
        let mut app = App::new(Some(sample_git_ctx("billing")), None).with_verbose(true);
        for i in 0..(MAX_VERBOSE_LOG_ENTRIES + 5) {
            let _ = app.handle_worker_event(WorkerEvent::VerboseLog(VerboseLogEntry::now(
                LogKind::Request,
                format!("req-{i}"),
            )));
        }
        assert_eq!(app.verbose_log.entries.len(), MAX_VERBOSE_LOG_ENTRIES);
        assert_eq!(app.verbose_log.dropped_count, 5);
        assert_eq!(app.verbose_log.entries.front().unwrap().message, "req-5");

        let _ = app.handle_key(key(KeyCode::Char('L')));
        assert!(app.verbose_log.open);
        app.verbose_log.area = Some(Rect::new(0, 0, 80, 20));
        app.verbose_log.viewport_height = 10;
        app.verbose_log.total_lines = 40;
        app.verbose_log.scroll = 30;
        app.verbose_log.follow = true;

        // Scrolling up disables follow; scrolling back to bottom re-enables it.
        let _ = app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.verbose_log.scroll, 29);
        assert!(!app.verbose_log.follow);
        let _ = app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.verbose_log.scroll, 30);
        assert!(app.verbose_log.follow);

        let _ = app.handle_key(key(KeyCode::Char('g')));
        assert_eq!(app.verbose_log.scroll, 0);
        assert!(!app.verbose_log.follow);
        let _ = app.handle_key(key(KeyCode::Char('G')));
        assert_eq!(app.verbose_log.scroll, 30);
        assert!(app.verbose_log.follow);

        let _ = app.handle_key(key(KeyCode::PageUp));
        assert!(!app.verbose_log.follow);
        let _ = app.handle_key(key(KeyCode::PageDown));
        assert_eq!(app.verbose_log.scroll, 30);

        // Mouse wheel scrolls inside modal and pauses follow.
        let t0 = Instant::now();
        let _ = app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            t0,
        );
        assert_eq!(app.verbose_log.scroll, 27);
        assert!(!app.verbose_log.follow);

        // Clear resets entries, dropped count, scroll, and re-enables follow.
        let _ = app.handle_key(key(KeyCode::Char('c')));
        assert!(app.verbose_log.entries.is_empty());
        assert_eq!(app.verbose_log.dropped_count, 0);
        assert_eq!(app.verbose_log.scroll, 0);
        assert!(app.verbose_log.follow);

        // Close with Esc, reopen with L, close with q, reopen with L, close with L.
        let _ = app.handle_key(key(KeyCode::Esc));
        assert!(!app.verbose_log.open);
        let _ = app.handle_key(key(KeyCode::Char('L')));
        assert!(app.verbose_log.open);
        let _ = app.handle_key(key(KeyCode::Char('q')));
        assert!(!app.verbose_log.open);
        assert!(!app.should_quit);
        let _ = app.handle_key(key(KeyCode::Char('L')));
        assert!(app.verbose_log.open);
        let _ = app.handle_key(key(KeyCode::Char('L')));
        assert!(!app.verbose_log.open);

        // Draft recovery takes priority over open verbose modal.
        let _ = app.handle_key(key(KeyCode::Char('L')));
        assert!(app.verbose_log.open);
        let _ = app.on_editor_finished(EditorOutcome::Failed {
            draft: PendingDraft {
                kind: DraftKind::NewItem {
                    default_repo: "billing".into(),
                    branch: None,
                    commit_sha: None,
                },
                draft_path: PathBuf::from("/tmp/preserved.md"),
                error_message: "bad @ref".into(),
            },
        });
        assert!(app.draft_recovery.is_some());
        let _ = app.handle_key(key(KeyCode::Esc));
        assert!(app.draft_recovery.is_none());
        assert!(app.verbose_log.open);

        // Stale response drop emits a diagnostic log and queues it for mirroring.
        app.list_seq = 5;
        let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: 2,
            items: vec![],
        });
        assert!(
            app.verbose_log
                .entries
                .iter()
                .any(|e| e.message.contains("dropped stale ItemsLoaded"))
        );
        let mirrored = app.drain_verbose_mirror();
        assert!(
            mirrored
                .iter()
                .any(|e| e.message.contains("dropped stale ItemsLoaded"))
        );
        assert!(app.drain_verbose_mirror().is_empty());
    }

    #[test]
    fn preview_navigation_first_two_immediate_third_rapid_debounced() {
        let mut app = App::new(Some(sample_git_ctx("billing")), None);
        app.terminal_width = 140;
        let _ = app.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let items: Vec<_> = (1..=6).map(|id| sample_summary(id, false)).collect();
        let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: app.list_seq,
            items,
        });

        let t0 = Instant::now();

        // 1st `j`: immediate fetch for #2.
        let r1 = app.handle_key_at(key(KeyCode::Char('j')), t0);
        assert!(matches!(
            r1.as_slice(),
            [WorkerRequest::GetItem {
                id: 2,
                target: LoadTarget::PreviewPane,
                ..
            }]
        ));
        assert!(app.preview.pending_fetch.is_none());

        // 2nd rapid `j`: immediate fetch for #3.
        let r2 = app.handle_key_at(key(KeyCode::Char('j')), t0 + Duration::from_millis(50));
        assert!(matches!(
            r2.as_slice(),
            [WorkerRequest::GetItem {
                id: 3,
                target: LoadTarget::PreviewPane,
                ..
            }]
        ));
        assert!(app.preview.pending_fetch.is_none());

        // 3rd rapid `j`: debounced for #4.
        let t3 = t0 + Duration::from_millis(100);
        let r3 = app.handle_key_at(key(KeyCode::Char('j')), t3);
        assert!(r3.is_empty());
        assert_eq!(app.preview.pending_fetch, Some((4, t3 + PREVIEW_DEBOUNCE)));
        assert_eq!(app.next_deadline(), Some(t3 + PREVIEW_DEBOUNCE));

        // 4th rapid `j`: replaces pending fetch with #5 and extends deadline.
        let t4 = t0 + Duration::from_millis(150);
        let r4 = app.handle_key_at(key(KeyCode::Char('j')), t4);
        assert!(r4.is_empty());
        assert_eq!(app.preview.pending_fetch, Some((5, t4 + PREVIEW_DEBOUNCE)));

        // Earlier than deadline does not fire; exact deadline fetches #5.
        assert!(
            app.tick(t4 + PREVIEW_DEBOUNCE - Duration::from_millis(1))
                .is_empty()
        );
        let fired = app.tick(t4 + PREVIEW_DEBOUNCE);
        assert!(matches!(
            fired.as_slice(),
            [WorkerRequest::GetItem {
                id: 5,
                target: LoadTarget::PreviewPane,
                ..
            }]
        ));
        assert!(app.preview.pending_fetch.is_none());

        // After a pause, mixed directions (`k`, `j`, `k`) within PREVIEW_BURST_WINDOW debounce on #3.
        let t_mix = t4 + PREVIEW_BURST_WINDOW + Duration::from_millis(10);
        let rm1 = app.handle_key_at(key(KeyCode::Char('k')), t_mix);
        assert!(matches!(
            rm1.as_slice(),
            [WorkerRequest::GetItem {
                id: 4,
                target: LoadTarget::PreviewPane,
                ..
            }]
        ));
        let rm2 = app.handle_key_at(key(KeyCode::Char('j')), t_mix + Duration::from_millis(40));
        assert!(matches!(
            rm2.as_slice(),
            [WorkerRequest::GetItem {
                id: 5,
                target: LoadTarget::PreviewPane,
                ..
            }]
        ));
        let rm3 = app.handle_key_at(key(KeyCode::Char('k')), t_mix + Duration::from_millis(80));
        assert!(rm3.is_empty());
        assert_eq!(
            app.preview.pending_fetch,
            Some((4, t_mix + Duration::from_millis(80) + PREVIEW_DEBOUNCE))
        );

        // Pause longer than PREVIEW_BURST_WINDOW resets streak even across mixed controls.
        let after_pause =
            t_mix + Duration::from_millis(80) + PREVIEW_BURST_WINDOW + Duration::from_millis(10);
        let rc1 = app.handle_key_at(key(KeyCode::Char('k')), after_pause);
        assert!(matches!(
            rc1.as_slice(),
            [WorkerRequest::GetItem {
                id: 3,
                target: LoadTarget::PreviewPane,
                ..
            }]
        ));
        // Home is the 2nd actual change -> still immediate.
        let rc2 = app.handle_key_at(key(KeyCode::Home), after_pause + Duration::from_millis(20));
        assert!(matches!(
            rc2.as_slice(),
            [WorkerRequest::GetItem {
                id: 1,
                target: LoadTarget::PreviewPane,
                ..
            }]
        ));
        // Home when already at 0 is a no-op; End right after is the 3rd actual change -> debounced!
        let noop_home =
            app.handle_key_at(key(KeyCode::Home), after_pause + Duration::from_millis(30));
        assert!(noop_home.is_empty());
        let rc3 = app.handle_key_at(key(KeyCode::End), after_pause + Duration::from_millis(40));
        assert!(rc3.is_empty());
        assert_eq!(
            app.preview.pending_fetch,
            Some((
                6,
                after_pause + Duration::from_millis(40) + PREVIEW_DEBOUNCE
            ))
        );
        // End when already at last item is also a boundary no-op.
        let noop_end =
            app.handle_key_at(key(KeyCode::End), after_pause + Duration::from_millis(50));
        assert!(noop_end.is_empty());

        // Mixed keyboard + mouse wheel shares the same burst counter.
        let t_wm = after_pause + Duration::from_secs(1);
        app.list_area = Some(Rect::new(0, 1, 50, 20));
        let wm1 = app.handle_key_at(key(KeyCode::Char('k')), t_wm);
        assert!(matches!(
            wm1.as_slice(),
            [WorkerRequest::GetItem {
                id: 5,
                target: LoadTarget::PreviewPane,
                ..
            }]
        ));
        let wm2 = app.handle_key_at(key(KeyCode::Char('k')), t_wm + Duration::from_millis(40));
        assert!(matches!(
            wm2.as_slice(),
            [WorkerRequest::GetItem {
                id: 4,
                target: LoadTarget::PreviewPane,
                ..
            }]
        ));
        let wm3 = app.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            t_wm + Duration::from_millis(80),
        );
        assert!(wm3.is_empty());
        assert_eq!(
            app.preview.pending_fetch,
            Some((3, t_wm + Duration::from_millis(80) + PREVIEW_DEBOUNCE))
        );

        // Resizing into wide mode resets burst and fetches immediately without consuming a slot.
        let mut narrow = App::new(Some(sample_git_ctx("billing")), None);
        narrow.terminal_width = 80;
        let _ = narrow.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let _ = narrow.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: narrow.list_seq,
            items: (1..=4).map(|id| sample_summary(id, false)).collect(),
        });
        let resize_reqs = narrow.on_resize(140);
        assert!(matches!(
            resize_reqs.as_slice(),
            [WorkerRequest::GetItem {
                id: 1,
                target: LoadTarget::PreviewPane,
                ..
            }]
        ));
        assert!(narrow.last_preview_burst.is_none());
        let tn = Instant::now();
        assert!(!narrow.handle_key_at(key(KeyCode::Char('j')), tn).is_empty());
        assert!(
            !narrow
                .handle_key_at(key(KeyCode::Char('j')), tn + Duration::from_millis(20))
                .is_empty()
        );
        assert!(
            narrow
                .handle_key_at(key(KeyCode::Char('j')), tn + Duration::from_millis(40))
                .is_empty()
        );

        // next_deadline picks earliest of preview pending_fetch and status.expires_at.
        let soon = t4 + Duration::from_millis(500);
        let later = t4 + Duration::from_millis(900);
        app.preview.pending_fetch = Some((6, later));
        app.status = Some(StatusMessage {
            text: "info".into(),
            is_error: false,
            expires_at: Some(soon),
        });
        assert_eq!(app.next_deadline(), Some(soon));
        app.preview.pending_fetch = Some((6, soon));
        app.status.as_mut().unwrap().expires_at = Some(later);
        assert_eq!(app.next_deadline(), Some(soon));
    }

    #[test]
    fn mouse_wheel_list_navigation_first_two_immediate_third_debounced() {
        let mut app = App::new(Some(sample_git_ctx("billing")), None);
        app.terminal_width = 140;
        app.list_area = Some(Rect::new(0, 1, 50, 20));
        let _ = app.handle_worker_event(WorkerEvent::Connected {
            user: "alice".into(),
            server_version: 1,
        });
        let items: Vec<_> = (1..=5).map(|id| sample_summary(id, false)).collect();
        let _ = app.handle_worker_event(WorkerEvent::ItemsLoaded {
            seq: app.list_seq,
            items,
        });

        let wheel_down = |t| {
            MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            }
            .pipe(t)
        };
        trait Pipe: Sized {
            fn pipe(self, t: Instant) -> (Self, Instant) {
                (self, t)
            }
        }
        impl Pipe for MouseEvent {}

        let t0 = Instant::now();
        let (e1, ts1) = wheel_down(t0);
        let r1 = app.handle_mouse(e1, ts1);
        assert!(matches!(
            r1.as_slice(),
            [WorkerRequest::GetItem {
                id: 2,
                target: LoadTarget::PreviewPane,
                ..
            }]
        ));
        let (e2, ts2) = wheel_down(t0 + Duration::from_millis(60));
        let r2 = app.handle_mouse(e2, ts2);
        assert!(matches!(
            r2.as_slice(),
            [WorkerRequest::GetItem {
                id: 3,
                target: LoadTarget::PreviewPane,
                ..
            }]
        ));
        let (e3, ts3) = wheel_down(t0 + Duration::from_millis(120));
        let r3 = app.handle_mouse(e3, ts3);
        assert!(r3.is_empty());
        assert_eq!(app.preview.pending_fetch, Some((4, ts3 + PREVIEW_DEBOUNCE)));
    }

    #[test]
    fn origin_policy_client_filter_and_server_override() {
        // 1. Client policy filters out non-matching repo -> All Repos + blank draft repo.
        let mut app = App::new(Some(sample_git_ctx("ripgrep")), None).with_origin_policy(
            Some("github.com".to_string()),
            None,
            vec!["git-vps.example.com".to_string()],
        );
        assert!(app.git_ctx.is_none());
        assert_eq!(app.local_repo, None);
        assert_eq!(app.filter.scope, RepoScope::AllRepos);
        let _ = app.handle_worker_event(WorkerEvent::Connected {
            user: "alice".to_string(),
            server_version: 1,
        });
        let _ = app.handle_key(key(KeyCode::Char('n')));
        assert!(matches!(
            app.take_ui_action(),
            Some(UiAction::OpenEditor {
                kind: DraftKind::NewItem { default_repo, branch, commit_sha }
            }) if default_repo.is_empty() && branch.is_none() && commit_sha.is_none()
        ));

        // 2. Server policy overrides empty client list before Connected fetches list.
        let mut srv_blocks = App::new(Some(sample_git_ctx("ripgrep")), None)
            .with_verbose(true)
            .with_origin_policy(Some("github.com".to_string()), None, vec![]);
        assert_eq!(
            srv_blocks.filter.scope,
            RepoScope::CurrentRepo("ripgrep".to_string())
        );
        let _ = srv_blocks.handle_worker_event(WorkerEvent::ServerAllowedOriginHosts(vec![
            "git-vps.example.com".to_string(),
        ]));
        assert!(srv_blocks.git_ctx.is_none());
        assert_eq!(srv_blocks.filter.scope, RepoScope::AllRepos);
        let reqs = srv_blocks.handle_worker_event(WorkerEvent::Connected {
            user: "alice".to_string(),
            server_version: 1,
        });
        assert!(matches!(
            reqs.as_slice(),
            [WorkerRequest::ListItems { filter, .. }] if filter.repo.is_none()
        ));

        // 3. Server policy overrides stricter client list and restores repo scope.
        let mut srv_allows = App::new(Some(sample_git_ctx("billing")), None).with_origin_policy(
            Some("mygit".to_string()),
            Some("git-vps.example.com".to_string()),
            vec!["other.example.com".to_string()],
        );
        assert_eq!(srv_allows.filter.scope, RepoScope::AllRepos);
        let _ = srv_allows.handle_worker_event(WorkerEvent::ServerAllowedOriginHosts(vec![
            "git-vps.example.com".to_string(),
        ]));
        assert_eq!(srv_allows.local_repo.as_deref(), Some("billing"));
        assert_eq!(
            srv_allows.filter.scope,
            RepoScope::CurrentRepo("billing".to_string())
        );
    }

    #[test]
    fn backoff_curve_double_r_manual_only_and_budget_reset() {
        let mut app = App::new(Some(sample_git_ctx("billing")), None);
        let t0 = Instant::now();

        // Initial connect failure enters sticky-red 1/5 cooldown (2s).
        let _ = app.handle_worker_event_at(
            WorkerEvent::Disconnected {
                message: "timed out after 12s".into(),
                timed_out: true,
                source: DisconnectSource::Connect,
            },
            t0,
        );
        assert_eq!(app.retry_countdown_secs(t0), Some(2));
        assert_eq!(
            app.status.as_ref().unwrap().text,
            "Timed out — retrying in 2s"
        );
        assert_eq!(
            app.next_deadline_from(t0),
            Some(t0 + Duration::from_secs(1))
        );

        // Duplicate disconnect during cooldown does not advance the curve.
        let _ = app.handle_worker_event_at(
            WorkerEvent::Disconnected {
                message: "duplicate".into(),
                timed_out: false,
                source: DisconnectSource::Read,
            },
            t0,
        );
        assert!(matches!(
            app.connection,
            ConnectionState::Disconnected {
                phase: DisconnectPhase::BackoffCooldown {
                    next_attempt: 1,
                    ..
                },
                ..
            }
        ));

        // Expected cooldown sequence: 2s -> 4s -> 8s -> 16s -> 30s -> ManualOnly.
        let mut now = t0;
        let expected_secs = [2u64, 4, 8, 16, 30];
        for (idx, &secs) in expected_secs.iter().enumerate() {
            let attempt = (idx + 1) as u8;
            assert_eq!(app.retry_countdown_secs(now), Some(secs));
            // Before deadline: no retry emitted.
            assert!(
                app.tick(now + Duration::from_secs(secs) - Duration::from_millis(1))
                    .is_empty()
            );
            now += Duration::from_secs(secs);

            if attempt == 2 {
                // Verify double-R during 4s cooldown skips remaining time without resetting curve:
                // arm -> nav key disarms -> arm again -> second R fires attempt 2.
                let earlier = now - Duration::from_secs(2);
                assert!(
                    app.handle_key_at(key(KeyCode::Char('R')), earlier)
                        .is_empty()
                );
                assert!(app.force_retry_armed_secs(earlier).is_some());
                let _ = app.handle_key_at(key(KeyCode::Char('j')), earlier);
                assert!(app.force_retry_armed_secs(earlier).is_none());
                assert!(
                    app.handle_key_at(key(KeyCode::Char('R')), earlier)
                        .is_empty()
                );
                let reqs = app.handle_key_at(key(KeyCode::Char('R')), earlier);
                assert!(matches!(reqs.as_slice(), [WorkerRequest::Reconnect]));
                now = earlier;
            } else {
                let reqs = app.tick(now);
                assert!(matches!(reqs.as_slice(), [WorkerRequest::Reconnect]));
            }
            assert!(matches!(
                app.connection,
                ConnectionState::Disconnected {
                    phase: DisconnectPhase::Retrying {
                        attempt: Some(a),
                    },
                    ..
                } if a == attempt
            ));

            // Fail this attempt.
            let _ = app.handle_worker_event_at(
                WorkerEvent::Disconnected {
                    message: "still unreachable".into(),
                    timed_out: true,
                    source: DisconnectSource::Connect,
                },
                now,
            );
        }

        // After 5th failure: ManualOnly, zero further automatic retries.
        assert!(matches!(
            app.connection,
            ConnectionState::Disconnected {
                phase: DisconnectPhase::ManualOnly,
                ..
            }
        ));
        assert!(app.tick(now + Duration::from_secs(600)).is_empty());

        // Single R triggers immediate manual reconnect (no double-R confirmation).
        let manual_reqs = app.handle_key_at(key(KeyCode::Char('R')), now);
        assert!(matches!(manual_reqs.as_slice(), [WorkerRequest::Reconnect]));
        assert!(matches!(
            app.connection,
            ConnectionState::Disconnected {
                phase: DisconnectPhase::Retrying { attempt: None },
                ..
            }
        ));

        // Failure in manual-only stays manual-only without restarting 5-step loop.
        let _ = app.handle_worker_event_at(
            WorkerEvent::Disconnected {
                message: "still down".into(),
                timed_out: false,
                source: DisconnectSource::Connect,
            },
            now,
        );
        assert!(matches!(
            app.connection,
            ConnectionState::Disconnected {
                phase: DisconnectPhase::ManualOnly,
                ..
            }
        ));
        assert!(app.tick(now + Duration::from_secs(600)).is_empty());

        // Successful reconnect resets the 5-attempt budget.
        let _ = app.handle_key_at(key(KeyCode::Char('R')), now);
        let _ = app.handle_worker_event_at(
            WorkerEvent::Connected {
                user: "alice".into(),
                server_version: 1,
            },
            now,
        );
        assert!(matches!(app.connection, ConnectionState::Connected { .. }));
        let _ = app.handle_worker_event_at(
            WorkerEvent::Disconnected {
                message: "dropped again".into(),
                timed_out: false,
                source: DisconnectSource::Read,
            },
            now,
        );
        assert!(matches!(
            app.connection,
            ConnectionState::Disconnected {
                phase: DisconnectPhase::BackoffCooldown {
                    next_attempt: 1,
                    ..
                },
                ..
            }
        ));
        assert_eq!(app.retry_countdown_secs(now), Some(2));
    }

    #[test]
    fn slow_grace_yellow_superseded_preview_and_write_timeout_safety() {
        let mut app = App::new(Some(sample_git_ctx("billing")), None);
        app.terminal_width = 140;
        let t0 = Instant::now();

        let init_reqs = app.handle_worker_event_at(
            WorkerEvent::Connected {
                user: "alice".into(),
                server_version: 1,
            },
            t0,
        );
        let list_seq = match init_reqs[0] {
            WorkerRequest::ListItems { seq, .. } => seq,
            _ => unreachable!(),
        };
        assert!(!app.is_slow_waiting(t0 + Duration::from_millis(1499)));
        assert_eq!(app.next_deadline_from(t0), Some(t0 + DEFAULT_SLOW_GRACE));
        assert!(app.is_slow_waiting(t0 + DEFAULT_SLOW_GRACE));

        // Completing list clears slow-waiting.
        let _ = app.handle_worker_event_at(
            WorkerEvent::ItemsLoaded {
                seq: list_seq,
                items: vec![sample_summary(1, false), sample_summary(2, false)],
            },
            t0 + Duration::from_millis(1600),
        );
        // Preview fetch for #1 started at t0+1600ms; move to #2 at t0+1700ms (supersedes #1).
        let superseded_seq = app.preview_seq;
        assert!(app.in_flight_rpcs.contains_key(&superseded_seq));
        let _ = app.handle_key_at(key(KeyCode::Char('j')), t0 + Duration::from_millis(1700));
        assert!(
            !app.in_flight_rpcs.contains_key(&superseded_seq),
            "superseded preview seq must be evicted so header cannot stay stuck yellow"
        );
        let preview2_seq = app.preview_seq;
        let _ = app.handle_worker_event_at(
            WorkerEvent::ItemLoaded {
                seq: preview2_seq,
                target: LoadTarget::PreviewPane,
                detail: sample_detail(2, ItemStatus::Open, false, vec![]),
            },
            t0 + Duration::from_millis(1800),
        );
        assert!(!app.is_slow_waiting(t0 + Duration::from_secs(10)));

        // Write timeout (inline pin) surfaces verify warning and never replays write on reconnect.
        let pin_reqs = app.handle_key_at(key(KeyCode::Char('p')), t0 + Duration::from_secs(2));
        assert!(matches!(
            pin_reqs.as_slice(),
            [WorkerRequest::SetItemPinned {
                id: 2,
                pinned: true,
                ..
            }]
        ));
        let _ = app.handle_worker_event_at(
            WorkerEvent::Disconnected {
                message: "timed out after 12s".into(),
                timed_out: true,
                source: DisconnectSource::Write,
            },
            t0 + Duration::from_secs(14),
        );
        assert!(
            app.status
                .as_ref()
                .unwrap()
                .text
                .contains("verify changes after reconnecting")
        );

        // Guard inline mutations while disconnected.
        assert!(
            app.handle_key_at(key(KeyCode::Char('p')), t0 + Duration::from_secs(14))
                .is_empty()
        );

        // Reconnect emits only read refresh (ListItems), never SetItemPinned.
        let after_conn = app.handle_worker_event_at(
            WorkerEvent::Connected {
                user: "alice".into(),
                server_version: 1,
            },
            t0 + Duration::from_secs(16),
        );
        assert!(
            after_conn.iter().all(|r| matches!(
                r,
                WorkerRequest::ListItems { .. } | WorkerRequest::GetItem { .. }
            )),
            "reconnect must never auto-replay writes: {after_conn:?}"
        );
    }

    #[test]
    fn help_overlay_keyboard_and_mouse_scrolling_and_reset() {
        let mut app = App::new(Some(sample_git_ctx("billing")), None);
        let _ = app.handle_key(key(KeyCode::Char('?')));
        assert!(app.show_help);
        assert_eq!(app.help_scroll, 0);

        app.help_area = Some(Rect::new(3, 1, 74, 22));
        app.help_viewport_height = 20;
        app.help_total_lines = 30;
        assert_eq!(app.help_max_scroll(), 10);

        // Line-by-line scrolling via j/Down and k/Up with clamping.
        let _ = app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.help_scroll, 1);
        let _ = app.handle_key(key(KeyCode::Down));
        assert_eq!(app.help_scroll, 2);
        let _ = app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.help_scroll, 1);
        let _ = app.handle_key(key(KeyCode::Up));
        assert_eq!(app.help_scroll, 0);
        let _ = app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.help_scroll, 0);

        // End/G jump to bottom, Home/g jump to top.
        let _ = app.handle_key(key(KeyCode::End));
        assert_eq!(app.help_scroll, 10);
        let _ = app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.help_scroll, 10);
        let _ = app.handle_key(key(KeyCode::Home));
        assert_eq!(app.help_scroll, 0);
        let _ = app.handle_key(key(KeyCode::Char('G')));
        assert_eq!(app.help_scroll, 10);
        let _ = app.handle_key(key(KeyCode::Char('g')));
        assert_eq!(app.help_scroll, 0);

        // PageDown / PageUp advance by viewport_height - 2 = 18, clamped at max_scroll.
        let _ = app.handle_key(key(KeyCode::PageDown));
        assert_eq!(app.help_scroll, 10);
        let _ = app.handle_key(key(KeyCode::PageUp));
        assert_eq!(app.help_scroll, 0);

        // Mouse wheel scrolls inside help_area (coalescing rapid bursts) and ignores outside.
        let mut now = Instant::now();
        app.preview.area = Some(Rect::new(0, 0, 80, 24));
        app.preview.detail = Some(sample_detail(1, ItemStatus::Open, false, vec![]));
        app.preview.total_lines = 40;
        app.preview.viewport_height = 10;

        for ms in [0, 0, 1] {
            let _ = app.handle_mouse(
                mouse_scroll(MouseEventKind::ScrollDown, 10, 5),
                now + Duration::from_millis(ms),
            );
        }
        assert_eq!(app.help_scroll, MOUSE_SCROLL_LINES);
        assert_eq!(app.preview.scroll, 0);

        // Wheel outside help_area does not scroll help OR background preview.
        now += MOUSE_SCROLL_COALESCE;
        let _ = app.handle_mouse(mouse_scroll(MouseEventKind::ScrollDown, 0, 0), now);
        assert_eq!(app.help_scroll, MOUSE_SCROLL_LINES);
        assert_eq!(app.preview.scroll, 0);

        // Wheel up inside help_area scrolls back to 0.
        now += MOUSE_SCROLL_COALESCE;
        let _ = app.handle_mouse(mouse_scroll(MouseEventKind::ScrollUp, 10, 5), now);
        assert_eq!(app.help_scroll, 0);

        // Scroll down then close -> help_scroll resets to 0.
        let _ = app.handle_key(key(KeyCode::Char('G')));
        assert_eq!(app.help_scroll, 10);
        let _ = app.handle_key(key(KeyCode::Esc));
        assert!(!app.show_help);
        assert_eq!(app.help_scroll, 0);
    }
}
