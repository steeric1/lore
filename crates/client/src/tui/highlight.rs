//! Markdown and `@ref` code snippet card renderer for the Ratatui TUI.
//!
//! # Hard Invariant #6
//! All `@ref` snippet cards are rendered strictly from the immutable snapshot stored in
//! `CodeRef` (`content`, `path`, `commit_sha`, `start_line`, `end_line`, `highlight_line`).
//! This module never invokes `git`.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};

use chrono::{DateTime, Utc};
use lore_protocol::{CodeRef, CommitAction, ThreadDetail};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Style as SynStyle, Theme, ThemeSet};
use syntect::parsing::SyntaxSet;
use tui_markdown::{Options as MarkdownOptions, from_str_with_options};
use unicode_width::UnicodeWidthChar;

use crate::format::format_relative_time;

const HIGHLIGHT_LINE_BG: Color = Color::Rgb(42, 48, 66);
const MAX_HIGHLIGHT_CACHE_ENTRIES: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct HighlightKey {
    path: String,
    content_len: usize,
    content_hash: u64,
}

impl HighlightKey {
    fn new(path: &str, content: &str) -> Self {
        let mut hasher = DefaultHasher::new();
        path.hash(&mut hasher);
        content.hash(&mut hasher);
        Self {
            path: path.to_string(),
            content_len: content.len(),
            content_hash: hasher.finish(),
        }
    }
}

enum HighlightRequest {
    Highlight {
        key: HighlightKey,
        path: String,
        content: String,
    },
    Shutdown,
}

struct HighlightResult {
    key: HighlightKey,
    lines: Vec<Vec<Span<'static>>>,
}

#[derive(Debug)]
struct HighlightWorker {
    tx: Option<Sender<HighlightRequest>>,
    rx: Receiver<HighlightResult>,
    handle: Option<JoinHandle<()>>,
}

