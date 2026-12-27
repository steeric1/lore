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
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};

use chrono::{DateTime, Utc};
use lore_protocol::{CodeRef, CommitAction, ThreadDetail};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use syntect::easy::HighlightLines;
use syntect::highlighting::{FontStyle, Style as SynStyle, Theme, ThemeSet};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use tui_markdown::pulldown_cmark::{
    BlockQuoteKind, CodeBlockKind, CowStr, Event, Options as ParseOptions, Parser, Tag, TagEnd,
};
use tui_markdown::{AlertKind, DefaultStyleSheet, Options as MarkdownOptions, StyleSheet};
use unicode_width::UnicodeWidthStr;

use crate::format::format_relative_time;
use crate::tui::search::SearchHighlighter;

const HIGHLIGHT_LINE_BG: Color = Color::Rgb(42, 48, 66);
const CARD_BORDER_STYLE: Style = Style::new().fg(Color::DarkGray);
const CARD_TITLE_STYLE: Style = Style::new().fg(Color::Gray);
const MAX_HIGHLIGHT_CACHE_ENTRIES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThreadLayout {
    Flat,
    Cards,
}

fn replies_card_title(reply_count: usize) -> String {
    if reply_count == 1 {
        " 1 reply ".to_string()
    } else {
        format!(" {reply_count} replies ")
    }
}

fn card_top_border(title: Option<&str>, card_w: usize) -> Line<'static> {
    let inner_budget = card_w.saturating_sub(2);
    let Some(title) = title else {
        return Line::from(Span::styled(
            format!("╭{}╮", "─".repeat(inner_budget)),
            CARD_BORDER_STYLE,
        ));
    };
    let (title_clipped, title_w) = truncate_to_width(title, inner_budget);
    let fill_len = inner_budget.saturating_sub(title_w);
    Line::from(vec![
        Span::styled("╭", CARD_BORDER_STYLE),
        Span::styled(title_clipped, CARD_TITLE_STYLE),
        Span::styled("─".repeat(fill_len), CARD_BORDER_STYLE),
        Span::styled("╮", CARD_BORDER_STYLE),
    ])
}

fn card_bottom_border(card_w: usize) -> Line<'static> {
    Line::from(Span::styled(
        format!("╰{}╯", "─".repeat(card_w.saturating_sub(2))),
        CARD_BORDER_STYLE,
    ))
}

