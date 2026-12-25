//! Client-side search query parsing, Unicode-safe matching, and span highlighting for the TUI.

use std::ops::Range;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

/// Highlight style applied to non-focused search matches across List, Preview, and Thread views.
pub const PASSIVE_MATCH_STYLE: Style = Style::new()
    .bg(Color::Yellow)
    .fg(Color::Black)
    .add_modifier(Modifier::BOLD);

/// Highlight style applied to the currently focused search match in Thread View.
pub const ACTIVE_MATCH_STYLE: Style = Style::new()
    .bg(Color::Rgb(255, 150, 50))
    .fg(Color::Black)
    .add_modifier(Modifier::BOLD)
    .add_modifier(Modifier::UNDERLINED);

/// Parses user search input into deduplicated, lowercased terms mirroring server FTS5 parsing.
///
/// Balanced double-quoted phrases match as a single literal phrase; unquoted whitespace-delimited
/// tokens with at least one alphanumeric character become individual terms. If non-empty input
/// contains no alphanumeric tokens (e.g. searching `->` locally inside a thread), falls back to
/// the trimmed literal.
pub fn parse_search_terms(raw: &str) -> Vec<Vec<char>> {
    let trimmed_all = raw.trim();
    if trimmed_all.is_empty() {
        return Vec::new();
    }

    let mut terms: Vec<Vec<char>> = Vec::new();
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() {
            break;
        }

        if chars[i] == '"' {
            let start = i + 1;
            let mut end = start;
            let mut found_close = false;
            while end < chars.len() {
                if chars[end] == '"' {
                    found_close = true;
                    break;
                }
                end += 1;
            }

            if found_close {
                let phrase: String = chars[start..end].iter().collect();
                let trimmed = phrase.trim();
                if trimmed.chars().any(char::is_alphanumeric) {
                    push_unique_term(&mut terms, trimmed.to_lowercase().chars().collect());
                }
                i = end + 1;
                continue;
            }
            // Unbalanced quote: skip it and parse the remainder as unquoted tokens.
            i += 1;
            continue;
        }

        let start = i;
        while i < chars.len() && !chars[i].is_whitespace() && chars[i] != '"' {
            i += 1;
        }
        let token: String = chars[start..i].iter().collect();
        if token.chars().any(char::is_alphanumeric) {
            push_unique_term(&mut terms, token.to_lowercase().chars().collect());
        }
    }

    if terms.is_empty() {
        push_unique_term(&mut terms, trimmed_all.to_lowercase().chars().collect());
    }

    terms
}

fn push_unique_term(terms: &mut Vec<Vec<char>>, term: Vec<char>) {
    if !term.is_empty() && !terms.contains(&term) {
        terms.push(term);
    }
}

/// Finds sorted, non-overlapping character index ranges in `text` matching any of `terms`.
///
/// Matches case-insensitively with full Unicode lowercase expansion mapping back to original
/// character indices. At each position, the longest matching term wins.
pub fn find_match_char_ranges(text: &str, terms: &[Vec<char>]) -> Vec<Range<usize>> {
    if terms.is_empty() || text.is_empty() {
        return Vec::new();
    }

    let mut lower_chars: Vec<char> = Vec::new();
    let mut char_map: Vec<usize> = Vec::new();
    let mut orig_char_count = 0usize;

    for (orig_idx, ch) in text.chars().enumerate() {
        for lc in ch.to_lowercase() {
            lower_chars.push(lc);
            char_map.push(orig_idx);
        }
        orig_char_count = orig_idx + 1;
    }

    let mut ranges = Vec::new();
    let mut pos = 0usize;

    while pos < lower_chars.len() {
        // Only start matches on original character boundaries.
        if pos > 0 && char_map[pos] == char_map[pos - 1] {
            pos += 1;
            continue;
        }

        let mut best_len = 0usize;
        for term in terms {
            if !term.is_empty()
                && term.len() > best_len
                && lower_chars[pos..].starts_with(term.as_slice())
            {
                best_len = term.len();
            }
        }

        if best_len > 0 {
            let orig_start = char_map[pos];
            let next_pos = pos + best_len;
            let raw_end = if next_pos < char_map.len() {
                char_map[next_pos]
            } else {
                orig_char_count
            };
            let orig_end = raw_end.max((char_map[next_pos - 1] + 1).min(orig_char_count));
            ranges.push(orig_start..orig_end);
            pos = next_pos;
            while pos < char_map.len() && char_map[pos] < orig_end {
                pos += 1;
            }
        } else {
            pos += 1;
        }
    }

    ranges
}