impl HighlightWorker {
    fn spawn() -> Self {
        let (req_tx, req_rx) = mpsc::channel::<HighlightRequest>();
        let (res_tx, res_rx) = mpsc::channel::<HighlightResult>();
        let handle = thread::spawn(move || {
            // Pre-warm SyntaxSet + ThemeSet off the UI thread while the client connects.
            let _ = syntax_assets();
            while let Ok(req) = req_rx.recv() {
                match req {
                    HighlightRequest::Shutdown => break,
                    HighlightRequest::Highlight { key, path, content } => {
                        let lines = highlight_code_lines(&path, &content);
                        if res_tx.send(HighlightResult { key, lines }).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Self {
            tx: Some(req_tx),
            rx: res_rx,
            handle: Some(handle),
        }
    }

    fn send(&self, req: HighlightRequest) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(req);
        }
    }

    fn try_recv(&self) -> Option<HighlightResult> {
        self.rx.try_recv().ok()
    }

    #[cfg(test)]
    fn shutdown_and_join(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(HighlightRequest::Shutdown);
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for HighlightWorker {
    fn drop(&mut self) {
        // Send shutdown and detach without joining so quitting the TUI never blocks
        // on an in-progress cold syntax regex compilation.
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(HighlightRequest::Shutdown);
        }
        drop(self.handle.take());
    }
}

#[derive(Debug)]
struct SnippetHighlightStore {
    cache: HashMap<HighlightKey, Vec<Vec<Span<'static>>>>,
    order: VecDeque<HighlightKey>,
    in_flight: HashSet<HighlightKey>,
    worker: Option<HighlightWorker>,
    rev: u64,
    max_entries: usize,
}

impl Default for SnippetHighlightStore {
    fn default() -> Self {
        Self {
            cache: HashMap::new(),
            order: VecDeque::new(),
            in_flight: HashSet::new(),
            worker: None,
            rev: 0,
            max_entries: MAX_HIGHLIGHT_CACHE_ENTRIES,
        }
    }
}

impl SnippetHighlightStore {
    fn with_background_highlighter() -> Self {
        Self {
            cache: HashMap::new(),
            order: VecDeque::new(),
            in_flight: HashSet::new(),
            worker: Some(HighlightWorker::spawn()),
            rev: 0,
            max_entries: MAX_HIGHLIGHT_CACHE_ENTRIES,
        }
    }

    fn insert_cached(&mut self, key: HighlightKey, lines: Vec<Vec<Span<'static>>>) {
        if let Some(existing) = self.cache.get_mut(&key) {
            *existing = lines;
            return;
        }
        while self.max_entries > 0 && self.cache.len() >= self.max_entries {
            if let Some(oldest) = self.order.pop_front() {
                self.cache.remove(&oldest);
            } else {
                break;
            }
        }
        if self.max_entries > 0 {
            self.order.push_back(key.clone());
            self.cache.insert(key, lines);
        }
    }

    fn resolve_lines(&mut self, code_ref: &CodeRef) -> Vec<Vec<Span<'static>>> {
        let key = HighlightKey::new(&code_ref.path, &code_ref.content);
        if let Some(cached) = self.cache.get(&key) {
            return cached.clone();
        }
        if let Some(worker) = &self.worker {
            if self.in_flight.insert(key.clone()) {
                worker.send(HighlightRequest::Highlight {
                    key,
                    path: code_ref.path.clone(),
                    content: code_ref.content.clone(),
                });
            }
            return code_ref
                .content
                .lines()
                .map(|line| vec![Span::raw(line.to_string())])
                .collect();
        }
        let lines = highlight_code_lines(&code_ref.path, &code_ref.content);
        self.insert_cached(key, lines.clone());
        lines
    }

    fn poll(&mut self) -> bool {
        let mut completed = Vec::new();
        if let Some(worker) = &self.worker {
            while let Some(res) = worker.try_recv() {
                completed.push(res);
            }
        }
        if completed.is_empty() {
            return false;
        }
        for res in completed {
            self.in_flight.remove(&res.key);
            self.insert_cached(res.key, res.lines);
            self.rev = self.rev.wrapping_add(1);
        }
        true
    }
}

struct SyntaxAssets {
    syntax_set: SyntaxSet,
    theme: Theme,
}

fn syntax_assets() -> &'static SyntaxAssets {
    static ASSETS: OnceLock<SyntaxAssets> = OnceLock::new();
    ASSETS.get_or_init(|| {
        let syntax_set = SyntaxSet::load_defaults_newlines();
        let mut themes = ThemeSet::load_defaults().themes;
        let theme = themes
            .remove("base16-ocean.dark")
            .or_else(|| themes.into_values().next())
            .expect("syntect default themes must contain at least one theme");
        SyntaxAssets { syntax_set, theme }
    })
}

fn syntect_to_ratatui_style(syn: SynStyle) -> Style {
    let mut style = Style::default().fg(Color::Rgb(
        syn.foreground.r,
        syn.foreground.g,
        syn.foreground.b,
    ));
    if syn.font_style.contains(FontStyle::BOLD) {
        style = style.add_modifier(Modifier::BOLD);
    }
    if syn.font_style.contains(FontStyle::ITALIC) {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if syn.font_style.contains(FontStyle::UNDERLINE) {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    style
}

/// Highlights source lines using `syntect` based on the file extension in `path`.
///
/// Falls back to plain text when the extension is unknown or absent.
pub fn highlight_code_lines(path: &str, content: &str) -> Vec<Vec<Span<'static>>> {
    let assets = syntax_assets();
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    let syntax = if !ext.is_empty() {
        assets
            .syntax_set
            .find_syntax_by_extension(ext)
            .unwrap_or_else(|| assets.syntax_set.find_syntax_plain_text())
    } else {
        assets.syntax_set.find_syntax_plain_text()
    };

    let mut highlighter = HighlightLines::new(syntax, &assets.theme);
    let mut out = Vec::new();

    for line in content.lines() {
        let with_nl = format!("{line}\n");
        let spans = match highlighter.highlight_line(&with_nl, &assets.syntax_set) {
            Ok(ranges) => {
                let mut row_spans: Vec<Span<'static>> = ranges
                    .into_iter()
                    .filter_map(|(syn_style, slice)| {
                        let cleaned = slice.strip_suffix('\n').unwrap_or(slice);
                        let cleaned = cleaned.strip_suffix('\r').unwrap_or(cleaned);
                        if cleaned.is_empty() {
                            return None;
                        }
                        Some(Span::styled(
                            cleaned.to_string(),
                            syntect_to_ratatui_style(syn_style),
                        ))
                    })
                    .collect();
                if row_spans.is_empty() {
                    row_spans.push(Span::raw(String::new()));
                }
                row_spans
            }
            Err(_) => vec![Span::raw(line.to_string())],
        };
        out.push(spans);
    }

    out
}

fn parse_fence_marker(trimmed: &str) -> Option<(char, usize)> {
    let first = trimmed.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let count = trimmed.chars().take_while(|&c| c == first).count();
    if count >= 3 {
        Some((first, count))
    } else {
        None
    }
}

enum BodySegment<'a> {
    Markdown(String),
    CodeRef(&'a CodeRef),
}

fn split_body_segments<'a>(body: &str, code_refs: &'a [CodeRef]) -> Vec<BodySegment<'a>> {
    let mut segments = Vec::new();
    let mut md_lines: Vec<&str> = Vec::new();
    let mut used = HashSet::new();
    let mut active_fence: Option<(char, usize)> = None;

    for line in body.lines() {
        let trimmed = line.trim();
        if let Some((fence_char, fence_len)) = active_fence {
            if let Some((ch, len)) = parse_fence_marker(trimmed)
                && ch == fence_char
                && len >= fence_len
                && trimmed[len..].trim().is_empty()
            {
                active_fence = None;
            }
            md_lines.push(line);
            continue;
        }

        if let Some(fence) = parse_fence_marker(trimmed) {
            active_fence = Some(fence);
            md_lines.push(line);
            continue;
        }

        let spec = trimmed
            .strip_prefix("@ref ")
            .or_else(|| trimmed.strip_prefix("@ref\t"))
            .map(str::trim);

        if let Some(target) = spec
            && let Some((idx, code_ref)) = code_refs
                .iter()
                .enumerate()
                .find(|(_, r)| r.ref_key == target)
        {
            if !md_lines.is_empty() {
                segments.push(BodySegment::Markdown(md_lines.join("\n")));
                md_lines.clear();
            }
            used.insert(idx);
            segments.push(BodySegment::CodeRef(code_ref));
            continue;
        }

        md_lines.push(line);
    }

    if !md_lines.is_empty() {
        segments.push(BodySegment::Markdown(md_lines.join("\n")));
    }

    for (idx, code_ref) in code_refs.iter().enumerate() {
        if !used.contains(&idx) {
            segments.push(BodySegment::CodeRef(code_ref));
        }
    }

    segments
}

fn owned_line(line: Line<'_>) -> Line<'static> {
    let spans: Vec<Span<'static>> = line
        .spans
        .into_iter()
        .map(|s| Span::styled(s.content.into_owned(), s.style))
        .collect();
    let mut owned = Line::from(spans).style(line.style);
    if let Some(align) = line.alignment {
        owned = owned.alignment(align);
    }
    owned
}

fn display_width_str(s: &str) -> usize {
    s.chars().map(|c| c.width().unwrap_or(0)).sum()
}

fn truncate_to_width(s: &str, max_width: usize) -> (String, usize) {
    let mut out = String::new();
    let mut used = 0;
    for ch in s.chars() {
        let cw = ch.width().unwrap_or(0);
        if used + cw > max_width {
            break;
        }
        out.push(ch);
        used += cw;
    }
    (out, used)
}

fn clip_and_pad_spans(
    spans: Vec<Span<'static>>,
    target_width: usize,
    base_style: Style,
) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut used = 0;

    for span in spans {
        if used >= target_width {
            break;
        }
        let remaining = target_width - used;
        let style = base_style.patch(span.style);
        let (piece, pw) = truncate_to_width(&span.content, remaining);
        if !piece.is_empty() {
            used += pw;
            out.push(Span::styled(piece, style));
        }
    }

    if used < target_width {
        out.push(Span::styled(" ".repeat(target_width - used), base_style));
    }

    out
}

/// Wraps a single styled `Line` into one or more lines each fitting within `max_width` columns.
pub fn wrap_styled_line(line: Line<'static>, max_width: usize) -> Vec<Line<'static>> {
    if max_width == 0 {
        return vec![line];
    }
    let total_width: usize = line
        .spans
        .iter()
        .map(|s| display_width_str(&s.content))
        .sum();
    if total_width <= max_width {
        return vec![line];
    }

    // Flatten styled chars into chunks that fit within `max_width`, preferring whitespace breaks.
    let mut styled_chars: Vec<(char, Style)> = Vec::new();
    for span in line.spans {
        let style = line.style.patch(span.style);
        for ch in span.content.chars() {
            styled_chars.push((ch, style));
        }
    }

    let mut result = Vec::new();
    let mut idx = 0;

    while idx < styled_chars.len() {
        let mut width = 0;
        let mut end = idx;
        let mut last_space: Option<usize> = None;

        while end < styled_chars.len() {
            let (ch, _) = styled_chars[end];
            let cw = ch.width().unwrap_or(0);
            if width + cw > max_width {
                break;
            }
            if ch.is_whitespace() {
                last_space = Some(end);
            }
            width += cw;
            end += 1;
        }

        if end == idx {
            // Single character wider than `max_width`; emit it to guarantee forward progress.
            end = idx + 1;
        } else if end < styled_chars.len()
            && let Some(space_pos) = last_space
            && space_pos > idx
        {
            end = space_pos;
        }

        let slice = &styled_chars[idx..end];
        let mut spans: Vec<Span<'static>> = Vec::new();
        for &(ch, style) in slice {
            if let Some(last) = spans.last_mut()
                && last.style == style
            {
                last.content.to_mut().push(ch);
            } else {
                spans.push(Span::styled(ch.to_string(), style));
            }
        }
        result.push(Line::from(spans));

        idx = end;
        if idx < styled_chars.len()
            && styled_chars[idx].0.is_whitespace()
            && last_space == Some(end)
        {
            idx += 1;
        }
    }

    if result.is_empty() {
        result.push(Line::raw(String::new()));
    }
    result
}

fn render_markdown_lines(markdown: &str, width: usize) -> Vec<Line<'static>> {
    let table_w = u16::try_from(width.max(10)).unwrap_or(u16::MAX);
    let opts = MarkdownOptions::default().table_width(table_w);
    let text = from_str_with_options(markdown, &opts);
    let mut lines = Vec::new();
    for line in text.lines {
        let owned = owned_line(line);
        lines.extend(wrap_styled_line(owned, width));
    }
    lines
}

/// Renders an immutable `@ref` snippet card with box borders, right-aligned line numbers,
/// `syntect` syntax highlighting, optional highlight-line styling, and an optional
/// `stale_badge` hook (populated by Slice 4).
pub fn render_code_ref_card(
    code_ref: &CodeRef,
    width: usize,
    focused: bool,
    stale_badge: Option<&str>,
) -> Vec<Line<'static>> {
    let highlighted = highlight_code_lines(&code_ref.path, &code_ref.content);
    render_code_ref_card_with_highlighted(code_ref, width, focused, stale_badge, &highlighted)
}

