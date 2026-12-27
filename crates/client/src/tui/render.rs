//! Ratatui layout and view rendering for `lore`.

use std::time::Instant;

use chrono::{DateTime, Utc};
use lore_protocol::{ItemKind, ItemStatus, ItemSummary, ThreadDetail};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Padding, Paragraph, Scrollbar,
    ScrollbarOrientation, ScrollbarState, Wrap,
};
use unicode_width::UnicodeWidthStr;

use crate::format::{format_relative_time, item_timestamp_labels};
use crate::tui::highlight::{ThreadRenderCache, wrap_styled_line};
use crate::tui::search::{has_any_match, highlight_str_spans, parse_search_terms};
use crate::tui::state::{
    App, ConnectionState, DisconnectPhase, EditPickerState, InputMode, PendingDraft, RepoScope,
    ThreadSearchOverride, WIDE_SPLIT_THRESHOLD,
};
use crate::verbose::LogKind;

const ACCENT_COLOR: Color = Color::Cyan;
const MUTED_BORDER_COLOR: Color = Color::DarkGray;

fn has_active_modal(app: &App) -> bool {
    app.show_help
        || app.draft_recovery.is_some()
        || app.edit_picker.is_some()
        || app.verbose_log.open
}

fn pane_block<'a>(title: impl Into<Line<'a>>, focused: bool) -> Block<'a> {
    let (border_style, title_style) = if focused {
        (
            Style::default().fg(ACCENT_COLOR),
            Style::default()
                .fg(ACCENT_COLOR)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        (
            Style::default().fg(MUTED_BORDER_COLOR),
            Style::default().fg(Color::Gray),
        )
    };
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border_style)
        .title_style(title_style)
        .title(title)
}

fn modal_block<'a>(title: impl Into<Line<'a>>, border_color: Color) -> Block<'a> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color))
        .title_style(
            Style::default()
                .fg(border_color)
                .add_modifier(Modifier::BOLD),
        )
        .title(title)
}

fn str_width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

fn truncate_ellipsis(s: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if str_width(s) <= max_width {
        return s.to_string();
    }
    if max_width == 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    for ch in s.chars() {
        let prev_len = out.len();
        out.push(ch);
        if UnicodeWidthStr::width(out.as_str()) + 1 > max_width {
            out.truncate(prev_len);
            break;
        }
    }
    out.push('…');
    out
}

fn kind_badge(kind: ItemKind) -> (&'static str, Color) {
    match kind {
        ItemKind::Issue => ("ISS", Color::LightRed),
        ItemKind::Discussion => ("DISC", Color::LightBlue),
    }
}

fn status_style(status: ItemStatus) -> Style {
    match status {
        ItemStatus::Open => Style::default().fg(Color::Green),
        ItemStatus::Closed => Style::default().fg(Color::DarkGray),
    }
}

/// Renders the entire `lore` TUI frame and synchronizes layout-dependent state on `app`.
pub fn draw(
    frame: &mut Frame<'_>,
    app: &mut App,
    cache: &mut ThreadRenderCache,
    now: DateTime<Utc>,
) {
    draw_at(frame, app, cache, now, Instant::now());
}

/// Renders the entire `lore` TUI frame using an explicit monotonic timestamp for deterministic
/// slow-grace yellow indicators and retry countdowns.
pub fn draw_at(
    frame: &mut Frame<'_>,
    app: &mut App,
    cache: &mut ThreadRenderCache,
    now: DateTime<Utc>,
    monotonic_now: Instant,
) {
    let area = frame.area();
    app.terminal_width = area.width;
    app.list_area = None;
    app.preview.area = None;
    app.verbose_log.area = None;
    app.help_area = None;
    if let Some(thread) = &mut app.thread {
        thread.feed_area = None;
    }

    let disconnected_height = u16::from(matches!(
        app.connection,
        ConnectionState::Disconnected { .. }
    ));
    let input_height = u16::from(!matches!(app.input, InputMode::None));

    let [header_area, banner_area, main_area, input_area, footer_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(disconnected_height),
        Constraint::Min(1),
        Constraint::Length(input_height),
        Constraint::Length(1),
    ])
    .areas(area);

    draw_header(frame, app, header_area, monotonic_now);
    if disconnected_height > 0 {
        draw_disconnected_banner(frame, app, banner_area, monotonic_now);
    }

    match app.view {
        crate::tui::state::View::List => draw_list_view(frame, app, cache, main_area, now),
        crate::tui::state::View::Thread => draw_thread_view(frame, app, cache, main_area, now),
    }

    if input_height > 0 {
        draw_input_bar(frame, app, input_area);
    }

    let help_overlay = app.show_help.then(|| {
        let help_rect = help_overlay_rect(app.verbose, area);
        let help_lines = help_overlay_lines(app.verbose);
        let inner = Block::default().borders(Borders::ALL).inner(help_rect);
        app.help_area = Some(help_rect);
        app.help_viewport_height = inner.height;
        app.help_total_lines = u16::try_from(help_lines.len()).unwrap_or(u16::MAX);
        app.clamp_help_scroll();
        (help_rect, help_lines)
    });

    draw_footer(frame, app, footer_area, monotonic_now);

    if let Some((help_rect, help_lines)) = help_overlay {
        draw_help_overlay(frame, app, help_rect, help_lines);
    } else if let Some(pending) = &app.draft_recovery {
        draw_draft_recovery_overlay(frame, pending, area);
    } else if let Some(picker) = &app.edit_picker {
        draw_edit_picker_overlay(frame, picker, area);
    } else if app.verbose_log.open {
        draw_verbose_log_overlay(frame, app, area);
    }
}