/// Returns `true` if `text` contains at least one match for `terms`.
pub fn has_any_match(text: &str, terms: &[Vec<char>]) -> bool {
    !find_match_char_ranges(text, terms).is_empty()
}

/// Splits `text` into styled spans with `PASSIVE_MATCH_STYLE` patched onto matching segments.
///
/// Preserves exact character contents and display widths.
pub fn highlight_str_spans(
    text: &str,
    base_style: Style,
    terms: &[Vec<char>],
) -> Vec<Span<'static>> {
    if text.is_empty() {
        return Vec::new();
    }
    let ranges = find_match_char_ranges(text, terms);
    if ranges.is_empty() {
        return vec![Span::styled(text.to_string(), base_style)];
    }

    let match_style = base_style.patch(PASSIVE_MATCH_STYLE);
    let mut spans = Vec::new();
    let mut range_idx = 0usize;
    let mut current = String::new();
    let mut current_matched: Option<bool> = None;

    for (char_idx, ch) in text.chars().enumerate() {
        while range_idx < ranges.len() && ranges[range_idx].end <= char_idx {
            range_idx += 1;
        }
        let is_matched = range_idx < ranges.len()
            && ranges[range_idx].start <= char_idx
            && char_idx < ranges[range_idx].end;

        if current_matched == Some(is_matched) {
            current.push(ch);
        } else {
            if let Some(prev_matched) = current_matched {
                let style = if prev_matched {
                    match_style
                } else {
                    base_style
                };
                spans.push(Span::styled(std::mem::take(&mut current), style));
            }
            current.push(ch);
            current_matched = Some(is_matched);
        }
    }

    if let Some(prev_matched) = current_matched {
        let style = if prev_matched {
            match_style
        } else {
            base_style
        };
        spans.push(Span::styled(current, style));
    }

    spans
}

/// Stateful search match highlighter and visual row tracker used while rendering a thread feed.
#[derive(Debug, Clone)]
pub struct SearchHighlighter {
    terms: Vec<Vec<char>>,
    active_match: Option<usize>,
    match_spans: Vec<(u16, u16)>,
}

impl SearchHighlighter {
    /// Creates a new highlighter for `query` with optional zero-based `active_match` index.
    pub fn new(query: &str, active_match: Option<usize>) -> Self {
        Self {
            terms: parse_search_terms(query),
            active_match,
            match_spans: Vec::new(),
        }
    }

    /// Returns `true` if at least one searchable term was parsed from the query.
    pub fn has_terms(&self) -> bool {
        !self.terms.is_empty()
    }

    /// Consumes the highlighter and returns `(start_row, end_row)` for each match in display order.
    pub fn into_match_spans(self) -> Vec<(u16, u16)> {
        self.match_spans
    }

    fn style_for_match(&self, base: Style, match_id: usize) -> Style {
        if self.active_match == Some(match_id) {
            base.patch(ACTIVE_MATCH_STYLE)
        } else {
            base.patch(PASSIVE_MATCH_STYLE)
        }
    }

    /// Highlights matches across span boundaries *before* word-wrapping `line` into `out_lines`,
    /// recording each match's `(start_row, end_row)` span so wrapped phrases count as one match.
    pub fn highlight_and_wrap_line(
        &mut self,
        line: Line<'static>,
        max_width: usize,
        out_lines: &mut Vec<Line<'static>>,
    ) {
        self.highlight_and_wrap_line_skip_prefix(line, max_width, 0, out_lines);
    }