fn render_code_ref_card_with_highlighted(
    code_ref: &CodeRef,
    width: usize,
    focused: bool,
    stale_badge: Option<&str>,
    highlighted: &[Vec<Span<'static>>],
) -> Vec<Line<'static>> {
    let card_w = width.max(20).min(width.max(4));
    let border_style = if focused {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let header_text_style = if focused {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD)
    };
    let line_num_style = Style::default().fg(Color::DarkGray);
    let highlight_gutter_style = Style::default()
        .fg(Color::Yellow)
        .bg(HIGHLIGHT_LINE_BG)
        .add_modifier(Modifier::BOLD);

    let short_sha = &code_ref.commit_sha[..code_ref.commit_sha.len().min(12)];
    let focus_prefix = if focused { "▶ " } else { "" };
    let stale_suffix = match stale_badge {
        Some(badge) if !badge.is_empty() => format!(" [{badge}]"),
        _ => String::new(),
    };
    let header_label = format!(
        " {focus_prefix}{}:{}-{}  @ {short_sha}{stale_suffix} ",
        code_ref.path, code_ref.start_line, code_ref.end_line
    );

    // Header: `┌─<label>─...─┐`
    let inner_header_budget = card_w.saturating_sub(3); // ┌ ─ ... ┐
    let (label_clipped, label_w) = truncate_to_width(&header_label, inner_header_budget);
    let fill_len = inner_header_budget.saturating_sub(label_w);
    let mut lines = Vec::new();
    lines.push(Line::from(vec![
        Span::styled("┌─", border_style),
        Span::styled(label_clipped, header_text_style),
        Span::styled("─".repeat(fill_len), border_style),
        Span::styled("┐", border_style),
    ]));

    let num_w = code_ref.end_line.to_string().len().max(2);
    // Row format: `│ <num> │ <code> │`
    // Fixed overhead: 2 ("│ ") + num_w + 3 (" │ ") + 2 (" │") = num_w + 7
    let overhead = num_w + 7;
    let code_budget = card_w.saturating_sub(overhead);

    let raw_lines: Vec<&str> = code_ref.content.lines().collect();

    for (idx, raw_line) in raw_lines.iter().enumerate() {
        let line_no = code_ref.start_line.saturating_add(idx as u32);
        let is_hl = code_ref.highlight_line == Some(line_no);
        let base_style = if is_hl {
            Style::default().bg(HIGHLIGHT_LINE_BG)
        } else {
            Style::default()
        };
        let gutter_sep = if is_hl { " > " } else { " │ " };
        let num_style = if is_hl {
            highlight_gutter_style
        } else {
            line_num_style
        };

        let code_spans = highlighted
            .get(idx)
            .cloned()
            .unwrap_or_else(|| vec![Span::raw((*raw_line).to_string())]);
        let fitted = clip_and_pad_spans(code_spans, code_budget, base_style);

        let mut row = Vec::with_capacity(fitted.len() + 4);
        row.push(Span::styled("│ ", border_style));
        row.push(Span::styled(format!("{line_no:>num_w$}"), num_style));
        row.push(Span::styled(
            gutter_sep,
            if is_hl {
                highlight_gutter_style
            } else {
                border_style
            },
        ));
        row.extend(fitted);
        row.push(Span::styled(" │", border_style));
        lines.push(Line::from(row));
    }

    // Footer: `└─...─┘`
    let footer_fill = card_w.saturating_sub(2);
    lines.push(Line::from(vec![Span::styled(
        format!("└{}┘", "─".repeat(footer_fill)),
        border_style,
    )]));

    lines
}