fn draw_header(frame: &mut Frame<'_>, app: &App, area: Rect, monotonic_now: Instant) {
    let (conn_label, conn_style) = match &app.connection {
        ConnectionState::Connected { user, .. } => {
            if app.is_slow_waiting(monotonic_now) {
                (
                    "◌ waiting…".to_string(),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                (
                    format!("● {user}"),
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                )
            }
        }
        ConnectionState::Connecting => (
            "◌ connecting…".to_string(),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        ConnectionState::Disconnected { phase, .. } => {
            let label = match phase {
                DisconnectPhase::BackoffCooldown { .. } => {
                    let secs = app.retry_countdown_secs(monotonic_now).unwrap_or(1);
                    format!("✕ retry in {secs}s")
                }
                DisconnectPhase::Retrying { .. } => "✕ retrying…".to_string(),
                DisconnectPhase::ManualOnly => "✕ disconnected".to_string(),
            };
            (
                label,
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            )
        }
    };

    let bar_bg = Color::Rgb(30, 34, 42);
    let base = Style::default().bg(bar_bg).fg(Color::White);
    let total_w = usize::from(area.width);
    let right_width = str_width(&conn_label) + 1;

    let mut left_spans = vec![Span::styled(
        " lore ",
        base.fg(Color::Black)
            .bg(ACCENT_COLOR)
            .add_modifier(Modifier::BOLD),
    )];

    match app.view {
        crate::tui::state::View::List => {
            let scope_text = match &app.filter.scope {
                RepoScope::CurrentRepo(repo) => format!("repo: {repo}"),
                RepoScope::AllRepos => "ALL REPOS".to_string(),
            };
            let count_text = if !app.items_loaded {
                if app.list_loading || matches!(app.connection, ConnectionState::Connecting) {
                    "loading…".to_string()
                } else {
                    "—".to_string()
                }
            } else if app.items.len() == 1 {
                "1 item".to_string()
            } else {
                format!("{} items", app.items.len())
            };

            left_spans.extend([
                Span::styled(" ", base),
                Span::styled(
                    scope_text,
                    base.fg(ACCENT_COLOR).add_modifier(Modifier::BOLD),
                ),
                Span::styled(" │ ", base.fg(Color::DarkGray)),
                Span::styled(app.filter.status.label(), base.fg(Color::Yellow)),
                Span::styled(" · ", base.fg(Color::DarkGray)),
                Span::styled(app.filter.kind.label(), base.fg(Color::Magenta)),
            ]);
            if let Some(tag) = &app.filter.tag {
                left_spans.push(Span::styled(" · ", base.fg(Color::DarkGray)));
                left_spans.push(Span::styled(
                    format!("tag:{tag}"),
                    base.fg(Color::LightBlue),
                ));
            }
            if let Some(q) = &app.filter.search {
                left_spans.push(Span::styled(" · ", base.fg(Color::DarkGray)));
                left_spans.push(Span::styled(format!("/{q}"), base.fg(Color::LightGreen)));
            }
            left_spans.push(Span::styled(" │ ", base.fg(Color::DarkGray)));
            left_spans.push(Span::styled(count_text, base.fg(Color::Gray)));
        }
        crate::tui::state::View::Thread => {
            if let Some(thread) = &app.thread {
                let repo = thread
                    .detail
                    .as_ref()
                    .map(|d| d.item.repo.as_str())
                    .or_else(|| {
                        app.items
                            .iter()
                            .find(|it| it.id == thread.item_id)
                            .map(|it| it.repo.as_str())
                    })
                    .or(match &app.filter.scope {
                        RepoScope::CurrentRepo(r) => Some(r.as_str()),
                        RepoScope::AllRepos => None,
                    });
                let id_label = format!("#{}", thread.item_id);
                left_spans.push(Span::styled(" ", base));
                if let Some(repo) = repo {
                    let repo_prefix = "repo: ";
                    let repo_full = format!("{repo_prefix}{repo}");
                    let fixed_w = str_width(" lore ")
                        + 1
                        + str_width(" > ")
                        + str_width(&id_label)
                        + 1
                        + right_width;
                    let repo_budget = total_w.saturating_sub(fixed_w);
                    let repo_text = if repo_budget >= str_width(&repo_full) {
                        Some(repo_full)
                    } else if repo_budget > str_width(repo_prefix) + 1 {
                        Some(format!(
                            "{repo_prefix}{}",
                            truncate_ellipsis(repo, repo_budget - str_width(repo_prefix))
                        ))
                    } else if repo_budget >= 2 {
                        Some(truncate_ellipsis(&repo_full, repo_budget))
                    } else {
                        None
                    };
                    if let Some(repo_text) = repo_text {
                        left_spans.push(Span::styled(
                            repo_text,
                            base.fg(ACCENT_COLOR).add_modifier(Modifier::BOLD),
                        ));
                        left_spans.push(Span::styled(" > ", base.fg(Color::DarkGray)));
                    }
                }
                left_spans.push(Span::styled(
                    id_label,
                    base.fg(Color::Yellow).add_modifier(Modifier::BOLD),
                ));
            }
        }
    }

    let left_width: usize = left_spans.iter().map(|s| str_width(&s.content)).sum();
    let pad = total_w.saturating_sub(left_width + right_width);
    if pad > 0 {
        left_spans.push(Span::styled(" ".repeat(pad), base));
    } else if total_w > right_width {
        left_spans.push(Span::styled(" ", base));
    }
    left_spans.push(Span::styled(
        format!("{conn_label} "),
        conn_style.bg(bar_bg),
    ));

    frame.render_widget(Paragraph::new(Line::from(left_spans)).style(base), area);
}

fn draw_disconnected_banner(frame: &mut Frame<'_>, app: &App, area: Rect, monotonic_now: Instant) {
    let (prefix, reason) = match &app.connection {
        ConnectionState::Disconnected { reason, phase } => {
            let prefix = match phase {
                DisconnectPhase::BackoffCooldown { next_attempt, .. } => {
                    let secs = app.retry_countdown_secs(monotonic_now).unwrap_or(1);
                    format!(" Disconnected — retry {next_attempt}/5 in {secs}s")
                }
                DisconnectPhase::Retrying { attempt: Some(n) } => {
                    format!(" Disconnected — retrying (attempt {n}/5)…")
                }
                DisconnectPhase::Retrying { attempt: None } => {
                    " Disconnected — reconnecting…".to_string()
                }
                DisconnectPhase::ManualOnly => " ✕ disconnected — press R to reconnect".to_string(),
            };
            (prefix, reason.trim())
        }
        _ => (String::new(), ""),
    };
    let text = if reason.is_empty() || usize::from(area.width) <= str_width(&prefix) + 5 {
        prefix
    } else {
        let avail = usize::from(area.width).saturating_sub(str_width(&prefix) + 4);
        format!("{prefix} ({})", truncate_ellipsis(reason, avail))
    };
    let style = Style::default()
        .bg(Color::Red)
        .fg(Color::White)
        .add_modifier(Modifier::BOLD);
    frame.render_widget(Paragraph::new(text).style(style), area);
}

fn draw_list_view(
    frame: &mut Frame<'_>,
    app: &mut App,
    cache: &mut ThreadRenderCache,
    area: Rect,
    now: DateTime<Utc>,
) {
    let show_repo = matches!(app.filter.scope, RepoScope::AllRepos);
    let list_focused = !has_active_modal(app);
    if area.width >= WIDE_SPLIT_THRESHOLD {
        let [list_area, preview_area] =
            Layout::horizontal([Constraint::Percentage(40), Constraint::Percentage(60)])
                .areas(area);
        draw_items_list(frame, app, list_area, show_repo, list_focused, now);
        draw_preview_pane(frame, app, cache, preview_area, false, now);
    } else {
        draw_items_list(frame, app, area, show_repo, list_focused, now);
    }
}

fn format_list_row(
    item: &ItemSummary,
    width: usize,
    show_repo: bool,
    search_terms: &[Vec<char>],
    now: DateTime<Utc>,
) -> ListItem<'static> {
    let pin_str = if item.pinned { "* " } else { "  " };
    let id_str = format!("#{:<3}", item.id);
    let (kind_str, kind_color) = kind_badge(item.kind);
    let status_char = match item.status {
        ItemStatus::Open => "open",
        ItemStatus::Closed => "closed",
    };
    let rel = format_relative_time(&item.updated_at, now);
    let replies = format!("{}r", item.comment_count);
    let tags_str = if item.tags.is_empty() {
        String::new()
    } else {
        item.tags
            .iter()
            .map(|t| format!("#{t}"))
            .collect::<Vec<_>>()
            .join(" ")
    };

    let mut spans = vec![
        Span::styled(
            pin_str,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            id_str,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            format!("{kind_str:<4}"),
            Style::default().fg(kind_color).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
    ];

    if width >= 72 {
        spans.push(Span::styled(
            format!("{status_char:<6}"),
            status_style(item.status),
        ));
        spans.push(Span::raw(" "));
    }

    if show_repo && width >= 68 {
        let repo_part = truncate_ellipsis(&item.repo, 12);
        spans.extend(highlight_str_spans(
            &repo_part,
            Style::default().fg(Color::Cyan),
            search_terms,
        ));
        spans.push(Span::raw(" "));
    }

    let left_used: usize = spans.iter().map(|s| str_width(&s.content)).sum();

    let mut right_spans = Vec::new();
    if width >= 78 {
        right_spans.push(Span::styled(
            format!(" {} ", item.author),
            Style::default().fg(Color::Gray),
        ));
    }
    right_spans.push(Span::styled(
        format!("{replies:>3}"),
        Style::default().fg(Color::DarkGray),
    ));
    right_spans.push(Span::raw(" "));
    right_spans.push(Span::styled(
        format!("{rel:>8}"),
        Style::default().fg(Color::DarkGray),
    ));

    let right_used: usize = right_spans.iter().map(|s| str_width(&s.content)).sum();
    let middle_budget = width.saturating_sub(left_used + right_used + 1);

    let show_tags = !tags_str.is_empty() && middle_budget >= 24;
    if show_tags {
        let tag_budget = (middle_budget / 3).clamp(6, 18);
        let clipped_tags = truncate_ellipsis(&tags_str, tag_budget);
        let title_budget = middle_budget.saturating_sub(str_width(&clipped_tags) + 1);
        let clipped_title = truncate_ellipsis(&item.title, title_budget);
        let title_pad = title_budget.saturating_sub(str_width(&clipped_title));
        spans.extend(highlight_str_spans(
            &clipped_title,
            Style::default().fg(Color::White),
            search_terms,
        ));
        spans.push(Span::raw(" ".repeat(title_pad + 1)));
        spans.push(Span::styled(
            clipped_tags,
            Style::default().fg(Color::LightBlue),
        ));
    } else {
        let clipped_title = truncate_ellipsis(&item.title, middle_budget);
        let title_pad = middle_budget.saturating_sub(str_width(&clipped_title));
        spans.extend(highlight_str_spans(
            &clipped_title,
            Style::default().fg(Color::White),
            search_terms,
        ));
        spans.push(Span::raw(" ".repeat(title_pad)));
    }

    spans.push(Span::raw(" "));
    spans.extend(right_spans);
    ListItem::new(Line::from(spans))
}

fn draw_items_list(
    frame: &mut Frame<'_>,
    app: &mut App,
    area: Rect,
    show_repo: bool,
    focused: bool,
    now: DateTime<Utc>,
) {
    app.list_area = Some(area);
    let block = pane_block(" Issues & Discussions ", focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if app.items.is_empty() {
        let msg = if app.list_loading || matches!(app.connection, ConnectionState::Connecting) {
            "Loading items…"
        } else if !app.items_loaded {
            "Unable to load items."
        } else {
            "No items match the current filters."
        };
        let para = Paragraph::new(Line::from(Span::styled(
            msg,
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
        )));
        frame.render_widget(para, inner);
        return;
    }

    // Reserve 2 columns for highlight symbol (`▸ `).
    let row_width = usize::from(inner.width).saturating_sub(2);
    let selected_style = Style::default()
        .bg(Color::Rgb(45, 52, 68))
        .add_modifier(Modifier::BOLD);
    let search_terms = app
        .filter
        .search
        .as_deref()
        .map(parse_search_terms)
        .unwrap_or_default();
    let rows: Vec<ListItem<'static>> = app
        .items
        .iter()
        .enumerate()
        .map(|(idx, it)| {
            let item = format_list_row(it, row_width, show_repo, &search_terms, now);
            if app.selected_idx == Some(idx) {
                item.style(selected_style)
            } else {
                item
            }
        })
        .collect();

    let list = List::new(rows).highlight_symbol(Line::from(Span::styled("▸ ", selected_style)));
    let mut state = ListState::default();
    state.select(app.selected_idx);
    frame.render_stateful_widget(list, inner, &mut state);
}

fn draw_preview_pane(
    frame: &mut Frame<'_>,
    app: &mut App,
    cache: &mut ThreadRenderCache,
    area: Rect,
    focused: bool,
    now: DateTime<Utc>,
) {
    app.preview.area = Some(area);
    let inner = Block::default().borders(Borders::ALL).inner(area);

    let Some(detail) = app.preview.detail.clone() else {
        let title = if app.selected_item().is_some() {
            " Preview — Enter to open "
        } else {
            " Preview "
        };
        let block = pane_block(title, focused);
        frame.render_widget(block, area);
        app.preview.reset_scroll();
        let msg = if app.preview.loading {
            "Loading preview…"
        } else if app.items.is_empty() {
            "Select an item to preview."
        } else {
            "Preview unavailable."
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                msg,
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            ))),
            inner,
        );
        return;
    };

    let search_query = app.filter.search.clone();
    let search_terms = search_query
        .as_deref()
        .map(parse_search_terms)
        .unwrap_or_default();
    let meta_lines = build_compact_meta_lines(&detail, &search_terms, now, inner.width);
    // Reserve one empty separator line below the metadata block (including tags when present)
    // so thread content never sits flush against the header, even while scrolling.
    let meta_height = u16::try_from(meta_lines.len() + 1).unwrap_or(4);
    let [meta_area, feed_area] =
        Layout::vertical([Constraint::Length(meta_height), Constraint::Min(1)]).areas(inner);

    // Reserve 1 column for scrollbar when overflowing.
    let content_width = feed_area.width.saturating_sub(1);
    let rendered = cache.get_or_render_preview(
        &detail,
        content_width,
        &app.preview.stale_badges,
        app.preview.stale_rev,
        search_query.as_deref(),
        now,
    );
    let total_lines = u16::try_from(rendered.lines.len()).unwrap_or(u16::MAX);
    let viewport_height = feed_area.height;
    let match_count = rendered.match_spans.len();
    let lines = rendered.lines.clone();

    let title = if !search_terms.is_empty() {
        let meta_match = has_any_match(&detail.item.title, &search_terms)
            || has_any_match(&detail.item.repo, &search_terms);
        if match_count == 1 {
            " Preview (1 match) — Enter to open ".to_string()
        } else if match_count > 1 {
            format!(" Preview ({match_count} matches) — Enter to open ")
        } else if meta_match {
            " Preview (title match) — Enter to open ".to_string()
        } else {
            " Preview — Enter to open ".to_string()
        }
    } else {
        " Preview — Enter to open ".to_string()
    };
    frame.render_widget(pane_block(title, focused), area);
    frame.render_widget(Paragraph::new(meta_lines), meta_area);

    app.preview.viewport_height = viewport_height;
    app.preview.total_lines = total_lines;
    app.preview.clamp_scroll();
    let scroll = app.preview.scroll;

    let text_area = Rect {
        width: content_width,
        ..feed_area
    };
    frame.render_widget(
        Paragraph::new(Text::from(lines)).scroll((scroll, 0)),
        text_area,
    );

    if total_lines > viewport_height {
        let mut sb_state =
            ScrollbarState::new(usize::from(total_lines.saturating_sub(viewport_height)))
                .position(usize::from(scroll));
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None);
        frame.render_stateful_widget(scrollbar, feed_area, &mut sb_state);
    }
}