    /// Same as [`Self::highlight_and_wrap_line`], but excludes the first `skip_prefix_chars`
    /// Unicode scalar values from matching (used for synthetic prefixes like `"● commit "`).
    pub fn highlight_and_wrap_line_skip_prefix(
        &mut self,
        line: Line<'static>,
        max_width: usize,
        skip_prefix_chars: usize,
        out_lines: &mut Vec<Line<'static>>,
    ) {
        if !self.has_terms() {
            out_lines.push(line);
            return;
        }

        let mut flat: Vec<(char, Style)> = Vec::new();
        for span in line.spans {
            let style = line.style.patch(span.style);
            for ch in span.content.chars() {
                flat.push((ch, style));
            }
        }

        let searchable_text: String = flat
            .iter()
            .skip(skip_prefix_chars)
            .map(|(ch, _)| *ch)
            .collect();
        let ranges = find_match_char_ranges(&searchable_text, &self.terms);

        let base_match_id = self.match_spans.len();
        let mut match_ids: Vec<Option<usize>> = vec![None; flat.len()];
        let mut seen_bounds: Vec<Option<(u16, u16)>> = vec![None; ranges.len()];

        for (offset, range) in ranges.iter().enumerate() {
            let match_id = base_match_id + offset;
            let start = range.start.saturating_add(skip_prefix_chars);
            let end = range.end.saturating_add(skip_prefix_chars).min(flat.len());
            for slot in &mut match_ids[start..end] {
                *slot = Some(match_id);
            }
        }

        let styled_chars: Vec<(char, Style, Option<usize>)> = flat
            .into_iter()
            .zip(match_ids)
            .map(|((ch, base_style), mid)| {
                let style = match mid {
                    Some(id) => self.style_for_match(base_style, id),
                    None => base_style,
                };
                (ch, style, mid)
            })
            .collect();

        let fallback_row = u16::try_from(out_lines.len()).unwrap_or(u16::MAX);

        if max_width == 0 || styled_chars.is_empty() {
            emit_wrapped_slice(
                &styled_chars,
                fallback_row,
                base_match_id,
                &mut seen_bounds,
                out_lines,
            );
        } else {
            let total_width: usize = styled_chars
                .iter()
                .map(|(ch, _, _)| ch.width().unwrap_or(0))
                .sum();
            if total_width <= max_width {
                emit_wrapped_slice(
                    &styled_chars,
                    fallback_row,
                    base_match_id,
                    &mut seen_bounds,
                    out_lines,
                );
            } else {
                let mut idx = 0usize;
                while idx < styled_chars.len() {
                    let mut width = 0usize;
                    let mut end = idx;
                    let mut last_space: Option<usize> = None;

                    while end < styled_chars.len() {
                        let (ch, _, _) = styled_chars[end];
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
                        end = idx + 1;
                    } else if end < styled_chars.len()
                        && let Some(space_pos) = last_space
                        && space_pos > idx
                    {
                        end = space_pos;
                    }

                    let row = u16::try_from(out_lines.len()).unwrap_or(u16::MAX);
                    emit_wrapped_slice(
                        &styled_chars[idx..end],
                        row,
                        base_match_id,
                        &mut seen_bounds,
                        out_lines,
                    );

                    idx = end;
                    if idx < styled_chars.len()
                        && styled_chars[idx].0.is_whitespace()
                        && last_space == Some(end)
                    {
                        idx += 1;
                    }
                }
            }
        }

        for bound in seen_bounds {
            self.match_spans
                .push(bound.unwrap_or((fallback_row, fallback_row)));
        }
    }

    /// Highlights matches across `spans` belonging to a single already-clipped visual `row`.
    pub fn highlight_spans_on_row(
        &mut self,
        spans: Vec<Span<'static>>,
        row: u16,
    ) -> Vec<Span<'static>> {
        if !self.has_terms() || spans.is_empty() {
            return spans;
        }

        let mut full_text = String::new();
        for span in &spans {
            full_text.push_str(&span.content);
        }
        let ranges = find_match_char_ranges(&full_text, &self.terms);
        if ranges.is_empty() {
            return spans;
        }

        let base_match_id = self.match_spans.len();
        for _ in &ranges {
            self.match_spans.push((row, row));
        }

        let mut out: Vec<Span<'static>> = Vec::new();
        let mut char_idx = 0usize;
        let mut range_idx = 0usize;