/// Pre-rendered thread feed with `@ref` card row spans for scroll-into-view focus cycling.
#[derive(Debug, Clone)]
pub struct RenderedThread {
    pub lines: Vec<Line<'static>>,
    pub ref_spans: Vec<(u16, u16)>,
}

/// Returns all `CodeRef`s in the exact display order used by [`build_rendered_thread`],
/// keeping `focused_ref`, `ref_spans`, staleness badges, and `o` jump-to-line synchronized.
pub fn collect_ordered_code_refs(detail: &ThreadDetail) -> Vec<CodeRef> {
    let mut ordered = Vec::new();
    for seg in split_body_segments(&detail.item.body, &detail.code_refs) {
        if let BodySegment::CodeRef(code_ref) = seg {
            ordered.push(code_ref.clone());
        }
    }

    let mut comments: Vec<&lore_protocol::CommentDetail> = detail.comments.iter().collect();
    comments.sort_by(|a, b| {
        a.comment
            .created_at
            .cmp(&b.comment.created_at)
            .then(a.comment.id.cmp(&b.comment.id))
    });
    for c in comments {
        for seg in split_body_segments(&c.comment.body, &c.code_refs) {
            if let BodySegment::CodeRef(code_ref) = seg {
                ordered.push(code_ref.clone());
            }
        }
    }

    ordered
}