fn build_compact_meta_lines(
    detail: &ThreadDetail,
    search_terms: &[Vec<char>],
    now: DateTime<Utc>,
    width: u16,
) -> Vec<Line<'static>> {
    let item = &detail.item;
    let (kind_str, kind_color) = kind_badge(item.kind);
    let mut title_spans = vec![Span::styled(
        format!("#{} ", item.id),
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    )];
    title_spans.extend(highlight_str_spans(
        &item.title,
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
        search_terms,
    ));
    if item.pinned {
        title_spans.push(Span::styled(
            "  *pinned",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let mut info_spans = vec![
        Span::styled(
            format!("[{kind_str}]"),
            Style::default().fg(kind_color).add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            format!("[{}]", item.status),
            status_style(item.status).add_modifier(Modifier::BOLD),
        ),
        Span::styled("  repo: ", Style::default().fg(Color::DarkGray)),
    ];
    info_spans.extend(highlight_str_spans(
        &item.repo,
        Style::default().fg(Color::Cyan),
        search_terms,
    ));
    info_spans.extend([
        Span::styled("  by ", Style::default().fg(Color::DarkGray)),
        Span::styled(item.author.clone(), Style::default().fg(Color::White)),
    ]);
    let ts_insert_at = info_spans.len();
    if let Some(branch) = &item.branch {
        info_spans.push(Span::styled(
            "  branch: ",
            Style::default().fg(Color::DarkGray),
        ));
        info_spans.push(Span::styled(
            branch.clone(),
            Style::default().fg(Color::Gray),
        ));
    }
    if let Some(sha) = &item.commit_sha {
        let short = &sha[..sha.len().min(12)];
        info_spans.push(Span::styled(
            format!(" @{short}"),
            Style::default().fg(Color::DarkGray),
        ));
    }

    // Timestamps: inline on the info line when everything fits, otherwise on their own line,
    // otherwise `created`/`updated` stacked on two lines. Never passed through search highlighting.
    let labels = item_timestamp_labels(&item.created_at, &item.updated_at, now);
    let max_w = usize::from(width);
    let ts_style = Style::default().fg(Color::DarkGray);
    let joined = labels.joined();
    let inline = format!("  ·  {joined}");
    let mut ts_lines: Vec<Line<'static>> = Vec::new();
    if Line::from(info_spans.clone()).width() + Span::raw(inline.clone()).width() <= max_w {
        info_spans.insert(ts_insert_at, Span::styled(inline, ts_style));
    } else if labels.updated.is_none() || Span::raw(joined.clone()).width() <= max_w {
        ts_lines.push(Line::from(Span::styled(joined, ts_style)));
    } else {
        ts_lines.push(Line::from(Span::styled(labels.created.clone(), ts_style)));
        if let Some(updated) = labels.updated.clone() {
            ts_lines.push(Line::from(Span::styled(updated, ts_style)));
        }
    }

    let mut lines = vec![Line::from(title_spans), Line::from(info_spans)];
    lines.extend(ts_lines);
    if !detail.tags.is_empty() {
        let mut tag_spans = vec![Span::styled("tags: ", Style::default().fg(Color::DarkGray))];
        for (i, t) in detail.tags.iter().enumerate() {
            if i > 0 {
                tag_spans.push(Span::raw(", "));
            }
            tag_spans.push(Span::styled(
                t.clone(),
                Style::default().fg(Color::LightBlue),
            ));
        }
        lines.push(Line::from(tag_spans));
    }
    lines
}

fn draw_thread_view(
    frame: &mut Frame<'_>,
    app: &mut App,
    cache: &mut ThreadRenderCache,
    area: Rect,
    now: DateTime<Utc>,
) {
    let active_search = app.active_thread_search().map(str::to_string);
    let search_terms = active_search
        .as_deref()
        .map(parse_search_terms)
        .unwrap_or_default();
    let Some(thread) = app.thread.as_ref() else {
        return;
    };

    let Some(detail) = thread.detail.clone() else {
        let block = pane_block(format!(" Thread #{} ", thread.item_id), false);
        let msg = if thread.loading || matches!(app.connection, ConnectionState::Connecting) {
            format!("Loading thread #{}…", thread.item_id)
        } else {
            format!("Thread #{} not loaded.", thread.item_id)
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                msg,
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            )))
            .block(block),
            area,
        );
        return;
    };

    let thread_focused_ref = thread.focused_ref;
    let thread_stale_badges = thread.stale_badges.clone();
    let thread_stale_rev = thread.stale_rev;
    let thread_active_match = thread.active_match;

    let meta_lines =
        build_compact_meta_lines(&detail, &search_terms, now, area.width.saturating_sub(2));
    let meta_height = u16::try_from(meta_lines.len() + 2).unwrap_or(5);
    let [meta_area, feed_area] =
        Layout::vertical([Constraint::Length(meta_height), Constraint::Min(1)]).areas(area);

    let mut rendered = cache.get_or_render_thread(
        &detail,
        feed_area.width,
        feed_area.height,
        thread_focused_ref,
        &thread_stale_badges,
        thread_stale_rev,
        active_search.as_deref(),
        thread_active_match,
        now,
    );
    let clamped_active = if active_search.is_none() || rendered.match_spans.is_empty() {
        None
    } else {
        thread_active_match.map(|i| i.min(rendered.match_spans.len() - 1))
    };
    if clamped_active != thread_active_match {
        rendered = cache.get_or_render_thread(
            &detail,
            feed_area.width,
            feed_area.height,
            thread_focused_ref,
            &thread_stale_badges,
            thread_stale_rev,
            active_search.as_deref(),
            clamped_active,
            now,
        );
    }
    let total_lines = u16::try_from(rendered.lines.len()).unwrap_or(u16::MAX);
    let viewport_height = feed_area.height;
    let ref_spans = rendered.ref_spans.clone();
    let match_spans = rendered.match_spans.clone();
    let lines = rendered.lines.clone();

    let scroll = if let Some(thread_mut) = &mut app.thread {
        thread_mut.feed_area = Some(feed_area);
        thread_mut.viewport_height = viewport_height;
        thread_mut.total_lines = total_lines;
        thread_mut.ref_count = ref_spans.len();
        thread_mut.ref_spans = ref_spans;
        thread_mut.match_spans = match_spans.clone();
        thread_mut.active_match = clamped_active;
        if thread_mut.pending_jump_to_first_match {
            thread_mut.pending_jump_to_first_match = false;
            thread_mut.ensure_active_match_visible();
        }
        thread_mut.clamp_scroll();
        thread_mut.scroll
    } else {
        0
    };

    let mut meta_block = Block::default()
        .borders(Borders::BOTTOM)
        .border_style(Style::default().fg(MUTED_BORDER_COLOR))
        .padding(Padding::new(1, 1, 1, 0));
    let has_search_badge = active_search.is_some() && !search_terms.is_empty();
    if has_search_badge && let Some(q) = &active_search {
        let suffix = if !match_spans.is_empty() {
            match clamped_active {
                Some(i) => format!("({}/{})", i + 1, match_spans.len()),
                None => {
                    let word = if match_spans.len() == 1 {
                        "match"
                    } else {
                        "matches"
                    };
                    format!("({} {word})", match_spans.len())
                }
            }
        } else if has_any_match(&detail.item.title, &search_terms)
            || has_any_match(&detail.item.repo, &search_terms)
        {
            "(title match)".to_string()
        } else {
            "(no matches)".to_string()
        };
        let badge_spans = vec![
            Span::raw(" "),
            Span::styled(format!("/{q}"), Style::default().fg(Color::LightGreen)),
            Span::styled(format!(" {suffix}"), Style::default().fg(Color::Gray)),
            Span::raw(" "),
        ];
        meta_block = meta_block.title_bottom(Line::from(badge_spans).right_aligned());
    }
    frame.render_widget(Paragraph::new(meta_lines).block(meta_block), meta_area);

    let overflows = total_lines > viewport_height;
    let text_area = Rect {
        width: if overflows {
            feed_area.width.saturating_sub(1)
        } else {
            feed_area.width
        },
        ..feed_area
    };
    frame.render_widget(
        Paragraph::new(Text::from(lines)).scroll((scroll, 0)),
        text_area,
    );

    if overflows {
        let mut sb_state =
            ScrollbarState::new(usize::from(total_lines.saturating_sub(viewport_height)))
                .position(usize::from(scroll));
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None);
        frame.render_stateful_widget(scrollbar, feed_area, &mut sb_state);
    }
}