        for span in spans {
            let base_style = span.style;
            for ch in span.content.chars() {
                while range_idx < ranges.len() && ranges[range_idx].end <= char_idx {
                    range_idx += 1;
                }
                let style = if range_idx < ranges.len()
                    && ranges[range_idx].start <= char_idx
                    && char_idx < ranges[range_idx].end
                {
                    self.style_for_match(base_style, base_match_id + range_idx)
                } else {
                    base_style
                };

                if let Some(last) = out.last_mut()
                    && last.style == style
                {
                    last.content.to_mut().push(ch);
                } else {
                    out.push(Span::styled(ch.to_string(), style));
                }
                char_idx += 1;
            }
        }

        out
    }
}

fn emit_wrapped_slice(
    slice: &[(char, Style, Option<usize>)],
    row: u16,
    base_match_id: usize,
    seen_bounds: &mut [Option<(u16, u16)>],
    out_lines: &mut Vec<Line<'static>>,
) {
    let mut spans: Vec<Span<'static>> = Vec::new();
    for &(ch, style, mid) in slice {
        if let Some(match_id) = mid {
            let local_idx = match_id - base_match_id;
            seen_bounds[local_idx] = Some(match seen_bounds[local_idx] {
                Some((start, end)) => (start.min(row), end.max(row)),
                None => (row, row),
            });
        }
        if let Some(last) = spans.last_mut()
            && last.style == style
        {
            last.content.to_mut().push(ch);
        } else {
            spans.push(Span::styled(ch.to_string(), style));
        }
    }
    out_lines.push(Line::from(spans));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_str_terms(terms: Vec<Vec<char>>) -> Vec<String> {
        terms.into_iter().map(|t| t.into_iter().collect()).collect()
    }

    #[test]
    fn parse_search_terms_handles_phrases_quotes_dedup_and_symbol_fallback() {
        assert!(parse_search_terms("").is_empty());
        assert!(parse_search_terms("   \t\n ").is_empty());

        assert_eq!(
            to_str_terms(parse_search_terms("Retry  Backoff  retry")),
            vec!["retry", "backoff"]
        );
        assert_eq!(
            to_str_terms(parse_search_terms(
                "\"Exact Phrase\" token \"exact phrase\""
            )),
            vec!["exact phrase", "token"]
        );
        assert_eq!(
            to_str_terms(parse_search_terms("\"unclosed quote")),
            vec!["unclosed", "quote"]
        );
        assert_eq!(
            to_str_terms(parse_search_terms("src/sync.rs:112")),
            vec!["src/sync.rs:112"]
        );
        // Non-alphanumeric fallback for local in-thread find.
        assert_eq!(to_str_terms(parse_search_terms("  ->  ")), vec!["->"]);
    }

    #[test]
    fn find_match_char_ranges_handles_unicode_emojis_and_overlaps() {
        // Case-insensitive Nordic characters and emoji offset safety.
        let terms = parse_search_terms("åäö");
        let text = "🐛 prefix ÅÄÖ suffix åäö";
        let ranges = find_match_char_ranges(text, &terms);
        let chars: Vec<char> = text.chars().collect();
        assert_eq!(ranges.len(), 2);
        let m1: String = chars[ranges[0].clone()].iter().collect();
        let m2: String = chars[ranges[1].clone()].iter().collect();
        assert_eq!(m1, "ÅÄÖ");
        assert_eq!(m2, "åäö");

        // Turkish dotted capital 'İ' expands to 2 lowercase chars ('i' + combining dot).
        let i_terms = parse_search_terms("i");
        let i_text = "xİy";
        let i_ranges = find_match_char_ranges(i_text, &i_terms);
        assert_eq!(i_ranges, vec![1..2]);

        // Longest term wins on overlap.
        let overlap_terms = parse_search_terms("retry \"retry loop\"");
        let overlap_ranges = find_match_char_ranges("retry loop retry", &overlap_terms);
        assert_eq!(overlap_ranges, vec![0..10, 11..16]);
    }

    #[test]
    fn highlight_str_spans_preserves_text_and_styles() {
        let base = Style::default().fg(Color::White);
        let terms = parse_search_terms("backoff");
        let spans = highlight_str_spans("Retry BACKOFF loop", base, &terms);
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0].content, "Retry ");
        assert_eq!(spans[0].style, base);
        assert_eq!(spans[1].content, "BACKOFF");
        assert_eq!(spans[1].style, base.patch(PASSIVE_MATCH_STYLE));
        assert_eq!(spans[2].content, " loop");
        assert_eq!(spans[2].style, base);
    }

    #[test]
    fn highlight_and_wrap_line_matches_across_spans_and_wrapped_lines() {
        let mut sh = SearchHighlighter::new("\"retry loop\" bug", Some(0));
        let line = Line::from(vec![
            Span::styled("alpha ", Style::default().fg(Color::Gray)),
            Span::styled("retry ", Style::default().fg(Color::Cyan)),
            Span::styled("loop", Style::default().fg(Color::Green)),
            Span::styled(" beta bug", Style::default().fg(Color::Gray)),
        ]);

        // Force wrap between "retry" and "loop" so the phrase spans two rows.
        let mut out = Vec::new();
        sh.highlight_and_wrap_line(line, 12, &mut out);
        assert_eq!(out.len(), 3, "lines={out:?}");
        assert_eq!(out[0].to_string(), "alpha retry");
        assert_eq!(out[1].to_string(), "loop beta");
        assert_eq!(out[2].to_string(), "bug");

        let spans = sh.into_match_spans();
        assert_eq!(spans, vec![(0, 1), (2, 2)]);

        // Active match on row 0 ("retry") and row 1 ("loop") gets ACTIVE_MATCH_STYLE.
        assert_eq!(out[0].spans.last().unwrap().content, "retry");
        assert_eq!(
            out[0].spans.last().unwrap().style.bg,
            Some(Color::Rgb(255, 150, 50))
        );
        assert_eq!(out[1].spans[0].content, "loop");
        assert_eq!(out[1].spans[0].style.bg, Some(Color::Rgb(255, 150, 50)));
        assert!(
            out[1].spans[0]
                .style
                .add_modifier
                .contains(Modifier::UNDERLINED)
        );

        // Passive match on row 2 ("bug") gets PASSIVE_MATCH_STYLE.
        assert_eq!(out[2].spans[0].content, "bug");
        assert_eq!(out[2].spans[0].style.bg, Some(Color::Yellow));
    }

    #[test]
    fn highlight_and_wrap_line_skip_prefix_excludes_label() {
        let mut sh = SearchHighlighter::new("commit", Some(0));
        let line = Line::from(vec![
            Span::styled("● commit ", Style::default().fg(Color::Green)),
            Span::styled(
                "abc by alice — commit fix",
                Style::default().fg(Color::Gray),
            ),
        ]);
        let mut out = Vec::new();
        let prefix_chars = "● commit ".chars().count();
        sh.highlight_and_wrap_line_skip_prefix(line, 80, prefix_chars, &mut out);
        let spans = sh.into_match_spans();
        assert_eq!(spans, vec![(0, 0)]);
        assert_eq!(out[0].spans[0].style.bg, None);
        assert!(
            out[0]
                .spans
                .iter()
                .any(|s| s.content == "commit" && s.style.bg == Some(Color::Rgb(255, 150, 50)))
        );
    }

    #[test]
    fn highlight_spans_on_row_matches_across_syntax_spans() {
        let mut sh = SearchHighlighter::new("\"let x\"", Some(0));
        let spans = vec![
            Span::styled("let", Style::default().fg(Color::Magenta)),
            Span::raw(" "),
            Span::styled("x", Style::default().fg(Color::White)),
            Span::raw(" = 42;"),
        ];
        let highlighted = sh.highlight_spans_on_row(spans, 7);
        assert_eq!(sh.into_match_spans(), vec![(7, 7)]);
        assert_eq!(highlighted.len(), 2);
        assert_eq!(highlighted[0].content, "let x");
        assert_eq!(highlighted[0].style.bg, Some(Color::Rgb(255, 150, 50)));
        assert_eq!(highlighted[1].content, " = 42;");
        assert_eq!(highlighted[1].style.bg, None);
    }
}