#[allow(clippy::too_many_arguments)]
fn push_body_with_refs(
    lines: &mut Vec<Line<'static>>,
    ref_spans: &mut Vec<(u16, u16)>,
    body: &str,
    code_refs: &[CodeRef],
    width: usize,
    focused_ref: Option<usize>,
    stale_badges: &HashMap<i64, String>,
    ref_cursor: &mut usize,
    mut snippets: Option<&mut SnippetHighlightStore>,
) {
    let segments = split_body_segments(body, code_refs);
    for (seg_idx, segment) in segments.into_iter().enumerate() {
        match segment {
            BodySegment::Markdown(md) => {
                if !md.trim().is_empty() {
                    if seg_idx > 0 && !lines.last().is_some_and(|l| l.width() == 0) {
                        lines.push(Line::raw(String::new()));
                    }
                    lines.extend(render_markdown_lines(&md, width));
                }
            }
            BodySegment::CodeRef(code_ref) => {
                if !lines.is_empty() && !lines.last().is_some_and(|l| l.width() == 0) {
                    lines.push(Line::raw(String::new()));
                }
                let idx = *ref_cursor;
                *ref_cursor += 1;
                let focused = focused_ref == Some(idx);
                let stale = stale_badges.get(&code_ref.id).map(String::as_str);
                let start_row = u16::try_from(lines.len()).unwrap_or(u16::MAX);
                let card = match snippets.as_deref_mut() {
                    Some(store) => {
                        let highlighted = store.resolve_lines(code_ref);
                        render_code_ref_card_with_highlighted(
                            code_ref,
                            width,
                            focused,
                            stale,
                            &highlighted,
                        )
                    }
                    None => render_code_ref_card(code_ref, width, focused, stale),
                };
                lines.extend(card);
                let end_row = u16::try_from(lines.len().saturating_sub(1)).unwrap_or(u16::MAX);
                ref_spans.push((start_row, end_row));
            }
        }
    }
}

/// Renders a complete `ThreadDetail` into wrapped lines and `@ref` row spans.
pub fn build_rendered_thread(
    detail: &ThreadDetail,
    width: u16,
    focused_ref: Option<usize>,
    stale_badges: &HashMap<i64, String>,
    now: DateTime<Utc>,
) -> RenderedThread {
    build_rendered_thread_with_snippets(detail, width, focused_ref, stale_badges, now, None)
}