fn draw_input_bar(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let (prompt, buffer, cursor) = match &app.input {
        InputMode::Search { buffer, cursor, .. } => ("Search: ", buffer.as_str(), *cursor),
        InputMode::ThreadSearch { buffer, cursor, .. } => ("Find: ", buffer.as_str(), *cursor),
        InputMode::TagFilter { buffer, cursor } => ("Filter tag: ", buffer.as_str(), *cursor),
        InputMode::EditTags { buffer, cursor, .. } => {
            ("Edit tags (comma-separated): ", buffer.as_str(), *cursor)
        }
        InputMode::None => return,
    };

    let style = Style::default().bg(Color::Rgb(35, 42, 54)).fg(Color::White);
    let line = Line::from(vec![
        Span::styled(prompt, style.fg(Color::Yellow).add_modifier(Modifier::BOLD)),
        Span::styled(buffer, style),
    ]);
    frame.render_widget(Paragraph::new(line).style(style), area);

    let prefix: String = buffer.chars().take(cursor).collect();
    let prefix_w = UnicodeWidthStr::width(prefix.as_str());
    let cx = area
        .x
        .saturating_add(u16::try_from(str_width(prompt) + prefix_w).unwrap_or(u16::MAX))
        .min(area.x.saturating_add(area.width.saturating_sub(1)));
    frame.set_cursor_position(Position::new(cx, area.y));
}

fn thread_has_code_refs(detail: &ThreadDetail) -> bool {
    !detail.code_refs.is_empty() || detail.comments.iter().any(|c| !c.code_refs.is_empty())
}