fn frame_lines_in_card(lines: &mut [Line<'static>], inner_w: usize) {
    for line in lines {
        let spans = std::mem::take(&mut line.spans);
        let base_style = line.style;
        line.style = Style::default();
        line.alignment = None;
        let (mut fitted, used) = clip_spans_to_width(spans, inner_w, base_style);
        if used < inner_w {
            fitted.push(Span::raw(" ".repeat(inner_w - used)));
        }
        let mut framed = Vec::with_capacity(fitted.len() + 2);
        framed.push(Span::styled("│ ", CARD_BORDER_STYLE));
        framed.extend(fitted);
        framed.push(Span::styled(" │", CARD_BORDER_STYLE));
        line.spans = framed;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum SyntaxHint {
    Path(String),
    Token(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct HighlightKey {
    hint: SyntaxHint,
    content_len: usize,
    content_hash: u64,
}

impl HighlightKey {
    fn from_hint(hint: SyntaxHint, content: &str) -> Self {
        let mut hasher = DefaultHasher::new();
        hint.hash(&mut hasher);
        content.hash(&mut hasher);
        Self {
            hint,
            content_len: content.len(),
            content_hash: hasher.finish(),
        }
    }

    #[cfg(test)]
    fn new(path: &str, content: &str) -> Self {
        Self::from_hint(SyntaxHint::Path(path.to_string()), content)
    }
}

enum HighlightRequest {
    Highlight {
        key: HighlightKey,
        hint: SyntaxHint,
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
    fn spawn(wake: Option<Arc<dyn Fn() + Send + Sync>>) -> Self {
        let (req_tx, req_rx) = mpsc::channel::<HighlightRequest>();
        let (res_tx, res_rx) = mpsc::channel::<HighlightResult>();
        let handle = thread::spawn(move || {
            // Pre-warm SyntaxSet + ThemeSet off the UI thread while the client connects.
            let _ = syntax_assets();
            while let Ok(req) = req_rx.recv() {
                match req {
                    HighlightRequest::Shutdown => break,
                    HighlightRequest::Highlight { key, hint, content } => {
                        let lines = highlight_code_lines_for_hint(&hint, &content);
                        if res_tx.send(HighlightResult { key, lines }).is_err() {
                            break;
                        }
                        if let Some(wake) = &wake {
                            wake();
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
    fn with_background_highlighter(wake: Option<Arc<dyn Fn() + Send + Sync>>) -> Self {
        Self {
            cache: HashMap::new(),
            order: VecDeque::new(),
            in_flight: HashSet::new(),
            worker: Some(HighlightWorker::spawn(wake)),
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

    fn resolve_lines_for_hint(
        &mut self,
        hint: SyntaxHint,
        content: &str,
    ) -> Vec<Vec<Span<'static>>> {
        let key = HighlightKey::from_hint(hint.clone(), content);
        if let Some(cached) = self.cache.get(&key) {
            return cached.clone();
        }
        if let Some(worker) = &self.worker {
            if self.in_flight.insert(key.clone()) {
                worker.send(HighlightRequest::Highlight {
                    key,
                    hint,
                    content: content.to_string(),
                });
            }
            return content
                .lines()
                .map(|line| vec![Span::raw(line.to_string())])
                .collect();
        }
        let lines = highlight_code_lines_for_hint(&hint, content);
        self.insert_cached(key, lines.clone());
        lines
    }

    fn resolve_lines(&mut self, code_ref: &CodeRef) -> Vec<Vec<Span<'static>>> {
        self.resolve_lines_for_hint(SyntaxHint::Path(code_ref.path.clone()), &code_ref.content)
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

fn extract_fence_lang_token(info: &str) -> Option<String> {
    let trimmed = info.trim();
    if trimmed.is_empty() {
        return None;
    }
    let first = trimmed
        .split(|c: char| c.is_whitespace() || c == ',' || c == '{')
        .next()
        .unwrap_or("")
        .trim_start_matches('.');
    if first.is_empty() {
        return None;
    }
    let token = first.to_ascii_lowercase();
    match token.as_str() {
        "text" | "txt" | "plain" | "plaintext" => None,
        _ => Some(token),
    }
}

fn resolve_syntax_for_hint<'a>(assets: &'a SyntaxAssets, hint: &SyntaxHint) -> &'a SyntaxReference {
    match hint {
        SyntaxHint::Path(path) => {
            let p = Path::new(path);
            if let Some(ext) = p.extension().and_then(|e| e.to_str())
                && let Some(syntax) = assets.syntax_set.find_syntax_by_extension(ext)
            {
                return syntax;
            }
            if let Some(name) = p.file_name().and_then(|n| n.to_str())
                && let Some(syntax) = assets.syntax_set.find_syntax_by_extension(name)
            {
                return syntax;
            }
            assets.syntax_set.find_syntax_plain_text()
        }
        SyntaxHint::Token(token) => {
            if let Some(syntax) = assets.syntax_set.find_syntax_by_token(token) {
                return syntax;
            }
            let alias = match token.as_str() {
                "shell" | "console" => Some("sh"),
                "c++" => Some("cpp"),
                "c#" | "csharp" => Some("cs"),
                _ => None,
            };
            if let Some(alias) = alias
                && let Some(syntax) = assets.syntax_set.find_syntax_by_token(alias)
            {
                return syntax;
            }
            assets.syntax_set.find_syntax_plain_text()
        }
    }
}

fn highlight_code_lines_for_hint(hint: &SyntaxHint, content: &str) -> Vec<Vec<Span<'static>>> {
    let assets = syntax_assets();
    let syntax = resolve_syntax_for_hint(assets, hint);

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

/// Highlights source lines using `syntect` based on the file extension in `path`.
///
/// Falls back to plain text when the extension is unknown or absent.
pub fn highlight_code_lines(path: &str, content: &str) -> Vec<Vec<Span<'static>>> {
    highlight_code_lines_for_hint(&SyntaxHint::Path(path.to_string()), content)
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
    UnicodeWidthStr::width(s)
}

fn truncate_to_width(s: &str, max_width: usize) -> (String, usize) {
    let full_w = UnicodeWidthStr::width(s);
    if full_w <= max_width {
        return (s.to_string(), full_w);
    }
    let mut out = String::new();
    for ch in s.chars() {
        let prev_len = out.len();
        out.push(ch);
        if UnicodeWidthStr::width(out.as_str()) > max_width {
            out.truncate(prev_len);
            break;
        }
    }
    let used = UnicodeWidthStr::width(out.as_str());
    (out, used)
}

fn clip_spans_to_width(
    spans: Vec<Span<'static>>,
    target_width: usize,
    base_style: Style,
) -> (Vec<Span<'static>>, usize) {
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

    (out, used)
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
        let mut chunk_str = String::new();
        let mut end = idx;
        let mut last_space: Option<usize> = None;

        while end < styled_chars.len() {
            let (ch, _) = styled_chars[end];
            let prev_len = chunk_str.len();
            chunk_str.push(ch);
            if UnicodeWidthStr::width(chunk_str.as_str()) > max_width {
                chunk_str.truncate(prev_len);
                break;
            }
            if ch.is_whitespace() {
                last_space = Some(end);
            }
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

#[derive(Debug, Clone, Copy, Default)]
struct LoreMarkdownStyleSheet;

impl StyleSheet for LoreMarkdownStyleSheet {
    fn code_block_fence(&self) -> &str {
        ""
    }
}

fn markdown_parse_options() -> ParseOptions {
    let mut parse_opts = ParseOptions::empty();
    parse_opts.insert(ParseOptions::ENABLE_STRIKETHROUGH);
    parse_opts.insert(ParseOptions::ENABLE_TASKLISTS);
    parse_opts.insert(ParseOptions::ENABLE_HEADING_ATTRIBUTES);
    parse_opts.insert(ParseOptions::ENABLE_YAML_STYLE_METADATA_BLOCKS);
    parse_opts.insert(ParseOptions::ENABLE_SUPERSCRIPT);
    parse_opts.insert(ParseOptions::ENABLE_SUBSCRIPT);
    parse_opts.insert(ParseOptions::ENABLE_MATH);
    parse_opts.insert(ParseOptions::ENABLE_FOOTNOTES);
    parse_opts.insert(ParseOptions::ENABLE_DEFINITION_LIST);
    parse_opts.insert(ParseOptions::ENABLE_GFM);
    parse_opts.insert(ParseOptions::ENABLE_TABLES);
    parse_opts
}

fn alert_kind_from_blockquote(kind: BlockQuoteKind) -> AlertKind {
    match kind {
        BlockQuoteKind::Note => AlertKind::Note,
        BlockQuoteKind::Tip => AlertKind::Tip,
        BlockQuoteKind::Important => AlertKind::Important,
        BlockQuoteKind::Warning => AlertKind::Warning,
        BlockQuoteKind::Caution => AlertKind::Caution,
    }
}

struct FencedCodeBlock {
    info: String,
    lang_token: Option<String>,
    content: String,
    quote_style: Option<Style>,
}

fn fence_sentinel(idx: usize) -> String {
    format!("\u{0}LORE_FENCE_{idx}\u{0}")
}

fn parse_fence_sentinel(s: &str) -> Option<usize> {
    s.strip_prefix("\u{0}LORE_FENCE_")?
        .strip_suffix('\u{0}')?
        .parse()
        .ok()
}

#[cfg(test)]
fn render_markdown_lines(
    markdown: &str,
    width: usize,
    snippets: Option<&mut SnippetHighlightStore>,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    push_markdown_lines(markdown, width, snippets, None, &mut lines);
    lines
}

fn push_markdown_lines(
    markdown: &str,
    width: usize,
    mut snippets: Option<&mut SnippetHighlightStore>,
    mut search: Option<&mut SearchHighlighter>,
    lines: &mut Vec<Line<'static>>,
) {
    let mut parser = Parser::new_ext(markdown, markdown_parse_options());
    let mut transformed_events = Vec::new();
    let mut blocks: Vec<FencedCodeBlock> = Vec::new();
    let mut blockquote_styles: Vec<Style> = Vec::new();

    while let Some(event) = parser.next() {
        match event {
            Event::Start(Tag::BlockQuote(kind)) => {
                let style = match kind {
                    Some(k) => DefaultStyleSheet.alert(alert_kind_from_blockquote(k)),
                    None => DefaultStyleSheet.blockquote(),
                };
                blockquote_styles.push(style);
                transformed_events.push(Event::Start(Tag::BlockQuote(kind)));
            }
            Event::End(TagEnd::BlockQuote(kind)) => {
                blockquote_styles.pop();
                transformed_events.push(Event::End(TagEnd::BlockQuote(kind)));
            }
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) => {
                let mut content = String::new();
                for inner in parser.by_ref() {
                    match inner {
                        Event::End(TagEnd::CodeBlock) => break,
                        Event::Text(chunk) => content.push_str(&chunk),
                        _ => {}
                    }
                }
                let info_trimmed = info.trim().to_string();
                let lang_token = extract_fence_lang_token(&info_trimmed);
                let idx = blocks.len();
                blocks.push(FencedCodeBlock {
                    info: info_trimmed,
                    lang_token,
                    content,
                    quote_style: blockquote_styles.last().copied(),
                });
                transformed_events.push(Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(
                    CowStr::Borrowed(""),
                ))));
                transformed_events.push(Event::Text(CowStr::Boxed(
                    fence_sentinel(idx).into_boxed_str(),
                )));
                transformed_events.push(Event::End(TagEnd::CodeBlock));
            }
            other => transformed_events.push(other),
        }
    }

    let table_w = u16::try_from(width.max(10)).unwrap_or(u16::MAX);
    let opts = MarkdownOptions::new(LoreMarkdownStyleSheet).table_width(table_w);
    let text = opts.render_events(transformed_events);

    let fence_style = Style::default().fg(Color::DarkGray);
    let lang_style = Style::default().fg(Color::Cyan);

    for line in text.lines {
        if let Some(block_idx) = line
            .spans
            .last()
            .and_then(|s| parse_fence_sentinel(&s.content))
            && let Some(block) = blocks.get(block_idx)
        {
            let raw_prefixes = &line.spans[..line.spans.len() - 1];
            let prefix_spans: Vec<Span<'static>> = raw_prefixes
                .iter()
                .map(|s| {
                    if s.content.as_ref() == ">"
                        && let Some(qs) = block.quote_style
                    {
                        Span::styled(s.content.clone().into_owned(), qs)
                    } else {
                        Span::raw(s.content.clone().into_owned())
                    }
                })
                .collect();
            let quote_only_prefixes: Vec<Span<'static>> = prefix_spans
                .iter()
                .rposition(|s| s.content.as_ref() == ">")
                .map_or_else(Vec::new, |last_q| prefix_spans[..=last_q].to_vec());

            let mut open_spans = prefix_spans.clone();
            open_spans.push(Span::styled("```", fence_style));
            if !block.info.is_empty() {
                open_spans.push(Span::styled(block.info.clone(), lang_style));
            }
            lines.extend(wrap_styled_line(Line::from(open_spans), width));

            if !block.content.is_empty() {
                let code_lines: Vec<Vec<Span<'static>>> = match &block.lang_token {
                    Some(token) => match snippets.as_deref_mut() {
                        Some(store) => store.resolve_lines_for_hint(
                            SyntaxHint::Token(token.clone()),
                            &block.content,
                        ),
                        None => highlight_code_lines_for_hint(
                            &SyntaxHint::Token(token.clone()),
                            &block.content,
                        ),
                    },
                    None => block
                        .content
                        .lines()
                        .map(|l| vec![Span::raw(l.to_string())])
                        .collect(),
                };

                for row_spans in code_lines {
                    if row_spans.iter().all(|s| s.content.is_empty()) {
                        lines.push(Line::from(quote_only_prefixes.clone()));
                    } else {
                        let prefix_char_count: usize =
                            prefix_spans.iter().map(|s| s.content.chars().count()).sum();
                        let mut code_spans =
                            Vec::with_capacity(prefix_spans.len() + row_spans.len());
                        code_spans.extend(prefix_spans.iter().cloned());
                        code_spans.extend(row_spans);
                        let code_line = Line::from(code_spans);
                        if let Some(sh) = search.as_deref_mut()
                            && sh.has_terms()
                        {
                            sh.highlight_and_wrap_line_skip_prefix(
                                code_line,
                                width,
                                prefix_char_count,
                                lines,
                            );
                        } else {
                            lines.extend(wrap_styled_line(code_line, width));
                        }
                    }
                }
            }

            let mut close_spans = prefix_spans;
            close_spans.push(Span::styled("```", fence_style));
            lines.extend(wrap_styled_line(Line::from(close_spans), width));
        } else {
            let owned = owned_line(line);
            if let Some(sh) = search.as_deref_mut()
                && sh.has_terms()
            {
                sh.highlight_and_wrap_line(owned, width, lines);
            } else {
                lines.extend(wrap_styled_line(owned, width));
            }
        }
    }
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
    render_code_ref_card_with_highlighted(
        code_ref,
        width,
        focused,
        stale_badge,
        &highlighted,
        0,
        None,
    )
}

fn render_code_ref_card_with_highlighted(
    code_ref: &CodeRef,
    width: usize,
    focused: bool,
    stale_badge: Option<&str>,
    highlighted: &[Vec<Span<'static>>],
    card_start_row: u16,
    mut search: Option<&mut SearchHighlighter>,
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
        let (mut fitted, used) = clip_spans_to_width(code_spans, code_budget, base_style);
        if let Some(sh) = search.as_deref_mut()
            && sh.has_terms()
        {
            let code_row = card_start_row
                .saturating_add(1)
                .saturating_add(u16::try_from(idx).unwrap_or(u16::MAX));
            fitted = sh.highlight_spans_on_row(fitted, code_row);
        }
        if used < code_budget {
            fitted.push(Span::styled(" ".repeat(code_budget - used), base_style));
        }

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

/// Pre-rendered thread feed with `@ref` card and search match row spans for scroll-into-view.
#[derive(Debug, Clone)]
pub struct RenderedThread {
    pub lines: Vec<Line<'static>>,
    pub ref_spans: Vec<(u16, u16)>,
    pub match_spans: Vec<(u16, u16)>,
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
    mut search: Option<&mut SearchHighlighter>,
) {
    let segments = split_body_segments(body, code_refs);
    for (seg_idx, segment) in segments.into_iter().enumerate() {
        match segment {
            BodySegment::Markdown(md) => {
                if !md.trim().is_empty() {
                    if seg_idx > 0 && !lines.last().is_some_and(|l| l.width() == 0) {
                        lines.push(Line::raw(String::new()));
                    }
                    push_markdown_lines(
                        &md,
                        width,
                        snippets.as_deref_mut(),
                        search.as_deref_mut(),
                        lines,
                    );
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
                            start_row,
                            search.as_deref_mut(),
                        )
                    }
                    None => {
                        let highlighted = highlight_code_lines(&code_ref.path, &code_ref.content);
                        render_code_ref_card_with_highlighted(
                            code_ref,
                            width,
                            focused,
                            stale,
                            &highlighted,
                            start_row,
                            search.as_deref_mut(),
                        )
                    }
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
    build_rendered_thread_with_snippets(
        detail,
        width,
        focused_ref,
        stale_badges,
        now,
        None,
        None,
        None,
        ThreadLayout::Flat,
    )
}

/// Renders a complete `ThreadDetail` with optional search match highlighting and tracking.
#[allow(clippy::too_many_arguments)]
pub fn build_rendered_thread_with_search(
    detail: &ThreadDetail,
    width: u16,
    focused_ref: Option<usize>,
    stale_badges: &HashMap<i64, String>,
    search_query: Option<&str>,
    active_match: Option<usize>,
    now: DateTime<Utc>,
) -> RenderedThread {
    build_rendered_thread_with_snippets(
        detail,
        width,
        focused_ref,
        stale_badges,
        now,
        None,
        search_query,
        active_match,
        ThreadLayout::Flat,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_rendered_thread_with_snippets(
    detail: &ThreadDetail,
    width: u16,
    focused_ref: Option<usize>,
    stale_badges: &HashMap<i64, String>,
    now: DateTime<Utc>,
    mut snippets: Option<&mut SnippetHighlightStore>,
    search_query: Option<&str>,
    active_match: Option<usize>,
    layout: ThreadLayout,
) -> RenderedThread {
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

    let mut lines = Vec::new();
    let mut ref_spans = Vec::new();
    let mut ref_cursor = 0usize;
    let mut search = search_query
        .map(|q| SearchHighlighter::new(q, active_match))
        .filter(SearchHighlighter::has_terms);

    let push_commit_event = |link: &lore_protocol::CommitLink,
                             w: usize,
                             search: &mut Option<SearchHighlighter>,
                             lines: &mut Vec<Line<'static>>| {
        let short = &link.commit_sha[..link.commit_sha.len().min(7)];
        let (action_label, color) = match link.action {
            CommitAction::Fixes => ("fixes", Color::Green),
            CommitAction::Refs => ("refs", Color::Cyan),
        };
        let prefix = "● commit ";
        let raw = Line::from(vec![
            Span::styled(prefix, Style::default().fg(color)),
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
        if let Some(sh) = search.as_mut() {
            sh.highlight_and_wrap_line_skip_prefix(raw, w, prefix.chars().count(), lines);
        } else {
            lines.extend(wrap_styled_line(raw, w));
        }
    };

    match layout {
        ThreadLayout::Flat => {
            let w = usize::from(width.max(20));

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
                search.as_mut(),
            );

            if lines.is_empty() {
                lines.push(Line::from(Span::styled(
                    "(no description)",
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::ITALIC),
                )));
            }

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
                            let author_style = Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD);
                            let author_spans = if let Some(sh) = search.as_mut() {
                                let row = u16::try_from(lines.len()).unwrap_or(u16::MAX);
                                sh.highlight_spans_on_row(
                                    vec![Span::styled(c.comment.author.clone(), author_style)],
                                    row,
                                )
                            } else {
                                vec![Span::styled(c.comment.author.clone(), author_style)]
                            };
                            let mut header_spans = author_spans;
                            header_spans.push(Span::styled(
                                format!("  ·  {rel}"),
                                Style::default().fg(Color::DarkGray),
                            ));
                            lines.push(Line::from(header_spans));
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
                                search.as_mut(),
                            );
                        }
                        Event::Commit(link) => {
                            push_commit_event(link, w, &mut search, &mut lines);
                        }
                    }
                }
            }
        }
        ThreadLayout::Cards => {
            let card_w = usize::from(width.max(6));
            let inner_w = card_w.saturating_sub(4).max(1);

            // Body card
            lines.push(card_top_border(None, card_w));
            let body_start = lines.len();
            push_body_with_refs(
                &mut lines,
                &mut ref_spans,
                &detail.item.body,
                &detail.code_refs,
                inner_w,
                focused_ref,
                stale_badges,
                &mut ref_cursor,
                snippets.as_deref_mut(),
                search.as_mut(),
            );
            if lines.len() == body_start {
                lines.push(Line::from(Span::styled(
                    "(no description)",
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::ITALIC),
                )));
            }
            frame_lines_in_card(&mut lines[body_start..], inner_w);
            lines.push(card_bottom_border(card_w));

            // Replies card
            lines.push(card_top_border(
                Some(&replies_card_title(detail.comments.len())),
                card_w,
            ));
            let replies_start = lines.len();
            if events.is_empty() {
                lines.push(Line::from(Span::styled(
                    "(no replies)",
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::ITALIC),
                )));
            } else {
                let rule = "─".repeat(inner_w);
                for (event_idx, (_, _, _, event)) in events.into_iter().enumerate() {
                    if event_idx > 0 {
                        lines.push(Line::raw(String::new()));
                    }
                    match event {
                        Event::Comment(c) => {
                            if event_idx > 0 {
                                lines.push(Line::from(Span::styled(
                                    rule.clone(),
                                    Style::default().fg(Color::DarkGray),
                                )));
                            }
                            let rel = format_relative_time(&c.comment.created_at, now);
                            let author_style = Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD);
                            let author_spans = if let Some(sh) = search.as_mut() {
                                let row = u16::try_from(lines.len()).unwrap_or(u16::MAX);
                                sh.highlight_spans_on_row(
                                    vec![Span::styled(c.comment.author.clone(), author_style)],
                                    row,
                                )
                            } else {
                                vec![Span::styled(c.comment.author.clone(), author_style)]
                            };
                            let mut header_spans = author_spans;
                            header_spans.push(Span::styled(
                                format!("  ·  {rel}"),
                                Style::default().fg(Color::DarkGray),
                            ));
                            lines.push(Line::from(header_spans));
                            push_body_with_refs(
                                &mut lines,
                                &mut ref_spans,
                                &c.comment.body,
                                &c.code_refs,
                                inner_w,
                                focused_ref,
                                stale_badges,
                                &mut ref_cursor,
                                snippets.as_deref_mut(),
                                search.as_mut(),
                            );
                        }
                        Event::Commit(link) => {
                            push_commit_event(link, inner_w, &mut search, &mut lines);
                        }
                    }
                }
            }
            frame_lines_in_card(&mut lines[replies_start..], inner_w);
            lines.push(card_bottom_border(card_w));
        }
    }

    RenderedThread {
        lines,
        ref_spans,
        match_spans: search.map_or_else(Vec::new, SearchHighlighter::into_match_spans),
    }
}

fn hash_code_ref(r: &CodeRef, hasher: &mut DefaultHasher) {
    r.id.hash(hasher);
    r.ref_key.hash(hasher);
    r.commit_sha.hash(hasher);
    r.path.hash(hasher);
    r.start_line.hash(hasher);
    r.end_line.hash(hasher);
    r.highlight_line.hash(hasher);
    r.content.hash(hasher);
}

fn thread_content_hash(detail: &ThreadDetail) -> u64 {
    let mut hasher = DefaultHasher::new();
    detail.item.body.hash(&mut hasher);
    detail.code_refs.len().hash(&mut hasher);
    for r in &detail.code_refs {
        hash_code_ref(r, &mut hasher);
    }
    detail.comments.len().hash(&mut hasher);
    for c in &detail.comments {
        c.comment.id.hash(&mut hasher);
        c.comment.author.hash(&mut hasher);
        c.comment.body.hash(&mut hasher);
        c.comment.created_at.hash(&mut hasher);
        c.comment.updated_at.hash(&mut hasher);
        c.code_refs.len().hash(&mut hasher);
        for r in &c.code_refs {
            hash_code_ref(r, &mut hasher);
        }
    }
    detail.commit_links.len().hash(&mut hasher);
    for link in &detail.commit_links {
        link.id.hash(&mut hasher);
        link.commit_sha.hash(&mut hasher);
        link.author.hash(&mut hasher);
        link.summary.hash(&mut hasher);
        link.action.as_str().hash(&mut hasher);
        link.created_at.hash(&mut hasher);
    }
    hasher.finish()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CacheKey {
    item_id: i64,
    updated_at: String,
    comment_count: usize,
    commit_link_count: usize,
    content_hash: u64,
    focused_ref: Option<usize>,
    stale_rev: u64,
    highlight_rev: u64,
    search_query: Option<String>,
    active_match: Option<usize>,
    width: u16,
    viewport_height: u16,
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
        Self::with_background_highlighter_and_wake(None)
    }

    /// Creates a cache backed by a background `syntect` worker that invokes `wake` whenever
    /// a highlighted snippet becomes ready.
    pub fn with_background_highlighter_and_wake(wake: Option<Arc<dyn Fn() + Send + Sync>>) -> Self {
        Self {
            thread_key: None,
            thread_val: None,
            preview_key: None,
            preview_val: None,
            snippets: SnippetHighlightStore::with_background_highlighter(wake),
        }
    }

    /// Drains completed background syntax-highlight results without blocking.
    /// Returns `true` if any snippet cache entry was updated.
    pub fn poll_highlights(&mut self) -> bool {
        self.snippets.poll()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn get_or_render_thread(
        &mut self,
        detail: &ThreadDetail,
        width: u16,
        viewport_height: u16,
        focused_ref: Option<usize>,
        stale_badges: &HashMap<i64, String>,
        stale_rev: u64,
        search_query: Option<&str>,
        active_match: Option<usize>,
        now: DateTime<Utc>,
    ) -> &RenderedThread {
        let normalized_query = search_query.filter(|q| !q.trim().is_empty());
        let normalized_active = normalized_query.and(active_match);
        let key = CacheKey {
            item_id: detail.item.id,
            updated_at: detail.item.updated_at.clone(),
            comment_count: detail.comments.len(),
            commit_link_count: detail.commit_links.len(),
            content_hash: thread_content_hash(detail),
            focused_ref,
            stale_rev,
            highlight_rev: self.snippets.rev,
            search_query: normalized_query.map(str::to_string),
            active_match: normalized_active,
            width,
            viewport_height,
        };
        if self.thread_key.as_ref() != Some(&key) || self.thread_val.is_none() {
            let mut rendered = build_rendered_thread_with_snippets(
                detail,
                width,
                focused_ref,
                stale_badges,
                now,
                Some(&mut self.snippets),
                normalized_query,
                normalized_active,
                ThreadLayout::Cards,
            );
            if rendered.lines.len() > usize::from(viewport_height) && width > 1 {
                rendered = build_rendered_thread_with_snippets(
                    detail,
                    width - 1,
                    focused_ref,
                    stale_badges,
                    now,
                    Some(&mut self.snippets),
                    normalized_query,
                    normalized_active,
                    ThreadLayout::Cards,
                );
            }
            self.thread_val = Some(rendered);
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
        search_query: Option<&str>,
        now: DateTime<Utc>,
    ) -> &RenderedThread {
        let normalized_query = search_query.filter(|q| !q.trim().is_empty());
        let key = CacheKey {
            item_id: detail.item.id,
            updated_at: detail.item.updated_at.clone(),
            comment_count: detail.comments.len(),
            commit_link_count: detail.commit_links.len(),
            content_hash: thread_content_hash(detail),
            focused_ref: None,
            stale_rev,
            highlight_rev: self.snippets.rev,
            search_query: normalized_query.map(str::to_string),
            active_match: None,
            width,
            viewport_height: 0,
        };
        if self.preview_key.as_ref() != Some(&key) || self.preview_val.is_none() {
            self.preview_val = Some(build_rendered_thread_with_snippets(
                detail,
                width,
                None,
                stale_badges,
                now,
                Some(&mut self.snippets),
                normalized_query,
                None,
                ThreadLayout::Flat,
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
            let rendered = cache.get_or_render_thread(
                &detail,
                72,
                100,
                Some(0),
                &HashMap::new(),
                0,
                None,
                None,
                now,
            );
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

        let rendered = cache.get_or_render_thread(
            &detail,
            72,
            100,
            Some(0),
            &HashMap::new(),
            0,
            None,
            None,
            now,
        );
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

        sync_cache.get_or_render_thread(
            &detail,
            72,
            100,
            None,
            &HashMap::new(),
            0,
            None,
            None,
            now,
        );
        sync_cache.get_or_render_thread(
            &detail,
            90,
            100,
            Some(0),
            &HashMap::new(),
            1,
            None,
            None,
            now,
        );
        sync_cache.get_or_render_preview(&detail, 60, &HashMap::new(), 2, None, now);

        assert_eq!(sync_cache.snippets.cache.len(), 1);
        assert_eq!(sync_cache.snippets.order.len(), 1);

        let mut async_cache = ThreadRenderCache::with_background_highlighter();
        async_cache.get_or_render_thread(
            &detail,
            72,
            100,
            None,
            &HashMap::new(),
            0,
            None,
            None,
            now,
        );
        async_cache.get_or_render_thread(
            &detail,
            90,
            100,
            Some(0),
            &HashMap::new(),
            1,
            None,
            None,
            now,
        );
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
        let mut worker = HighlightWorker::spawn(None);
        let key = HighlightKey::new("src/x.rs", "fn x() {}");
        worker.send(HighlightRequest::Highlight {
            key: key.clone(),
            hint: SyntaxHint::Path("src/x.rs".to_string()),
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

    #[test]
    fn render_cache_invalidates_on_comment_and_body_edits_with_same_timestamp() {
        let now = DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut detail = ThreadDetail {
            item: Item {
                id: 7,
                repo: "billing".into(),
                kind: ItemKind::Issue,
                status: ItemStatus::Open,
                pinned: false,
                title: "Cache key test".into(),
                body: "Initial body v1".into(),
                author: "alice".into(),
                branch: None,
                commit_sha: None,
                created_at: "2026-12-25T10:00:00Z".into(),
                updated_at: "2026-12-25T10:30:00Z".into(),
            },
            tags: vec![],
            code_refs: vec![],
            comments: vec![CommentDetail {
                comment: Comment {
                    id: 1,
                    item_id: 7,
                    author: "bob".into(),
                    body: "Initial reply v1".into(),
                    created_at: "2026-12-25T10:30:00Z".into(),
                    updated_at: "2026-12-25T10:30:00Z".into(),
                },
                code_refs: vec![],
            }],
            commit_links: vec![],
        };

        let mut cache = ThreadRenderCache::default();
        let badges = HashMap::new();

        let render_text = |lines: &[Line<'static>]| {
            lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };

        let t1 = render_text(
            &cache
                .get_or_render_thread(&detail, 72, 100, None, &badges, 0, None, None, now)
                .lines,
        );
        let p1 = render_text(
            &cache
                .get_or_render_preview(&detail, 72, &badges, 0, None, now)
                .lines,
        );
        assert!(t1.contains("Initial body v1"));
        assert!(t1.contains("Initial reply v1"));
        assert!(p1.contains("Initial body v1"));
        assert!(p1.contains("Initial reply v1"));

        // Mutate comment body while keeping item.updated_at and comments.len() identical.
        detail.comments[0].comment.body = "Edited reply v2".into();
        let t2 = render_text(
            &cache
                .get_or_render_thread(&detail, 72, 100, None, &badges, 0, None, None, now)
                .lines,
        );
        let p2 = render_text(
            &cache
                .get_or_render_preview(&detail, 72, &badges, 0, None, now)
                .lines,
        );
        assert!(t2.contains("Edited reply v2"));
        assert!(!t2.contains("Initial reply v1"));
        assert!(p2.contains("Edited reply v2"));
        assert!(!p2.contains("Initial reply v1"));

        // Mutate item body while keeping item.updated_at and comments.len() identical.
        detail.item.body = "Edited body v2".into();
        let t3 = render_text(
            &cache
                .get_or_render_thread(&detail, 72, 100, None, &badges, 0, None, None, now)
                .lines,
        );
        let p3 = render_text(
            &cache
                .get_or_render_preview(&detail, 72, &badges, 0, None, now)
                .lines,
        );
        assert!(t3.contains("Edited body v2"));
        assert!(!t3.contains("Initial body v1"));
        assert!(p3.contains("Edited body v2"));
        assert!(!p3.contains("Initial body v1"));
    }

    fn has_rgb_fg(line: &Line<'_>) -> bool {
        line.spans
            .iter()
            .any(|s| matches!(s.style.fg, Some(Color::Rgb(_, _, _))))
    }

    #[test]
    fn fenced_code_blocks_highlight_common_languages_with_muted_fences() {
        let cases = [
            ("rust", "pub fn retry(attempt: u32) -> bool { attempt < 6 }"),
            ("sql", "SELECT repo, count(*) FROM items GROUP BY repo;"),
            ("diff", "- const OLD: u64 = 1;\n+ const NEW: u64 = 2;"),
            ("yaml", "title: example\nkind: issue"),
        ];

        for (lang, code) in cases {
            let md = format!("Intro\n\n```{lang}\n{code}\n```\n\nAfter");
            let lines = render_markdown_lines(&md, 80, None);

            let open_line = lines
                .iter()
                .find(|l| l.to_string() == format!("```{lang}"))
                .unwrap_or_else(|| panic!("opening fence missing for {lang}: {lines:?}"));
            assert_eq!(open_line.spans[0].content, "```");
            assert_eq!(open_line.spans[0].style.fg, Some(Color::DarkGray));
            assert_eq!(open_line.spans[1].content, lang);
            assert_eq!(open_line.spans[1].style.fg, Some(Color::Cyan));

            let close_line = lines
                .iter()
                .find(|l| l.to_string() == "```")
                .unwrap_or_else(|| panic!("closing fence missing for {lang}: {lines:?}"));
            assert_eq!(close_line.spans[0].style.fg, Some(Color::DarkGray));

            let first_code_text = code.lines().next().unwrap();
            let code_line = lines
                .iter()
                .find(|l| l.to_string() == first_code_text)
                .unwrap_or_else(|| panic!("code line missing for {lang}: {lines:?}"));
            assert!(
                has_rgb_fg(code_line),
                "expected RGB syntax highlighting for {lang}: {code_line:?}"
            );
            assert!(
                code_line
                    .spans
                    .iter()
                    .all(|s| s.style.bg != Some(Color::Black)),
                "did not expect Color::Black background on {lang} code line: {code_line:?}"
            );

            let after_line = lines
                .iter()
                .find(|l| l.to_string() == "After")
                .expect("trailing paragraph missing");
            assert!(
                after_line
                    .spans
                    .iter()
                    .all(|s| s.style.bg != Some(Color::Black)),
                "on_black() leaked onto trailing paragraph for {lang}: {after_line:?}"
            );
        }
    }

    #[test]
    fn fenced_code_info_attributes_and_tilde_fences_highlight() {
        let md = "\
```rust,no_run
fn a() {}
```

```Rust title=\"demo.rs\"
fn b() {}
```

```.rs
fn c() {}
```

~~~rust
fn d() {}
~~~";
        let lines = render_markdown_lines(md, 80, None);
        for snippet in ["fn a() {}", "fn b() {}", "fn c() {}", "fn d() {}"] {
            let line = lines
                .iter()
                .find(|l| l.to_string() == snippet)
                .unwrap_or_else(|| panic!("missing line {snippet}"));
            assert!(
                has_rgb_fg(line),
                "expected syntax highlighting for {snippet}: {line:?}"
            );
        }
        assert!(
            lines
                .iter()
                .any(|l| l.to_string() == "```Rust title=\"demo.rs\"")
        );
        assert!(lines.iter().any(|l| l.to_string() == "```rust,no_run"));
    }

    #[test]
    fn unlabeled_plain_unknown_and_empty_fences_behave_cleanly() {
        let mut store = SnippetHighlightStore::default();

        let md_plain = "\
```
plain unlabeled
```

```text
explicit plain text
```

```rust
```";
        let lines = render_markdown_lines(md_plain, 80, Some(&mut store));
        assert_eq!(
            store.cache.len(),
            0,
            "unlabeled, plain-text, and empty fenced blocks must not enter highlight cache"
        );
        assert!(lines.iter().any(|l| l.to_string() == "plain unlabeled"));
        assert!(lines.iter().any(|l| l.to_string() == "explicit plain text"));
        assert!(lines.iter().any(|l| l.to_string() == "```rust"));

        let md_unknown = "```notalang\nhello world\n```";
        let unknown_lines = render_markdown_lines(md_unknown, 80, Some(&mut store));
        let hello_line = unknown_lines
            .iter()
            .find(|l| l.to_string() == "hello world")
            .expect("unknown lang line present");
        assert!(
            hello_line
                .spans
                .iter()
                .all(|s| s.style.bg != Some(Color::Black))
        );
    }

    #[test]
    fn fenced_code_preserves_multiline_syntax_state_across_blank_lines() {
        let md = "```rust\n/* first\n\nlast */\n```";
        let lines = render_markdown_lines(md, 80, None);
        let first = lines
            .iter()
            .find(|l| l.to_string() == "/* first")
            .expect("first comment line");
        let last = lines
            .iter()
            .find(|l| l.to_string() == "last */")
            .expect("last comment line");
        let first_fg = first.spans[0].style.fg;
        let last_fg = last.spans[0].style.fg;
        assert!(matches!(first_fg, Some(Color::Rgb(_, _, _))));
        assert_eq!(
            first_fg, last_fg,
            "expected comment color to persist across blank line: first={first:?} last={last:?}"
        );
    }

    #[test]
    fn fenced_code_inside_blockquote_ordered_list_and_ref_links() {
        let quote_md = "> ```rust\n> let x = 1;\n> ```";
        let quote_lines = render_markdown_lines(quote_md, 80, None);
        assert_eq!(quote_lines.len(), 3, "{quote_lines:?}");
        for line in &quote_lines {
            assert_eq!(line.spans[0].content, ">");
            assert_eq!(line.spans[0].style.fg, Some(Color::Green));
        }
        assert!(has_rgb_fg(&quote_lines[1]));

        let list_md = "1. First\n\n   ```rust\n   let y = 2;\n   ```\n\n2. Second";
        let list_lines = render_markdown_lines(list_md, 80, None);
        let code_line = list_lines
            .iter()
            .find(|l| l.to_string().contains("let y = 2;"))
            .expect("list code line");
        assert!(code_line.to_string().starts_with("   let y = 2;"));
        assert!(has_rgb_fg(code_line));
        assert!(
            list_lines.iter().any(|l| l.to_string() == "2. Second"),
            "ordered list numbering must stay at 2.: {list_lines:?}"
        );

        let ref_link_md = "Read [guide][docs].\n\n```rust\nlet z = 3;\n```\n\n[docs]: /guide";
        let ref_lines = render_markdown_lines(ref_link_md, 80, None);
        assert!(
            ref_lines
                .iter()
                .any(|l| l.to_string().contains("guide (/guide)")),
            "reference link after fenced code block must still resolve: {ref_lines:?}"
        );
    }

    #[test]
    fn ref_directive_inside_fenced_block_stays_literal() {
        let now = DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let detail = ThreadDetail {
            item: Item {
                id: 55,
                repo: "billing".into(),
                kind: ItemKind::Issue,
                status: ItemStatus::Open,
                pinned: false,
                title: "Literal fenced ref".into(),
                body: "Example:\n\n```markdown\n@ref src/main.rs:11\n```\n\nReal:\n\n@ref src/main.rs:11".into(),
                author: "alice".into(),
                branch: None,
                commit_sha: None,
                created_at: "2026-12-25T10:00:00Z".into(),
                updated_at: "2026-12-25T11:00:00Z".into(),
            },
            tags: vec![],
            code_refs: vec![sample_ref("src/main.rs:11", "src/main.rs", Some(11))],
            comments: vec![],
            commit_links: vec![],
        };

        let rendered = build_rendered_thread(&detail, 80, None, &HashMap::new(), now);
        assert_eq!(rendered.ref_spans.len(), 1);
        let text = rendered
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("@ref src/main.rs:11"));
        assert!(text.contains("```markdown"));
    }

    #[test]
    fn async_highlight_upgrades_fenced_markdown_code_blocks_and_deduplicates() {
        let now = DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let detail = ThreadDetail {
            item: Item {
                id: 101,
                repo: "billing".into(),
                kind: ItemKind::Issue,
                status: ItemStatus::Open,
                pinned: false,
                title: "Async fenced code".into(),
                body: "```rust\npub fn compute(x: u32) -> u32 {\n    x + 1\n}\n```".into(),
                author: "alice".into(),
                branch: None,
                commit_sha: None,
                created_at: "2026-12-25T10:00:00Z".into(),
                updated_at: "2026-12-25T11:00:00Z".into(),
            },
            tags: vec![],
            code_refs: vec![],
            comments: vec![],
            commit_links: vec![],
        };

        let mut cache = ThreadRenderCache::with_background_highlighter();
        let initial_len = {
            let rendered = cache.get_or_render_thread(
                &detail,
                72,
                100,
                None,
                &HashMap::new(),
                0,
                None,
                None,
                now,
            );
            let fn_line = rendered
                .lines
                .iter()
                .find(|l| l.to_string().contains("pub fn compute"))
                .expect("initial plain code line present");
            assert!(
                !has_rgb_fg(fn_line),
                "expected plain immediate render before worker completes: {fn_line:?}"
            );
            rendered.lines.len()
        };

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

        let rendered =
            cache.get_or_render_thread(&detail, 72, 100, None, &HashMap::new(), 0, None, None, now);
        assert_eq!(rendered.lines.len(), initial_len);
        let fn_line = rendered
            .lines
            .iter()
            .find(|l| l.to_string().contains("pub fn compute"))
            .expect("upgraded code line present");
        assert!(
            has_rgb_fg(fn_line),
            "expected syntect RGB styles after upgrade: {fn_line:?}"
        );

        // Width/focus/preview re-renders reuse the single cached entry.
        cache.get_or_render_thread(
            &detail,
            90,
            100,
            Some(0),
            &HashMap::new(),
            1,
            None,
            None,
            now,
        );
        cache.get_or_render_preview(&detail, 60, &HashMap::new(), 2, None, now);
        assert_eq!(cache.snippets.cache.len(), 1);
    }

    #[test]
    fn search_highlights_body_fenced_code_refs_authors_and_commits_cleanly() {
        let now = DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let detail = ThreadDetail {
            item: Item {
                id: 77,
                repo: "billing".into(),
                kind: ItemKind::Issue,
                status: ItemStatus::Open,
                pinned: false,
                title: "Search test".into(),
                body: "Intro needle text.\n\n```rust\nlet needle = 1;\n```\n\n@ref src/main.rs:11"
                    .into(),
                author: "alice".into(),
                branch: None,
                commit_sha: None,
                created_at: "2026-12-25T10:00:00Z".into(),
                updated_at: "2026-12-25T11:00:00Z".into(),
            },
            tags: vec![],
            code_refs: vec![CodeRef {
                id: 1,
                item_id: 77,
                comment_id: None,
                ref_key: "src/main.rs:11".into(),
                commit_sha: "9f4a21c01234567890abcdef".into(),
                path: "src/main.rs".into(),
                start_line: 10,
                end_line: 12,
                highlight_line: Some(11),
                content: "fn run() {\n    let needle = 42;\n}".into(),
            }],
            comments: vec![CommentDetail {
                comment: Comment {
                    id: 1,
                    item_id: 77,
                    author: "needle_bot".into(),
                    body: "Reply ok".into(),
                    created_at: "2026-12-25T10:30:00Z".into(),
                    updated_at: "2026-12-25T10:30:00Z".into(),
                },
                code_refs: vec![],
            }],
            commit_links: vec![CommitLink {
                id: 1,
                item_id: 77,
                repo: "billing".into(),
                commit_sha: "abcdef0123456789".into(),
                author: "carol".into(),
                summary: "Fix needle bug".into(),
                action: CommitAction::Fixes,
                created_at: "2026-12-25T10:45:00Z".into(),
            }],
        };

        let rendered = build_rendered_thread_with_search(
            &detail,
            72,
            None,
            &HashMap::new(),
            Some("needle"),
            Some(2),
            now,
        );
        // 1: body prose, 2: fenced code, 3: @ref card line, 4: comment author, 5: commit summary
        assert_eq!(
            rendered.match_spans.len(),
            5,
            "spans={:?}",
            rendered.match_spans
        );

        // Check active match (index 2 -> @ref card line) has orange bg while borders/line numbers do not.
        let (ref_row, _) = rendered.match_spans[2];
        let ref_line = &rendered.lines[usize::from(ref_row)];
        assert!(
            ref_line
                .spans
                .iter()
                .any(|s| s.content.contains("needle")
                    && s.style.bg == Some(Color::Rgb(255, 150, 50))),
            "expected active orange highlight on @ref line: {ref_line:?}"
        );
        assert_eq!(
            ref_line.spans[0].style.bg, None,
            "@ref border must not be highlighted"
        );
        assert!(
            ref_line.spans[1].style.bg != Some(Color::Rgb(255, 150, 50)),
            "@ref line number must not receive search highlight"
        );

        // Comment timestamp must not be highlighted even when searching "ago".
        let ago_rendered = build_rendered_thread_with_search(
            &detail,
            72,
            None,
            &HashMap::new(),
            Some("ago"),
            Some(0),
            now,
        );
        assert!(
            ago_rendered.match_spans.is_empty(),
            "relative timestamp must not match: {:?}",
            ago_rendered.match_spans
        );

        // Searching "commit" must not match the synthetic "● commit " prefix.
        let commit_rendered = build_rendered_thread_with_search(
            &detail,
            72,
            None,
            &HashMap::new(),
            Some("commit"),
            Some(0),
            now,
        );
        assert!(
            commit_rendered.match_spans.is_empty(),
            "synthetic commit prefix must not match: {:?}",
            commit_rendered.match_spans
        );
    }

    #[test]
    fn cards_layout_frames_body_and_replies_with_exact_widths_and_spans() {
        let now = DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let base_item = |body: &str| Item {
            id: 7,
            repo: "billing".into(),
            kind: ItemKind::Issue,
            status: ItemStatus::Open,
            pinned: false,
            title: "Cards layout".into(),
            body: body.into(),
            author: "alice".into(),
            branch: None,
            commit_sha: None,
            created_at: "2026-12-25T10:00:00Z".into(),
            updated_at: "2026-12-25T11:00:00Z".into(),
        };
        let make_comment = |id: i64, author: &str, body: &str, ts: &str| CommentDetail {
            comment: Comment {
                id,
                item_id: 7,
                author: author.into(),
                body: body.into(),
                created_at: ts.into(),
                updated_at: ts.into(),
            },
            code_refs: vec![],
        };
        let make_commit = || CommitLink {
            id: 99,
            item_id: 7,
            repo: "billing".into(),
            commit_sha: "abcdef0123456789".into(),
            author: "carol".into(),
            summary: "Fixes #7".into(),
            action: CommitAction::Fixes,
            created_at: "2026-12-25T10:45:00Z".into(),
        };

        // 0 replies, empty body.
        let empty = ThreadDetail {
            item: base_item(""),
            tags: vec![],
            code_refs: vec![],
            comments: vec![],
            commit_links: vec![],
        };
        let r0 = build_rendered_thread_with_snippets(
            &empty,
            60,
            None,
            &HashMap::new(),
            now,
            None,
            None,
            None,
            ThreadLayout::Cards,
        );
        assert_eq!(r0.lines.len(), 6);
        assert_eq!(r0.lines[0].to_string(), format!("╭{}╮", "─".repeat(58)));
        assert_eq!(r0.lines[0].spans[0].style.fg, Some(Color::DarkGray));
        assert!(r0.lines[1].to_string().contains("(no description)"));
        assert!(r0.lines[2].to_string().starts_with('╰'));
        assert!(r0.lines[3].to_string().starts_with("╭ 0 replies "));
        assert_eq!(r0.lines[3].spans[0].style.fg, Some(Color::DarkGray));
        assert_eq!(r0.lines[3].spans[1].style.fg, Some(Color::Gray));
        assert!(
            !r0.lines[3].spans[1]
                .style
                .add_modifier
                .contains(Modifier::BOLD)
        );
        assert!(r0.lines[4].to_string().contains("(no replies)"));
        assert!(r0.lines[5].to_string().starts_with('╰'));
        for line in &r0.lines {
            assert_eq!(line.width(), 60, "line={:?}", line.to_string());
        }

        // 0 replies with commit link: heading is "0 replies" and commit link renders without "(no replies)".
        let commit_only = ThreadDetail {
            item: base_item("Body text"),
            tags: vec![],
            code_refs: vec![],
            comments: vec![],
            commit_links: vec![make_commit()],
        };
        let rc = build_rendered_thread_with_snippets(
            &commit_only,
            60,
            None,
            &HashMap::new(),
            now,
            None,
            None,
            None,
            ThreadLayout::Cards,
        );
        let rc_text: Vec<String> = rc.lines.iter().map(ToString::to_string).collect();
        assert!(rc_text.iter().any(|l| l.starts_with("╭ 0 replies ")));
        assert!(rc_text.iter().any(|l| l.contains("abcdef0")));
        assert!(!rc_text.iter().any(|l| l.contains("(no replies)")));
        for line in &rc.lines {
            assert_eq!(line.width(), 60, "line={:?}", line.to_string());
        }

        // 1 reply heading.
        let one = ThreadDetail {
            item: base_item("Hello"),
            tags: vec![],
            code_refs: vec![],
            comments: vec![make_comment(1, "bob", "First", "2026-12-25T10:30:00Z")],
            commit_links: vec![],
        };
        let r1 = build_rendered_thread_with_snippets(
            &one,
            60,
            None,
            &HashMap::new(),
            now,
            None,
            None,
            None,
            ThreadLayout::Cards,
        );
        assert!(
            r1.lines
                .iter()
                .any(|l| l.to_string().starts_with("╭ 1 reply "))
        );

        // 2 replies with @ref card, wrapped prose, divider check, and search exclusion on borders/titles.
        let two = ThreadDetail {
            item: base_item(
                "This Body line mentions replies and wraps cleanly across multiple rows when narrow.\n\n@ref src/main.rs:11",
            ),
            tags: vec![],
            code_refs: vec![sample_ref("src/main.rs:11", "src/main.rs", Some(11))],
            comments: vec![
                make_comment(1, "bob", "First reply text.", "2026-12-25T10:30:00Z"),
                make_comment(2, "carol", "Second reply text.", "2026-12-25T10:40:00Z"),
            ],
            commit_links: vec![],
        };
        let r2 = build_rendered_thread_with_snippets(
            &two,
            56,
            Some(0),
            &HashMap::new(),
            now,
            None,
            Some("replies"),
            Some(0),
            ThreadLayout::Cards,
        );
        let texts: Vec<String> = r2.lines.iter().map(ToString::to_string).collect();
        for line in &r2.lines {
            assert_eq!(line.width(), 56, "line={:?}", line.to_string());
        }
        let replies_top = texts
            .iter()
            .position(|l| l.starts_with("╭ 2 replies "))
            .expect("2 replies top border");
        // No divider before the first reply.
        assert!(
            texts[replies_top + 1].contains("bob"),
            "first reply should immediately follow top border, got {:?}",
            texts[replies_top + 1]
        );
        // Divider between first and second reply spans inner_w = 52.
        let expected_divider = format!("│ {} │", "─".repeat(52));
        let div_pos = texts[replies_top..]
            .iter()
            .position(|l| l == &expected_divider)
            .map(|i| replies_top + i)
            .expect("inter-reply divider");
        assert!(texts[div_pos + 1].contains("carol"));

        // ref_spans points to the exact nested @ref box rows.
        assert_eq!(r2.ref_spans.len(), 1);
        let (rs, re) = r2.ref_spans[0];
        assert!(texts[usize::from(rs)].contains("┌─"));
        assert!(texts[usize::from(re)].contains("└─"));

        // Searching "replies" matches the body prose once, NOT the " 2 replies " card title.
        assert_eq!(r2.match_spans.len(), 1, "spans={:?}", r2.match_spans);
        assert!(r2.match_spans[0].0 < u16::try_from(replies_top).unwrap());
        assert!(
            r2.lines[replies_top]
                .spans
                .iter()
                .all(|s| s.style.bg.is_none())
        );
    }

    #[test]
    fn markdown_tables_render_within_card_width_narrow_and_wide() {
        let now = DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let body = "\
### Observed Latency

| Mode | Writers | p50 (ms) | p95 (ms) | p99 (ms) | Busy Retries |
| :--- | ---: | ---: | ---: | ---: | ---: |
| Passive | 4 | 1.8 | 4.9 | 6.4 | 0 |
| Full | 8 | 5.1 | 14.3 | 22.8 | 3 |
| Restart | 8 | 9.6 | 24.0 | 41.2 | 7 |";
        let detail = ThreadDetail {
            item: Item {
                id: 10,
                repo: "billing".into(),
                kind: ItemKind::Issue,
                status: ItemStatus::Open,
                pinned: false,
                title: "Table test".into(),
                body: body.into(),
                author: "alice".into(),
                branch: None,
                commit_sha: None,
                created_at: "2026-12-25T10:00:00Z".into(),
                updated_at: "2026-12-25T10:00:00Z".into(),
            },
            tags: vec![],
            code_refs: vec![],
            comments: vec![],
            commit_links: vec![],
        };

        for width in [80u16, 140u16] {
            let rendered = build_rendered_thread_with_snippets(
                &detail,
                width,
                None,
                &HashMap::new(),
                now,
                None,
                None,
                None,
                ThreadLayout::Cards,
            );
            let texts: Vec<String> = rendered.lines.iter().map(ToString::to_string).collect();
            let joined = texts.join("\n");
            for needle in ["Mode", "Writers", "Passive", "Full", "Restart", "41.2"] {
                assert!(
                    joined.contains(needle),
                    "missing table cell {needle:?} at width {width}:\n{joined}"
                );
            }
            for line in &rendered.lines {
                assert_eq!(
                    line.width(),
                    usize::from(width),
                    "width {width} mismatch for line={:?}",
                    line.to_string()
                );
                let s = line.to_string();
                if !s.starts_with('╭') && !s.starts_with('╰') {
                    assert!(
                        s.starts_with("│ ") && s.ends_with(" │"),
                        "card border damaged at width {width}: {s:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn markdown_gfm_alerts_render_all_five_kinds() {
        let cases = [
            ("NOTE", "Note body", Color::Blue),
            ("TIP", "Tip body", Color::Green),
            ("IMPORTANT", "Important body", Color::Magenta),
            ("WARNING", "Warning body", Color::Yellow),
            ("CAUTION", "Caution body", Color::Red),
        ];

        for (tag, body, expected_fg) in cases {
            let md = format!("> [!{tag}]\n> {body}");
            let lines = render_markdown_lines(&md, 80, None);
            let joined: String = lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                joined.contains(body),
                "missing alert body {body:?} for {tag}:\n{joined}"
            );
            let body_line = lines
                .iter()
                .find(|l| l.to_string().contains(body))
                .expect("alert body line");
            assert!(
                body_line.spans.iter().any(|s| {
                    s.content.contains('>')
                        && body_line.style.patch(s.style).fg == Some(expected_fg)
                }),
                "expected {tag} quote prefix fg {expected_fg:?}, got: {body_line:?}"
            );
        }

        // Fenced code block inside a WARNING alert retains yellow quote prefix and RGB code colors.
        let alert_code = "> [!WARNING]\n> Check this:\n>\n> ```rust\n> let x = 42;\n> ```";
        let lines = render_markdown_lines(alert_code, 80, None);
        let code_line = lines
            .iter()
            .find(|l| l.to_string().contains("let x = 42;"))
            .expect("fenced code line inside warning alert");
        assert!(
            code_line
                .spans
                .iter()
                .any(|s| s.content.as_ref() == ">" && s.style.fg == Some(Color::Yellow)),
            "expected yellow '>' prefix on fenced code line inside warning alert: {code_line:?}"
        );
        assert!(
            has_rgb_fg(code_line),
            "expected RGB syntax highlighting inside warning alert: {code_line:?}"
        );
    }

    #[test]
    fn markdown_task_lists_strikethrough_nested_blockquotes_and_long_urls() {
        let now = DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let long_url = format!(
            "https://example.invalid/very/long/path/{}",
            "segment-".repeat(12)
        );
        assert!(long_url.len() >= 120);
        let body = format!(
            "\
- [x] Done task
- [ ] Pending task

Some ~~removed~~ text.

> Outer quote
>> Inner quote

{long_url}"
        );
        let detail = ThreadDetail {
            item: Item {
                id: 11,
                repo: "billing".into(),
                kind: ItemKind::Issue,
                status: ItemStatus::Open,
                pinned: false,
                title: "Markdown extras".into(),
                body,
                author: "alice".into(),
                branch: None,
                commit_sha: None,
                created_at: "2026-12-25T10:00:00Z".into(),
                updated_at: "2026-12-25T10:00:00Z".into(),
            },
            tags: vec![],
            code_refs: vec![],
            comments: vec![],
            commit_links: vec![],
        };

        let rendered = build_rendered_thread_with_snippets(
            &detail,
            56,
            None,
            &HashMap::new(),
            now,
            None,
            None,
            None,
            ThreadLayout::Cards,
        );
        let texts: Vec<String> = rendered.lines.iter().map(ToString::to_string).collect();
        let joined = texts.join("\n");

        assert!(
            joined.contains("[x] Done task"),
            "missing checked task:\n{joined}"
        );
        assert!(
            joined.contains("[ ] Pending task"),
            "missing unchecked task:\n{joined}"
        );
        assert!(joined.contains("Outer quote"));
        assert!(joined.contains("Inner quote"));
        let nested_line = rendered
            .lines
            .iter()
            .find(|l| l.to_string().contains("Inner quote"))
            .expect("nested blockquote line");
        assert!(
            nested_line.to_string().matches('>').count() >= 2,
            "expected nested '>' markers: {nested_line:?}"
        );

        let strike_line = rendered
            .lines
            .iter()
            .find(|l| l.to_string().contains("removed"))
            .expect("strikethrough line");
        assert!(
            strike_line
                .spans
                .iter()
                .any(|s| s.content.contains("removed")
                    && s.style.add_modifier.contains(Modifier::CROSSED_OUT)),
            "expected CROSSED_OUT modifier on 'removed': {strike_line:?}"
        );

        let url_rows: Vec<&Line<'_>> = rendered
            .lines
            .iter()
            .filter(|l| {
                let s = l.to_string();
                s.contains("https://example.invalid") || s.contains("segment-")
            })
            .collect();
        assert!(
            url_rows.len() >= 2,
            "expected long URL to wrap across multiple rows: {url_rows:?}"
        );

        for line in &rendered.lines {
            assert_eq!(line.width(), 56, "line={:?}", line.to_string());
            let s = line.to_string();
            if !s.starts_with('╭') && !s.starts_with('╰') {
                assert!(
                    s.starts_with("│ ") && s.ends_with(" │"),
                    "card border damaged: {s:?}"
                );
            }
        }
    }

    #[test]
    fn commit_links_render_refs_cyan_and_fixes_green() {
        let now = DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let detail = ThreadDetail {
            item: Item {
                id: 12,
                repo: "billing".into(),
                kind: ItemKind::Issue,
                status: ItemStatus::Open,
                pinned: false,
                title: "Commit actions".into(),
                body: "Body".into(),
                author: "alice".into(),
                branch: None,
                commit_sha: None,
                created_at: "2026-12-25T10:00:00Z".into(),
                updated_at: "2026-12-25T10:00:00Z".into(),
            },
            tags: vec![],
            code_refs: vec![],
            comments: vec![],
            commit_links: vec![
                CommitLink {
                    id: 1,
                    item_id: 12,
                    repo: "billing".into(),
                    commit_sha: "1111111aaaaaaaa".into(),
                    author: "bob".into(),
                    summary: "Refs #12".into(),
                    action: CommitAction::Refs,
                    created_at: "2026-12-25T10:30:00Z".into(),
                },
                CommitLink {
                    id: 2,
                    item_id: 12,
                    repo: "billing".into(),
                    commit_sha: "2222222bbbbbbbb".into(),
                    author: "carol".into(),
                    summary: "Fixes #12".into(),
                    action: CommitAction::Fixes,
                    created_at: "2026-12-25T10:45:00Z".into(),
                },
            ],
        };

        let rendered = build_rendered_thread_with_snippets(
            &detail,
            80,
            None,
            &HashMap::new(),
            now,
            None,
            None,
            None,
            ThreadLayout::Cards,
        );
        let refs_line = rendered
            .lines
            .iter()
            .find(|l| l.to_string().contains("(refs)"))
            .expect("refs commit link line");
        assert!(
            refs_line
                .spans
                .iter()
                .any(|s| s.content == "● commit " && s.style.fg == Some(Color::Cyan)),
            "expected cyan '● commit ' prefix for Refs: {refs_line:?}"
        );
        let fixes_line = rendered
            .lines
            .iter()
            .find(|l| l.to_string().contains("(fixes)"))
            .expect("fixes commit link line");
        assert!(
            fixes_line
                .spans
                .iter()
                .any(|s| s.content == "● commit " && s.style.fg == Some(Color::Green)),
            "expected green '● commit ' prefix for Fixes: {fixes_line:?}"
        );
    }

    #[test]
    fn unreferenced_code_refs_append_as_cards_with_spans() {
        let now = DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut comment_ref = sample_ref("src/comment.rs:10-12", "src/comment.rs", None);
        comment_ref.id = 2;
        comment_ref.comment_id = Some(1);
        let detail = ThreadDetail {
            item: Item {
                id: 13,
                repo: "billing".into(),
                kind: ItemKind::Issue,
                status: ItemStatus::Open,
                pinned: false,
                title: "Unreferenced refs".into(),
                body: "No inline directive here.".into(),
                author: "alice".into(),
                branch: None,
                commit_sha: None,
                created_at: "2026-12-25T10:00:00Z".into(),
                updated_at: "2026-12-25T10:00:00Z".into(),
            },
            tags: vec![],
            code_refs: vec![sample_ref("src/body.rs:10-12", "src/body.rs", None)],
            comments: vec![CommentDetail {
                comment: Comment {
                    id: 1,
                    item_id: 13,
                    author: "bob".into(),
                    body: "Reply without inline directive.".into(),
                    created_at: "2026-12-25T10:30:00Z".into(),
                    updated_at: "2026-12-25T10:30:00Z".into(),
                },
                code_refs: vec![comment_ref],
            }],
            commit_links: vec![],
        };

        let rendered = build_rendered_thread_with_snippets(
            &detail,
            72,
            None,
            &HashMap::new(),
            now,
            None,
            None,
            None,
            ThreadLayout::Cards,
        );
        assert_eq!(rendered.ref_spans.len(), 2);
        let texts: Vec<String> = rendered.lines.iter().map(ToString::to_string).collect();
        for (idx, (start, end)) in rendered.ref_spans.iter().enumerate() {
            assert!(
                texts[usize::from(*start)].contains("┌─"),
                "ref {idx} start row missing '┌─': {:?}",
                texts[usize::from(*start)]
            );
            assert!(
                texts[usize::from(*end)].contains("└─"),
                "ref {idx} end row missing '└─': {:?}",
                texts[usize::from(*end)]
            );
        }
        let joined = texts.join("\n");
        assert!(joined.contains("src/body.rs:10-12"));
        assert!(joined.contains("src/comment.rs:10-12"));
    }

    #[test]
    fn cards_layout_preserves_right_border_with_vs16_alert_icons() {
        let now = DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let body = "> [!NOTE]\n> Heads up note.\n\n> [!WARNING]\n> Watch out for VS16.";
        let detail = ThreadDetail {
            item: Item {
                id: 14,
                repo: "billing".into(),
                kind: ItemKind::Issue,
                status: ItemStatus::Open,
                pinned: false,
                title: "VS16 alert borders".into(),
                body: body.into(),
                author: "alice".into(),
                branch: None,
                commit_sha: None,
                created_at: "2026-12-25T10:00:00Z".into(),
                updated_at: "2026-12-25T10:00:00Z".into(),
            },
            tags: vec![],
            code_refs: vec![],
            comments: vec![],
            commit_links: vec![],
        };

        let card_w = 64u16;
        let rendered = build_rendered_thread_with_snippets(
            &detail,
            card_w,
            None,
            &HashMap::new(),
            now,
            None,
            None,
            None,
            ThreadLayout::Cards,
        );
        for line in &rendered.lines {
            assert_eq!(
                line.width(),
                usize::from(card_w),
                "width mismatch for VS16 alert line={:?}",
                line.to_string()
            );
            let s = line.to_string();
            if !s.starts_with('╭') && !s.starts_with('╰') {
                assert!(
                    s.starts_with("│ ") && s.ends_with(" │"),
                    "card border broken on VS16 alert line: {s:?}"
                );
            }
        }
    }
}