fn build_rendered_thread_with_snippets(
    detail: &ThreadDetail,
    width: u16,
    focused_ref: Option<usize>,
    stale_badges: &HashMap<i64, String>,
    now: DateTime<Utc>,
    mut snippets: Option<&mut SnippetHighlightStore>,
) -> RenderedThread {
    let w = usize::from(width.max(20));
    let mut lines = Vec::new();
    let mut ref_spans = Vec::new();
    let mut ref_cursor = 0usize;

    push_body_with_refs(
        &mut lines,
        &mut ref_spans,
        &detail.item.body,
        &detail.code_refs,
        w,
        focused_ref,
        stale_badges,
        &mut ref_cursor,
        snippets.as_deref_mut(),
    );

    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "(no description)",
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
        )));
    }

    enum Event<'a> {
        Comment(&'a lore_protocol::CommentDetail),
        Commit(&'a lore_protocol::CommitLink),
    }

    let mut events: Vec<(&str, u8, i64, Event<'_>)> = Vec::new();
    for c in &detail.comments {
        events.push((&c.comment.created_at, 0, c.comment.id, Event::Comment(c)));
    }
    for link in &detail.commit_links {
        events.push((&link.created_at, 1, link.id, Event::Commit(link)));
    }
    events.sort_by(|a, b| a.0.cmp(b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));

    if !events.is_empty() {
        let rule = "─".repeat(usize::from(width));
        for (_, _, _, event) in events {
            lines.push(Line::raw(String::new()));
            match event {
                Event::Comment(c) => {
                    let rel = format_relative_time(&c.comment.created_at, now);
                    lines.push(Line::from(Span::styled(
                        rule.clone(),
                        Style::default().fg(Color::DarkGray),
                    )));
                    lines.push(Line::from(vec![
                        Span::styled(
                            c.comment.author.clone(),
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(format!("  ·  {rel}"), Style::default().fg(Color::DarkGray)),
                    ]));
                    push_body_with_refs(
                        &mut lines,
                        &mut ref_spans,
                        &c.comment.body,
                        &c.code_refs,
                        w,
                        focused_ref,
                        stale_badges,
                        &mut ref_cursor,
                        snippets.as_deref_mut(),
                    );
                }
                Event::Commit(link) => {
                    let short = &link.commit_sha[..link.commit_sha.len().min(7)];
                    let (action_label, color) = match link.action {
                        CommitAction::Fixes => ("fixes", Color::Green),
                        CommitAction::Refs => ("refs", Color::Cyan),
                    };
                    let raw = Line::from(vec![
                        Span::styled("● commit ", Style::default().fg(color)),
                        Span::styled(
                            short.to_string(),
                            Style::default()
                                .fg(Color::Yellow)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            format!(" by {} ({action_label}) — {}", link.author, link.summary),
                            Style::default().fg(Color::Gray),
                        ),
                    ]);
                    lines.extend(wrap_styled_line(raw, w));
                }
            }
        }
    }

    RenderedThread { lines, ref_spans }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CacheKey {
    item_id: i64,
    updated_at: String,
    comment_count: usize,
    commit_link_count: usize,
    focused_ref: Option<usize>,
    stale_rev: u64,
    highlight_rev: u64,
    width: u16,
}

/// Caches the most recently rendered thread so idle/scroll frames avoid re-highlighting.
#[derive(Debug, Default)]
pub struct ThreadRenderCache {
    thread_key: Option<CacheKey>,
    thread_val: Option<RenderedThread>,
    preview_key: Option<CacheKey>,
    preview_val: Option<RenderedThread>,
    snippets: SnippetHighlightStore,
}

impl ThreadRenderCache {
    /// Creates a cache backed by a dedicated background `syntect` worker thread so
    /// cold syntax compilation never blocks the Ratatui draw loop.
    pub fn with_background_highlighter() -> Self {
        Self {
            thread_key: None,
            thread_val: None,
            preview_key: None,
            preview_val: None,
            snippets: SnippetHighlightStore::with_background_highlighter(),
        }
    }

    /// Drains completed background syntax-highlight results without blocking.
    /// Returns `true` if any snippet cache entry was updated.
    pub fn poll_highlights(&mut self) -> bool {
        self.snippets.poll()
    }

    pub fn get_or_render_thread(
        &mut self,
        detail: &ThreadDetail,
        width: u16,
        focused_ref: Option<usize>,
        stale_badges: &HashMap<i64, String>,
        stale_rev: u64,
        now: DateTime<Utc>,
    ) -> &RenderedThread {
        let key = CacheKey {
            item_id: detail.item.id,
            updated_at: detail.item.updated_at.clone(),
            comment_count: detail.comments.len(),
            commit_link_count: detail.commit_links.len(),
            focused_ref,
            stale_rev,
            highlight_rev: self.snippets.rev,
            width,
        };
        if self.thread_key.as_ref() != Some(&key) || self.thread_val.is_none() {
            self.thread_val = Some(build_rendered_thread_with_snippets(
                detail,
                width,
                focused_ref,
                stale_badges,
                now,
                Some(&mut self.snippets),
            ));
            self.thread_key = Some(key);
        }
        self.thread_val.as_ref().expect("just populated")
    }

    pub fn get_or_render_preview(
        &mut self,
        detail: &ThreadDetail,
        width: u16,
        stale_badges: &HashMap<i64, String>,
        stale_rev: u64,
        now: DateTime<Utc>,
    ) -> &RenderedThread {
        let key = CacheKey {
            item_id: detail.item.id,
            updated_at: detail.item.updated_at.clone(),
            comment_count: detail.comments.len(),
            commit_link_count: detail.commit_links.len(),
            focused_ref: None,
            stale_rev,
            highlight_rev: self.snippets.rev,
            width,
        };
        if self.preview_key.as_ref() != Some(&key) || self.preview_val.is_none() {
            self.preview_val = Some(build_rendered_thread_with_snippets(
                detail,
                width,
                None,
                stale_badges,
                now,
                Some(&mut self.snippets),
            ));
            self.preview_key = Some(key);
        }
        self.preview_val.as_ref().expect("just populated")
    }
}

#[cfg(test)]
mod tests {
    use lore_protocol::{Comment, CommentDetail, CommitLink, Item, ItemKind, ItemStatus};

    use super::*;

    fn sample_ref(ref_key: &str, path: &str, hl: Option<u32>) -> CodeRef {
        CodeRef {
            id: 1,
            item_id: 1,
            comment_id: None,
            ref_key: ref_key.to_string(),
            commit_sha: "9f4a21c01234567890abcdef".to_string(),
            path: path.to_string(),
            start_line: 10,
            end_line: 12,
            highlight_line: hl,
            content: "fn main() {\n    let x = 42;\n}".to_string(),
        }
    }

    #[test]
    fn split_skips_fenced_refs_and_appends_unreferenced() {
        let refs = vec![
            sample_ref("src/a.rs:10-12", "src/a.rs", None),
            sample_ref("src/unused.rs:1-3", "src/unused.rs", None),
        ];
        let body = "\
Intro
```md
@ref src/a.rs:10-12
```
@ref src/a.rs:10-12
Outro";
        let segs = split_body_segments(body, &refs);
        assert_eq!(segs.len(), 4);
        assert!(matches!(segs[0], BodySegment::Markdown(_)));
        assert!(matches!(segs[1], BodySegment::CodeRef(r) if r.ref_key == "src/a.rs:10-12"));
        assert!(matches!(segs[2], BodySegment::Markdown(_)));
        assert!(matches!(segs[3], BodySegment::CodeRef(r) if r.ref_key == "src/unused.rs:1-3"));
    }

    #[test]
    fn syntect_highlights_rust_and_falls_back_on_unknown_ext() {
        let rs_lines = highlight_code_lines("src/lib.rs", "fn hello() -> u32 { 42 }");
        assert_eq!(rs_lines.len(), 1);
        assert!(
            rs_lines[0].len() > 1,
            "expected multiple styled spans for Rust code"
        );

        let unknown = highlight_code_lines("notes.unknownext", "plain text line");
        assert_eq!(unknown.len(), 1);
        assert!(
            unknown[0]
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
                .contains("plain text line")
        );
    }

    #[test]
    fn code_ref_card_widths_focus_and_highlight_line() {
        let code_ref = sample_ref("src/main.rs:11", "src/main.rs", Some(11));

        let unfocused = render_code_ref_card(&code_ref, 56, false, None);
        let focused = render_code_ref_card(&code_ref, 56, true, Some("changed since 9f4a21c"));

        for line in unfocused.iter().chain(focused.iter()) {
            assert_eq!(line.width(), 56, "line={:?}", line.to_string());
        }

        let unfocused_text: String = unfocused
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(unfocused_text.contains("src/main.rs:10-12"));
        assert!(unfocused_text.contains("11 >"));
        assert!(!unfocused_text.contains("▶ "));

        let focused_header = focused[0].to_string();
        assert!(focused_header.contains("▶ "));
        assert!(focused_header.contains("changed since"));
    }

    #[test]
    fn build_rendered_thread_orders_events_and_tracks_ref_spans() {
        let now = DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let detail = ThreadDetail {
            item: Item {
                id: 7,
                repo: "billing".into(),
                kind: ItemKind::Issue,
                status: ItemStatus::Open,
                pinned: true,
                title: "Retry bug".into(),
                body: "# Summary\n\n@ref src/main.rs:11".into(),
                author: "alice".into(),
                branch: Some("main".into()),
                commit_sha: Some("9f4a21c01234".into()),
                created_at: "2026-12-25T10:00:00Z".into(),
                updated_at: "2026-12-25T11:00:00Z".into(),
            },
            tags: vec!["bug".into()],
            code_refs: vec![sample_ref("src/main.rs:11", "src/main.rs", Some(11))],
            comments: vec![CommentDetail {
                comment: Comment {
                    id: 1,
                    item_id: 7,
                    author: "bob".into(),
                    body: "Look at line 11.".into(),
                    created_at: "2026-12-25T10:30:00Z".into(),
                    updated_at: "2026-12-25T10:30:00Z".into(),
                },
                code_refs: vec![],
            }],
            commit_links: vec![CommitLink {
                id: 1,
                item_id: 7,
                repo: "billing".into(),
                commit_sha: "abcdef0123456789".into(),
                author: "carol".into(),
                summary: "Fixes #7".into(),
                action: CommitAction::Fixes,
                created_at: "2026-12-25T10:45:00Z".into(),
            }],
        };

        let rendered = build_rendered_thread(&detail, 72, Some(0), &HashMap::new(), now);
        assert_eq!(rendered.ref_spans.len(), 1);
        let (s, e) = rendered.ref_spans[0];
        assert!(e > s);
        let text = rendered
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let bob_pos = text.find("bob").expect("bob comment present");
        let commit_pos = text.find("abcdef0").expect("commit link present");
        assert!(bob_pos < commit_pos);
    }

    #[test]
    fn comment_divider_matches_exact_width_without_cap() {
        let now = DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let detail = ThreadDetail {
            item: Item {
                id: 7,
                repo: "billing".into(),
                kind: ItemKind::Issue,
                status: ItemStatus::Open,
                pinned: false,
                title: "Divider width".into(),
                body: "Body text".into(),
                author: "alice".into(),
                branch: None,
                commit_sha: None,
                created_at: "2026-12-25T10:00:00Z".into(),
                updated_at: "2026-12-25T11:00:00Z".into(),
            },
            tags: vec![],
            code_refs: vec![],
            comments: vec![CommentDetail {
                comment: Comment {
                    id: 1,
                    item_id: 7,
                    author: "bob".into(),
                    body: "Reply".into(),
                    created_at: "2026-12-25T10:30:00Z".into(),
                    updated_at: "2026-12-25T10:30:00Z".into(),
                },
                code_refs: vec![],
            }],
            commit_links: vec![],
        };

        for width in [10u16, 77, 137] {
            let rendered = build_rendered_thread(&detail, width, None, &HashMap::new(), now);
            let expected = "─".repeat(usize::from(width));
            let divider_line = rendered
                .lines
                .iter()
                .map(ToString::to_string)
                .find(|l| !l.is_empty() && l.chars().all(|c| c == '─'))
                .expect("expected comment divider line");
            assert_eq!(divider_line, expected, "width={width}");
            assert_eq!(
                divider_line.chars().count(),
                usize::from(width),
                "width={width}"
            );
        }
    }

    fn sample_thread_with_rust_ref() -> ThreadDetail {
        ThreadDetail {
            item: Item {
                id: 99,
                repo: "billing".into(),
                kind: ItemKind::Issue,
                status: ItemStatus::Open,
                pinned: false,
                title: "Async highlight".into(),
                body: "@ref src/main.rs:11".into(),
                author: "alice".into(),
                branch: Some("main".into()),
                commit_sha: Some("9f4a21c01234".into()),
                created_at: "2026-12-25T10:00:00Z".into(),
                updated_at: "2026-12-25T11:00:00Z".into(),
            },
            tags: vec![],
            code_refs: vec![sample_ref("src/main.rs:11", "src/main.rs", Some(11))],
            comments: vec![],
            commit_links: vec![],
        }
    }

    #[test]
    fn async_highlight_renders_plain_immediately_then_upgrades() {
        let now = DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let detail = sample_thread_with_rust_ref();
        let mut cache = ThreadRenderCache::with_background_highlighter();

        let (initial_spans, initial_len, initial_text) = {
            let rendered =
                cache.get_or_render_thread(&detail, 72, Some(0), &HashMap::new(), 0, now);
            let text = rendered
                .lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            (rendered.ref_spans.clone(), rendered.lines.len(), text)
        };
        assert_eq!(initial_spans.len(), 1);
        assert!(initial_text.contains("src/main.rs:10-12"));
        assert!(initial_text.contains("11 >"));
        assert!(initial_text.contains("let x = 42;"));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut upgraded = false;
        while std::time::Instant::now() < deadline {
            if cache.poll_highlights() {
                upgraded = true;
                break;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(upgraded, "expected background highlight worker to finish");

        let rendered = cache.get_or_render_thread(&detail, 72, Some(0), &HashMap::new(), 0, now);
        assert_eq!(rendered.ref_spans, initial_spans);
        assert_eq!(rendered.lines.len(), initial_len);

        let fn_line = rendered
            .lines
            .iter()
            .find(|l| l.to_string().contains("fn main()"))
            .expect("code line present");
        let has_rgb_syntax = fn_line
            .spans
            .iter()
            .any(|s| matches!(s.style.fg, Some(Color::Rgb(_, _, _))));
        assert!(
            has_rgb_syntax,
            "expected syntect RGB styles after upgrade: {fn_line:?}"
        );
    }

    #[test]
    fn snippet_cache_deduplicates_across_focus_and_width_changes() {
        let now = DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let detail = sample_thread_with_rust_ref();
        let mut sync_cache = ThreadRenderCache::default();

        sync_cache.get_or_render_thread(&detail, 72, None, &HashMap::new(), 0, now);
        sync_cache.get_or_render_thread(&detail, 90, Some(0), &HashMap::new(), 1, now);
        sync_cache.get_or_render_preview(&detail, 60, &HashMap::new(), 2, now);

        assert_eq!(sync_cache.snippets.cache.len(), 1);
        assert_eq!(sync_cache.snippets.order.len(), 1);

        let mut async_cache = ThreadRenderCache::with_background_highlighter();
        async_cache.get_or_render_thread(&detail, 72, None, &HashMap::new(), 0, now);
        async_cache.get_or_render_thread(&detail, 90, Some(0), &HashMap::new(), 1, now);
        assert!(async_cache.snippets.in_flight.len() <= 1);
    }

    #[test]
    fn snippet_cache_evicts_fifo_at_capacity() {
        let mut store = SnippetHighlightStore {
            max_entries: 2,
            ..SnippetHighlightStore::default()
        };
        let k1 = HighlightKey::new("a.rs", "let a = 1;");
        let k2 = HighlightKey::new("b.rs", "let b = 2;");
        let k3 = HighlightKey::new("c.rs", "let c = 3;");

        store.insert_cached(k1.clone(), vec![vec![Span::raw("a")]]);
        store.insert_cached(k2.clone(), vec![vec![Span::raw("b")]]);
        store.insert_cached(k3.clone(), vec![vec![Span::raw("c")]]);

        assert_eq!(store.cache.len(), 2);
        assert!(!store.cache.contains_key(&k1));
        assert!(store.cache.contains_key(&k2));
        assert!(store.cache.contains_key(&k3));
    }

    #[test]
    fn highlight_worker_shuts_down_cleanly() {
        let mut worker = HighlightWorker::spawn();
        let key = HighlightKey::new("src/x.rs", "fn x() {}");
        worker.send(HighlightRequest::Highlight {
            key: key.clone(),
            path: "src/x.rs".to_string(),
            content: "fn x() {}".to_string(),
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut received = false;
        while std::time::Instant::now() < deadline {
            if let Some(res) = worker.try_recv() {
                assert_eq!(res.key, key);
                received = true;
                break;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(received, "expected worker response");
        worker.shutdown_and_join();
    }
}