fn footer_hints(app: &App) -> Vec<(&'static str, &'static str)> {
    if app.show_help {
        if app.help_total_lines > app.help_viewport_height {
            return vec![("j/k", "scroll"), ("?/Esc", "close")];
        }
        return vec![("?/Esc", "close")];
    }
    if app.draft_recovery.is_some() {
        return vec![("Enter/e", "reopen"), ("Esc/q", "dismiss")];
    }
    if app.edit_picker.is_some() {
        return vec![("j/k", "select"), ("Enter", "open"), ("Esc", "cancel")];
    }
    if app.verbose_log.open {
        return vec![
            ("j/k", "scroll"),
            ("G", "bottom"),
            ("c", "clear"),
            ("L/Esc", "close"),
        ];
    }
    match &app.input {
        InputMode::Search { .. } => {
            return vec![("Enter", "search"), ("Esc", "cancel"), ("Ctrl+u", "clear")];
        }
        InputMode::ThreadSearch { .. } => {
            return vec![("Enter", "find"), ("Esc", "cancel"), ("Ctrl+u", "clear")];
        }
        InputMode::TagFilter { .. } => {
            return vec![
                ("Enter", "apply tag"),
                ("Esc", "cancel"),
                ("Ctrl+u", "clear"),
            ];
        }
        InputMode::EditTags { .. } => {
            return vec![
                ("Enter", "save tags"),
                ("Esc", "cancel"),
                ("Ctrl+u", "clear"),
            ];
        }
        InputMode::None => {}
    }
    let has_local_thread_search = app
        .thread
        .as_ref()
        .is_some_and(|t| matches!(t.search_override, ThreadSearchOverride::Local(_)));
    let has_thread_search = app.active_thread_search().is_some();
    if let ConnectionState::Disconnected { phase, .. } = &app.connection {
        let r_label = match phase {
            DisconnectPhase::BackoffCooldown { .. } => "force retry",
            DisconnectPhase::Retrying { .. } | DisconnectPhase::ManualOnly => "reconnect",
        };
        let mut hints = match app.view {
            crate::tui::state::View::List if app.filter.search.is_some() => vec![
                ("R", r_label),
                ("j/k", "nav"),
                ("?", "help"),
                ("q/Esc", "clear search"),
            ],
            crate::tui::state::View::List => {
                vec![("R", r_label), ("j/k", "nav"), ("?", "help"), ("q", "quit")]
            }
            crate::tui::state::View::Thread if has_local_thread_search => vec![
                ("R", r_label),
                ("j/k", "scroll"),
                ("n/N", "match"),
                ("?", "help"),
                ("q/Esc", "clear find"),
            ],
            crate::tui::state::View::Thread if has_thread_search => vec![
                ("R", r_label),
                ("j/k", "scroll"),
                ("n/N", "match"),
                ("?", "help"),
                ("q", "back"),
            ],
            crate::tui::state::View::Thread => vec![
                ("R", r_label),
                ("j/k", "scroll"),
                ("?", "help"),
                ("q", "back"),
            ],
        };
        if app.verbose
            && let Some(help_pos) = hints.iter().position(|(k, _)| *k == "?")
        {
            hints.insert(help_pos, ("L", "logs"));
        }
        return hints;
    }
    match app.view {
        crate::tui::state::View::List => {
            let pin_label = if app.selected_item().is_some_and(|item| item.pinned) {
                "unpin"
            } else {
                "pin"
            };
            let exit_hint = if app.filter.search.is_some() {
                ("q/Esc", "clear search")
            } else {
                ("q", "quit")
            };
            let mut hints = vec![
                ("j/k", "nav"),
                ("Enter", "open"),
                ("n", "new"),
                ("/", "search"),
                ("a", "repo"),
                ("Tab", "kind"),
                ("s", "status"),
                ("t", "tag"),
                ("p", pin_label),
                ("R", "refresh"),
            ];
            if app.verbose {
                hints.push(("L", "logs"));
            }
            hints.push(("?", "help"));
            hints.push(exit_hint);
            hints
        }
        crate::tui::state::View::Thread => {
            let detail = app.thread.as_ref().and_then(|t| t.detail.as_ref());
            let status_label = match detail.map(|d| d.item.status) {
                Some(ItemStatus::Open) => "close",
                Some(ItemStatus::Closed) => "reopen",
                None => "close/reopen",
            };
            let pin_label = if detail.is_some_and(|d| d.item.pinned) {
                "unpin"
            } else {
                "pin"
            };
            let has_code_refs = detail.is_some_and(thread_has_code_refs);

            let mut hints = vec![("j/k", "scroll"), ("/", "find")];
            if has_thread_search {
                hints.push(("n/N", "match"));
            }
            hints.extend([
                ("r", "reply"),
                ("e", "edit"),
                ("x", status_label),
                ("p", pin_label),
                ("t", "tags"),
                ("y", "copy"),
            ]);
            if has_code_refs {
                hints.push(("[/]", "refs"));
                hints.push(("o", "open ref"));
            }
            hints.push(("R", "refresh"));
            if app.verbose {
                hints.push(("L", "logs"));
            }
            hints.push(("?", "help"));
            hints.push(if has_local_thread_search {
                ("q/Esc", "clear find")
            } else {
                ("q", "back")
            });
            hints
        }
    }
}

fn build_footer_hints_line(hints: &[(&str, &str)], max_width: u16, bar_bg: Color) -> Line<'static> {
    if max_width == 0 || hints.is_empty() {
        return Line::default();
    }

    let base = Style::default().bg(bar_bg);
    let key_style = base.fg(ACCENT_COLOR).add_modifier(Modifier::BOLD);
    let label_style = base.fg(Color::Gray);
    let sep_style = base.fg(Color::DarkGray);

    let usable = usize::from(max_width).saturating_sub(1);
    let pair_widths: Vec<usize> = hints
        .iter()
        .map(|(k, a)| str_width(k) + 1 + str_width(a))
        .collect();
    let total_width = 1 + pair_widths.iter().sum::<usize>() + hints.len().saturating_sub(1);

    if total_width <= usable {
        let mut spans = Vec::with_capacity(hints.len() * 3 + 1);
        spans.push(Span::styled(" ", sep_style));
        for (i, (k, a)) in hints.iter().enumerate() {
            if i > 0 {
                spans.push(Span::styled(" ", sep_style));
            }
            spans.push(Span::styled((*k).to_string(), key_style));
            spans.push(Span::styled(format!(":{a}"), label_style));
        }
        return Line::from(spans);
    }

    let limit = usable.saturating_sub(2);
    let mut spans = vec![Span::styled(" ", sep_style)];
    let mut used = 1usize;
    let mut emitted = 0usize;

    for ((k, a), pair_w) in hints.iter().zip(pair_widths.iter().copied()) {
        let sep_w = usize::from(emitted > 0);
        if used + sep_w + pair_w > limit {
            break;
        }
        if emitted > 0 {
            spans.push(Span::styled(" ", sep_style));
            used += 1;
        }
        spans.push(Span::styled((*k).to_string(), key_style));
        spans.push(Span::styled(format!(":{a}"), label_style));
        used += pair_w;
        emitted += 1;
    }

    if emitted == 0 {
        let (k, a) = hints[0];
        let clipped = truncate_ellipsis(&format!("{k}:{a}"), usable);
        spans.push(Span::styled(clipped, label_style));
        return Line::from(spans);
    }

    spans.push(Span::styled(" …", sep_style));
    Line::from(spans)
}

fn draw_footer(frame: &mut Frame<'_>, app: &App, area: Rect, monotonic_now: Instant) {
    let bar_bg = Color::Rgb(24, 27, 34);
    let line = if let Some(secs) = app.force_retry_armed_secs(monotonic_now) {
        let prompt = format!("Retrying in {secs}s — press R again to force retry");
        let msg = truncate_ellipsis(&prompt, usize::from(area.width).saturating_sub(2));
        Line::from(Span::styled(
            format!(" {msg}"),
            Style::default()
                .bg(bar_bg)
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ))
    } else if let Some(status) = &app.status {
        let color = if status.is_error {
            Color::LightRed
        } else {
            Color::LightCyan
        };
        let msg = truncate_ellipsis(&status.text, usize::from(area.width).saturating_sub(2));
        Line::from(Span::styled(
            format!(" {msg}"),
            Style::default()
                .bg(bar_bg)
                .fg(color)
                .add_modifier(Modifier::BOLD),
        ))
    } else {
        build_footer_hints_line(&footer_hints(app), area.width, bar_bg)
    };

    frame.render_widget(
        Paragraph::new(line).style(Style::default().bg(bar_bg)),
        area,
    );
}

