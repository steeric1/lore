//! Ratatui layout and view rendering for `lore`.

use chrono::{DateTime, Utc};
use lore_protocol::{ItemKind, ItemStatus, ItemSummary, ThreadDetail};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph, Scrollbar,
    ScrollbarOrientation, ScrollbarState, Wrap,
};
use unicode_width::UnicodeWidthChar;

use crate::format::format_relative_time;
use crate::tui::highlight::ThreadRenderCache;
use crate::tui::state::{
    App, ConnectionState, EditPickerState, InputMode, PendingDraft, RepoScope, WIDE_SPLIT_THRESHOLD,
};

const ACCENT_COLOR: Color = Color::Cyan;
const MUTED_BORDER_COLOR: Color = Color::DarkGray;

fn has_active_modal(app: &App) -> bool {
    app.show_help || app.draft_recovery.is_some() || app.edit_picker.is_some()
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
    s.chars().map(|c| c.width().unwrap_or(0)).sum()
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
    let mut used = 0;
    for ch in s.chars() {
        let cw = ch.width().unwrap_or(0);
        if used + cw + 1 > max_width {
            break;
        }
        out.push(ch);
        used += cw;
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
    let area = frame.area();
    app.terminal_width = area.width;
    app.list_area = None;
    app.preview.area = None;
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

    draw_header(frame, app, header_area);
    if disconnected_height > 0 {
        draw_disconnected_banner(frame, app, banner_area);
    }

    match app.view {
        crate::tui::state::View::List => draw_list_view(frame, app, cache, main_area, now),
        crate::tui::state::View::Thread => draw_thread_view(frame, app, cache, main_area, now),
    }

    if input_height > 0 {
        draw_input_bar(frame, app, input_area);
    }
    draw_footer(frame, app, footer_area);

    if app.show_help {
        draw_help_overlay(frame, area);
    } else if let Some(pending) = &app.draft_recovery {
        draw_draft_recovery_overlay(frame, pending, area);
    } else if let Some(picker) = &app.edit_picker {
        draw_edit_picker_overlay(frame, picker, area);
    }
}

fn draw_header(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let scope_text = match &app.filter.scope {
        RepoScope::CurrentRepo(repo) => format!("repo: {repo}"),
        RepoScope::AllRepos => "ALL REPOS".to_string(),
    };
    let count_text = if app.list_loading && !app.items_loaded {
        "loading…".to_string()
    } else if app.items.len() == 1 {
        "1 item".to_string()
    } else {
        format!("{} items", app.items.len())
    };

    let (conn_label, conn_style) = match &app.connection {
        ConnectionState::Connected { user, .. } => (
            format!("● {user}"),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        ConnectionState::Connecting => (
            "◌ connecting…".to_string(),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        ConnectionState::Disconnected { .. } => (
            "✕ disconnected".to_string(),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ),
    };

    let bar_bg = Color::Rgb(30, 34, 42);
    let base = Style::default().bg(bar_bg).fg(Color::White);

    let mut left_spans = vec![
        Span::styled(
            " lore ",
            base.fg(Color::Black)
                .bg(ACCENT_COLOR)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" ", base),
        Span::styled(
            scope_text,
            base.fg(ACCENT_COLOR).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" │ ", base.fg(Color::DarkGray)),
        Span::styled(app.filter.status.label(), base.fg(Color::Yellow)),
        Span::styled(" · ", base.fg(Color::DarkGray)),
        Span::styled(app.filter.kind.label(), base.fg(Color::Magenta)),
    ];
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

    let left_width: usize = left_spans.iter().map(|s| str_width(&s.content)).sum();
    let right_width = str_width(&conn_label) + 1;
    let total_w = usize::from(area.width);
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

fn draw_disconnected_banner(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let reason = match &app.connection {
        ConnectionState::Disconnected { reason } => reason.trim(),
        _ => "",
    };
    let prefix = " Disconnected — press R to reconnect";
    let text = if reason.is_empty() || usize::from(area.width) <= str_width(prefix) + 5 {
        prefix.to_string()
    } else {
        let avail = usize::from(area.width).saturating_sub(str_width(prefix) + 4);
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
        spans.push(Span::styled(
            format!("{repo_part} "),
            Style::default().fg(Color::Cyan),
        ));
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
        spans.push(Span::styled(
            clipped_title,
            Style::default().fg(Color::White),
        ));
        spans.push(Span::raw(" ".repeat(title_pad + 1)));
        spans.push(Span::styled(
            clipped_tags,
            Style::default().fg(Color::LightBlue),
        ));
    } else {
        let clipped_title = truncate_ellipsis(&item.title, middle_budget);
        let title_pad = middle_budget.saturating_sub(str_width(&clipped_title));
        spans.push(Span::styled(
            clipped_title,
            Style::default().fg(Color::White),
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

    // Reserve 2 columns for highlight symbol (`> `).
    let row_width = usize::from(inner.width).saturating_sub(2);
    let rows: Vec<ListItem<'static>> = app
        .items
        .iter()
        .map(|it| format_list_row(it, row_width, show_repo, now))
        .collect();

    let list = List::new(rows).highlight_symbol("▸ ").highlight_style(
        Style::default()
            .bg(Color::Rgb(45, 52, 68))
            .add_modifier(Modifier::BOLD),
    );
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
    let title = match app.selected_item() {
        Some(item) => format!(" Preview #{} — Enter to open ", item.id),
        None => " Preview ".to_string(),
    };
    let block = pane_block(title, focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(detail) = app.preview.detail.clone() else {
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

    let meta_lines = build_compact_meta_lines(&detail, now);
    // Reserve one empty separator line below the metadata block (including tags when present)
    // so thread content never sits flush against the header, even while scrolling.
    let meta_height = u16::try_from(meta_lines.len() + 1).unwrap_or(4);
    let [meta_area, feed_area] =
        Layout::vertical([Constraint::Length(meta_height), Constraint::Min(1)]).areas(inner);

    frame.render_widget(Paragraph::new(meta_lines), meta_area);

    // Reserve 1 column for scrollbar when overflowing.
    let content_width = feed_area.width.saturating_sub(1);
    let rendered = cache.get_or_render_preview(
        &detail,
        content_width,
        &app.preview.stale_badges,
        app.preview.stale_rev,
        now,
    );
    let total_lines = u16::try_from(rendered.lines.len()).unwrap_or(u16::MAX);
    let viewport_height = feed_area.height;
    let lines = rendered.lines.clone();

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

fn build_compact_meta_lines(detail: &ThreadDetail, now: DateTime<Utc>) -> Vec<Line<'static>> {
    let item = &detail.item;
    let (kind_str, kind_color) = kind_badge(item.kind);
    let mut title_spans = vec![
        Span::styled(
            format!("#{} ", item.id),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            item.title.clone(),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
    ];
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
        Span::styled(item.repo.clone(), Style::default().fg(Color::Cyan)),
        Span::styled("  by ", Style::default().fg(Color::DarkGray)),
        Span::styled(item.author.clone(), Style::default().fg(Color::White)),
        Span::styled(
            format!(
                "  ·  updated {}",
                format_relative_time(&item.updated_at, now)
            ),
            Style::default().fg(Color::DarkGray),
        ),
    ];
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

    let mut lines = vec![Line::from(title_spans), Line::from(info_spans)];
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
    let Some(thread) = app.thread.as_ref() else {
        return;
    };

    let focused = !has_active_modal(app);

    let Some(detail) = thread.detail.clone() else {
        let block = pane_block(format!(" Thread #{} ", thread.item_id), focused);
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

    let meta_lines = build_compact_meta_lines(&detail, now);
    let meta_height = u16::try_from(meta_lines.len() + 2).unwrap_or(5);
    let [meta_area, feed_area] =
        Layout::vertical([Constraint::Length(meta_height), Constraint::Min(1)]).areas(area);

    let meta_block = pane_block(format!(" #{} ", detail.item.id), false);
    frame.render_widget(Paragraph::new(meta_lines).block(meta_block), meta_area);

    let feed_block = pane_block(
        if thread.loading {
            " Discussion (refreshing…) "
        } else {
            " Discussion "
        },
        focused,
    );
    let feed_inner = feed_block.inner(feed_area);
    frame.render_widget(feed_block, feed_area);

    // Reserve 1 column for scrollbar when overflowing.
    let content_width = feed_inner.width.saturating_sub(1);
    let rendered = cache.get_or_render_thread(
        &detail,
        content_width,
        thread.focused_ref,
        &thread.stale_badges,
        thread.stale_rev,
        now,
    );
    let total_lines = u16::try_from(rendered.lines.len()).unwrap_or(u16::MAX);
    let viewport_height = feed_inner.height;
    let ref_spans = rendered.ref_spans.clone();
    let lines = rendered.lines.clone();

    let scroll = if let Some(thread_mut) = &mut app.thread {
        thread_mut.feed_area = Some(feed_area);
        thread_mut.viewport_height = viewport_height;
        thread_mut.total_lines = total_lines;
        thread_mut.ref_count = ref_spans.len();
        thread_mut.ref_spans = ref_spans;
        thread_mut.clamp_scroll();
        thread_mut.scroll
    } else {
        0
    };

    let text_area = Rect {
        width: content_width,
        ..feed_inner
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
        frame.render_stateful_widget(scrollbar, feed_inner, &mut sb_state);
    }
}

fn draw_input_bar(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let (prompt, buffer, cursor) = match &app.input {
        InputMode::Search { buffer, cursor, .. } => ("Search: ", buffer.as_str(), *cursor),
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

    let prefix_w: usize = buffer
        .chars()
        .take(cursor)
        .map(|c| c.width().unwrap_or(0))
        .sum();
    let cx = area
        .x
        .saturating_add(u16::try_from(str_width(prompt) + prefix_w).unwrap_or(u16::MAX))
        .min(area.x.saturating_add(area.width.saturating_sub(1)));
    frame.set_cursor_position(Position::new(cx, area.y));
}

fn footer_hints(app: &App) -> &'static [(&'static str, &'static str)] {
    if app.show_help {
        return &[("?/Esc", "close")];
    }
    if app.draft_recovery.is_some() {
        return &[("Enter/e", "reopen"), ("Esc/q", "dismiss")];
    }
    if app.edit_picker.is_some() {
        return &[("j/k", "select"), ("Enter", "open"), ("Esc", "cancel")];
    }
    match &app.input {
        InputMode::Search { .. } => {
            return &[("Enter", "search"), ("Esc", "cancel"), ("Ctrl+u", "clear")];
        }
        InputMode::TagFilter { .. } => {
            return &[
                ("Enter", "apply tag"),
                ("Esc", "cancel"),
                ("Ctrl+u", "clear"),
            ];
        }
        InputMode::EditTags { .. } => {
            return &[
                ("Enter", "save tags"),
                ("Esc", "cancel"),
                ("Ctrl+u", "clear"),
            ];
        }
        InputMode::None => {}
    }
    if matches!(app.connection, ConnectionState::Disconnected { .. }) {
        return match app.view {
            crate::tui::state::View::List => &[
                ("R", "reconnect"),
                ("j/k", "nav"),
                ("?", "help"),
                ("q", "quit"),
            ],
            crate::tui::state::View::Thread => &[
                ("R", "reconnect"),
                ("j/k", "scroll"),
                ("?", "help"),
                ("q", "back"),
            ],
        };
    }
    match app.view {
        crate::tui::state::View::List => &[
            ("j/k", "nav"),
            ("Enter", "open"),
            ("n", "new"),
            ("/", "search"),
            ("a", "repo"),
            ("Tab", "kind"),
            ("s", "status"),
            ("t", "tag"),
            ("p", "pin"),
            ("R", "refresh"),
            ("?", "help"),
            ("q", "quit"),
        ],
        crate::tui::state::View::Thread => &[
            ("j/k", "scroll"),
            ("r", "reply"),
            ("e", "edit"),
            ("x", "close/reopen"),
            ("p", "pin"),
            ("t", "tags"),
            ("y", "copy"),
            ("[/]", "refs"),
            ("o", "open"),
            ("R", "refresh"),
            ("?", "help"),
            ("q", "back"),
        ],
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

fn draw_footer(frame: &mut Frame<'_>, app: &App, area: Rect) {
    let bar_bg = Color::Rgb(24, 27, 34);
    let line = if let Some(status) = &app.status {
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
        build_footer_hints_line(footer_hints(app), area.width, bar_bg)
    };

    frame.render_widget(
        Paragraph::new(line).style(Style::default().bg(bar_bg)),
        area,
    );
}

fn draw_help_overlay(frame: &mut Frame<'_>, area: Rect) {
    let modal_w = area.width.saturating_sub(4).clamp(40, 74).min(area.width);
    let modal_h = area.height.saturating_sub(2).clamp(12, 26).min(area.height);
    let x = area.x + area.width.saturating_sub(modal_w) / 2;
    let y = area.y + area.height.saturating_sub(modal_h) / 2;
    let rect = Rect::new(x, y, modal_w, modal_h);

    let key_style = Style::default()
        .fg(Color::Yellow)
        .add_modifier(Modifier::BOLD);
    let sec_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);

    let lines = vec![
        Line::from(Span::styled("Global", sec_style)),
        Line::from(vec![
            Span::styled("  q / Esc     ", key_style),
            Span::raw("Back to List View / Quit"),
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
            Span::raw("Refresh (or reconnect when disconnected)"),
        ]),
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
    ];

    frame.render_widget(Clear, rect);
    let block = modal_block(" Keybindings (press ? or Esc to close) ", ACCENT_COLOR);
    frame.render_widget(Paragraph::new(lines).block(block), rect);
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