fn help_overlay_rect(verbose: bool, area: Rect) -> Rect {
    let modal_w = area.width.saturating_sub(4).clamp(40, 74).min(area.width);
    let max_h = if verbose { 29 } else { 28 };
    let modal_h = area
        .height
        .saturating_sub(2)
        .clamp(12, max_h)
        .min(area.height);
    let x = area.x + area.width.saturating_sub(modal_w) / 2;
    let y = area.y + area.height.saturating_sub(modal_h) / 2;
    Rect::new(x, y, modal_w, modal_h)
}

fn help_overlay_lines(verbose: bool) -> Vec<Line<'static>> {
    let key_style = Style::default()
        .fg(Color::Yellow)
        .add_modifier(Modifier::BOLD);
    let sec_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);

    let mut lines = vec![
        Line::from(Span::styled("Global", sec_style)),
        Line::from(vec![
            Span::styled("  q / Esc     ", key_style),
            Span::raw("Clear search / Back to List View / Quit"),
        ]),
        Line::from(vec![
            Span::styled("  Ctrl+c      ", key_style),
            Span::raw("Quit immediately"),
        ]),
        Line::from(vec![
            Span::styled("  ?           ", key_style),
            Span::raw("Toggle this help overlay"),
        ]),
        Line::from(vec![
            Span::styled("  R           ", key_style),
            Span::raw("Refresh / Reconnect (R twice skips backoff)"),
        ]),
    ];
    if verbose {
        lines.push(Line::from(vec![
            Span::styled("  L           ", key_style),
            Span::raw("Toggle verbose log modal"),
        ]));
    }
    lines.extend([
        Line::raw(""),
        Line::from(Span::styled("List View", sec_style)),
        Line::from(vec![
            Span::styled("  j/k, ↑/↓    ", key_style),
            Span::raw("Move selection (Home/End jump)"),
        ]),
        Line::from(vec![
            Span::styled("  Enter       ", key_style),
            Span::raw("Open selected thread"),
        ]),
        Line::from(vec![
            Span::styled("  n           ", key_style),
            Span::raw("New item in $EDITOR"),
        ]),
        Line::from(vec![
            Span::styled("  /           ", key_style),
            Span::raw("Full-text search (FTS5)"),
        ]),
        Line::from(vec![
            Span::styled("  a           ", key_style),
            Span::raw("Toggle Current Repo vs All Repos"),
        ]),
        Line::from(vec![
            Span::styled("  Tab / s     ", key_style),
            Span::raw("Cycle kind / status filter"),
        ]),
        Line::from(vec![
            Span::styled("  t / p       ", key_style),
            Span::raw("Filter by tag / Toggle pin"),
        ]),
        Line::raw(""),
        Line::from(Span::styled("Thread View", sec_style)),
        Line::from(vec![
            Span::styled("  j/k, PgUp/Dn", key_style),
            Span::raw("Scroll thread (Home/End jump)"),
        ]),
        Line::from(vec![
            Span::styled("  /           ", key_style),
            Span::raw("Find within thread"),
        ]),
        Line::from(vec![
            Span::styled("  n / N       ", key_style),
            Span::raw("Next / previous search match"),
        ]),
        Line::from(vec![
            Span::styled("  r / e       ", key_style),
            Span::raw("Reply / Edit own item or comment in $EDITOR"),
        ]),
        Line::from(vec![
            Span::styled("  x / p / t   ", key_style),
            Span::raw("Close-Reopen / Pin / Edit tags"),
        ]),
        Line::from(vec![
            Span::styled("  y           ", key_style),
            Span::raw("Copy 'Refs #<id>' to clipboard"),
        ]),
        Line::from(vec![
            Span::styled("  ] / [       ", key_style),
            Span::raw("Cycle focused @ref snippet card"),
        ]),
        Line::from(vec![
            Span::styled("  o           ", key_style),
            Span::raw("Open focused @ref in $EDITOR +<line>"),
        ]),
    ]);
    lines
}

fn draw_help_overlay(frame: &mut Frame<'_>, app: &App, rect: Rect, lines: Vec<Line<'static>>) {
    frame.render_widget(Clear, rect);
    let block = modal_block(" Keybindings (press ? or Esc to close) ", ACCENT_COLOR);
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let overflows = app.help_total_lines > inner.height;
    let text_area = Rect {
        width: if overflows {
            inner.width.saturating_sub(1)
        } else {
            inner.width
        },
        ..inner
    };
    frame.render_widget(
        Paragraph::new(lines).scroll((app.help_scroll, 0)),
        text_area,
    );

    if overflows {
        let mut sb_state = ScrollbarState::new(usize::from(
            app.help_total_lines.saturating_sub(inner.height),
        ))
        .position(usize::from(app.help_scroll));
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None);
        frame.render_stateful_widget(scrollbar, inner, &mut sb_state);
    }
}

fn draw_verbose_log_overlay(frame: &mut Frame<'_>, app: &mut App, area: Rect) {
    let modal_w = area
        .width
        .saturating_sub(4)
        .max(area.width.min(40))
        .min(area.width);
    let modal_h = area
        .height
        .saturating_sub(4)
        .max(area.height.min(10))
        .min(area.height);
    let x = area.x + area.width.saturating_sub(modal_w) / 2;
    let y = area.y + area.height.saturating_sub(modal_h) / 2;
    let rect = Rect::new(x, y, modal_w, modal_h);

    let count = app.verbose_log.entries.len();
    let count_label = if count == 1 {
        "1 entry".to_string()
    } else {
        format!("{count} entries")
    };
    let mut status_parts = vec![count_label];
    if app.verbose_log.dropped_count > 0 {
        status_parts.push(format!("+{} older dropped", app.verbose_log.dropped_count));
    }
    if app.verbose_log.follow && count > 0 {
        status_parts.push("following".to_string());
    }
    let title = format!(" Verbose Log ({}) ", status_parts.join(" · "));

    frame.render_widget(Clear, rect);
    let block = modal_block(title, ACCENT_COLOR);
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    app.verbose_log.area = Some(rect);
    app.verbose_log.viewport_height = inner.height;

    if inner.width == 0 || inner.height == 0 {
        app.verbose_log.total_lines = 0;
        app.verbose_log.scroll = 0;
        return;
    }

    if app.verbose_log.entries.is_empty() {
        app.verbose_log.total_lines = 0;
        app.verbose_log.scroll = 0;
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                "No verbose output recorded yet.",
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            ))),
            inner,
        );
        return;
    }

    // Reserve 1 column for scrollbar when overflowing.
    let wrap_width = usize::from(inner.width.saturating_sub(1).max(1));
    let mut wrapped: Vec<Line<'static>> = Vec::with_capacity(count);
    for entry in &app.verbose_log.entries {
        let (tag_color, msg_color) = match entry.kind {
            LogKind::Request => (Color::Cyan, Color::White),
            LogKind::Response => (Color::Green, Color::White),
            LogKind::Info => (Color::LightBlue, Color::Gray),
            LogKind::Warning => (Color::Yellow, Color::Yellow),
            LogKind::Error => (Color::LightRed, Color::LightRed),
        };
        let line = Line::from(vec![
            Span::styled(
                format!("[{}] ", entry.timestamp_str()),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(
                format!("{} ", entry.kind.tag()),
                Style::default().fg(tag_color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(entry.message.clone(), Style::default().fg(msg_color)),
        ]);
        wrapped.extend(wrap_styled_line(line, wrap_width));
    }

    let total_lines = u16::try_from(wrapped.len()).unwrap_or(u16::MAX);
    let viewport_height = inner.height;
    app.verbose_log.total_lines = total_lines;
    if app.verbose_log.follow {
        app.verbose_log.scroll = app.verbose_log.max_scroll();
    } else {
        app.verbose_log.clamp_scroll();
    }
    let scroll = app.verbose_log.scroll;

    let overflows = total_lines > viewport_height;
    let text_area = Rect {
        width: if overflows {
            inner.width.saturating_sub(1)
        } else {
            inner.width
        },
        ..inner
    };
    frame.render_widget(
        Paragraph::new(Text::from(wrapped)).scroll((scroll, 0)),
        text_area,
    );

    if overflows {
        let mut sb_state =
            ScrollbarState::new(usize::from(total_lines.saturating_sub(viewport_height)))
                .position(usize::from(scroll));
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None);
        frame.render_stateful_widget(scrollbar, inner, &mut sb_state);
    }
}

fn draw_edit_picker_overlay(frame: &mut Frame<'_>, picker: &EditPickerState, area: Rect) {
    let modal_w = area.width.saturating_sub(4).clamp(36, 72).min(area.width);
    let desired_h = u16::try_from(picker.targets.len() + 4).unwrap_or(10);
    let modal_h = area
        .height
        .saturating_sub(2)
        .clamp(6, desired_h.clamp(6, 18))
        .min(area.height);
    let x = area.x + area.width.saturating_sub(modal_w) / 2;
    let y = area.y + area.height.saturating_sub(modal_h) / 2;
    let rect = Rect::new(x, y, modal_w, modal_h);

    frame.render_widget(Clear, rect);
    let block = modal_block(
        " Select target to edit (Enter: open, Esc: cancel) ",
        Color::Yellow,
    );
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let max_label_w = usize::from(inner.width).saturating_sub(3);
    let rows: Vec<ListItem<'static>> = picker
        .targets
        .iter()
        .map(|t| ListItem::new(truncate_ellipsis(&t.label, max_label_w)))
        .collect();
    let list = List::new(rows).highlight_symbol("▸ ").highlight_style(
        Style::default()
            .bg(Color::Rgb(45, 52, 68))
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    );
    let mut state = ListState::default();
    state.select(Some(picker.selected));
    frame.render_stateful_widget(list, inner, &mut state);
}

fn draw_draft_recovery_overlay(frame: &mut Frame<'_>, pending: &PendingDraft, area: Rect) {
    let modal_w = area.width.saturating_sub(4).clamp(40, 76).min(area.width);
    let modal_h = area.height.saturating_sub(2).clamp(8, 12).min(area.height);
    let x = area.x + area.width.saturating_sub(modal_w) / 2;
    let y = area.y + area.height.saturating_sub(modal_h) / 2;
    let rect = Rect::new(x, y, modal_w, modal_h);

    let lines = vec![
        Line::from(vec![
            Span::styled(
                format!("Failed to submit {}: ", pending.kind.label()),
                Style::default()
                    .fg(Color::LightRed)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                pending.error_message.clone(),
                Style::default().fg(Color::White),
            ),
        ]),
        Line::raw(""),
        Line::from(vec![
            Span::styled("Draft saved at: ", Style::default().fg(Color::Yellow)),
            Span::styled(
                pending.draft_path.display().to_string(),
                Style::default().fg(Color::Cyan),
            ),
        ]),
        Line::raw(""),
        Line::from(vec![
            Span::styled(
                "Enter / e",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" Re-open in $EDITOR with error note   "),
            Span::styled(
                "Esc / q",
                Style::default()
                    .fg(Color::Gray)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" Keep file & dismiss"),
        ]),
    ];

    frame.render_widget(Clear, rect);
    let block = modal_block(" Draft Preserved ", Color::Red);
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block),
        rect,
    );
}

#[cfg(test)]
mod tests {
    use lore_protocol::{Item, ThreadDetail};

    use super::*;

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-25T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn detail(created: &str, updated: &str) -> ThreadDetail {
        ThreadDetail {
            item: Item {
                id: 42,
                repo: "billing".to_string(),
                kind: ItemKind::Issue,
                status: ItemStatus::Open,
                pinned: false,
                title: "Retry loop drops backoff".to_string(),
                body: String::new(),
                author: "alice".to_string(),
                branch: Some("feat/retry".to_string()),
                commit_sha: Some("9f4a21c01234".to_string()),
                created_at: created.to_string(),
                updated_at: updated.to_string(),
            },
            tags: vec!["bug".to_string(), "ops".to_string()],
            code_refs: vec![],
            comments: vec![],
            commit_links: vec![],
        }
    }

    fn text(line: &Line<'_>) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn meta_timestamps_inline_on_wide_width() {
        let d = detail("2026-12-25T10:00:00Z", "2026-12-25T11:30:00Z");
        let lines = build_compact_meta_lines(&d, &[], now(), 200);
        assert_eq!(lines.len(), 3);
        assert!(
            text(&lines[1])
                .contains("by alice  ·  created 2h ago · updated 30m ago  branch: feat/retry"),
            "{:?}",
            text(&lines[1])
        );
    }

    #[test]
    fn meta_timestamps_own_line_on_medium_width() {
        let d = detail("2026-12-25T10:00:00Z", "2026-12-25T11:30:00Z");
        let lines = build_compact_meta_lines(&d, &[], now(), 82);
        assert_eq!(lines.len(), 4);
        assert!(!text(&lines[1]).contains("created"));
        assert_eq!(text(&lines[2]), "created 2h ago · updated 30m ago");
        assert!(lines[2].width() <= 82);
        assert!(text(&lines[3]).contains("tags: bug, ops"));
    }

    #[test]
    fn meta_timestamps_stack_on_very_narrow_width() {
        let d = detail("2026-10-01T12:00:00Z", "2026-11-15T12:00:00Z");
        let lines = build_compact_meta_lines(&d, &[], now(), 30);
        let texts: Vec<String> = lines.iter().map(text).collect();
        let c = texts
            .iter()
            .position(|t| t == "created 2026-10-01")
            .unwrap();
        let u = texts
            .iter()
            .position(|t| t == "updated 2026-11-15")
            .unwrap();
        assert_ne!(c, u);
        assert!(lines[c].width() <= 30 && lines[u].width() <= 30);
    }

    #[test]
    fn meta_timestamps_omit_updated_when_never_updated() {
        let d = detail("2026-12-25T10:00:00Z", "2026-12-25T10:00:00Z");
        for width in [200, 82, 30] {
            let lines = build_compact_meta_lines(&d, &[], now(), width);
            assert!(
                lines.iter().all(|l| !text(l).contains("updated")),
                "width {width}"
            );
            assert!(lines.iter().any(|l| text(l).contains("created 2h ago")));
        }
    }

    #[test]
    fn meta_timestamps_are_not_search_highlighted() {
        let d = detail("2026-12-25T10:00:00Z", "2026-12-25T11:30:00Z");
        let terms = parse_search_terms("created");
        let lines = build_compact_meta_lines(&d, &terms, now(), 82);
        let span = lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .find(|s| s.content.contains("created"))
            .expect("created span");
        assert_eq!(span.style, Style::default().fg(Color::DarkGray));
    }

    fn connected_app(initial_item_id: Option<i64>) -> App {
        let mut app = App::new(None, initial_item_id);
        app.connection = ConnectionState::Connected {
            user: "alice".to_string(),
            server_version: 1,
        };
        app
    }

    fn summary(id: i64, pinned: bool) -> ItemSummary {
        ItemSummary {
            id,
            repo: "billing".to_string(),
            kind: ItemKind::Issue,
            status: ItemStatus::Open,
            pinned,
            title: format!("Item {id}"),
            author: "alice".to_string(),
            branch: None,
            commit_sha: None,
            tags: vec![],
            comment_count: 0,
            created_at: "2026-12-25T10:00:00Z".to_string(),
            updated_at: "2026-12-25T10:00:00Z".to_string(),
        }
    }

    fn sample_code_ref(id: i64, comment_id: Option<i64>) -> lore_protocol::CodeRef {
        lore_protocol::CodeRef {
            id,
            item_id: 42,
            comment_id,
            ref_key: "src/lib.rs:1".to_string(),
            commit_sha: "9f4a21c01234567890abcdef".to_string(),
            path: "src/lib.rs".to_string(),
            start_line: 1,
            end_line: 1,
            highlight_line: Some(1),
            content: "fn main() {}".to_string(),
        }
    }

    #[test]
    fn footer_hints_list_view_dynamic_pin_and_search() {
        let mut app = connected_app(None);
        // Empty list falls back to p:pin.
        let hints = footer_hints(&app);
        assert!(hints.contains(&("p", "pin")));
        assert!(!hints.contains(&("p", "unpin")));
        assert!(hints.contains(&("q", "quit")));

        // Pinned highlighted item shows p:unpin.
        app.items = vec![summary(1, true), summary(2, false)];
        app.selected_idx = Some(0);
        let hints = footer_hints(&app);
        assert!(hints.contains(&("p", "unpin")));
        assert!(!hints.contains(&("p", "pin")));

        // Unpinned highlighted item shows p:pin; active search keeps dynamic p and switches exit hint.
        app.selected_idx = Some(1);
        app.filter.search = Some("backoff".to_string());
        let hints = footer_hints(&app);
        assert!(hints.contains(&("p", "pin")));
        assert!(!hints.contains(&("p", "unpin")));
        assert!(hints.contains(&("q/Esc", "clear search")));

        // Pinned item with active search shows both p:unpin and q/Esc:clear search.
        app.selected_idx = Some(0);
        let hints = footer_hints(&app);
        assert!(hints.contains(&("p", "unpin")));
        assert!(hints.contains(&("q/Esc", "clear search")));
    }

    #[test]
    fn footer_hints_thread_view_dynamic_status_pin_refs_and_search() {
        use crate::tui::state::ThreadState;
        use lore_protocol::{Comment, CommentDetail};

        let mut app = connected_app(Some(42));

        // While loading (detail: None), fall back to close/reopen + pin and omit ref hints.
        let hints = footer_hints(&app);
        assert!(hints.contains(&("x", "close/reopen")));
        assert!(hints.contains(&("p", "pin")));
        assert!(!hints.iter().any(|(k, _)| *k == "[/]" || *k == "o"));

        // Open + pinned + body @ref -> close, unpin, [/]:refs, o:open ref.
        let mut d = detail("2026-12-25T10:00:00Z", "2026-12-25T11:30:00Z");
        d.item.status = ItemStatus::Open;
        d.item.pinned = true;
        d.code_refs = vec![sample_code_ref(1, None)];
        app.thread = Some(ThreadState::from_loaded(d));
        let hints = footer_hints(&app);
        assert!(hints.contains(&("x", "close")));
        assert!(hints.contains(&("p", "unpin")));
        assert!(hints.contains(&("[/]", "refs")));
        assert!(hints.contains(&("o", "open ref")));
        assert!(!hints.contains(&("x", "close/reopen")));
        assert!(!hints.contains(&("o", "open")));
        assert!(hints.contains(&("q", "back")));

        // Closed + unpinned + no @refs -> reopen, pin, no [/] or o.
        let mut d = detail("2026-12-25T10:00:00Z", "2026-12-25T11:30:00Z");
        d.item.status = ItemStatus::Closed;
        d.item.pinned = false;
        app.thread = Some(ThreadState::from_loaded(d));
        let hints = footer_hints(&app);
        assert!(hints.contains(&("x", "reopen")));
        assert!(hints.contains(&("p", "pin")));
        assert!(!hints.iter().any(|(k, _)| *k == "[/]" || *k == "o"));

        // No body @ref, reply has @ref -> includes [/]:refs and o:open ref.
        let mut d = detail("2026-12-25T10:00:00Z", "2026-12-25T11:30:00Z");
        d.item.status = ItemStatus::Closed;
        d.item.pinned = true;
        d.comments.push(CommentDetail {
            comment: Comment {
                id: 10,
                item_id: 42,
                author: "bob".to_string(),
                body: "@ref src/lib.rs:1".to_string(),
                created_at: "2026-12-25T11:00:00Z".to_string(),
                updated_at: "2026-12-25T11:00:00Z".to_string(),
            },
            code_refs: vec![sample_code_ref(2, Some(10))],
        });
        app.thread = Some(ThreadState::from_loaded(d));
        let hints = footer_hints(&app);
        assert!(hints.contains(&("x", "reopen")));
        assert!(hints.contains(&("p", "unpin")));
        assert!(hints.contains(&("[/]", "refs")));
        assert!(hints.contains(&("o", "open ref")));

        // Local thread search preserves match/clear hints alongside dynamic labels.
        app.thread.as_mut().unwrap().search_override =
            ThreadSearchOverride::Local("fn".to_string());
        let hints = footer_hints(&app);
        assert!(hints.contains(&("n/N", "match")));
        assert!(hints.contains(&("x", "reopen")));
        assert!(hints.contains(&("p", "unpin")));
        assert!(hints.contains(&("[/]", "refs")));
        assert!(hints.contains(&("o", "open ref")));
        assert!(hints.contains(&("q/Esc", "clear find")));

        // Inherited thread search keeps n/N:match and uses q:back.
        app.thread.as_mut().unwrap().search_override = ThreadSearchOverride::Inherit;
        app.filter.search = Some("fn".to_string());
        let hints = footer_hints(&app);
        assert!(hints.contains(&("n/N", "match")));
        assert!(hints.contains(&("x", "reopen")));
        assert!(hints.contains(&("p", "unpin")));
        assert!(hints.contains(&("[/]", "refs")));
        assert!(hints.contains(&("o", "open ref")));
        assert!(hints.contains(&("q", "back")));
        assert!(!hints.contains(&("q/Esc", "clear find")));
    }

    #[test]
    fn footer_hints_show_logs_only_when_verbose() {
        let mut quiet = connected_app(None);
        assert!(!footer_hints(&quiet).contains(&("L", "logs")));

        quiet.connection = ConnectionState::Disconnected {
            reason: "eof".into(),
            phase: DisconnectPhase::ManualOnly,
        };
        assert!(!footer_hints(&quiet).contains(&("L", "logs")));

        let mut verbose_list = connected_app(None).with_verbose(true);
        let hints = footer_hints(&verbose_list);
        assert!(hints.contains(&("L", "logs")));
        let l_pos = hints.iter().position(|(k, _)| *k == "L").unwrap();
        let h_pos = hints.iter().position(|(k, _)| *k == "?").unwrap();
        assert!(l_pos < h_pos);

        verbose_list.connection = ConnectionState::Disconnected {
            reason: "eof".into(),
            phase: DisconnectPhase::ManualOnly,
        };
        assert!(footer_hints(&verbose_list).contains(&("L", "logs")));

        let mut verbose_thread = connected_app(Some(42)).with_verbose(true);
        assert!(footer_hints(&verbose_thread).contains(&("L", "logs")));
        verbose_thread.connection = ConnectionState::Disconnected {
            reason: "eof".into(),
            phase: DisconnectPhase::ManualOnly,
        };
        assert!(footer_hints(&verbose_thread).contains(&("L", "logs")));

        verbose_thread.verbose_log.open = true;
        assert_eq!(
            footer_hints(&verbose_thread),
            vec![
                ("j/k", "scroll"),
                ("G", "bottom"),
                ("c", "clear"),
                ("L/Esc", "close"),
            ]
        );
    }

    #[test]
    fn footer_hints_help_overlay_scroll_when_overflowing() {
        let mut app = connected_app(None);
        app.show_help = true;
        app.help_total_lines = 24;
        app.help_viewport_height = 20;
        assert_eq!(
            footer_hints(&app),
            vec![("j/k", "scroll"), ("?/Esc", "close")]
        );

        app.help_viewport_height = 24;
        assert_eq!(footer_hints(&app), vec![("?/Esc", "close")]);

        app.help_viewport_height = 28;
        assert_eq!(footer_hints(&app), vec![("?/Esc", "close")]);
    }
}
