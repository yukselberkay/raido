use crate::{
    app::{App, InputKind, Mode, Pane, PickerRow, ThemeChoice},
    archive::ArchiveView,
    config::{color, Theme},
    editor::Buffer,
    gitgraph::{self, Focus as GitFocus, GitView, RefKind},
    hex::HexView,
    lsp::Diagnostic,
    markdown, minimap,
    quickdiff::Change,
    review::{self, ChangesView},
    sheet::{self, Align, Drawn, Kind, SheetView, ROW_LINES},
    workspace::{printable, Mark},
};
use ratatui::{
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap},
    Frame,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

fn panel<'a>(title: impl Into<Line<'a>>, theme: &Theme, active: bool) -> Block<'a> {
    Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(color(if active {
            &theme.accent
        } else {
            &theme.border
        })))
        .title(title)
        .title_style(Style::default().fg(color(if active { &theme.accent } else { &theme.muted })))
}
/// A pane's (or the explorer's, the Git section's) frame. The one taking your keys
/// carries Raido's ◉ in the accent color before its title.
fn pane_panel<'a>(title: &str, theme: &Theme, active: bool) -> Block<'a> {
    let title = if active {
        Line::from(vec![
            Span::styled(
                " ◉",
                Style::default()
                    .fg(color(&theme.accent))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(title.to_string()),
        ])
    } else {
        Line::from(title.to_string())
    };
    panel(title, theme, active)
}
fn text(frame: &mut Frame, area: Rect, value: impl Into<String>, fg: Color) {
    // Never past the screen's edge: drawing there panics.
    let area = area.intersection(frame.area());
    if area.height > 0 && area.width > 0 {
        frame.render_widget(
            Paragraph::new(value.into()).style(Style::default().fg(fg)),
            area,
        );
    }
}

pub fn draw(frame: &mut Frame, app: &mut App) {
    let area = frame.area();
    let theme = app.theme.clone();
    frame.render_widget(
        Block::default().style(
            Style::default()
                .bg(color(&theme.background))
                .fg(color(&theme.foreground)),
        ),
        area,
    );
    if area.width < 45 || area.height < 12 {
        frame.render_widget(
            Paragraph::new(
                "RAIDO\nTerminal too small.\nResize to at least 45 × 12.\nCtrl-q to quit.",
            )
            .alignment(Alignment::Center),
            area,
        );
        return;
    }
    let layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(2),
        ])
        .split(area);
    // Copy view: only the focused pane's text, so a mouse selection takes nothing else.
    let bare = app.copy_view.is_some();
    let root = app.root.file_name().unwrap_or_default().to_string_lossy();
    let mut title = vec![Span::styled(
        " ◉ RAIDO ",
        Style::default()
            .fg(color(&theme.background))
            .bg(color(&theme.accent))
            .add_modifier(Modifier::BOLD),
    )];
    // The project you're working on carries on from Raido's badge, like a
    // breadcrumb: its name in bold on a band of its own, behind a folder where the
    // font has one. A long name is cut so the dock tabs beside it still fit.
    let band = Style::default().bg(color(&theme.selection));
    title.push(Span::styled(" ", band));
    if app.config.icons == crate::config::Icons::Nerd {
        title.push(Span::styled("\u{f07c} ", band.fg(color(&theme.secondary))));
    }
    title.push(Span::styled(
        shorten(&printable(&root), (area.width / 3) as usize),
        band.fg(color(&theme.foreground))
            .add_modifier(Modifier::BOLD),
    ));
    title.push(Span::styled(" ", band));
    let title = Line::from(title);
    let title_width = title.width() as u16;
    if !bare {
        frame.render_widget(
            Paragraph::new(title),
            Rect::new(area.x, area.y, area.width, 1),
        );
    }
    app.dock_tabs.clear();
    let end = if area.width > 110 {
        area.right() - 45
    } else {
        area.right()
    };
    let mut x = area.x + title_width + 2;
    // Ctrl-b y: a reminder that the mouse is the terminal's until it's taken back.
    if !bare && app.mouse_released {
        let badges = [
            format!(
                " ⇱ MOUSE RELEASED · select, {} · Ctrl-b y takes it back ",
                crate::platform::COPY_KEY
            ),
            " ⇱ MOUSE RELEASED · Ctrl-b y ".into(),
            " ⇱ MOUSE ".into(),
        ];
        if let Some(badge) = badges.iter().find(|b| x + b.chars().count() as u16 <= end) {
            let width = badge.chars().count() as u16;
            frame.render_widget(
                Paragraph::new(badge.as_str()).style(
                    Style::default()
                        .fg(color(&theme.background))
                        .bg(color(&theme.warning))
                        .add_modifier(Modifier::BOLD),
                ),
                Rect::new(x, area.y, width, 1),
            );
            x += width + 1;
        }
    }
    if !bare && !app.docked.is_empty() {
        dock_tabs(frame, app, x, end, area.y);
    }
    if area.width > 110 && !bare {
        let right = format!(
            "{}  ·  {} panes ",
            if app.git.branch.is_empty() {
                "local"
            } else {
                &app.git.branch
            },
            app.visible().len()
        );
        frame.render_widget(
            Paragraph::new(right)
                .style(Style::default().fg(color(&theme.muted)))
                .alignment(Alignment::Right),
            Rect::new(area.x + area.width - 45, area.y, 45, 1),
        );
    }
    let body = if bare { area } else { layout[1] };
    app.explorer_rows = Rect::default();
    app.git_area = Rect::default();
    app.help_area = Rect::default();
    // In a small window the sidebar hides by itself, so the code keeps its room;
    // opened by hand (Ctrl-e, Ctrl-b g, :files) it shows while you use it, and
    // Ctrl-b s keeps it. On narrower screens the open guide takes its room.
    let (room, git_room) = app.sidebar_room(area.width, area.height);
    let kept = app.sidebar_pinned || app.sidebar_focus;
    let sidebar_shown = !bare
        && app.sidebar_visible
        && ((room && !(app.help && area.width < 140)) || kept && body.width >= 45);
    if !bare && app.sidebar_visible {
        if !room && !kept && app.sidebar_had_room == Some(true) {
            app.notice("Sidebar hidden to give the code room · Ctrl-e opens it, Ctrl-b s keeps it");
        }
        app.sidebar_had_room = Some(room);
    }
    app.sidebar_shown = sidebar_shown;
    let content = if sidebar_shown {
        // Without room, the panes keep 25 columns beside it.
        let width = if room {
            app.config.sidebar_width
        } else {
            app.config.sidebar_width.min(body.width.saturating_sub(25))
        };
        let columns = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(width), Constraint::Min(25)])
            .split(body);
        let git = git_room || app.git_focus || app.sidebar_pinned;
        sidebar(frame, app, columns[0], git);
        columns[1]
    } else {
        body
    };
    // The guide docks on the right so the panes and command line stay usable.
    let content = if app.help && !bare {
        let width = if content.width >= 110 {
            (content.width * 45 / 100).clamp(56, 86)
        } else if content.width >= 70 {
            // Keep ~30 columns for your work and give the guide the rest, up to 56.
            (content.width / 2).max(content.width.saturating_sub(30).min(56))
        } else {
            // Too small to share: the guide covers the panes; F1 gives them back.
            content.width
        };
        let guide = Rect::new(content.right() - width, content.y, width, content.height);
        help(frame, app, guide);
        app.help_area = guide;
        Rect::new(content.x, content.y, content.width - width, content.height)
    } else {
        content
    };
    app.rectangles.clear();
    app.minimaps.clear();
    if app.zoom || bare {
        app.rectangles.push((app.focused, content));
        app.panes_area = Rect::default();
    } else {
        app.tiles.layout(content, &app.docked, &mut app.rectangles);
        app.panes_area = content;
    }
    let rectangles = app.rectangles.clone();
    let selection = app.selection();
    let customs = app.custom_agents();
    // Launcher: the CLIs that would reopen a closed pane's conversation.
    let reopen: Vec<&str> = ["codex", "claude", "gemini", "agy", "opencode"]
        .into_iter()
        .filter(|p| app.reopens(p))
        .collect();
    let fresh = app.fresh_launch;
    // The terminal rows a mouse selection is on that run on into the next row.
    let mut wrapped = Vec::new();
    for (id, rect) in rectangles {
        let active = id == app.focused && !app.sidebar_focus;
        let number = app.pane_number(id);
        let title = match app.panes.get(&id) {
            Some(Pane::Editor(buffer)) => format!(
                " {} {}{} ",
                number,
                printable(&app.buffers[*buffer].name()),
                if app.buffers[*buffer].dirty {
                    " ●"
                } else {
                    ""
                }
            ),
            Some(Pane::Preview(p)) => format!(
                " {} {} · preview{} ",
                number,
                printable(&app.buffers[p.buffer].name()),
                if app.buffers[p.buffer].dirty {
                    " ●"
                } else {
                    ""
                }
            ),
            Some(Pane::Terminal(t)) => format!(
                " {} {}{}{} ",
                number,
                t.title,
                if app.copy.as_ref().is_some_and(|c| c.pane == id) {
                    " · COPY"
                } else if t.exited.is_some() {
                    " · exited"
                } else {
                    " · live"
                },
                // An AI pane's changes waiting for review.
                match app.changes.by(&t.title) {
                    0 => String::new(),
                    n => format!(" · ✎ {} · ^B v", review::files(n)),
                }
            ),
            Some(Pane::Git(view)) => format!(
                " {} GIT · {} ",
                number,
                match &view.only {
                    Some(name) => format!("{} only · a shows all", printable(name)),
                    None => "all branches".into(),
                }
            ),
            Some(Pane::Archive(view)) => format!(
                " {} {} · archive · read-only{} ",
                number,
                printable(
                    &view
                        .path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                ),
                if view.peeked { " · preview" } else { "" }
            ),
            Some(Pane::Hex(view)) => format!(
                " {} {} · hex · read-only{} ",
                number,
                printable(
                    &view
                        .path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                ),
                if view.peeked { " · preview" } else { "" }
            ),
            Some(Pane::Sheet(view)) if view.buffer.is_some() => {
                let buffer = &app.buffers[view.buffer.unwrap_or_default()];
                format!(
                    " {} {} · grid{} ",
                    number,
                    printable(&buffer.name()),
                    if buffer.dirty { " ●" } else { "" }
                )
            }
            Some(Pane::Sheet(view)) => format!(
                " {} {}{} · read-only{} ",
                number,
                printable(
                    &view
                        .path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                ),
                view.sheet()
                    .filter(|_| view.sheets.len() > 1)
                    .map(|s| format!(" · {}", printable(&s.name)))
                    .unwrap_or_default(),
                if view.peeked { " · preview" } else { "" }
            ),
            Some(Pane::Changes(_)) => {
                let (added, removed) = app.changes.totals();
                match app.changes.files.len() {
                    0 => format!(" {} CHANGES · nothing to review ", number),
                    n => format!(
                        " {} CHANGES · {} +{added} −{removed} ",
                        number,
                        review::files(n)
                    ),
                }
            }
            Some(Pane::Docs(view)) => format!(
                " {} DOCS{}{} ",
                number,
                view.context
                    .as_ref()
                    .filter(|c| c.language != "Plain text")
                    .map(|c| format!(" · {}", printable(&c.language)))
                    .unwrap_or_default(),
                if view.asking.is_some() {
                    " · answering"
                } else {
                    ""
                }
            ),
            _ => format!(" {} AI / copilot ", number),
        };
        let inner = if bare {
            rect
        } else {
            let mut block = pane_panel(&title, &theme, active);
            // An AI pane's model and effort, at the bottom right of its frame.
            let in_use = app
                .agent_models
                .get(&id)
                .and_then(|w| w.in_use.as_ref())
                .filter(
                    |_| matches!(app.panes.get(&id), Some(Pane::Terminal(t)) if t.exited.is_none()),
                )
                .and_then(|m| m.label(usize::from(rect.width.saturating_sub(4))));
            // The review's file under the cursor, there the same way.
            let reviewing = match app.panes.get_mut(&id) {
                Some(Pane::Changes(view)) => {
                    view.sync(&app.changes);
                    view.place(&app.changes, usize::from(rect.width.saturating_sub(4)))
                }
                _ => None,
            };
            if let Some(label) = in_use.or(reviewing) {
                let shade = if active { &theme.accent } else { &theme.muted };
                block = block.title_bottom(
                    Line::styled(label, Style::default().fg(color(shade))).right_aligned(),
                );
            }
            let inner = block.inner(rect);
            frame.render_widget(block, rect);
            // Maximized (Ctrl-b z): say so, and that other panes are still running.
            let hidden = app.visible().len().saturating_sub(1);
            if app.zoom && hidden > 0 {
                let badge = [
                    format!(
                        " ⛶ MAXIMIZED · {hidden} more {} · Ctrl-b z restores ",
                        if hidden == 1 { "pane" } else { "panes" }
                    ),
                    format!(
                        " ⛶ +{hidden} {} · Ctrl-b z ",
                        if hidden == 1 { "pane" } else { "panes" }
                    ),
                    format!(" ⛶ +{hidden} "),
                ];
                let room = rect
                    .width
                    .saturating_sub(title.chars().count() as u16 + 4 + if active { 2 } else { 0 });
                if let Some(badge) = badge.iter().find(|b| b.chars().count() as u16 <= room) {
                    let width = badge.chars().count() as u16;
                    frame.render_widget(
                        Paragraph::new(badge.clone()).style(
                            Style::default()
                                .fg(color(&theme.background))
                                .bg(color(&theme.accent))
                                .add_modifier(Modifier::BOLD),
                        ),
                        Rect::new(rect.right() - 2 - width, rect.y, width, 1),
                    );
                }
            }
            inner
        };
        if inner.width < 2 || inner.height < 1 {
            continue;
        }
        match app.panes.get_mut(&id) {
            Some(Pane::Editor(buffer_id)) => {
                let buffer_id = *buffer_id;
                let buffer = &mut app.buffers[buffer_id];
                let footer = !bare && inner.height > 3;
                let height = inner.height - u16::from(footer);
                if buffer.row < buffer.scroll {
                    buffer.scroll = buffer.row;
                }
                if buffer.row >= buffer.scroll + height as usize {
                    buffer.scroll = buffer.row.saturating_sub(height.saturating_sub(1) as usize);
                }
                let more = app
                    .syntax
                    .prepare(buffer_id, buffer, buffer.scroll + height as usize);
                // The minimap's lines are highlighted after the screen's, a little
                // each frame (64 lines take about 5 ms); meanwhile they keep the
                // colors they had.
                let gutter = buffer.lines().to_string().len().max(3) as u16 + 2;
                let map = app.config.minimap && !bare && minimap::fits(inner.width, gutter);
                if map && !more {
                    let top = minimap::top(buffer.lines(), buffer.scroll, height.into(), height);
                    let end = top + usize::from(height) * minimap::LINES;
                    app.redraw |= app.syntax.prepare_lines(buffer_id, buffer, end, 64);
                } else {
                    app.redraw |= more;
                }
                let code = Rect::new(
                    inner.x,
                    inner.y,
                    inner.width - if map { minimap::SPACE } else { 0 },
                    height,
                );
                let lines = app.syntax.cache.get(&buffer_id).map(|c| &c.lines);
                let selection = if active { selection } else { None };
                // A note drawn rendered: the focused pane's cursor line shows its
                // Markdown, to edit.
                let live = app
                    .live
                    .get(
                        buffer_id,
                        buffer,
                        app.config.markdown_live && !bare,
                        &app.syntax,
                    )
                    .map(|doc| (doc, active.then_some(buffer.row)));
                let diagnostics = app
                    .lsp
                    .diagnostics
                    .get(&buffer_id)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let changes = app
                    .diffs
                    .get(&buffer_id)
                    .map(|d| d.marks.as_slice())
                    .unwrap_or_default();
                let cursor = editor(
                    frame,
                    buffer,
                    lines,
                    selection,
                    diagnostics,
                    changes,
                    code,
                    &theme,
                    active && app.input.is_none(),
                    app.config.relative_numbers,
                    app.config.inline_diagnostics,
                    app.config.tab_width,
                    bare,
                    live,
                );
                if active {
                    app.cursor_at = cursor;
                }
                if map {
                    let area = Rect::new(code.right(), inner.y, minimap::SPACE, height);
                    let cache = app.syntax.cache.get_mut(&buffer_id);
                    let (highlight, shades) = match cache {
                        Some(c) => (Some(&c.lines), Some(&mut c.shades)),
                        None => (None, None),
                    };
                    let sources = minimap::Sources {
                        highlight,
                        shades,
                        diagnostics,
                        changes,
                        tab: app.config.tab_width.max(1),
                    };
                    let top = minimap::draw(frame, area, buffer, height.into(), sources, &theme);
                    app.minimaps.push(minimap::Placed {
                        pane: id,
                        area,
                        top,
                        lines: buffer.lines(),
                        scroll: buffer.scroll,
                        view: height.into(),
                    });
                }
                if footer {
                    let area = Rect::new(inner.x, inner.bottom() - 1, inner.width, 1);
                    // The diagnostic under the cursor line replaces the status details.
                    if let Some(d) = diagnostics.iter().find(|d| d.row == buffer.row) {
                        text(
                            frame,
                            area,
                            format!(" ● {}", printable(&d.message)),
                            severity_color(&theme, d.severity),
                        );
                    } else {
                        let compose = buffer
                            .path
                            .as_deref()
                            .is_some_and(crate::language::is_compose);
                        let shell = crate::language::shell(
                            buffer.path.as_deref(),
                            &crate::language::first_line(buffer),
                        );
                        let language = match shell {
                            _ if compose => "Docker Compose".to_string(),
                            Some(shell) => format!("Shell ({})", shell.name()),
                            None if app.live.rendered(
                                buffer_id,
                                buffer,
                                app.config.markdown_live,
                            ) =>
                            {
                                format!("{} · rendered (^B R)", app.syntax.language(buffer))
                            }
                            None => app.syntax.language(buffer),
                        };
                        let errors = diagnostics.iter().filter(|d| d.severity == 1).count();
                        let warnings = diagnostics.iter().filter(|d| d.severity == 2).count();
                        let mut server = app
                            .lsp
                            .status(buffer_id, buffer)
                            .map(|s| format!("  ·  {s}"))
                            .unwrap_or_default();
                        if errors + warnings > 0 {
                            server.push_str(&format!("  ·  {errors}E {warnings}W"));
                        }
                        let detail = format!(
                            " {language}{server}  ·  {} / {}     {}:{}  {}%",
                            buffer.encoding.name(buffer.bom),
                            match (buffer.crlf, buffer.eol_changed) {
                                (false, false) => "LF",
                                (false, true) => "CRLF→LF",
                                (true, false) => "CRLF",
                                (true, true) => "LF→CRLF",
                            },
                            buffer.row + 1,
                            buffer.col + 1,
                            (buffer.row + 1) * 100 / buffer.lines()
                        );
                        text(frame, area, detail, color(&theme.muted));
                    }
                }
            }
            Some(Pane::Terminal(_)) if app.copy.as_ref().is_some_and(|c| c.pane == id) => {
                if let Some(mode) = app.copy.as_mut() {
                    copy_mode(frame, mode, inner, &theme);
                }
            }
            Some(Pane::Terminal(terminal)) => {
                let _ = terminal.resize(inner.height, inner.width);
                if let Ok(parser) = terminal.parser.lock() {
                    let screen = parser.screen();
                    // A pane smaller than the terminal's minimum shows the rows
                    // around the cursor, where the prompt is.
                    let (height, _) = screen.size();
                    let (cursor_row, _) = screen.cursor_position();
                    let top = if height > inner.height {
                        cursor_row
                            .saturating_sub(inner.height - 1)
                            .min(height - inner.height)
                    } else {
                        0
                    };
                    let selecting = app.grab.as_ref().is_some_and(|g| g.pane == id);
                    if selecting || app.link_click.is_some_and(|(pane, ..)| pane == id) {
                        wrapped = (0..inner.height)
                            .map(|row| screen.row_wrapped(row + top))
                            .collect();
                    }
                    for row in 0..inner.height {
                        for col in 0..inner.width {
                            if let Some(cell) = screen.cell(row + top, col) {
                                if cell.is_wide_continuation() {
                                    continue;
                                }
                                let style = cell_style(cell, &theme);
                                let contents = cell.contents();
                                let symbol = if contents.is_empty() { " " } else { &contents };
                                let x = inner.x + col;
                                let y = inner.y + row;
                                frame.buffer_mut().set_stringn(
                                    x,
                                    y,
                                    symbol,
                                    (inner.width - col) as usize,
                                    style,
                                );
                            }
                        }
                    }
                    if active
                        && app.input.is_none()
                        && !screen.hide_cursor()
                        && screen.scrollback() == 0
                        && terminal.exited.is_none()
                    {
                        let (row, col) = screen.cursor_position();
                        if row >= top && row - top < inner.height && col < inner.width {
                            frame.set_cursor_position((inner.x + col, inner.y + row - top));
                        }
                    }
                    let back = screen.scrollback();
                    if back > 0 && !bare {
                        let hint = format!(" ↑ {back} lines · ↑↓ PgUp PgDn scroll · End returns ");
                        let width = (hint.chars().count() as u16).min(inner.width);
                        text(
                            frame,
                            Rect::new(inner.right() - width, inner.y, width, 1),
                            hint,
                            color(&theme.accent),
                        );
                    }
                }
                if let Some(exit) = terminal.exited.as_ref().filter(|_| !bare) {
                    text(
                        frame,
                        Rect::new(inner.x, inner.bottom() - 1, inner.width, 1),
                        format!("{exit} · Ctrl-b x closes pane"),
                        color(&theme.warning),
                    );
                }
            }
            Some(Pane::Preview(preview)) => {
                let buffer = &app.buffers[preview.buffer];
                let footer = !bare && inner.height > 3;
                let height = (inner.height - u16::from(footer)) as usize;
                // One column for the scrollbar, at least two of margin per side.
                let room = (inner.width as usize).saturating_sub(5);
                let width = room.clamp(1, markdown::max_width(buffer));
                let left = inner.x + 2 + ((room - width) / 2) as u16;
                let doc = app
                    .previews
                    .document(preview.buffer, buffer, width, &theme, &app.syntax);
                // Follow the source cursor (live split preview, or returning from the editor).
                if preview.synced != Some(buffer.row) {
                    preview.synced = Some(buffer.row);
                    preview.scroll = doc.line_for_source(buffer.row).saturating_sub(1);
                }
                let max = doc.lines.len().saturating_sub(height);
                preview.scroll = preview.scroll.min(max);
                preview.height = height;
                for (offset, line) in doc
                    .lines
                    .iter()
                    .skip(preview.scroll)
                    .take(height)
                    .enumerate()
                {
                    frame.render_widget(
                        Paragraph::new(line.clone()),
                        Rect::new(left, inner.y + offset as u16, width as u16, 1),
                    );
                }
                if doc.lines.is_empty() {
                    text(
                        frame,
                        Rect::new(left, inner.y, width as u16, 1),
                        "Empty document — press e to write",
                        color(&theme.muted),
                    );
                }
                if max > 0 && height > 1 && !bare {
                    let x = inner.right() - 1;
                    let thumb = (height * height / doc.lines.len()).max(1);
                    let at = preview.scroll * (height - thumb) / max;
                    for row in 0..height {
                        let on = (at..at + thumb).contains(&row);
                        text(
                            frame,
                            Rect::new(x, inner.y + row as u16, 1, 1),
                            if on { "┃" } else { "│" },
                            color(if on { &theme.accent } else { &theme.border }),
                        );
                    }
                }
                if footer {
                    let percent = (preview.scroll * 100).checked_div(max).unwrap_or(100);
                    let detail = format!(
                        " {}  ·  {} lines  ·  e edit  ·  [ ] {}     {percent}%",
                        doc.title,
                        buffer.lines(),
                        doc.marks
                    );
                    text(
                        frame,
                        Rect::new(inner.x, inner.bottom() - 1, inner.width, 1),
                        detail,
                        color(&theme.muted),
                    );
                }
            }
            Some(Pane::Ai(choice)) => ai(
                frame,
                inner,
                &theme,
                &customs,
                choice.as_ref(),
                &reopen,
                fresh,
            ),
            Some(Pane::Git(view)) => git_view(frame, view, inner, &theme, &app.syntax),
            Some(Pane::Sheet(view)) => sheet_view(frame, view, inner, &theme, bare),
            Some(Pane::Hex(view)) => hex_view(frame, view, inner, &theme, bare),
            Some(Pane::Archive(view)) => {
                archive_view(frame, view, inner, &theme, bare, app.config.icons)
            }
            Some(Pane::Docs(view)) => {
                let typing = active && app.input.is_none();
                docs_view(frame, view, inner, &theme, &app.syntax, typing, bare)
            }
            Some(Pane::Changes(view)) => {
                view.show = view.notes.unwrap_or(app.config.review_summary);
                changes_view(frame, &app.changes, view, inner, &theme, &app.syntax)
            }
            None => {}
        }
    }
    mouse_selection(frame, app, &wrapped, &theme);
    if let Some(find) = &app.find {
        let pane = app.rectangles.iter().find(|(id, _)| *id == app.focused);
        if let Some(&(_, rect)) = pane {
            find_bar(frame, find, &app.buffers[find.buffer], rect, &theme);
        }
    }
    if app.input.is_none() && app.find.is_none() {
        if let Some(at) = app.cursor_at.filter(|_| app.buffer_id().is_some()) {
            let pane = app
                .rectangles
                .iter()
                .find(|(id, _)| *id == app.focused)
                .map(|&(_, r)| {
                    Rect::new(
                        r.x + 1,
                        r.y + 1,
                        r.width.saturating_sub(2),
                        r.height.saturating_sub(2),
                    )
                });
            if let (Some(pane), true) = (pane, app.menu.is_some()) {
                completion_menu(frame, app, at, pane);
            } else if let Some(hover) = &app.hover {
                // Docs (K) may use the whole screen, short of the top and bottom bars.
                let screen = Rect::new(
                    area.x,
                    area.y + 1,
                    area.width,
                    area.height.saturating_sub(3),
                );
                hover_popup(frame, app, hover, at, screen);
            }
        }
    }
    match app.copy_view {
        None => footer(frame, app, layout[2]),
        // A reminder for the first moments only, so it can't end up in a copy.
        Some(since) if since.elapsed() < std::time::Duration::from_secs(2) => {
            let hint = " Copy view · select with the mouse · Ctrl-b Z returns ";
            let width = (hint.chars().count() as u16).min(area.width);
            frame.render_widget(
                Paragraph::new(hint).style(
                    Style::default()
                        .fg(color(&theme.background))
                        .bg(color(&theme.accent)),
                ),
                Rect::new(area.right() - width, area.bottom() - 1, width, 1),
            );
        }
        Some(_) => {}
    }
    if app.picker.is_some() {
        theme_picker(frame, app, area);
    }
    if app.finder.is_some() {
        file_finder(frame, app, area);
    }
    if app.dock_list.is_some() {
        dock_list(frame, app, area);
    }
}

/// The dock in the top bar: a tab per docked pane, numbered like the dock list; a
/// click brings it back. Tabs that don't fit become "+N".
fn dock_tabs(frame: &mut Frame, app: &mut App, start: u16, end: u16, y: u16) {
    let theme = &app.theme;
    let label = " dock ";
    let mut x = start;
    if x + label.len() as u16 + 8 > end {
        return;
    }
    text(
        frame,
        Rect::new(x, y, label.len() as u16, 1),
        label,
        color(&theme.muted),
    );
    x += label.len() as u16;
    let count = app.docked.len();
    let mut tabs = Vec::new();
    for (n, docked) in app.docked.iter().enumerate() {
        let mut name = app.pane_name(*docked);
        if name.chars().count() > 18 {
            name = name.chars().take(17).collect::<String>() + "…";
        }
        let exited = matches!(app.panes.get(docked), Some(Pane::Terminal(t)) if t.exited.is_some());
        let tab = format!(
            " {} {name}{} ",
            n + 1,
            if exited { " · exited" } else { "" }
        );
        let width = tab.chars().count() as u16;
        let more = format!(" +{} ", count - n);
        // Leave room for "+N", and the gap before it, unless this is the last tab.
        let reserve = if n + 1 < count {
            more.len() as u16 + 1
        } else {
            0
        };
        if x + width + reserve > end {
            if x + more.len() as u16 <= end {
                text(
                    frame,
                    Rect::new(x, y, more.len() as u16, 1),
                    more,
                    color(&theme.accent),
                );
            }
            break;
        }
        frame.render_widget(
            Paragraph::new(tab).style(
                Style::default()
                    .fg(color(&theme.foreground))
                    .bg(color(&theme.selection)),
            ),
            Rect::new(x, y, width, 1),
        );
        tabs.push((*docked, Rect::new(x, y, width, 1)));
        x += width + 1;
    }
    app.dock_tabs = tabs;
}

/// Ctrl-b D: the docked panes; Enter (or a digit) brings one back.
fn dock_list(frame: &mut Frame, app: &App, area: Rect) {
    let Some(selected) = app.dock_list else {
        return;
    };
    let theme = &app.theme;
    let width = area.width.saturating_sub(6).min(56);
    let height = (app.docked.len() as u16 + 3).min(area.height.saturating_sub(4));
    if width < 20 || height < 4 {
        return;
    }
    let rect = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, rect);
    let block = panel(" DOCK · Enter brings back · x closes · Esc ", theme, true)
        .style(Style::default().bg(color(&theme.background)));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    for (n, docked) in app
        .docked
        .iter()
        .enumerate()
        .take(inner.height as usize - 1)
    {
        let state = match app.panes.get(docked) {
            Some(Pane::Terminal(t)) if t.exited.is_some() => "exited",
            Some(Pane::Terminal(_)) => "running",
            Some(Pane::Editor(b)) if app.buffers[*b].dirty => "unsaved",
            _ => "",
        };
        let row = format!(" {}  {:<28} {state}", n + 1, app.pane_name(*docked));
        let style = if n == selected {
            Style::default()
                .fg(color(&theme.background))
                .bg(color(&theme.accent))
        } else {
            Style::default().fg(color(&theme.foreground))
        };
        frame.render_widget(
            Paragraph::new(row).style(style),
            Rect::new(inner.x, inner.y + n as u16, inner.width, 1),
        );
    }
}

/// Ctrl-p: the query, then the files that match it, best first: the name, then its
/// folder dimmed, the matched letters in the accent color; open files marked.
fn file_finder(frame: &mut Frame, app: &App, area: Rect) {
    let Some(finder) = &app.finder else {
        return;
    };
    let theme = &app.theme;
    let width = area.width.saturating_sub(4).min(96);
    let rows = finder.shown.len().clamp(1, 18);
    let height = (rows as u16 + 4).min(area.height.saturating_sub(2));
    let rect = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + 1.min(area.height),
        width,
        height,
    );
    frame.render_widget(Clear, rect);
    let count = if finder.loading() && finder.files.is_empty() {
        "reading the files…".to_string()
    } else {
        format!("{} files", finder.files.len())
    };
    let block = panel(
        format!(" OPEN FILE · {count} · ↑↓ · Enter open · ^O beside · file:42 to a line · Esc "),
        theme,
        true,
    )
    .style(Style::default().bg(color(&theme.background)));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    if inner.height < 2 {
        return;
    }
    let query = Line::from(vec![
        Span::styled(" › ", Style::default().fg(color(&theme.accent))),
        Span::styled(
            printable(&finder.query),
            Style::default().fg(color(&theme.foreground)),
        ),
        Span::styled("▏", Style::default().fg(color(&theme.accent))),
    ]);
    frame.render_widget(
        Paragraph::new(query),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );
    let visible = (inner.height - 1) as usize;
    let top = finder.selected.saturating_sub(visible.saturating_sub(1));
    let chosen = crate::markdown::mix(color(&theme.selection), color(&theme.accent), 0.45);
    if finder.shown.is_empty() {
        let note = if finder.query.trim().is_empty() {
            "No files here"
        } else {
            "No file matches · Enter makes a new file by that name"
        };
        text(
            frame,
            Rect::new(inner.x + 1, inner.y + 1, inner.width.saturating_sub(1), 1),
            note,
            color(&theme.muted),
        );
    }
    let open: Vec<std::path::PathBuf> = app.buffers.iter().filter_map(|b| b.path.clone()).collect();
    let root = app.root.canonicalize().unwrap_or_else(|_| app.root.clone());
    for (offset, (index, at)) in finder.shown.iter().skip(top).take(visible).enumerate() {
        let path = &finder.files[*index];
        let selected = top + offset == finder.selected;
        let base = if selected {
            Style::default().bg(chosen)
        } else {
            Style::default()
        };
        let split = path.rfind('/').map_or(0, |i| i + 1);
        let is_open = open.contains(&root.join(path));
        let mut spans = vec![Span::styled(
            if is_open { " ● " } else { "   " },
            base.fg(color(&theme.accent)),
        )];
        // The name, then the folder: each character in its color.
        let piece = |range: std::ops::Range<usize>, fg: Color, bold: bool| -> Vec<Span<'static>> {
            path.chars()
                .enumerate()
                .skip(range.start)
                .take(range.end - range.start)
                .map(|(i, c)| {
                    let mut style = base.fg(if at.contains(&i) {
                        color(&theme.accent)
                    } else {
                        fg
                    });
                    if bold || at.contains(&i) {
                        style = style.add_modifier(Modifier::BOLD);
                    }
                    Span::styled(printable(&c.to_string()), style)
                })
                .collect()
        };
        let chars = path.chars().count();
        let name_start = path[..split].chars().count();
        spans.extend(piece(name_start..chars, color(&theme.foreground), false));
        if name_start > 0 {
            spans.push(Span::styled("  ", base));
            spans.extend(piece(0..name_start - 1, color(&theme.muted), false));
        }
        let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
        spans.push(Span::styled(
            " ".repeat((inner.width as usize).saturating_sub(used)),
            base,
        ));
        frame.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect::new(inner.x, inner.y + 1 + offset as u16, inner.width, 1),
        );
    }
}

fn theme_picker(frame: &mut Frame, app: &App, area: Rect) {
    let Some(picker) = &app.picker else {
        return;
    };
    let theme = &app.theme;
    let width = area.width.saturating_sub(6).min(52);
    let rows = picker.rows();
    let height = (rows.len().clamp(1, 18) as u16 + 4).min(area.height.saturating_sub(4));
    let rect = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    frame.render_widget(Clear, rect);
    let block = panel(
        format!(
            " THEMES · {} · Enter keep · Esc cancel ",
            picker.shown.len()
        ),
        theme,
        true,
    )
    .style(Style::default().bg(color(&theme.background)));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    if inner.height < 2 {
        return;
    }
    let filter = if picker.filter.is_empty() {
        Span::styled(" type to filter…", Style::default().fg(color(&theme.muted)))
    } else {
        Span::styled(
            format!(" filter: {}", printable(&picker.filter)),
            Style::default().fg(color(&theme.accent)),
        )
    };
    frame.render_widget(
        Paragraph::new(Line::from(filter)),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );
    let visible = (inner.height - 1) as usize;
    // The highlighted theme stays on screen, its heading above it when there's room.
    let at = rows
        .iter()
        .position(|row| *row == PickerRow::Theme(picker.selected))
        .unwrap_or(0);
    let top = at.saturating_sub(visible.saturating_sub(1));
    let chosen = crate::markdown::mix(color(&theme.selection), color(&theme.accent), 0.45);
    if picker.shown.is_empty() {
        text(
            frame,
            Rect::new(inner.x + 1, inner.y + 1, inner.width.saturating_sub(1), 1),
            "No theme matches",
            color(&theme.muted),
        );
    }
    for (offset, row) in rows.iter().skip(top).take(visible).enumerate() {
        let line_area = Rect::new(inner.x, inner.y + 1 + offset as u16, inner.width, 1);
        let at = match *row {
            // VS Code's separators: the group's name, then a rule.
            PickerRow::Heading(label) => {
                let rule = (inner.width as usize).saturating_sub(label.len() + 3);
                let line = Line::from(vec![
                    Span::styled(
                        format!(" {label} "),
                        Style::default().fg(color(&theme.muted)),
                    ),
                    Span::styled("─".repeat(rule), Style::default().fg(color(&theme.border))),
                ]);
                frame.render_widget(Paragraph::new(line), line_area);
                continue;
            }
            PickerRow::Theme(at) => at,
        };
        let ThemeChoice { name, origin, .. } = &picker.themes[picker.shown[at]];
        let selected = at == picker.selected;
        let mark = if *name == picker.original { "●" } else { " " };
        let base = if selected {
            Style::default().bg(chosen)
        } else {
            Style::default()
        };
        let name_width = (inner.width as usize).saturating_sub(15);
        let line = Line::from(vec![
            Span::styled(format!(" {mark} "), base.fg(color(&theme.accent))),
            Span::styled(
                format!("{:<name_width$}", printable(name)),
                base.fg(color(&theme.foreground)),
            ),
            Span::styled(
                format!("{origin:>9} "),
                base.fg(color(if selected {
                    &theme.foreground
                } else {
                    &theme.muted
                })),
            ),
        ]);
        frame.render_widget(Paragraph::new(line), line_area);
    }
}

/// The longest of `choices` that fits in `room` columns, else the last one cut
/// with an ellipsis: a narrow pane says less instead of losing the end.
fn fitting(choices: &[String], room: usize) -> String {
    if let Some(fits) = choices.iter().find(|c| c.width() <= room) {
        return fits.clone();
    }
    let mut cut = String::new();
    for c in choices.last().map_or("", String::as_str).chars() {
        if cut.width() + c.width().unwrap_or(0) + 1 > room {
            cut.push('…');
            break;
        }
        cut.push(c);
    }
    cut
}

/// The interactive documentation: the answers rendered as Markdown, what the agent
/// is doing, and the question being typed.
fn docs_view(
    frame: &mut Frame,
    view: &mut crate::docs::DocsView,
    inner: Rect,
    theme: &Theme,
    syntax: &crate::highlight::Syntax,
    typing: bool,
    bare: bool,
) {
    // The question at the bottom, on as many lines as it has (half the pane at
    // most), and what's going on above it when there's room.
    let status: u16 = if inner.height >= 4 && !bare { 1 } else { 0 };
    let lines = view.input.split('\n').count() as u16;
    let field_rows = lines
        .min((inner.height / 2).max(1))
        .min(inner.height.saturating_sub(status + 1).max(1));
    let rows = status + field_rows;
    let height = inner.height.saturating_sub(rows) as usize;
    // One column for the scrollbar, at least two of margin per side.
    let room = (inner.width as usize).saturating_sub(5);
    let width = room.clamp(1, markdown::MAX_WIDTH);
    let left = inner.x + 2 + ((room - width) / 2) as u16;
    view.layout(width, theme, syntax);
    view.place(height);
    if let Some(chooser) = &view.choosing {
        let area = Rect::new(left, inner.y, width as u16, height as u16);
        docs_chooser(frame, area, theme, chooser);
    } else if let Some(rendered) = &view.rendered {
        let lines = &rendered.document.lines;
        for (offset, line) in lines.iter().skip(view.scroll).take(height).enumerate() {
            frame.render_widget(
                Paragraph::new(line.clone()),
                Rect::new(left, inner.y + offset as u16, width as u16, 1),
            );
        }
        let max = lines.len().saturating_sub(height);
        if max > 0 && height > 1 && !bare {
            let x = inner.right() - 1;
            let thumb = (height * height / lines.len()).max(1);
            let at = view.scroll * (height - thumb) / max;
            for row in 0..height {
                let on = (at..at + thumb).contains(&row);
                text(
                    frame,
                    Rect::new(x, inner.y + row as u16, 1, 1),
                    if on { "┃" } else { "│" },
                    color(if on { &theme.accent } else { &theme.border }),
                );
            }
        }
    }
    if status == 1 {
        let y = inner.bottom() - rows;
        let (status, fg) = match &view.asking {
            _ if view.choosing.is_some() => (
                fitting(
                    &[
                        " ↑↓ Enter picks · 1–9 · Esc back · saved as docs_ai in config.toml"
                            .to_string(),
                        " ↑↓ Enter picks · 1–9 · Esc back".into(),
                        " Enter picks · Esc back".into(),
                    ],
                    inner.width as usize,
                ),
                &theme.muted,
            ),
            Some(asking) => {
                let by = view.entries.last().map_or("", |e| e.by.as_str());
                let doing = match asking.progress.as_str() {
                    "" => "thinking",
                    doing => doing,
                };
                let (spin, secs) = (asking.spinner(), asking.started.elapsed().as_secs());
                // What it's doing goes last: it's what a narrow pane can lose.
                let said = [
                    format!(" {spin} {by} · {secs}s · Esc stops · {doing}"),
                    format!(" {spin} {secs}s · Esc stops · {doing}"),
                ];
                (fitting(&said, inner.width as usize), &theme.accent)
            }
            None if view.multiline() => {
                let said = [
                    " Enter asks · Alt-Enter or ^J new line · ↑↓ move in it · PgUp PgDn scroll · ^Y copies the example".to_string(),
                    " Enter asks · Alt-Enter new line · PgUp PgDn scroll · ^Y copies".into(),
                    " Enter asks · Alt-Enter new line".into(),
                    " Enter asks".into(),
                ];
                (fitting(&said, inner.width as usize), &theme.muted)
            }
            None => {
                let said = [
                    " Enter asks · Alt-Enter new line · ↑↓ PgUp PgDn scroll · ^Y copies the example on screen · ^B n new topic".to_string(),
                    " Enter asks · Alt-Enter new line · ↑↓ scroll · ^Y copies the example".into(),
                    " Enter asks · ↑↓ scroll · ^Y copies the example".into(),
                    " Enter asks · ^Y copies".into(),
                ];
                (fitting(&said, inner.width as usize), &theme.muted)
            }
        };
        text(
            frame,
            Rect::new(inner.x, y, inner.width, 1),
            printable(&status),
            color(fg),
        );
    }
    // The question being typed, on lines of their own color.
    let top = inner.bottom() - field_rows;
    let field = color(&theme.selection);
    let mark = Style::default()
        .fg(color(&theme.accent))
        .bg(field)
        .add_modifier(Modifier::BOLD);
    for row in 0..field_rows {
        let line = Rect::new(inner.x, top + row, inner.width, 1);
        frame.render_widget(Paragraph::new("").style(Style::default().bg(field)), line);
    }
    let prompt = |frame: &mut Frame, row: u16, said: &str| {
        frame.render_widget(
            Paragraph::new(Span::styled(said.to_string(), mark)),
            Rect::new(inner.x, top + row, 3.min(inner.width), 1),
        );
    };
    prompt(frame, 0, " ❯ ");
    let x = inner.x + 3;
    let room = inner.width.saturating_sub(4) as usize;
    if room == 0 {
        return;
    }
    if view.input.is_empty() {
        let hints = match view.question() {
            Some((shown, _)) => [
                format!("Enter explains {shown} · or type a question"),
                format!("Enter explains {shown}"),
                "Type a question".into(),
                "Ask".into(),
            ],
            None => {
                let language = view
                    .context
                    .as_ref()
                    .map(|c| c.language.as_str())
                    .filter(|l| *l != "Plain text")
                    .unwrap_or("your language");
                [
                    format!(
                        "Ask how to do something in {language}, or paste code and ask how it works"
                    ),
                    format!("Ask how to do something in {language}, or about this project"),
                    format!("Ask how to do something in {language}"),
                    "Ask a question".into(),
                ]
            }
        };
        let hint = fitting(&hints, room);
        frame.render_widget(
            Paragraph::new(Span::styled(
                printable(&hint),
                Style::default().fg(color(&theme.muted)).bg(field),
            )),
            Rect::new(x, top, room as u16, 1),
        );
        if typing {
            frame.set_cursor_position((x, top));
        }
        return;
    }
    // The lines that hold the cursor, scrolled sideways together to keep it in view;
    // tabs go to the next of every 4 columns, as in the answers' code.
    let (line, col) = view.line_col();
    let lines: Vec<&str> = view.input.split('\n').collect();
    let first = (line + 1).saturating_sub(field_rows as usize);
    let (_, at) = tab_expanded(lines[line], col);
    let offset = (at + 1).saturating_sub(room);
    let style = Style::default().fg(color(&theme.foreground)).bg(field);
    for (row, text) in lines
        .iter()
        .enumerate()
        .skip(first)
        .take(field_rows as usize)
    {
        let (shown, _) = tab_expanded(text, usize::MAX);
        frame.render_widget(
            Paragraph::new(Span::styled(
                printable(&columns(&shown, offset, room)),
                style,
            )),
            Rect::new(x, top + (row - first) as u16, room as u16, 1),
        );
    }
    // Lines out of view, above and below.
    if first > 0 {
        prompt(frame, 0, " ↑ ");
    }
    if first + (field_rows as usize) < lines.len() {
        prompt(frame, field_rows - 1, " ↓ ");
    }
    if typing {
        frame.set_cursor_position((x + (at - offset) as u16, top + (line - first) as u16));
    }
}

/// `line` with its tabs as spaces to the next of every 4 columns, and the column
/// its character `upto` is at (its end, past the last).
fn tab_expanded(line: &str, upto: usize) -> (String, usize) {
    let mut out = String::with_capacity(line.len());
    let mut column = 0;
    let mut at = None;
    for (i, c) in line.chars().enumerate() {
        if i == upto {
            at = Some(column);
        }
        if c == '\t' {
            let spaces = 4 - column % 4;
            out.extend(std::iter::repeat_n(' ', spaces));
            column += spaces;
        } else {
            out.push(c);
            column += c.width().unwrap_or(0);
        }
    }
    (out, at.unwrap_or(column))
}

/// The part of `text` from column `from`, at most `width` columns of it.
fn columns(text: &str, from: usize, width: usize) -> String {
    let mut out = String::new();
    let mut column = 0;
    for c in text.chars() {
        let w = c.width().unwrap_or(0);
        if column >= from && column + w <= from + width {
            out.push(c);
        }
        column += w;
        if column >= from + width {
            break;
        }
    }
    out
}

/// The docs pane asking which AI answers: the heading, what picking does, then
/// one row per AI, scrolled to keep the selected one in view.
fn docs_chooser(frame: &mut Frame, area: Rect, theme: &Theme, chooser: &crate::docs::Chooser) {
    let fg = Style::default().fg(color(&theme.foreground));
    let muted = Style::default().fg(color(&theme.muted));
    let accent = Style::default()
        .fg(color(&theme.accent))
        .add_modifier(Modifier::BOLD);
    let width = area.width as usize;
    let mut head = vec![Line::styled("WHICH AI ANSWERS?", accent)];
    let about = "Picked once and saved in config.toml; :ask-with changes it. When it can't \
                 answer (signed out, out of quota), the next one installed does.";
    for line in crate::sheet::wrap_text(about, width) {
        head.push(Line::styled(line, muted));
    }
    head.push(Line::from(""));
    let mut rows: Vec<Line> = Vec::new();
    for (n, offer) in chooser.offers.iter().enumerate() {
        let key = if n < 9 {
            (n + 1).to_string()
        } else {
            "·".into()
        };
        let on = n == chooser.selected;
        let bg = |style: Style| match on {
            true => style.bg(color(&theme.selection)),
            false => style,
        };
        let mut line = Line::from(vec![
            Span::styled(format!("[{key}] "), bg(muted)),
            Span::styled(offer.label.clone(), bg(fg.add_modifier(Modifier::BOLD))),
            Span::styled(format!(" — {}", offer.note), bg(muted)),
        ]);
        if on {
            line = line.style(Style::default().bg(color(&theme.selection)));
        }
        rows.push(line);
    }
    let mut tail = Vec::new();
    if let Some(from) = &chooser.listing_from {
        tail.push(Line::styled(
            format!("Looking for the models on {from}…"),
            muted,
        ));
    }
    if let Some(problem) = &chooser.problem {
        tail.push(Line::styled(problem.clone(), muted));
    }
    // The rows come first: the heading's text goes when there's no room for them,
    // then the rows scroll to keep the selected one in view, saying how many are out.
    let height = area.height as usize;
    let room = height.saturating_sub(tail.len());
    let head_shown = head
        .len()
        .min(room.saturating_sub(rows.len()))
        .max(1.min(room));
    let mut window = room.saturating_sub(head_shown);
    let cut = rows.len() > window;
    if cut {
        window = window.saturating_sub(1);
    }
    let first = (chooser.selected + 1).saturating_sub(window);
    let shown = rows.len().saturating_sub(first).min(window);
    let more = rows.len() - first - shown;
    let mut lines: Vec<Line> = head.into_iter().take(head_shown).collect();
    lines.extend(rows.into_iter().skip(first).take(window));
    if cut {
        lines.push(Line::styled(
            match (first, more) {
                (0, more) => format!("↓ {more} more"),
                (above, 0) => format!("↑ {above} more"),
                (above, more) => format!("↑ {above} more · ↓ {more} more"),
            },
            muted,
        ));
    }
    lines.extend(tail);
    frame.render_widget(Paragraph::new(lines), area);
}

/// A terminal cell's colors and attributes in the theme.
fn cell_style(cell: &vt100::Cell, theme: &Theme) -> Style {
    let mut style = Style::default()
        .fg(term_color(cell.fgcolor(), color(&theme.foreground), theme))
        .bg(term_color(cell.bgcolor(), color(&theme.background), theme));
    if cell.bold() {
        style = style.add_modifier(Modifier::BOLD);
    }
    if cell.italic() {
        style = style.add_modifier(Modifier::ITALIC);
    }
    if cell.underline() {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    if cell.inverse() {
        style = style.add_modifier(Modifier::REVERSED);
    }
    style
}

/// A terminal pane in copy mode: the frozen history, the selection and the cursor.
fn copy_mode(frame: &mut Frame, mode: &mut crate::copymode::CopyMode, area: Rect, theme: &Theme) {
    mode.height = area.height as usize;
    mode.follow();
    let selected = color(&theme.selection);
    for offset in 0..area.height {
        let row = mode.top + offset as usize;
        let Some((cells, _)) = mode.rows.get(row) else {
            break;
        };
        for (col, cell) in cells.iter().enumerate().take(area.width as usize) {
            if cell.is_wide_continuation() {
                continue;
            }
            let mut style = cell_style(cell, theme);
            if mode.selected(row, col) {
                style = style.bg(selected).fg(color(&theme.foreground));
            }
            if row == mode.row && col == mode.col {
                style = style.add_modifier(Modifier::REVERSED);
            }
            let contents = cell.contents();
            let symbol = if contents.is_empty() { " " } else { &contents };
            frame.buffer_mut().set_stringn(
                area.x + col as u16,
                area.y + offset,
                symbol,
                area.width as usize - col,
                style,
            );
        }
    }
}

/// Quick diff gutter colors, VS Code's: green added, blue modified, red removed.
/// `tint`, moved toward the theme's text color until it stands out from the
/// background: icon colors made for dark themes (Markdown's near white, the pale
/// yellows) stay visible on light ones.
pub(crate) fn legible(tint: Color, theme: &Theme) -> Color {
    let (background, text) = (color(&theme.background), color(&theme.foreground));
    let luminance = crate::config::luminance;
    let contrast = |c: Color| match (luminance(c), luminance(background)) {
        (Some(a), Some(b)) => (a.max(b) + 0.05) / (a.min(b) + 0.05),
        _ => f32::MAX,
    };
    (0..=5)
        .map(|step| markdown::mix(tint, text, step as f32 * 0.2))
        .find(|c| contrast(*c) >= 2.5)
        .unwrap_or(text)
}

pub(crate) fn change_color(change: Change, theme: &Theme) -> Color {
    let ansi = |index: usize| theme.ansi.as_ref().map(|a| color(&a[index]));
    match change {
        Change::Added => ansi(10).unwrap_or_else(|| color(&theme.accent)),
        Change::Modified => ansi(12).unwrap_or_else(|| color(&theme.secondary)),
        Change::Deleted | Change::DeletedAbove => ansi(9).unwrap_or(Color::LightRed),
    }
}

/// Explorer colors for Git marks, from the theme's terminal palette when it has one.
pub(crate) fn mark_color(mark: Mark, theme: &Theme) -> Color {
    let ansi = |index: usize| theme.ansi.as_ref().map(|a| color(&a[index]));
    match mark {
        Mark::Ignored => color(&theme.muted),
        Mark::Untracked | Mark::Added | Mark::Renamed => {
            ansi(10).unwrap_or_else(|| color(&theme.accent))
        }
        Mark::Modified => color(&theme.warning),
        Mark::Deleted | Mark::Conflict => ansi(9).unwrap_or(Color::LightRed),
    }
}

/// The explorer's key hint: the longest wording that fits, never cut off.
fn explorer_hint(width: usize) -> &'static str {
    [
        " ^F search  ←→ fold  c/E all  r refresh",
        " ^F search  ←→ fold  c/E all  r ↻",
        " ^F search  ←→ fold  c/E all",
        " ^F search ←→ fold c/E all",
        " ^F search  ←→ fold",
        " ^F search",
    ]
    .into_iter()
    .find(|hint| hint.chars().count() <= width)
    .unwrap_or("")
}

/// The sidebar's Git section: branch, changed files, graph.
fn git_section(frame: &mut Frame, app: &mut App, area: Rect) {
    let theme = &app.theme;
    let block = pane_panel(" GIT / TREE ", theme, app.sidebar_focus && app.git_focus);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let mut lines = Vec::new();
    if let Some(error) = &app.git.error {
        lines.push(Line::styled(
            format!(" {error}"),
            Style::default().fg(color(&theme.muted)),
        ));
    } else {
        lines.push(Line::styled(
            format!(" ⎇ {}", app.git.branch),
            Style::default()
                .fg(color(&theme.accent))
                .add_modifier(Modifier::BOLD),
        ));
        lines.push(Line::styled(
            format!(
                " {} changed · {}",
                app.git.changes.len(),
                if app.git.changes.is_empty() {
                    "clean"
                } else {
                    "working tree"
                }
            ),
            Style::default().fg(color(&theme.muted)),
        ));
        let max_changes = if app.git.graph.is_empty() {
            inner.height.saturating_sub(3) as usize
        } else {
            (inner.height / 3).max(1) as usize
        };
        let start = if app.git_focus {
            app.git_selected
                .saturating_sub(max_changes.saturating_sub(1))
        } else {
            0
        };
        for (index, (code, path)) in app
            .git
            .changes
            .iter()
            .enumerate()
            .skip(start)
            .take(max_changes)
        {
            let mut style = Style::default().fg(color(&theme.warning));
            if app.sidebar_focus && app.git_focus && index == app.git_selected {
                style = style.bg(color(&theme.selection));
            }
            lines.push(Line::styled(format!(" {code} {}", printable(path)), style));
        }
        if !app.git.graph.is_empty() {
            lines.push(Line::from(""));
        }
        for graph in &app.git.graph {
            lines.push(Line::styled(
                format!(" {graph}"),
                Style::default().fg(color(&theme.secondary)),
            ));
        }
        if app.git.graph.is_empty() && app.git.changes.is_empty() {
            lines.push(Line::styled(
                " No commits yet",
                Style::default().fg(color(&theme.muted)),
            ));
        }
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

/// Find in files (Ctrl-f in the explorer), in place of the file tree: the query,
/// a count, then the results grouped by file.
fn explorer_search(frame: &mut Frame, app: &mut App, area: Rect) {
    let theme = app.theme.clone();
    let focused = app.sidebar_focus && !app.git_focus;
    let block = pane_panel(" SEARCH ", &theme, focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let Some(search) = app.explorer_search.as_mut() else {
        return;
    };
    if inner.height < 4 || inner.width < 8 {
        return;
    }
    let width = inner.width as usize;
    // The query, its end kept in view.
    let query: Vec<char> = search.query.chars().collect();
    let room = width.saturating_sub(4);
    let shown: String = query[query.len().saturating_sub(room)..].iter().collect();
    let shown = printable(&shown);
    text(
        frame,
        Rect::new(inner.x, inner.y, inner.width, 1),
        format!(" ⌕ {shown}"),
        color(&theme.accent),
    );
    if focused {
        let x = 3 + display_width(shown.chars(), 4) as u16;
        frame.set_cursor_position((inner.x + x.min(inner.width - 1), inner.y));
    }
    let status = if search.query.is_empty() {
        "Type to search file names and text".to_string()
    } else if search.running && search.hits.is_empty() {
        "Searching…".to_string()
    } else if search.hits.is_empty() {
        "No results".to_string()
    } else {
        format!(
            "{}{} results in {} files{}",
            if search.truncated { "First " } else { "" },
            search.hits.len(),
            search.files(),
            if search.running {
                " · searching…"
            } else {
                ""
            }
        )
    };
    text(
        frame,
        Rect::new(inner.x, inner.y + 1, inner.width, 1),
        format!(" {status}"),
        color(
            if search.hits.is_empty() && !search.query.is_empty() && !search.running {
                &theme.warning
            } else {
                &theme.muted
            },
        ),
    );
    // Rows: files whose name matches, then each file's matching lines under it.
    let mut rows: Vec<(Option<usize>, Line)> = Vec::new();
    let mut current: Option<&std::path::Path> = None;
    for (index, hit) in search.hits.iter().enumerate() {
        let name = hit.path.file_name().unwrap_or_default().to_string_lossy();
        let folder = hit
            .path
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let file_line = |marker: &str| {
            Line::from(vec![
                Span::styled(
                    format!(" {marker}{}", printable(&name)),
                    Style::default()
                        .fg(color(&theme.foreground))
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("  {}", printable(&folder)),
                    Style::default().fg(color(&theme.muted)),
                ),
            ])
        };
        match hit.line {
            None => rows.push((Some(index), file_line("▸ "))),
            Some(line) => {
                if current != Some(hit.path.as_path()) {
                    rows.push((None, file_line("")));
                    current = Some(hit.path.as_path());
                }
                rows.push((
                    Some(index),
                    Line::from(vec![
                        Span::styled(
                            format!("  {:>4} ", line + 1),
                            Style::default().fg(color(&theme.muted)),
                        ),
                        Span::styled(
                            printable(&hit.text.replace('\t', "  ")),
                            Style::default().fg(color(&theme.foreground)),
                        ),
                    ]),
                ));
            }
        }
    }
    let list = Rect::new(
        inner.x,
        inner.y + 2,
        inner.width,
        inner.height.saturating_sub(3),
    );
    let height = list.height as usize;
    let selected_row = rows
        .iter()
        .position(|(hit, _)| *hit == Some(search.selected))
        .unwrap_or(0);
    if selected_row < search.offset {
        search.offset = selected_row.saturating_sub(1);
    }
    if height > 0 && selected_row >= search.offset + height {
        search.offset = selected_row + 1 - height;
    }
    app.search_lines.clear();
    for (n, (hit, line)) in rows
        .into_iter()
        .skip(search.offset)
        .take(height)
        .enumerate()
    {
        let selected = hit == Some(search.selected);
        let style = if selected {
            Style::default().bg(color(&theme.selection))
        } else {
            Style::default()
        };
        frame.render_widget(
            Paragraph::new(line).style(style),
            Rect::new(list.x, list.y + n as u16, list.width, 1),
        );
        app.search_lines.push(hit);
    }
    app.explorer_rows = list;
    text(
        frame,
        Rect::new(inner.x, inner.bottom() - 1, inner.width, 1),
        if width >= 44 {
            " ↑↓ preview  Enter open  ^O beside  Esc tree"
        } else if width >= 34 {
            " ↑↓ preview  Enter open  Esc tree"
        } else {
            " ↑↓ Enter Esc"
        },
        color(&theme.muted),
    );
}

/// The explorer, with the Git section under it when `git` (a short window hides it).
fn sidebar(frame: &mut Frame, app: &mut App, area: Rect, git: bool) {
    let git_height = if git {
        (area.height / 3).clamp(8, 16).min(area.height / 2)
    } else {
        0
    };
    let regions = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(4), Constraint::Length(git_height)])
        .split(area);
    app.git_area = if git { regions[1] } else { Rect::default() };
    if app.explorer_search.is_some() {
        explorer_search(frame, app, regions[0]);
        if git {
            git_section(frame, app, regions[1]);
        }
        return;
    }
    let theme = &app.theme;
    let block = pane_panel(" EXPLORER ", theme, app.sidebar_focus && !app.git_focus);
    let inner = block.inner(regions[0]);
    frame.render_widget(block, regions[0]);
    let name = app.root.file_name().unwrap_or_default().to_string_lossy();
    frame.render_widget(
        Paragraph::new(format!(" {} /", printable(&name))).style(
            Style::default()
                .fg(color(&theme.accent))
                .add_modifier(Modifier::BOLD),
        ),
        Rect::new(inner.x, inner.y, inner.width, 1),
    );
    let visible = inner.height.saturating_sub(3) as usize;
    app.explorer_rows = Rect::new(inner.x, inner.y + 1, inner.width, visible as u16);
    if app.tree.selected < app.tree.offset {
        app.tree.offset = app.tree.selected;
    }
    if visible > 0 && app.tree.selected >= app.tree.offset + visible {
        app.tree.offset = app.tree.selected + 1 - visible;
    }
    for (offset, (index, entry)) in app
        .tree
        .entries
        .iter()
        .enumerate()
        .skip(app.tree.offset)
        .take(visible)
        .enumerate()
    {
        let name = entry.path.file_name().unwrap_or_default().to_string_lossy();
        let marker = if entry.directory {
            if app.tree.expanded.contains(&entry.path) {
                "▾"
            } else {
                "▸"
            }
        } else if entry.symlink {
            "↗"
        } else {
            "·"
        };
        let mark = entry.path.strip_prefix(&app.root).ok().and_then(|p| {
            let relative = p.to_string_lossy();
            app.git
                .mark(&relative.replace(std::path::MAIN_SEPARATOR, "/"))
        });
        let mut style = Style::default().fg(match mark {
            Some(mark) => mark_color(mark, theme),
            None if entry.directory => color(&theme.secondary),
            None => color(&theme.foreground),
        });
        if index == app.tree.selected {
            style = style.bg(color(&theme.selection));
            if app.sidebar_focus && !app.git_focus {
                style = style.add_modifier(Modifier::BOLD);
                if mark.is_none() {
                    style = style.fg(color(&theme.accent));
                }
            }
        }
        // VS Code style: a letter beside changed files, a dot beside folders
        // holding changes, ignored paths dimmed.
        let badge = match mark {
            Some(Mark::Ignored) | None => "",
            Some(_) if entry.directory => "●",
            Some(mark) => mark.letter(),
        };
        let indent = "  ".repeat(entry.depth);
        let line = if app.config.icons != crate::config::Icons::Off {
            let open = app.tree.expanded.contains(&entry.path);
            let icon = if entry.directory {
                crate::icons::folder(open, &name)
            } else {
                crate::icons::file(&entry.path)
            };
            let (glyph, tint) = if app.config.icons == crate::config::Icons::Basic {
                crate::icons::basic(icon, entry.directory, open)
            } else {
                icon
            };
            let folder_tint = entry.directory.then(|| color(&theme.secondary));
            let icon_style = match tint.or(folder_tint) {
                Some(tint) => style.fg(legible(tint, theme)),
                None => style,
            };
            let arrow = if entry.directory {
                marker
            } else if entry.symlink {
                "↗"
            } else {
                " "
            };
            Line::from(vec![
                Span::styled(format!(" {indent}{arrow} "), style),
                Span::styled(format!("{glyph} "), icon_style),
                Span::styled(printable(&name), style),
            ])
        } else {
            Line::styled(format!(" {indent}{marker} {}", printable(&name)), style)
        };
        let row = Rect::new(inner.x, inner.y + 1 + offset as u16, inner.width, 1);
        let badge_width = if badge.is_empty() { 0 } else { 2 }.min(row.width);
        frame.render_widget(
            Paragraph::new(line).style(style),
            Rect::new(row.x, row.y, row.width - badge_width, 1),
        );
        if badge_width > 0 {
            frame.render_widget(
                Paragraph::new(format!("{badge} ")).style(style),
                Rect::new(row.right() - badge_width, row.y, badge_width, 1),
            );
        }
    }
    if inner.height > 3 {
        text(
            frame,
            Rect::new(inner.x, inner.bottom() - 1, inner.width, 1),
            explorer_hint(inner.width as usize),
            color(&theme.muted),
        );
    }
    if git {
        git_section(frame, app, regions[1]);
    }
}

/// The fewest columns a diagnostic's message is shown in after its line.
const INLINE_ROOM: usize = 12;

#[allow(clippy::too_many_arguments)]
fn editor(
    frame: &mut Frame,
    buffer: &mut Buffer,
    highlight: Option<&Vec<Vec<(syntect::highlighting::Style, String)>>>,
    selection: Option<(usize, usize)>,
    diagnostics: &[Diagnostic],
    changes: &[Option<Change>],
    area: Rect,
    theme: &Theme,
    active: bool,
    relative: bool,
    inline: bool,
    tab_width: usize,
    bare: bool,
    live: Option<(&crate::livemd::Doc, Option<usize>)>,
) -> Option<(u16, u16)> {
    if let Some((doc, written)) = live.filter(|_| !bare) {
        let view = NoteView {
            highlight,
            selection,
            diagnostics,
            changes,
            theme,
            active,
            relative,
            inline,
            tab: tab_width,
            doc,
            written,
        };
        return note(frame, buffer, area, &view);
    }
    let digits = buffer.lines().to_string().len().max(3);
    // Copy view leaves out line numbers and marks: only the text is on screen.
    let gutter = if bare { 0 } else { (digits + 2) as u16 };
    if area.width <= gutter {
        return None;
    }
    let width = area.width - gutter;
    let current = buffer.line(buffer.row);
    let cursor_x = display_width(current.chars().take(buffer.col), tab_width);
    if cursor_x < buffer.hscroll {
        buffer.hscroll = cursor_x;
    }
    if cursor_x >= buffer.hscroll + width as usize {
        buffer.hscroll = cursor_x + 1 - width as usize;
    }
    for offset in 0..area.height {
        let row = buffer.scroll + offset as usize;
        let y = area.y + offset;
        if row >= buffer.lines() {
            if !bare {
                text(
                    frame,
                    Rect::new(area.x, y, gutter, 1),
                    "  ~",
                    color(&theme.border),
                );
            }
            continue;
        }
        let current_row = row == buffer.row;
        if current_row {
            frame.render_widget(
                Block::default().style(Style::default().bg(color(&theme.selection))),
                Rect::new(area.x, y, area.width, 1),
            );
        }
        let number = if relative && !current_row {
            row.abs_diff(buffer.row)
        } else {
            row + 1
        };
        let marks: Vec<&Diagnostic> = diagnostics.iter().filter(|d| d.row == row).collect();
        if !bare {
            text(
                frame,
                Rect::new(area.x, y, gutter, 1),
                format!("{number:>digits$} {}", if current_row { "▎" } else { "│" }),
                color(if current_row {
                    &theme.accent
                } else {
                    theme.line_number.as_ref().unwrap_or(&theme.muted)
                }),
            );
            // Quick diff: the separator becomes a colored bar on lines that differ from
            // Git, and a red marker where lines were removed.
            if let Some(Some(change)) = changes.get(row) {
                let glyph = match change {
                    Change::Added | Change::Modified => "▌",
                    Change::Deleted => "▁",
                    Change::DeletedAbove => "▔",
                };
                text(
                    frame,
                    Rect::new(area.x + digits as u16 + 1, y, 1, 1),
                    glyph,
                    change_color(*change, theme),
                );
            }
            if let Some(worst) = marks.iter().map(|d| d.severity).min() {
                text(
                    frame,
                    Rect::new(area.x + digits as u16 + 1, y, 1, 1),
                    "●",
                    severity_color(theme, worst),
                );
            }
        }
        let raw = buffer.line(row);
        let regions = highlight
            .and_then(|lines| lines.get(row))
            .filter(|line| !line.is_empty());
        let mut spans = Vec::new();
        let mut column = 0;
        if let Some(regions) = regions {
            for (style, value) in regions {
                let fg = style.foreground;
                let mut rs = Style::default().fg(Color::Rgb(fg.r, fg.g, fg.b));
                if style
                    .font_style
                    .contains(syntect::highlighting::FontStyle::BOLD)
                {
                    rs = rs.add_modifier(Modifier::BOLD);
                }
                if style
                    .font_style
                    .contains(syntect::highlighting::FontStyle::ITALIC)
                {
                    rs = rs.add_modifier(Modifier::ITALIC);
                }
                let clipped = clip(
                    value,
                    &mut column,
                    buffer.hscroll,
                    width as usize,
                    tab_width,
                );
                if !clipped.is_empty() {
                    spans.push(Span::styled(clipped, rs));
                }
            }
        } else {
            // Not highlighted (yet): the theme's text color, not the terminal's.
            spans.push(Span::styled(
                clip(&raw, &mut column, buffer.hscroll, width as usize, tab_width),
                Style::default().fg(color(&theme.foreground)),
            ));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect::new(area.x + gutter, y, width, 1),
        );
        // Why a line has a dot: an error's or warning's message after its text,
        // faint, where there's room. The cursor's line has it in the footer.
        if inline && !bare && !current_row {
            if let Some(d) = marks.iter().find(|d| d.severity <= 2) {
                let at = (display_width(raw.chars(), tab_width) + 3).saturating_sub(buffer.hscroll);
                let room = (width as usize).saturating_sub(at);
                if room >= INLINE_ROOM {
                    let message = printable(&d.message);
                    let shown = if message.width() > room {
                        format!("{}…", cut(&message, room - 1))
                    } else {
                        message
                    };
                    let faint = crate::markdown::mix(
                        severity_color(theme, d.severity),
                        color(&theme.background),
                        0.4,
                    );
                    text(
                        frame,
                        Rect::new(area.x + gutter + at as u16, y, room as u16, 1),
                        shown,
                        faint,
                    );
                }
            }
        }
        for d in &marks {
            let x0 = display_width(raw.chars().take(d.start), tab_width);
            let x1 = display_width(raw.chars().take(d.end), tab_width).max(x0 + 1);
            let mut style = Style::default().add_modifier(Modifier::UNDERLINED);
            if crate::platform::colored_underlines() {
                style = style.underline_color(severity_color(theme, d.severity));
            }
            for col in x0.max(buffer.hscroll)..x1.min(buffer.hscroll + width as usize) {
                if let Some(cell) = frame
                    .buffer_mut()
                    .cell_mut((area.x + gutter + (col - buffer.hscroll) as u16, y))
                {
                    cell.set_style(style);
                }
            }
        }
        if let Some((start, end)) = selection {
            let line_start = buffer.text.line_to_char(row);
            let line_end = line_start + raw.chars().count();
            if start <= line_end && end > line_start {
                let from = start.max(line_start) - line_start;
                let to = end.min(line_end) - line_start;
                let x0 = display_width(raw.chars().take(from), tab_width);
                // A selection running past the line end also covers the newline cell.
                let x1 =
                    display_width(raw.chars().take(to), tab_width) + usize::from(end > line_end);
                let bg = crate::markdown::mix(color(&theme.selection), color(&theme.accent), 0.45);
                for col in x0.max(buffer.hscroll)..x1.min(buffer.hscroll + width as usize) {
                    if let Some(cell) = frame
                        .buffer_mut()
                        .cell_mut((area.x + gutter + (col - buffer.hscroll) as u16, y))
                    {
                        cell.set_bg(bg);
                    }
                }
            }
        }
        // Search marks are rendered after syntax, but never alter the source.
        // The match under the cursor stands out, as in VS Code's find.
        if !buffer.search.is_empty() {
            let found = crate::editor::find_all(
                &raw,
                &buffer.search,
                !buffer.search_case,
                buffer.search_word,
            );
            for (byte, end) in found {
                let x = display_width(raw[..byte].chars(), tab_width);
                let len = display_width(raw[byte..end].chars(), tab_width);
                let here = current_row && raw[..byte].chars().count() == buffer.col;
                let bg = if here { &theme.accent } else { &theme.warning };
                let from = x.max(buffer.hscroll);
                let to = (x + len).min(buffer.hscroll + width as usize);
                for col in from..to {
                    if let Some(cell) = frame
                        .buffer_mut()
                        .cell_mut((area.x + gutter + (col - buffer.hscroll) as u16, y))
                    {
                        cell.set_bg(color(bg)).set_fg(color(&theme.background));
                    }
                }
            }
        }
    }
    if active && buffer.row >= buffer.scroll && buffer.row < buffer.scroll + area.height as usize {
        let at = (
            area.x + gutter + (cursor_x.saturating_sub(buffer.hscroll) as u16).min(width - 1),
            area.y + (buffer.row - buffer.scroll) as u16,
        );
        frame.set_cursor_position(at);
        return Some(at);
    }
    None
}

/// What a note is drawn with (see `note`): the same as an editor, and the note as
/// read for drawing rendered, with the line shown as written (the cursor's).
struct NoteView<'a> {
    highlight: Option<&'a Vec<Vec<(syntect::highlighting::Style, String)>>>,
    selection: Option<(usize, usize)>,
    diagnostics: &'a [Diagnostic],
    changes: &'a [Option<Change>],
    theme: &'a Theme,
    active: bool,
    relative: bool,
    inline: bool,
    tab: usize,
    doc: &'a crate::livemd::Doc,
    written: Option<usize>,
}

/// A Markdown note drawn rendered (see `livemd`), its long lines wrapped at words:
/// every line as it reads, but the cursor's and a selection's, which show their
/// Markdown to edit. Like `editor`, it says where the cursor is.
fn note(frame: &mut Frame, buffer: &mut Buffer, area: Rect, v: &NoteView) -> Option<(u16, u16)> {
    let theme = v.theme;
    let digits = buffer.lines().to_string().len().max(3);
    let gutter = (digits + 2) as u16;
    if area.width <= gutter + 1 || area.height == 0 {
        return None;
    }
    let width = usize::from(area.width - gutter);
    let height = usize::from(area.height);
    buffer.hscroll = 0;
    let palette = crate::markdown::Palette::new(theme);
    let plain = Style::default().fg(color(&theme.foreground));
    let selected = v.selection.map(|(start, end)| {
        let last = buffer.text.len_chars();
        buffer.text.char_to_line(start.min(last))..=buffer.text.char_to_line(end.min(last))
    });
    let lay = |buffer: &Buffer, row: usize| {
        let raw = buffer.line(row);
        let rendered =
            v.written != Some(row) && !selected.as_ref().is_some_and(|r| r.contains(&row));
        let regions = v
            .highlight
            .and_then(|lines| lines.get(row))
            .filter(|line| !line.is_empty())
            .map(Vec::as_slice);
        crate::livemd::lay(
            v.doc, row, &raw, rendered, regions, &palette, plain, v.tab, width,
        )
    };
    // The cursor's row stays on screen, a wrapped line taking the rows it takes.
    if buffer.row < buffer.scroll {
        buffer.scroll = buffer.row;
    }
    let cursor = lay(buffer, buffer.row);
    let cursor_col = cursor
        .at
        .get(buffer.col)
        .or(cursor.at.last())
        .copied()
        .unwrap_or(0);
    let (cursor_sub, cursor_x) = cursor.place(cursor_col);
    let above: Vec<usize> = (buffer.scroll..buffer.row)
        .map(|row| lay(buffer, row).rows.len())
        .collect();
    let mut used = above.iter().sum::<usize>() + cursor_sub + 1;
    for rows in above {
        if used <= height {
            break;
        }
        used -= rows;
        buffer.scroll += 1;
    }
    let mut placed = None;
    let mut y = 0;
    let mut row = buffer.scroll;
    while y < height {
        if row >= buffer.lines() {
            text(
                frame,
                Rect::new(area.x, area.y + y as u16, gutter, 1),
                "  ~",
                color(&theme.border),
            );
            y += 1;
            continue;
        }
        let laid = lay(buffer, row);
        let current = row == buffer.row;
        let marks: Vec<&Diagnostic> = v.diagnostics.iter().filter(|d| d.row == row).collect();
        let top = y;
        for sub in 0..laid.rows.len() {
            if y >= height {
                break;
            }
            let sy = area.y + y as u16;
            if current {
                frame.render_widget(
                    Block::default().style(Style::default().bg(color(&theme.selection))),
                    Rect::new(area.x, sy, area.width, 1),
                );
            }
            let bar = if current { "▎" } else { "│" };
            let number_color = color(if current {
                &theme.accent
            } else {
                theme.line_number.as_ref().unwrap_or(&theme.muted)
            });
            if sub == 0 {
                let number = if v.relative && !current {
                    row.abs_diff(buffer.row)
                } else {
                    row + 1
                };
                text(
                    frame,
                    Rect::new(area.x, sy, gutter, 1),
                    format!("{number:>digits$} {bar}"),
                    number_color,
                );
                if let Some(Some(change)) = v.changes.get(row) {
                    let glyph = match change {
                        Change::Added | Change::Modified => "▌",
                        Change::Deleted => "▁",
                        Change::DeletedAbove => "▔",
                    };
                    text(
                        frame,
                        Rect::new(area.x + digits as u16 + 1, sy, 1, 1),
                        glyph,
                        change_color(*change, theme),
                    );
                }
                if let Some(worst) = marks.iter().map(|d| d.severity).min() {
                    text(
                        frame,
                        Rect::new(area.x + digits as u16 + 1, sy, 1, 1),
                        "●",
                        severity_color(theme, worst),
                    );
                }
            } else {
                text(
                    frame,
                    Rect::new(area.x, sy, gutter, 1),
                    format!("{:>digits$} {bar}", ""),
                    number_color,
                );
            }
            let area = Rect::new(area.x + gutter, sy, width as u16, 1);
            if let Some(bg) = laid.fill {
                frame.render_widget(Block::default().style(Style::default().bg(bg)), area);
            }
            // A row the line wraps to: a quote's bars again, then under the text.
            let mut spans = Vec::new();
            if sub > 0 {
                let mut col = 0;
                for (at, glyph, style) in laid.bars.iter().filter(|b| b.0 < laid.hang) {
                    spans.push(Span::raw(" ".repeat(at - col)));
                    spans.push(Span::styled(glyph.clone(), *style));
                    col = at + glyph.width();
                }
                spans.push(Span::raw(" ".repeat(laid.hang.saturating_sub(col))));
            }
            spans.extend(
                laid.row(sub)
                    .into_iter()
                    .map(|(text, style)| Span::styled(text, style)),
            );
            frame.render_widget(Paragraph::new(Line::from(spans)), area);
            y += 1;
        }
        // The marks put where the characters were drawn: under a problem, behind
        // the selection and what the search found.
        let mark = |frame: &mut Frame, col: usize, set: &dyn Fn(&mut ratatui::buffer::Cell)| {
            let (sub, x) = laid.place(col);
            if top + sub < height && x < width {
                let at = (area.x + gutter + x as u16, area.y + (top + sub) as u16);
                if let Some(cell) = frame.buffer_mut().cell_mut(at) {
                    set(cell);
                }
            }
        };
        let col_of = |i: usize| laid.at.get(i).or(laid.at.last()).copied().unwrap_or(0);
        for d in &marks {
            let (x0, x1) = (col_of(d.start), col_of(d.end).max(col_of(d.start) + 1));
            let mut style = Style::default().add_modifier(Modifier::UNDERLINED);
            if crate::platform::colored_underlines() {
                style = style.underline_color(severity_color(theme, d.severity));
            }
            for col in x0..x1 {
                mark(frame, col, &|cell| {
                    cell.set_style(style);
                });
            }
        }
        if let Some((start, end)) = v.selection {
            let raw = buffer.line(row);
            let line_start = buffer.text.line_to_char(row);
            let line_end = line_start + raw.chars().count();
            if start <= line_end && end > line_start {
                let from = start.max(line_start) - line_start;
                let to = end.min(line_end) - line_start;
                let bg = crate::markdown::mix(color(&theme.selection), color(&theme.accent), 0.45);
                let x1 = col_of(to) + usize::from(end > line_end);
                for col in col_of(from)..x1 {
                    mark(frame, col, &|cell| {
                        cell.set_bg(bg);
                    });
                }
            }
        }
        if !buffer.search.is_empty() {
            let raw = buffer.line(row);
            let found = crate::editor::find_all(
                &raw,
                &buffer.search,
                !buffer.search_case,
                buffer.search_word,
            );
            for (byte, end) in found {
                let first = raw[..byte].chars().count();
                let here = current && first == buffer.col;
                let bg = color(if here { &theme.accent } else { &theme.warning });
                let fg = color(&theme.background);
                for col in col_of(first)..col_of(raw[..end].chars().count()) {
                    mark(frame, col, &|cell| {
                        cell.set_bg(bg).set_fg(fg);
                    });
                }
            }
        }
        // Why a line has a dot, after its text where there's room.
        if v.inline && !current {
            if let Some(d) = marks.iter().find(|d| d.severity <= 2) {
                let (sub, end) = laid.place(col_of(usize::MAX));
                let at = end + 3;
                let room = width.saturating_sub(at);
                if room >= INLINE_ROOM && top + sub < height {
                    let message = printable(&d.message);
                    let shown = if message.width() > room {
                        format!("{}…", cut(&message, room - 1))
                    } else {
                        message
                    };
                    let faint = crate::markdown::mix(
                        severity_color(theme, d.severity),
                        color(&theme.background),
                        0.4,
                    );
                    text(
                        frame,
                        Rect::new(
                            area.x + gutter + at as u16,
                            area.y + (top + sub) as u16,
                            room as u16,
                            1,
                        ),
                        shown,
                        faint,
                    );
                }
            }
        }
        if current && v.active && top + cursor_sub < height {
            let at = (
                area.x + gutter + (cursor_x as u16).min(width as u16 - 1),
                area.y + (top + cursor_sub) as u16,
            );
            frame.set_cursor_position(at);
            placed = Some(at);
        }
        row += 1;
    }
    placed
}

/// Text selected with the mouse outside an editor: highlighted where it was drawn,
/// and copied once the button is up.
/// A link clicked there opens, and a double-clicked one is selected and copied too.
fn mouse_selection(frame: &mut Frame, app: &mut App, wrapped: &[bool], theme: &Theme) {
    let link = app.link_click.take().and_then(|(pane, area, at)| {
        let (line, index, cells) = crate::grab::line_at(frame.buffer_mut(), area, at, wrapped);
        let (range, url) = crate::link::find(&line, index)?;
        if let Some(grab) = app.grab.as_mut().filter(|g| g.pane == pane) {
            grab.from = cells[range.start];
            grab.to = cells[range.end - 1];
            grab.words = false;
        }
        Some(url)
    });
    select(frame, app, wrapped, theme);
    if let Some(url) = link {
        let copied = app.grab.as_ref().is_some_and(|g| g.copied);
        app.open_link(url, copied);
    }
}

fn select(frame: &mut Frame, app: &mut App, wrapped: &[bool], theme: &Theme) {
    let Some(grab) = app.grab.as_mut() else {
        return;
    };
    // Its pane closed, docked or moved: the selection is gone with it.
    if !app
        .rectangles
        .iter()
        .any(|&(id, rect)| id == grab.pane && rect.intersection(grab.area) == grab.area)
    {
        app.grab = None;
        return;
    }
    grab.grow(frame.buffer_mut());
    let text = (grab.done && !grab.copied).then(|| grab.text(frame.buffer_mut(), wrapped));
    let bg = crate::markdown::mix(color(&theme.selection), color(&theme.accent), 0.45);
    for y in grab.area.y..grab.area.bottom() {
        for x in grab.columns(y).into_iter().flatten() {
            if let Some(cell) = frame.buffer_mut().cell_mut((x, y)) {
                cell.set_bg(bg);
            }
        }
    }
    if let Some(text) = text {
        grab.copied = true;
        app.copy_grab(text);
    }
}

pub(crate) fn severity_color(theme: &Theme, severity: u8) -> Color {
    match severity {
        1 => theme
            .ansi
            .as_ref()
            .map(|a| color(&a[9]))
            .unwrap_or_else(|| color(&theme.warning)),
        2 => color(&theme.warning),
        3 => color(&theme.secondary),
        _ => color(&theme.muted),
    }
}

/// Rows free below and above the cursor row inside `bounds`.
fn popup_room(at: (u16, u16), bounds: Rect) -> (u16, u16) {
    let below = bounds.bottom().saturating_sub(at.1 + 1);
    let above = at.1.saturating_sub(bounds.y);
    (below, above)
}

/// Rows a popup needs below the cursor to stay there (three items in a frame):
/// with fewer it goes above, if there's more room above.
const POPUP_BELOW: u16 = 5;

/// Whether a popup `height` rows tall opens below the cursor: it does when it fits,
/// or when a few rows fit there, so it doesn't cover the code you just read above.
fn popup_below(height: u16, (below, above): (u16, u16)) -> bool {
    below >= height.min(POPUP_BELOW) || below >= above
}

/// Place a popup of `width`×`height` below the cursor (shortened to the room there),
/// or above it when there's hardly any room below, never outside `bounds`.
fn popup_rect(at: (u16, u16), width: u16, height: u16, bounds: Rect) -> Rect {
    let width = width.min(bounds.width);
    let x = at.0.max(bounds.x).min(bounds.right().saturating_sub(width));
    let (below, above) = popup_room(at, bounds);
    if popup_below(height, (below, above)) {
        Rect::new(x, at.1 + 1, width, height.min(below))
    } else {
        let height = height.min(above);
        Rect::new(x, at.1 - height, width, height)
    }
}

/// The completion list, inside the pane being typed in: it never covers another
/// pane, and one that pops up by itself stays small.
fn completion_menu(frame: &mut Frame, app: &App, at: (u16, u16), pane: Rect) {
    let Some(menu) = &app.menu else {
        return;
    };
    let theme = &app.theme;
    let (below, above) = popup_room(at, pane);
    let most = if menu.auto { 6 } else { 10 };
    let wanted = menu.shown.len().min(most);
    // The side it opens on decides how many rows fit.
    let room = if popup_below(wanted as u16 + 2, (below, above)) {
        below
    } else {
        above
    };
    let rows = wanted.min(usize::from(room.saturating_sub(2)));
    if rows == 0 || pane.width < 12 {
        return;
    }
    let top = menu.selected.saturating_sub(rows - 1);
    let visible = &menu.shown[top..top + rows];
    let mut label_width = visible
        .iter()
        .map(|&i| menu.items[i].label.chars().count())
        .max()
        .unwrap_or(0)
        .clamp(8, 40);
    let mut detail_width = visible
        .iter()
        .map(|&i| menu.items[i].detail.chars().count())
        .max()
        .unwrap_or(0)
        .min(36);
    // Narrow pane: the details give way first, then the labels.
    let room = usize::from(pane.width).saturating_sub(5);
    if label_width + detail_width > room {
        detail_width = room.saturating_sub(label_width);
        label_width = label_width.min(room);
    }
    let width = (label_width + detail_width + 5) as u16;
    // Align the list with the start of the word being completed.
    let b = &app.buffers[menu.buffer];
    let shift = b.col.saturating_sub(menu.start) as u16;
    let rect = popup_rect(
        (at.0.saturating_sub(shift + 1), at.1),
        width,
        rows as u16 + 2,
        pane,
    );
    frame.render_widget(Clear, rect);
    let block = panel(
        format!(" {}/{} ", menu.selected + 1, menu.shown.len()),
        theme,
        true,
    )
    .style(Style::default().bg(color(&theme.background)));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let chosen = crate::markdown::mix(color(&theme.selection), color(&theme.accent), 0.45);
    for (offset, &index) in visible.iter().enumerate() {
        let item = &menu.items[index];
        let selected = top + offset == menu.selected;
        let mut label: String = item.label.chars().take(label_width).collect();
        label = format!(" {label:<label_width$} ");
        let detail: String = item.detail.chars().take(detail_width).collect();
        let base = if selected {
            Style::default().bg(chosen)
        } else {
            Style::default()
        };
        let line = Line::from(vec![
            Span::styled(label, base.fg(color(&theme.foreground))),
            Span::styled(
                format!("{detail:<detail_width$} "),
                base.fg(color(&theme.muted)),
            ),
        ]);
        if offset < inner.height as usize {
            frame.render_widget(
                Paragraph::new(line),
                Rect::new(inner.x, inner.y + offset as u16, inner.width, 1),
            );
        }
    }
}

/// The find / replace bar in the top-right corner of the editor, like VS Code's.
fn find_bar(
    frame: &mut Frame,
    find: &crate::app::Find,
    buffer: &Buffer,
    pane: Rect,
    theme: &Theme,
) {
    let width = 58.min(pane.width.saturating_sub(2));
    let height = if find.replacing { 4 } else { 3 };
    if width < 24 || pane.height < height + 2 {
        return;
    }
    let rect = Rect::new(pane.right() - 1 - width, pane.y + 1, width, height);
    frame.render_widget(Clear, rect);
    let title = if find.replacing {
        " Find & replace "
    } else {
        " Find "
    };
    let block = panel(title, theme, true).style(Style::default().bg(color(&theme.background)));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let (at, total) = buffer.match_position();
    let status = match (find.query.is_empty(), total) {
        (true, _) => String::new(),
        (false, 0) => "No results".to_string(),
        (false, n) if at == 0 => format!("? of {n}"),
        (false, n) => format!("{at} of {n}"),
    };
    let flags = format!(
        "{}{}",
        if buffer.search_case { " Aa" } else { "" },
        if find.whole_word { " ab|" } else { "" }
    );
    let right = format!("{status}{flags} ");
    let right_width = right.chars().count() as u16;
    let label = 9;
    let field_width = inner.width.saturating_sub(label + right_width + 1) as usize;
    let mut cursor = None;
    let rows = [
        ("Find", &find.query, !find.in_replace),
        ("Replace", &find.replace, find.in_replace),
    ];
    for (row, (name, value, typing)) in rows.iter().take(inner.height as usize).enumerate() {
        let y = inner.y + row as u16;
        text(
            frame,
            Rect::new(inner.x, y, label, 1),
            format!(" {name}"),
            color(if *typing { &theme.accent } else { &theme.muted }),
        );
        // The end of a long value stays in view, where you type.
        let chars: Vec<char> = value.chars().collect();
        let shown: String = chars[chars.len().saturating_sub(field_width.saturating_sub(1))..]
            .iter()
            .collect();
        let shown = printable(&shown);
        let mut style = Style::default().fg(color(&theme.foreground));
        if row == 0 && find.fresh {
            style = style.bg(color(&theme.selection));
        }
        frame.render_widget(
            Paragraph::new(shown.clone()).style(style),
            Rect::new(inner.x + label, y, field_width as u16, 1),
        );
        if *typing {
            let x = display_width(shown.chars(), 4).min(field_width) as u16;
            cursor = Some((inner.x + label + x, y));
        }
    }
    text(
        frame,
        Rect::new(inner.right() - right_width, inner.y, right_width, 1),
        right,
        color(if total == 0 && !find.query.is_empty() {
            &theme.warning
        } else {
            &theme.muted
        }),
    );
    if let Some(at) = cursor {
        frame.set_cursor_position(at);
    }
}

fn hover_popup(frame: &mut Frame, app: &App, hover: &str, at: (u16, u16), screen: Rect) {
    let theme = &app.theme;
    let width = 78.min(screen.width.saturating_sub(4)) as usize;
    let doc = crate::markdown::render(hover, width.saturating_sub(4), theme, &app.syntax);
    let used = doc
        .lines
        .iter()
        .map(|l| l.width())
        .max()
        .unwrap_or(10)
        .max(16);
    let height = doc.lines.len().clamp(1, 18);
    let rect = popup_rect((at.0, at.1), (used + 4) as u16, height as u16 + 2, screen);
    frame.render_widget(Clear, rect);
    let more = doc.lines.len() + 2 > rect.height as usize;
    let block = panel(if more { " more… " } else { "" }, theme, true)
        .style(Style::default().bg(color(&theme.background)));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    for (offset, line) in doc.lines.iter().take(inner.height as usize).enumerate() {
        frame.render_widget(
            Paragraph::new(line.clone()),
            Rect::new(
                inner.x + 1,
                inner.y + offset as u16,
                inner.width.saturating_sub(2),
                1,
            ),
        );
    }
}

/// `text` cut to at most `width` columns, ending in "…" where it was cut.
fn shorten(text: &str, width: usize) -> String {
    let columns = |c: char| UnicodeWidthChar::width(c).unwrap_or(0);
    if text.chars().map(columns).sum::<usize>() <= width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        if used + columns(c) + 1 > width {
            break;
        }
        used += columns(c);
        out.push(c);
    }
    out.push('…');
    out
}

pub(crate) fn display_width(chars: impl Iterator<Item = char>, tab: usize) -> usize {
    chars.fold(0, |column, c| {
        column
            + if c == '\t' {
                tab - column % tab
            } else {
                UnicodeWidthChar::width(c).unwrap_or(0)
            }
    })
}

fn clip(value: &str, column: &mut usize, start: usize, width: usize, tab: usize) -> String {
    let mut out = String::new();
    for c in value.chars() {
        if c == '\n' || c == '\r' {
            continue;
        }
        let size = if c == '\t' {
            tab - *column % tab
        } else {
            UnicodeWidthChar::width(c).unwrap_or(0)
        };
        let end = *column + size;
        if c == '\t' {
            let visible = end.min(start + width).saturating_sub((*column).max(start));
            out.push_str(&" ".repeat(visible));
        } else if *column >= start && end <= start + width && !c.is_control() {
            out.push(c);
        } else if end > start && *column < start + width {
            out.push_str(&" ".repeat(end.min(start + width).saturating_sub((*column).max(start))));
        }
        *column = end;
    }
    out
}

fn term_color(value: vt100::Color, fallback: Color, theme: &Theme) -> Color {
    match value {
        vt100::Color::Default => fallback,
        vt100::Color::Idx(n @ 0..=15) if theme.ansi.is_some() => {
            color(&theme.ansi.as_ref().expect("palette checked")[n as usize])
        }
        vt100::Color::Idx(n) => Color::Indexed(n),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

/// The AI launcher, or OpenCode's model choice (`choice`). `reopen`: CLIs whose
/// closed pane's conversation they'd reopen; `fresh`: `n` was pressed, so the
/// next one starts a new conversation instead.
fn ai(
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    customs: &[String],
    choice: Option<&crate::app::ModelChoice>,
    reopen: &[&str],
    fresh: bool,
) {
    let fg = Style::default().fg(color(&theme.foreground));
    let muted = Style::default().fg(color(&theme.muted));
    let accent = Style::default()
        .fg(color(&theme.accent))
        .add_modifier(Modifier::BOLD);
    if let Some(choice) = choice {
        return model_choice(frame, area, theme, choice);
    }
    let secondary = Style::default().fg(color(&theme.secondary));
    let entry = |key: char, label: &str, program: &str| {
        let mut spans = vec![Span::styled(format!("  [{key}]  {label}"), fg)];
        if reopen.contains(&program) {
            spans.push(if fresh {
                Span::styled(" · new conversation", secondary)
            } else {
                Span::styled(" · reopens your last conversation", secondary)
            });
        }
        Line::from(spans)
    };
    let mut lines = vec![
        Line::from(""),
        Line::styled("  YOUR TOOLS. YOUR KEYS.", accent),
        Line::from(""),
        entry('1', "OpenAI Codex", "codex"),
        entry('2', "Claude Code", "claude"),
        entry('3', "Gemini CLI", "gemini"),
        entry('4', "Antigravity CLI (agy)", "agy"),
        Line::styled("  [5]  Local LLM (yours, or Ollama/LM Studio)", fg),
        entry('6', "OpenCode", "opencode"),
    ];
    // Your own [ai.<name>] launchers take the digits after the built-ins (7–9).
    let first = crate::app::AGENTS.len() + 1;
    for (i, name) in customs.iter().take(10 - first).enumerate() {
        lines.push(Line::styled(format!("  [{}]  {name}", first + i), fg));
    }
    lines.extend([
        Line::from(""),
        Line::styled("  Native CLI · real terminal", muted),
        Line::styled("  Same project. Live file refresh.", muted),
        Line::from(""),
        Line::styled("  Sign in using the CLI's own flow.", muted),
        Line::styled("  Raido never stores API keys.", muted),
        Line::from(""),
        Line::styled(
            "  Focus: Ctrl-b → / o",
            Style::default().fg(color(&theme.secondary)),
        ),
        Line::styled(
            "  Launch: press a number · add your own: [ai.name]",
            Style::default().fg(color(&theme.secondary)),
        ),
    ]);
    if !reopen.is_empty() {
        lines.push(Line::styled(
            if fresh {
                "  n: reopen the last conversation instead"
            } else {
                "  n, then a number: a new conversation"
            },
            secondary,
        ));
    }
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
}

/// OpenCode's model choice in the AI launcher: your Ollama models as `ollama list`
/// gives them, then OpenCode's own choice, the row under the cursor highlighted.
fn model_choice(frame: &mut Frame, area: Rect, theme: &Theme, choice: &crate::app::ModelChoice) {
    let fg = Style::default().fg(color(&theme.foreground));
    let muted = Style::default().fg(color(&theme.muted));
    let accent = Style::default()
        .fg(color(&theme.accent))
        .add_modifier(Modifier::BOLD);
    let row = |n: usize, key: String, label: &str| {
        let style = if n == choice.selected {
            fg.bg(color(&theme.selection))
        } else {
            fg
        };
        Line::styled(format!("  [{key}]  {label}"), style)
    };
    let mut lines = vec![
        Line::from(""),
        Line::styled("  OPENCODE · WHICH MODEL?", accent),
        Line::from(""),
    ];
    if choice.listing() {
        lines.push(Line::styled(
            match &choice.server {
                Some(server) => format!("  Asking {server} for its models…"),
                None => "  Looking for your Ollama models…".into(),
            },
            muted,
        ));
    } else if let Some(problem) = &choice.problem {
        lines.push(Line::styled(format!("  {problem}"), muted));
    } else {
        lines.push(Line::styled(
            match &choice.server {
                Some(server) => format!("  Models on {server}:"),
                None => "  Your Ollama models:".into(),
            },
            muted,
        ));
    }
    for (n, model) in choice.models.iter().enumerate() {
        let key = if n < 9 {
            (n + 1).to_string()
        } else {
            "·".to_string()
        };
        lines.push(row(n, key, model));
    }
    lines.push(Line::from(""));
    lines.push(row(
        choice.models.len(),
        "0".into(),
        "OpenCode's own choice (its last model; /models inside)",
    ));
    lines.extend([
        Line::from(""),
        Line::styled(
            "  ↑↓ Enter starts it · 1–9 · 0 · Esc back",
            Style::default().fg(color(&theme.secondary)),
        ),
    ]);
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
}

/// Lane colors for the commit graph: the theme's own accents, then its ANSI palette.
fn lane_colors(theme: &Theme) -> Vec<Color> {
    let mut colors = vec![
        color(&theme.accent),
        color(&theme.secondary),
        color(&theme.warning),
    ];
    match &theme.ansi {
        Some(ansi) => colors.extend([13, 14, 9, 10, 12, 11].map(|i| color(&ansi[i]))),
        None => colors.extend([
            Color::Rgb(0xc6, 0x78, 0xdd),
            Color::Rgb(0x56, 0xb6, 0xc2),
            Color::Rgb(0xe0, 0x6c, 0x75),
            Color::Rgb(0x98, 0xc3, 0x79),
        ]),
    }
    colors
}

/// Keep `selected` inside a `height`-row window that starts at `scroll`.
fn follow(scroll: &mut usize, selected: usize, height: usize) {
    if selected < *scroll {
        *scroll = selected;
    } else if height > 0 && selected >= *scroll + height {
        *scroll = selected + 1 - height;
    }
}

/// `ahead 2, behind 1` → `↑2 ↓1`.
fn track(track: &str) -> String {
    track
        .split(", ")
        .filter(|t| !t.is_empty())
        .map(|t| {
            if let Some(n) = t.strip_prefix("ahead ") {
                format!("↑{n}")
            } else if let Some(n) = t.strip_prefix("behind ") {
                format!("↓{n}")
            } else {
                t.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Fit `spans` into `width` columns, then right-align `right` when it still fits.
fn fit_line<'a>(spans: Vec<Span<'a>>, right: Span<'a>, width: usize, fill: Style) -> Line<'a> {
    let mut out = Vec::new();
    let mut used = 0;
    let right_width = display_width(right.content.chars(), 4);
    for span in spans {
        let w = display_width(span.content.chars(), 4);
        if used + w <= width {
            used += w;
            out.push(span);
            continue;
        }
        let mut column = 0;
        let room = width.saturating_sub(used + 1);
        let cut = clip(&span.content, &mut column, 0, room, 4);
        used += display_width(cut.chars(), 4) + 1;
        out.push(Span::styled(format!("{cut}…"), span.style));
        break;
    }
    if used + right_width + 2 <= width {
        out.push(Span::styled(" ".repeat(width - used - right_width), fill));
        out.push(right);
    } else if used < width {
        out.push(Span::styled(" ".repeat(width - used), fill));
    }
    Line::from(out)
}

/// A commit's diff in the Git pane: message, file summary, then each file's hunks
/// with old and new line numbers, added lines green and removed lines red.
fn commit_diff(
    frame: &mut Frame,
    diff: &mut gitgraph::Diff,
    area: Rect,
    theme: &Theme,
    syntax: &crate::highlight::Syntax,
) {
    use gitgraph::Line as Kind;
    if area.height < 2 {
        return;
    }
    let fg = color(&theme.foreground);
    let muted = color(&theme.muted);
    let background = color(&theme.background);
    let added = change_color(Change::Added, theme);
    let removed = change_color(Change::Deleted, theme);
    let short: String = diff.hash.chars().take(9).collect();
    let (file, files) = diff.position();
    let title = if diff.loading {
        format!("── {short} · loading… ")
    } else {
        let place = match file {
            0 => format!("{files} file{}", if files == 1 { "" } else { "s" }),
            n => format!("file {n}/{files}"),
        };
        format!(
            "── {short} · {place} · +{} −{} · n N files  j k scroll  h l sideways  e AI explains  Esc back ",
            diff.added, diff.removed
        )
    };
    text(
        frame,
        Rect::new(area.x, area.y, area.width, 1),
        format!("{title}{}", "─".repeat(area.width as usize)),
        color(&theme.border),
    );
    let rows = Rect::new(area.x, area.y + 1, area.width, area.height - 1);
    diff.height = rows.height as usize;
    diff.scroll_by(0);
    // Line numbers when there is room for them and the code.
    let gutter = if rows.width >= 60 { 10 } else { 0 };
    let tint = |c: Color| crate::markdown::mix(background, c, 0.14);
    // The code on screen in its language's colors, a hunk at a time.
    let shown = diff.scroll..(diff.scroll + rows.height as usize).min(diff.lines.len());
    for index in shown.clone() {
        if let Some(h) = diff.hunk_of(index) {
            if !diff.colors.contains_key(&h) {
                let colored = syntax.hunk(&diff.hunks[h].2, &diff.hunk_lines(h));
                diff.colors.insert(h, colored);
            }
        }
    }
    for (offset, index) in shown.enumerate() {
        let line = &diff.lines[index];
        let y = rows.y + offset as u16;
        let (style, row_bg) = match line.kind {
            Kind::Added => (Style::default().fg(added), Some(tint(added))),
            Kind::Removed => (Style::default().fg(removed), Some(tint(removed))),
            Kind::Context => (Style::default().fg(fg), None),
            Kind::Hunk => (Style::default().fg(color(&theme.secondary)), None),
            Kind::File => (
                Style::default()
                    .fg(color(&theme.accent))
                    .add_modifier(Modifier::BOLD),
                Some(color(&theme.selection)),
            ),
            Kind::Meta | Kind::Stat => (Style::default().fg(muted), None),
            Kind::Message => (Style::default().fg(fg), None),
        };
        if let Some(bg) = row_bg {
            frame.render_widget(
                Block::default().style(Style::default().bg(bg)),
                Rect::new(rows.x, y, rows.width, 1),
            );
        }
        let style = row_bg.map_or(style, |bg| style.bg(bg));
        let number = |n: Option<usize>| n.map_or(String::new(), |n| n.to_string());
        let mut spans = Vec::new();
        // The message and summary aren't code: no line-number column for them.
        if gutter > 0 && !matches!(line.kind, Kind::Message | Kind::Stat) {
            spans.push(Span::styled(
                format!("{:>4} {:>4} ", number(line.old), number(line.new)),
                Style::default().fg(muted).bg(row_bg.unwrap_or(background)),
            ));
        }
        let body: String = match line.kind {
            Kind::File => format!(" ▌ {}", line.text),
            Kind::Message => format!(" {}", line.text),
            _ => line.text.chars().skip(diff.hscroll).collect(),
        };
        let colored = diff.hunk_of(index).and_then(|h| {
            let (start, ..) = diff.hunks[h];
            diff.colors.get(&h)?.as_ref()?.get(index - start - 1)
        });
        if let Some(regions) = colored.filter(|r| !r.is_empty()) {
            // The sign says what happened to the line; the code keeps its colors.
            let sign: String = line.text.chars().take(1).collect();
            let mut column = 0;
            let room = (rows.width as usize).saturating_sub(gutter + 1);
            let mut pieces = vec![Span::styled(sign, style)];
            for (look, value) in regions {
                let c = look.foreground;
                let mut piece = style.fg(Color::Rgb(c.r, c.g, c.b));
                if look
                    .font_style
                    .contains(syntect::highlighting::FontStyle::BOLD)
                {
                    piece = piece.add_modifier(Modifier::BOLD);
                }
                let clipped = clip(value, &mut column, diff.hscroll, room, 4);
                if !clipped.is_empty() {
                    pieces.push(Span::styled(clipped, piece));
                }
            }
            spans.extend(pieces);
        } else if line.kind == Kind::Stat {
            // " path | 12 ++--": the bar in the change colors.
            if let Some((name, bar)) = body.split_once(" | ") {
                spans.push(Span::styled(format!("{name} | "), style));
                for ch in bar.chars() {
                    let c = match ch {
                        '+' => added,
                        '-' => removed,
                        _ => muted,
                    };
                    spans.push(Span::styled(ch.to_string(), Style::default().fg(c)));
                }
            } else {
                spans.push(Span::styled(body, style));
            }
        } else {
            spans.push(Span::styled(body, style));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect::new(rows.x, y, rows.width, 1),
        );
    }
}

/// The review of AI agents' changes: a heading with the totals and keys, then each
/// changed file's hunks with old and new line numbers. The cursor row (a bar at the
/// left edge) is what y keeps and x undoes: its hunk, or its file on a heading.
fn changes_view(
    frame: &mut Frame,
    changes: &review::Changes,
    view: &mut ChangesView,
    area: Rect,
    theme: &Theme,
    syntax: &crate::highlight::Syntax,
) {
    use review::{Kind, Row, Status, Tone};
    if area.height < 2 {
        return;
    }
    view.width = area.width.saturating_sub(1) as usize;
    view.sync(changes);
    let fg = color(&theme.foreground);
    let muted = color(&theme.muted);
    let accent = color(&theme.accent);
    let background = color(&theme.background);
    let selection = color(&theme.selection);
    let added = change_color(Change::Added, theme);
    let removed = change_color(Change::Deleted, theme);
    // The keys, as many as fit.
    let keys = [
        "── y keep  x undo  Y X whole file  A U all  n N next change  ⏎ open  s explain  i notes ",
        "── y keep  x undo  Y X whole file  A U all  n N next change  ⏎ open ",
        "── y keep  x undo  Y X file  A U all  n N next  ⏎ open ",
        "── y keep  x undo  Y X file  n N next ",
        "── y keep  x undo ",
    ];
    let (heading, tone) = match &view.confirm {
        Some((_, question)) => (format!("── {question} "), color(&theme.warning)),
        None if changes.files.is_empty() => ("── Changes ".to_string(), color(&theme.border)),
        None => (
            keys.iter()
                .find(|k| k.chars().count() + 2 <= area.width as usize)
                .unwrap_or(&keys[4])
                .to_string(),
            color(&theme.border),
        ),
    };
    text(
        frame,
        Rect::new(area.x, area.y, area.width, 1),
        format!("{heading}{}", "─".repeat(area.width as usize)),
        tone,
    );
    let rows = Rect::new(area.x, area.y + 1, area.width, area.height - 1);
    if changes.files.is_empty() {
        let mut lines: Vec<String> = if let Some(problem) = &changes.problem {
            vec![
                "Agent changes are tracked in Git projects.".into(),
                format!("This folder: {problem}. `git init` makes it one."),
            ]
        } else if changes.loading() {
            vec!["Looking for changes…".into()]
        } else {
            vec![
                "No changes from AI agents to review.".into(),
                String::new(),
                "While an AI pane works, the files it changes show up here:".into(),
                "keep each change (y) or undo it (x).".into(),
            ]
        };
        if let Some(error) = &changes.error {
            lines.push(String::new());
            lines.push(error.clone());
        }
        let top = rows.y + rows.height.saturating_sub(lines.len() as u16) / 3;
        frame.render_widget(
            Paragraph::new(lines.join("\n"))
                .alignment(Alignment::Center)
                .wrap(Wrap { trim: false })
                .style(Style::default().fg(muted)),
            Rect::new(rows.x, top, rows.width, rows.bottom() - top),
        );
        return;
    }
    view.height = rows.height as usize;
    follow(&mut view.scroll, view.cursor, view.height);
    view.scroll = view.scroll.min(view.rows.len().saturating_sub(view.height));
    // Line numbers when there is room for them and the code.
    let gutter = rows.width >= 60;
    let tint = |c: Color| crate::markdown::mix(background, c, 0.14);
    let number = |n: Option<usize>| n.map_or(String::new(), |n| n.to_string());
    for (index, row) in view
        .rows
        .iter()
        .enumerate()
        .skip(view.scroll)
        .take(view.height)
    {
        let y = rows.y + (index - view.scroll) as u16;
        let current = index == view.cursor;
        let mut row_bg = match *row {
            Row::File(_) => Some(selection),
            Row::Line(f, h, l) => match changes.files[f].hunks()[h].lines[l].kind {
                Kind::Added => Some(tint(added)),
                Kind::Removed => Some(tint(removed)),
                Kind::Context => None,
            },
            _ => None,
        };
        if current {
            row_bg = Some(crate::markdown::mix(selection, accent, 0.22));
        }
        let fill = Style::default().bg(row_bg.unwrap_or(background));
        if let Some(bg) = row_bg {
            frame.render_widget(
                Block::default().style(Style::default().bg(bg)),
                Rect::new(rows.x, y, rows.width, 1),
            );
        }
        let mut spans = vec![Span::styled(
            if current { "▌" } else { " " },
            fill.fg(accent),
        )];
        let width = rows.width.saturating_sub(1) as usize;
        let line = match *row {
            Row::Gap => Line::from(spans),
            Row::File(f) => {
                let file = &changes.files[f];
                spans.push(Span::styled(
                    format!("{} ", printable(&file.name)),
                    fill.fg(accent).add_modifier(Modifier::BOLD),
                ));
                let status = match file.status {
                    Status::Added => "new file ",
                    Status::Deleted => "deleted ",
                    Status::Modified => "",
                };
                spans.push(Span::styled(status, fill.fg(muted)));
                let mut right = format!("+{} −{}", file.added, file.removed);
                if !file.by.is_empty() {
                    right.push_str(&format!(" · {}", file.by.join(", ")));
                }
                let right = Span::styled(format!("{right} "), fill.fg(muted));
                fit_line(spans, right, width + 1, fill)
            }
            Row::Hunk(f, h) => {
                let span = changes.files[f].hunks()[h].span;
                // Like Git: an empty range starts at the line before it.
                let range = |(start, end): (usize, usize)| {
                    let length = end - start;
                    format!("{},{length}", if length == 0 { start } else { start + 1 })
                };
                spans.push(Span::styled(
                    format!("@@ -{} +{} @@", range(span.old), range(span.new)),
                    fill.fg(color(&theme.secondary)),
                ));
                // The hunk the cursor is in says what y and x do to it.
                let inside = view.rows.get(view.cursor).and_then(|r| r.hunk()) == Some((f, h));
                let right = if inside {
                    Span::styled("y keep · x undo ", fill.fg(accent))
                } else {
                    Span::raw("")
                };
                fit_line(spans, right, width + 1, fill)
            }
            Row::Note(f) => {
                let file = &changes.files[f];
                let note = match (&file.body, file.status) {
                    (review::Body::Binary, _) => "binary or very large: keep or undo it whole",
                    (_, Status::Added) => "new empty file",
                    (_, Status::Deleted) => "empty file deleted",
                    _ => "only its line endings or mode changed",
                };
                spans.push(Span::styled(note, fill.fg(muted)));
                Line::from(spans)
            }
            Row::Text(_, t) => {
                let (tone, value) = &view.texts[t];
                let style = match tone {
                    Tone::Ai => fill.fg(accent),
                    Tone::New => fill.fg(added),
                    Tone::Changed => fill.fg(color(&theme.warning)),
                    Tone::Removed => fill.fg(removed),
                    Tone::Plain => fill.fg(fg),
                    Tone::Title => fill.fg(accent).add_modifier(Modifier::BOLD),
                    Tone::Faint => fill.fg(muted).add_modifier(Modifier::ITALIC),
                };
                let indent = if *tone == Tone::Title { " " } else { "   " };
                let mut value = format!("{indent}{}", printable(&value.replace('\t', "    ")));
                if value.chars().count() > width {
                    value = value
                        .chars()
                        .take(width.saturating_sub(1))
                        .collect::<String>()
                        + "…";
                }
                spans.push(Span::styled(value, style));
                Line::from(spans)
            }
            Row::Line(f, h, l) => {
                let file = &changes.files[f];
                let hunk = &file.hunks()[h];
                let diff_line = &hunk.lines[l];
                let (sign, style) = match diff_line.kind {
                    Kind::Added => ("+", fill.fg(added)),
                    Kind::Removed => ("-", fill.fg(removed)),
                    Kind::Context => (" ", fill.fg(fg)),
                };
                // The code in its language's colors, the sign and tint saying what
                // happened to it.
                let colored = view
                    .colors
                    .entry((f, h))
                    .or_insert_with(|| syntax.hunk(&file.name, &hunk.lines))
                    .as_ref()
                    .and_then(|lines| lines.get(l))
                    .filter(|regions| !regions.is_empty());
                if gutter {
                    spans.push(Span::styled(
                        format!("{:>4} {:>4} ", number(diff_line.old), number(diff_line.new)),
                        fill.fg(muted),
                    ));
                }
                spans.push(Span::styled(format!("{sign} "), style));
                match colored {
                    Some(regions) => {
                        let mut column = 0;
                        let room = width.saturating_sub(if gutter { 12 } else { 2 });
                        for (look, value) in regions {
                            let c = look.foreground;
                            let mut piece = fill.fg(Color::Rgb(c.r, c.g, c.b));
                            if look
                                .font_style
                                .contains(syntect::highlighting::FontStyle::BOLD)
                            {
                                piece = piece.add_modifier(Modifier::BOLD);
                            }
                            // clip lays tabs out as spaces (Go indents with them) and
                            // drops other control characters.
                            let clipped = clip(value, &mut column, view.hscroll, room, 4);
                            if !clipped.is_empty() {
                                spans.push(Span::styled(clipped, piece));
                            }
                        }
                    }
                    None => {
                        let body: String = printable(&diff_line.text.replace('\t', "    "))
                            .chars()
                            .skip(view.hscroll)
                            .collect();
                        spans.push(Span::styled(body, style));
                    }
                }
                if diff_line.unterminated {
                    spans.push(Span::styled("  ⏎ no newline at end", fill.fg(muted)));
                }
                Line::from(spans)
            }
        };
        frame.render_widget(Paragraph::new(line), Rect::new(rows.x, y, rows.width, 1));
    }
}

/// `text` in `width` columns, placed as `align` says; cut short with … when it
/// doesn't fit.
fn fit_cell(text: &str, width: usize, align: Align) -> String {
    let used = text.width();
    if used > width {
        let mut out = String::new();
        let mut taken = 0;
        for c in text.chars() {
            let w = c.width().unwrap_or(0);
            if taken + w + 1 > width {
                break;
            }
            taken += w;
            out.push(c);
        }
        out.push('…');
        taken += 1;
        out.push_str(&" ".repeat(width.saturating_sub(taken)));
        return out;
    }
    let room = width - used;
    let (before, after) = match align {
        Align::Left => (0, room),
        Align::Right => (room, 0),
        Align::Center => (room / 2, room - room / 2),
    };
    format!("{}{text}{}", " ".repeat(before), " ".repeat(after))
}

/// `text` cut to `width` columns (a wide character that doesn't fit is left out).
fn cut(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > width {
            break;
        }
        used += w;
        out.push(c);
    }
    out
}

/// One cell (or a run of cells its text spills into, or a merged range) on one
/// row: where it starts in the row's columns and how many it covers, its lines.
struct Piece {
    /// Index of its first column in the columns on screen, and how many it takes.
    first: usize,
    count: usize,
    lines: Vec<String>,
    style: Style,
    /// The selected cell is in it.
    lit: bool,
}

/// Data in a grid: column letters along the top, row numbers down the side, rows
/// kept on screen at the top (Excel's frozen rows, else the first row as a
/// header) and columns at the left (frozen columns), the selected cell lit. Text
/// Excel wraps (or, in a table, any long text) wraps in its column and the row
/// grows; other text spills into empty cells to its right, as in Excel. Below:
/// the selected cell in full, then the sheets as tabs.
fn sheet_view(frame: &mut Frame, view: &mut SheetView, area: Rect, theme: &Theme, bare: bool) {
    let muted = color(&theme.muted);
    let accent = color(&theme.accent);
    let warning = color(&theme.warning);
    let background = color(&theme.background);
    let fg = color(&theme.foreground);
    view.drawn = Drawn::default();
    let file = printable(
        &view
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
    );
    if let Some(error) = &view.error {
        text(frame, area, format!(" Can't show {file}: {error}"), warning);
        return;
    }
    let tabs = !bare && area.height > 6;
    let room = match area.height {
        _ if bare => 0,
        0..=3 => 0,
        4..=7 => 1,
        8..=15 => 2,
        _ => 4,
    };
    let panel = cell_panel(view, area.width as usize, room, theme);
    let footer = u16::from(tabs) + panel.len() as u16;
    let body = Rect::new(area.x, area.y, area.width, area.height - footer);
    if view.sheets.is_empty() {
        let what = if view.loading() {
            format!(" Reading {file}…")
        } else if view.database {
            " No tables in this database".into()
        } else {
            " No sheets in this workbook".into()
        };
        text(frame, area, what, muted);
        return;
    }
    grid_body(frame, view, body, theme);
    for (i, line) in panel.into_iter().enumerate() {
        frame.render_widget(
            Paragraph::new(line),
            Rect::new(area.x, body.bottom() + i as u16, area.width, 1),
        );
    }
    if tabs {
        sheet_tabs(
            frame,
            view,
            Rect::new(area.x, area.bottom() - 1, area.width, 1),
            theme,
        );
    }
    // Enter: the selected cell in full, over the grid.
    let mut scrolled = None;
    if let (Some(scroll), Some(grid), Some((r, c))) = (view.reading, view.grid(), view.selected()) {
        let mut popup = Rect::new(
            area.x + 2.min(area.width / 10),
            area.y + 1.min(area.height / 10),
            area.width.saturating_sub(2 * 2.min(area.width / 10)),
            area.height.saturating_sub(2 * 1.min(area.height / 10)),
        );
        if popup.width < 10 || popup.height < 3 {
            view.reading = None;
            return;
        }
        let inner_width = popup.width.saturating_sub(4) as usize;
        let mut lines: Vec<Line> = sheet::wrap_text(&grid.full(r, c), inner_width)
            .into_iter()
            .map(|l| Line::styled(format!(" {l}"), Style::default().fg(fg)))
            .collect();
        if let Some(formula) = grid.formula(r, c) {
            lines.push(Line::raw(""));
            for l in sheet::wrap_text(&format!("={formula}"), inner_width) {
                lines.push(Line::styled(format!(" {l}"), Style::default().fg(muted)));
            }
        }
        if let Some(exact) = grid.exact(r, c) {
            lines.push(Line::styled(
                format!(" exactly {exact}"),
                Style::default().fg(muted),
            ));
        }
        // As tall as the text, up to the pane.
        popup.height = popup.height.min(lines.len() as u16 + 2).max(3);
        let height = popup.height.saturating_sub(2) as usize;
        let last = lines.len().saturating_sub(height);
        let scroll = usize::from(scroll).min(last);
        scrolled = Some(scroll as u16);
        let more = if last > 0 {
            format!(" {}% ", (scroll * 100).checked_div(last).unwrap_or(100))
        } else {
            String::new()
        };
        let title = format!(" {} · y copy · Esc ", grid.label(r, c));
        frame.render_widget(Clear, popup);
        frame.render_widget(
            Paragraph::new(lines.split_off(scroll.min(lines.len())))
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_type(BorderType::Rounded)
                        .border_style(Style::default().fg(accent))
                        .title(Span::styled(title, Style::default().fg(accent)))
                        .title_bottom(
                            Line::styled(more, Style::default().fg(muted)).right_aligned(),
                        ),
                )
                .style(Style::default().bg(background)),
            popup,
        );
    }
    if scrolled.is_some() {
        view.reading = scrolled;
    }
}

/// The selected cell in full under the grid, wrapped over up to `room` lines:
/// its name, its text, its formula and its exact number; or the search typed.
fn cell_panel(view: &SheetView, width: usize, room: usize, theme: &Theme) -> Vec<Line<'static>> {
    let muted = Style::default().fg(color(&theme.muted));
    let accent = Style::default().fg(color(&theme.accent));
    let fg = Style::default().fg(color(&theme.foreground));
    if room == 0 {
        return Vec::new();
    }
    if let Some(typed) = &view.typing {
        return vec![Line::from(vec![
            Span::styled(" /", accent),
            Span::styled(printable(typed), fg),
            Span::styled("▏", accent),
        ])];
    }
    let (Some(grid), Some((r, c))) = (view.grid(), view.selected()) else {
        return vec![Line::raw("")];
    };
    let label = format!(" {} ", grid.label(r, c));
    let indent = label.width();
    let text_width = width.saturating_sub(indent + 1).max(8);
    let mut wrapped = sheet::wrap_text(&grid.full(r, c), text_width);
    let mut extra = Vec::new();
    if let Some(formula) = grid.formula(r, c) {
        extra.push(format!("={}", printable(formula)));
    }
    if let Some(exact) = grid.exact(r, c) {
        extra.push(format!("exactly {exact}"));
    }
    let extra = extra.join("   ");
    // The formula and exact number go after a short text, else on a line of their
    // own when there's room.
    let short = wrapped.len() == 1 && wrapped[0].width() + 3 + extra.width() <= text_width;
    let extra_line = !extra.is_empty() && !short;
    let lines_for_text = room - usize::from(extra_line && room > 1);
    let cut_short = wrapped.len() > lines_for_text;
    if cut_short {
        wrapped.truncate(lines_for_text.max(1));
        let note = "… Enter shows it all";
        if let Some(last) = wrapped.last_mut() {
            let keep = text_width.saturating_sub(note.width() + 1);
            *last = format!("{} {note}", cut(last, keep).trim_end());
        }
    }
    let mut lines: Vec<Line> = wrapped
        .into_iter()
        .enumerate()
        .map(|(i, text)| {
            let head = if i == 0 {
                Span::styled(label.clone(), accent.add_modifier(Modifier::BOLD))
            } else {
                Span::raw(" ".repeat(indent))
            };
            let mut spans = vec![head, Span::styled(text, fg)];
            if i == 0 && short && !extra.is_empty() {
                spans.push(Span::styled(format!("   {extra}"), muted));
            }
            Line::from(spans)
        })
        .collect();
    if extra_line && lines.len() < room {
        lines.push(Line::from(vec![
            Span::raw(" ".repeat(indent)),
            Span::styled(extra, muted),
        ]));
    }
    lines
}

/// The rows and columns of the shown sheet, in `body`.
fn grid_body(frame: &mut Frame, view: &mut SheetView, body: Rect, theme: &Theme) {
    let fg = color(&theme.foreground);
    let muted = color(&theme.muted);
    let accent = color(&theme.accent);
    let warning = color(&theme.warning);
    let background = color(&theme.background);
    let selection = color(&theme.selection);
    let border = color(&theme.border);
    let wrap = view.wrap;
    let current = view.current;
    let Some(sheet) = view.sheets.get_mut(current) else {
        return;
    };
    let sheet::Sheet {
        grid,
        row,
        col,
        top,
        left,
        name,
        ..
    } = sheet;
    let grid = match grid.as_ref() {
        None => {
            text(frame, body, format!(" Reading {}…", printable(name)), muted);
            return;
        }
        Some(Err(why)) => {
            text(frame, body, format!(" {why}"), muted);
            return;
        }
        Some(Ok(grid)) if grid.rows == 0 => {
            text(frame, body, " This sheet is empty", muted);
            return;
        }
        Some(Ok(grid)) => grid,
    };
    if body.height < 2 || body.width < 8 {
        return;
    }
    let digits = grid
        .number(grid.rows - 1)
        .len()
        .max(grid.number(0).len())
        .max(1);
    let gutter = digits as u16 + 1;
    let room = body.width.saturating_sub(gutter + 1);
    let shown = |c: &u32| !grid.is_hidden(*c);
    // Each column's width here: none wider than the pane (its text wraps there).
    let most = room.saturating_sub(3).max(1);
    let mut widths: Vec<u16> = grid.widths.iter().map(|&w| w.min(most)).collect();
    // Excel's frozen columns stay at the left. When they'd take more than three
    // quarters of the width, the widest give way (down to 24), then the last go.
    let limit = room * 3 / 4;
    let frozen_cols: Vec<u32> = (0..grid.frozen_cols).filter(shown).collect();
    let taken = |widths: &[u16]| -> u16 {
        frozen_cols
            .iter()
            .map(|&c| widths[c as usize].saturating_add(3))
            .sum()
    };
    while taken(&widths) > limit {
        match frozen_cols
            .iter()
            .copied()
            .max_by_key(|&c| widths[c as usize])
        {
            Some(c) if widths[c as usize] > 24 => widths[c as usize] -= 1,
            _ => break,
        }
    }
    let slot = |c: u32| widths[c as usize].saturating_add(3);
    let mut frozen = 0;
    let mut frozen_width = 0u16;
    for &c in &frozen_cols {
        if frozen_width + slot(c) > limit {
            break;
        }
        frozen_width += slot(c);
        frozen = c + 1;
    }
    if *left < frozen {
        *left = frozen;
    }
    if *col >= frozen {
        if *col < *left {
            *left = *col;
        }
        let space = room.saturating_sub(frozen_width);
        // The selected column is on screen whole: narrower if it must be.
        let fits = space.saturating_sub(3).max(1);
        if let Some(w) = widths.get_mut(*col as usize) {
            *w = (*w).min(fits);
        }
        let slot = |c: u32| widths[c as usize].saturating_add(3);
        while *left < *col
            && (*left..=*col)
                .filter(shown)
                .map(|c| u32::from(slot(c)))
                .sum::<u32>()
                > u32::from(space)
        {
            *left = grid.step_col(*left, 1);
        }
    }
    // (x, width on screen, column): a column cut by the pane's edge is narrower.
    let mut columns: Vec<(u16, u16, u32)> = Vec::new();
    let mut x = body.x + gutter + 1;
    for c in (0..frozen).chain(*left..grid.cols).filter(shown) {
        if x + 2 > body.right() {
            break;
        }
        let width = widths[c as usize].min(body.right() - x - 1);
        let full = widths[c as usize];
        // Cut by the pane's edge but still wide: its text wraps in what shows.
        if width < full && width >= 12 {
            widths[c as usize] = width;
        }
        columns.push((x, width, c));
        x = x.saturating_add(full + 3);
    }
    let last_frozen = columns.iter().rposition(|&(_, _, c)| c < frozen);

    // Rows: each as tall as the wrapped text of its columns on screen in full (up
    // to half the pane; Excel's frozen rows, or the header row, up to 3 lines).
    let height = |r: u32, most: usize| -> usize {
        if !wrap {
            return 1;
        }
        columns
            .iter()
            .filter(|&&(_, width, c)| {
                width == widths[c as usize]
                    && grid.merge_at(r, c).is_none()
                    && grid.wraps(r, c, wrap)
            })
            .map(|&(_, _, c)| grid.wrapped(r, c, widths[c as usize].into(), wrap).len())
            .max()
            .unwrap_or(1)
            .clamp(1, most)
    };
    let row_lines = ROW_LINES.max(usize::from(body.height) / 2);
    // Column letters, unless the first row names the columns (a database's).
    let letters_line = u16::from(!grid.named);
    let lines = usize::from(body.height - letters_line);
    // Rows kept at the top: no more than fit in half the grid.
    let pins = {
        let all = grid.pinned();
        let mut used = 0;
        let end = all
            .clone()
            .take_while(|&r| {
                used += height(r, 3);
                used <= lines / 2
            })
            .last()
            .map_or(all.start, |r| r + 1);
        all.start..end
    };
    let frozen_rows = grid.frozen_rows.is_some();
    let pinned_rows = |top: u32| -> Vec<u32> {
        if (frozen_rows && *row >= pins.end) || (!frozen_rows && top > pins.start) {
            pins.clone().collect()
        } else {
            Vec::new()
        }
    };
    if frozen_rows && *row >= pins.end && *top < pins.end {
        *top = pins.end;
    }
    for _ in 0..2 {
        let pinned: usize = pinned_rows(*top).into_iter().map(|r| height(r, 3)).sum();
        let space = lines.saturating_sub(pinned).max(1);
        if *row < *top {
            *top = *row;
            continue;
        }
        // Up from the selected row, as many rows as fit above it.
        let mut used = 0;
        let mut first = *row;
        loop {
            used += height(first, row_lines);
            if used > space {
                first = (first + 1).min(*row);
                break;
            }
            if first <= *top {
                break;
            }
            first -= 1;
        }
        *top = (*top).max(first);
    }
    let pinned = pinned_rows(*top);

    // The column letters.
    let line = Style::default().fg(border);
    let mut letters = vec![
        Span::raw(" ".repeat(gutter as usize)),
        Span::styled("│", line),
    ];
    for (i, &(_, width, c)) in columns.iter().enumerate() {
        let style = if c == *col {
            Style::default().fg(accent).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(muted)
        };
        letters.push(Span::styled(
            format!(
                " {} ",
                fit_cell(&sheet::column_name(c), width.into(), Align::Center)
            ),
            style,
        ));
        letters.push(separator(i, &columns, last_frozen, body, line));
    }
    if letters_line > 0 {
        frame.render_widget(
            Paragraph::new(Line::from(letters)),
            Rect::new(body.x, body.y, body.width, 1),
        );
    }

    let mut y = body.y + letters_line;
    let mut full = 0;
    let order: Vec<(u32, bool)> = pinned
        .iter()
        .map(|&r| (r, true))
        .chain((*top..grid.rows).map(|r| (r, false)))
        .collect();
    for (r, is_pinned) in order {
        if y >= body.bottom() {
            break;
        }
        let h = height(r, if is_pinned { 3 } else { row_lines });
        let drawn = h.min(usize::from(body.bottom() - y));
        if !is_pinned && drawn == h {
            full += 1;
        }
        let lit_row = r == *row;
        let underline = is_pinned && pinned.last() == Some(&r);
        // The cells of this row, each spilling or merged over the columns it takes.
        let mut pieces: Vec<Piece> = Vec::new();
        let mut i = 0;
        while i < columns.len() {
            let (_, width, c) = columns[i];
            let region_end = match last_frozen {
                Some(f) if i <= f => f + 1,
                _ => columns.len(),
            };
            let merge = grid.merge_at(r, c);
            let cell = grid.shown(r, c);
            let mut count = 1;
            let lines: Vec<String>;
            if let Some((r1, c1, _, c2)) = merge {
                while i + count < region_end && columns[i + count].2 <= c2 {
                    count += 1;
                }
                let span = span_width(&columns[i..i + count]);
                lines = if r == r1 && c == c1 {
                    let source = grid.shown(r1, c1);
                    let mut wrapped = grid.wrapped(r1, c1, span, wrap);
                    wrapped.truncate(h);
                    wrapped
                        .iter()
                        .map(|l| fit_cell(l, span, source.align))
                        .collect()
                } else {
                    vec![" ".repeat(span)]
                };
            } else if grid.wraps(r, c, wrap) {
                let full_width = usize::from(widths[c as usize]);
                let mut wrapped = grid.wrapped(r, c, full_width, wrap);
                if wrapped.len() > h {
                    wrapped.truncate(h);
                    if let Some(last) = wrapped.last_mut() {
                        *last = format!("{}…", cut(last, full_width.saturating_sub(1)));
                    }
                }
                lines = wrapped
                    .iter()
                    .map(|l| cut(&fit_cell(l, full_width, cell.align), width.into()))
                    .collect();
            } else {
                // Text too long for its column runs on over the empty cells to
                // its right, as in Excel.
                let long = cell.text.width() > usize::from(widths[c as usize]);
                if long && cell.align == Align::Left && cell.kind == Kind::Value {
                    while i + count < region_end {
                        let next = columns[i + count].2;
                        let empty = grid.shown(r, next).text.is_empty()
                            && grid.merge_at(r, next).is_none()
                            && !(lit_row && next == *col);
                        if !empty || cell.text.width() <= span_width(&columns[i..i + count]) {
                            break;
                        }
                        count += 1;
                    }
                }
                let span = span_width(&columns[i..i + count]);
                let full_width = if count == 1 {
                    usize::from(widths[c as usize])
                } else {
                    span
                };
                // A number too wide for its column isn't cut short (that would
                // read as another number): #### as in Excel.
                let text = if cell.number && cell.text.width() > full_width {
                    "#".repeat(full_width)
                } else {
                    cell.text.clone()
                };
                lines = vec![cut(&fit_cell(&text, full_width, cell.align), span)];
            }
            let source = merge.map_or(cell, |(r1, c1, _, _)| grid.shown(r1, c1));
            let mut style = Style::default().fg(match source.kind {
                Kind::Value => fg,
                Kind::Error => warning,
                Kind::Formula | Kind::Missing => muted,
            });
            if source.bold || is_pinned {
                style = style.add_modifier(Modifier::BOLD);
            }
            if source.kind == Kind::Formula {
                style = style.add_modifier(Modifier::ITALIC);
            }
            let lit = lit_row && columns[i..i + count].iter().any(|&(_, _, c)| c == *col);
            if lit_row {
                style = style.bg(selection);
            }
            if lit {
                style = Style::default()
                    .fg(background)
                    .bg(accent)
                    .add_modifier(Modifier::BOLD);
            }
            pieces.push(Piece {
                first: i,
                count,
                lines,
                style,
                lit,
            });
            i += count;
        }
        for l in 0..drawn {
            let number = if l == 0 {
                grid.number(r)
            } else {
                String::new()
            };
            let number_style = if lit_row {
                Style::default().fg(accent).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(muted)
            };
            let mut spans = vec![
                Span::styled(format!("{number:>digits$} "), number_style),
                Span::styled("│", line),
            ];
            for piece in &pieces {
                let span = span_width(&columns[piece.first..piece.first + piece.count]);
                let content = piece.lines.get(l).map(String::as_str).unwrap_or("");
                let mut style = piece.style;
                if underline && l + 1 == drawn {
                    style = style.add_modifier(Modifier::UNDERLINED);
                }
                let _ = piece.lit;
                spans.push(Span::styled(
                    format!(
                        " {}{} ",
                        content,
                        " ".repeat(span.saturating_sub(content.width()))
                    ),
                    style,
                ));
                let last = piece.first + piece.count - 1;
                let mut after = separator(last, &columns, last_frozen, body, line);
                if lit_row {
                    after.style = after.style.bg(selection);
                }
                spans.push(after);
            }
            frame.render_widget(
                Paragraph::new(Line::from(spans)),
                Rect::new(body.x, y + l as u16, body.width, 1),
            );
        }
        view.drawn.rows.push((y, drawn as u16, r));
        y += drawn as u16;
    }
    view.page = full.max(1);
    view.drawn.columns = columns;
}

/// The width a run of columns on screen takes, the lines between them included.
fn span_width(columns: &[(u16, u16, u32)]) -> usize {
    columns
        .iter()
        .map(|&(_, w, _)| usize::from(w))
        .sum::<usize>()
        + 3 * columns.len().saturating_sub(1)
}

/// The line after column `i` on screen: heavier after the frozen columns, none
/// after one the pane's edge cuts.
fn separator(
    i: usize,
    columns: &[(u16, u16, u32)],
    last_frozen: Option<usize>,
    body: Rect,
    style: Style,
) -> Span<'static> {
    let (x, width, _) = columns[i];
    if x + width + 3 >= body.right() {
        return Span::raw("");
    }
    Span::styled(if last_frozen == Some(i) { "┃" } else { "│" }, style)
}

/// The sheets as tabs, the one shown lit, its size at the right.
fn sheet_tabs(frame: &mut Frame, view: &mut SheetView, area: Rect, theme: &Theme) {
    let fg = color(&theme.foreground);
    let muted = color(&theme.muted);
    let accent = color(&theme.accent);
    let background = color(&theme.background);
    let border = color(&theme.border);
    let current = view.current;
    let size = match view.grid() {
        Some(grid) => format!("{} ", grid.size()),
        None if view.loading() => "reading… ".into(),
        None => String::new(),
    };
    let size_width = size.width() as u16;
    let room = area.width.saturating_sub(size_width + 1);
    let labels: Vec<String> = view
        .sheets
        .iter()
        .map(|s| match s.note {
            "" => format!(" {} ", printable(&s.name)),
            note => format!(" {} ({note}) ", printable(&s.name)),
        })
        .collect();
    // Leave out sheets at the start until the one shown fits.
    let mut first = 0;
    while first < current
        && labels[first..=current]
            .iter()
            .map(|l| l.width() + 1)
            .sum::<usize>()
            + 1
            > usize::from(room)
    {
        first += 1;
    }
    let mut spans = Vec::new();
    let mut x = area.x;
    if first > 0 {
        spans.push(Span::styled("‹", Style::default().fg(muted)));
        x += 1;
    }
    for (i, label) in labels.iter().enumerate().skip(first) {
        let width = label.width() as u16;
        // A tab that doesn't fit whole: › says there are more.
        if x + width + 1 > area.x + room && i != current {
            spans.push(Span::styled("›", Style::default().fg(muted)));
            break;
        }
        let style = if i == current {
            Style::default()
                .fg(background)
                .bg(accent)
                .add_modifier(Modifier::BOLD)
        } else if view.sheets[i].hidden {
            Style::default().fg(muted).add_modifier(Modifier::ITALIC)
        } else {
            Style::default().fg(fg)
        };
        spans.push(Span::styled(label.clone(), style));
        spans.push(Span::styled("│", Style::default().fg(border)));
        view.drawn.tabs.push((x, width, i));
        x = x.saturating_add(width + 1);
    }
    view.drawn.tabs_y = Some(area.y);
    frame.render_widget(
        Paragraph::new(Line::from(spans)),
        Rect::new(area.x, area.y, room, 1),
    );
    text(
        frame,
        Rect::new(
            area.right().saturating_sub(size_width),
            area.y,
            size_width,
            1,
        ),
        size,
        muted,
    );
}

/// An archive: what kind it is and what it holds above; its files and folders as a
/// tree (folders open and close), each with its size and date at the right; below,
/// the selected one's path in full.
fn archive_view(
    frame: &mut Frame,
    view: &mut ArchiveView,
    area: Rect,
    theme: &Theme,
    bare: bool,
    icons: crate::config::Icons,
) {
    let fg = color(&theme.foreground);
    let muted = color(&theme.muted);
    let accent = color(&theme.accent);
    let warning = color(&theme.warning);
    let selection = color(&theme.selection);
    let file = printable(
        &view
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
    );
    if let Some(error) = &view.error {
        text(frame, area, format!(" Can't read {file}: {error}"), warning);
        return;
    }
    if view.entries.is_empty() {
        let what = if view.loading() {
            format!(" Reading {file}…")
        } else {
            " The archive is empty".into()
        };
        text(frame, area, what, muted);
        return;
    }
    let header = u16::from(!bare && area.height > 2);
    let footer = u16::from(!bare && area.height > 4);
    if header > 0 {
        let kind = view.format.map_or("Archive", |f| f.name());
        text(
            frame,
            Rect::new(area.x, area.y, area.width, 1),
            format!(" {kind} · {}", view.summary()),
            accent,
        );
    }
    let body = Rect::new(
        area.x,
        area.y + header,
        area.width,
        area.height.saturating_sub(header + footer),
    );
    let rows = usize::from(body.height).max(1);
    view.page = rows;
    view.drawn_y = body.y;
    if view.selected < view.top {
        view.top = view.selected;
    }
    if view.selected >= view.top + rows {
        view.top = view.selected + 1 - rows;
    }
    // The size and date columns at the right, as room allows.
    let width = usize::from(area.width);
    let show_date = width >= 60;
    let show_size = width >= 36;
    let right = usize::from(show_size) * 11 + usize::from(show_date) * 18;
    for (line, &index) in view.rows.iter().enumerate().skip(view.top).take(rows) {
        let entry = &view.entries[index];
        let lit = line == view.selected;
        let style = if lit {
            Style::default().fg(fg).bg(selection)
        } else {
            Style::default().fg(fg)
        };
        let open = view.expanded.contains(&entry.path);
        let arrow = if entry.dir {
            if open {
                "▾"
            } else {
                "▸"
            }
        } else if entry.link.is_some() {
            "↗"
        } else {
            " "
        };
        let indent = "  ".repeat(entry.depth);
        let mut spans = vec![Span::styled(format!(" {indent}{arrow} "), style)];
        if icons != crate::config::Icons::Off {
            let icon = if entry.dir {
                crate::icons::folder(open, entry.name())
            } else {
                crate::icons::file(std::path::Path::new(entry.name()))
            };
            let (glyph, tint) = if icons == crate::config::Icons::Basic {
                crate::icons::basic(icon, entry.dir, open)
            } else {
                icon
            };
            let tint = tint.or(entry.dir.then(|| color(&theme.secondary)));
            let icon_style = match tint {
                Some(tint) => style.fg(legible(tint, theme)),
                None => style,
            };
            spans.push(Span::styled(format!("{glyph} "), icon_style));
        }
        let mut name = printable(entry.name());
        if let Some(target) = entry.link.as_deref().filter(|t| !t.is_empty()) {
            name.push_str(&format!(" → {}", printable(target)));
        }
        let used: usize = spans.iter().map(|s| s.content.width()).sum();
        let room = width.saturating_sub(used + right + 1);
        let name = if name.width() > room {
            format!("{}…", cut(&name, room.saturating_sub(1)))
        } else {
            name
        };
        let name_width = name.width();
        spans.push(Span::styled(name, style));
        let mut tail = String::new();
        if show_size {
            let size = if entry.dir {
                format!(
                    "{} {}",
                    entry.files,
                    if entry.files == 1 { "file" } else { "files" }
                )
            } else {
                crate::archive::short_size(entry.size)
            };
            tail.push_str(&format!("{size:>10} "));
        }
        if show_date {
            tail.push_str(&format!("{:>17} ", entry.modified.as_deref().unwrap_or("")));
        }
        let gap = width.saturating_sub(used + name_width + tail.width());
        spans.push(Span::styled(" ".repeat(gap), style));
        spans.push(Span::styled(
            tail,
            if lit {
                Style::default().fg(muted).bg(selection)
            } else {
                Style::default().fg(muted)
            },
        ));
        frame.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect::new(area.x, body.y + (line - view.top) as u16, area.width, 1),
        );
    }
    if footer > 0 {
        let y = area.bottom() - 1;
        let line = if let Some(typed) = &view.typing {
            Line::from(vec![
                Span::styled(" /", Style::default().fg(accent)),
                Span::styled(printable(typed), Style::default().fg(fg)),
                Span::styled("▏", Style::default().fg(accent)),
            ])
        } else if let Some(opening) = &view.opening {
            Line::styled(
                format!(" Copying out {}…", printable(opening)),
                Style::default().fg(muted),
            )
        } else if let Some(entry) = view.entry() {
            let mut detail = Vec::new();
            if !entry.dir {
                detail.push(crate::hex::size(entry.size));
                if let Some(packed) = entry.packed.filter(|&p| p > 0 && entry.size > 0) {
                    detail.push(format!(
                        "{}% packed",
                        (packed * 100 / entry.size.max(1)).min(999)
                    ));
                }
            }
            Line::from(vec![
                Span::styled(
                    format!(" {} ", printable(&entry.path)),
                    Style::default().fg(accent).add_modifier(Modifier::BOLD),
                ),
                Span::styled(detail.join(" · "), Style::default().fg(muted)),
            ])
        } else {
            Line::raw("")
        };
        frame.render_widget(Paragraph::new(line), Rect::new(area.x, y, area.width, 1));
    }
}

/// A file as hex: what kind of file it is above; each row's offset, its bytes in
/// hex (a gap after the eighth) and as characters, the selected byte lit in both;
/// below, that byte's offset and value.
fn hex_view(frame: &mut Frame, view: &mut HexView, area: Rect, theme: &Theme, bare: bool) {
    let fg = color(&theme.foreground);
    let muted = color(&theme.muted);
    let accent = color(&theme.accent);
    let secondary = color(&theme.secondary);
    let warning = color(&theme.warning);
    let background = color(&theme.background);
    if let Some(error) = &view.error {
        text(frame, area, format!(" Can't read it: {error}"), warning);
        return;
    }
    let header = u16::from(!bare && area.height > 2);
    let footer = u16::from(!bare && area.height > 4);
    if header > 0 {
        text(
            frame,
            Rect::new(area.x, area.y, area.width, 1),
            format!(" {}", view.what),
            accent,
        );
    }
    let body = Rect::new(
        area.x,
        area.y + header,
        area.width,
        area.height.saturating_sub(header + footer),
    );
    // Offsets in 8 hex digits (more past 4 GB); 16 bytes a row when they fit.
    let digits = format!("{:x}", view.len.saturating_sub(1)).len().max(8);
    let need = |n: u64| digits as u64 + 2 + n * 3 + u64::from(n >= 16) + 1 + n + 1;
    let per_row = [16u64, 8, 4]
        .into_iter()
        .find(|&n| need(n) <= u64::from(area.width))
        .unwrap_or(4);
    let rows = u64::from(body.height).max(1);
    view.per_row = per_row;
    view.page = rows;
    let row = view.cursor / per_row;
    if row < view.top {
        view.top = row;
    }
    if row >= view.top + rows {
        view.top = row + 1 - rows;
    }
    let start = view.top * per_row;
    let bytes = view.bytes(start, (rows * per_row) as usize);
    let hex_x = area.x + digits as u16 + 2;
    let chars_x = hex_x + (per_row * 3) as u16 + u16::from(per_row >= 16) + 1;
    view.drawn = (hex_x, chars_x, body.y, body.height);
    let class = |b: u8| match b {
        0 => muted,
        b'\t' | b'\n' | b'\r' | b' ' => secondary,
        0x21..=0x7e => fg,
        0x80.. => accent,
        _ => secondary,
    };
    let lit = Style::default()
        .fg(background)
        .bg(accent)
        .add_modifier(Modifier::BOLD);
    for i in 0..rows {
        let offset = start + i * per_row;
        if offset >= view.len {
            break;
        }
        let from = (i * per_row) as usize;
        let chunk = &bytes[from.min(bytes.len())..(from + per_row as usize).min(bytes.len())];
        let on_row = view.cursor / per_row == offset / per_row;
        let mut spans = vec![Span::styled(
            format!("{offset:0digits$x}  "),
            if on_row {
                Style::default().fg(accent).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(muted)
            },
        )];
        for j in 0..per_row as usize {
            let gap = if per_row >= 16 && j == per_row as usize / 2 - 1 {
                "  "
            } else {
                " "
            };
            match chunk.get(j) {
                Some(&b) => {
                    let style = if offset + j as u64 == view.cursor {
                        lit
                    } else {
                        Style::default().fg(class(b))
                    };
                    spans.push(Span::styled(format!("{b:02x}"), style));
                    spans.push(Span::raw(gap));
                }
                None => spans.push(Span::raw(format!("  {gap}"))),
            }
        }
        spans.push(Span::raw(" "));
        for (j, &b) in chunk.iter().enumerate() {
            let c = match b {
                0 => '·',
                0x20..=0x7e => b as char,
                _ => '.',
            };
            let style = if offset + j as u64 == view.cursor {
                lit
            } else {
                Style::default().fg(class(b))
            };
            spans.push(Span::styled(c.to_string(), style));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect::new(area.x, body.y + i as u16, area.width, 1),
        );
    }
    if view.len == 0 {
        text(frame, body, " The file is empty", muted);
    }
    if footer > 0 {
        let y = area.bottom() - 1;
        let line = if let Some(typed) = &view.typing {
            Line::from(vec![
                Span::styled(" /", Style::default().fg(accent)),
                Span::styled(printable(typed), Style::default().fg(fg)),
                Span::styled("▏", Style::default().fg(accent)),
            ])
        } else if view.len > 0 {
            let b = view.bytes(view.cursor, 1).first().copied().unwrap_or(0);
            let shown = match b {
                0x20..=0x7e => format!(" '{}'", b as char),
                _ => String::new(),
            };
            Line::from(vec![
                Span::styled(
                    format!(" 0x{:x} ", view.cursor),
                    Style::default().fg(accent).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("({})", sheet::thousands(&view.cursor.to_string())),
                    Style::default().fg(muted),
                ),
                Span::styled(
                    format!("   0x{b:02x} = {b}{shown}"),
                    Style::default().fg(fg),
                ),
            ])
        } else {
            Line::raw("")
        };
        frame.render_widget(Paragraph::new(line), Rect::new(area.x, y, area.width, 1));
    }
}

fn git_view(
    frame: &mut Frame,
    view: &mut GitView,
    area: Rect,
    theme: &Theme,
    syntax: &crate::highlight::Syntax,
) {
    let fg = color(&theme.foreground);
    let muted = color(&theme.muted);
    let accent = color(&theme.accent);
    let secondary = color(&theme.secondary);
    let warning = color(&theme.warning);
    let background = color(&theme.background);
    let selection = color(&theme.selection);
    if let Some(error) = &view.data.error {
        text(frame, area, format!(" {error}"), muted);
        return;
    }
    if view.data.commits.is_empty() && view.data.branches.is_empty() {
        text(frame, area, " Reading history…", muted);
        return;
    }
    let width = area.width as usize;

    // Header: where you are and how it compares with upstream.
    let mut header = vec![Span::styled(
        " ⎇ ",
        Style::default().fg(accent).add_modifier(Modifier::BOLD),
    )];
    match view.current_branch() {
        Some(branch) => {
            header.push(Span::styled(
                branch.name.clone(),
                Style::default().fg(accent).add_modifier(Modifier::BOLD),
            ));
            if !branch.upstream.is_empty() {
                header.push(Span::styled(
                    format!(" → {}", branch.upstream),
                    Style::default().fg(secondary),
                ));
                let state = track(&branch.track);
                header.push(Span::styled(
                    format!(
                        "  {}",
                        if state.is_empty() {
                            "in sync".into()
                        } else {
                            state
                        }
                    ),
                    Style::default().fg(warning),
                ));
            }
        }
        None => header.push(Span::styled(
            format!(
                "detached at {}",
                &view.data.head[..view.data.head.len().min(8)]
            ),
            Style::default().fg(warning),
        )),
    }
    let locals = view.data.branches.iter().filter(|b| !b.remote).count();
    header.push(Span::styled(
        format!(
            "   {locals} local · {} remote branches · {} commits",
            view.data.branches.len() - locals,
            view.data.commits.len()
        ),
        Style::default().fg(muted),
    ));
    frame.render_widget(
        Paragraph::new(fit_line(header, Span::raw(""), width, Style::default())),
        Rect::new(area.x, area.y, area.width, 1),
    );

    let body = Rect::new(
        area.x,
        area.y + 1,
        area.width,
        area.height.saturating_sub(1),
    );
    if let Some(diff) = view.diff.as_mut() {
        commit_diff(frame, diff, body, theme, syntax);
        return;
    }
    let detail_height = if view.details && body.height >= 12 {
        body.height * 2 / 5
    } else {
        0
    };
    let lists = Rect::new(body.x, body.y, body.width, body.height - detail_height);
    let (branch_rect, commit_rect) = if body.width >= 100 {
        let w = 34.min(body.width / 3);
        (
            Rect::new(lists.x, lists.y, w, lists.height),
            Rect::new(lists.x + w + 1, lists.y, lists.width - w - 1, lists.height),
        )
    } else {
        let h = (view.data.branches.len() as u16 + 1)
            .min(lists.height / 3)
            .max(2.min(lists.height));
        (
            Rect::new(lists.x, lists.y, lists.width, h),
            Rect::new(lists.x, lists.y + h, lists.width, lists.height - h),
        )
    };

    // Branches: yours first, then local and remote by recency.
    if branch_rect.height > 0 {
        let focused = view.focus == GitFocus::Branches;
        text(
            frame,
            Rect::new(branch_rect.x, branch_rect.y, branch_rect.width, 1),
            if focused {
                " BRANCHES · Enter shows one"
            } else {
                " BRANCHES · Tab"
            },
            if focused { accent } else { muted },
        );
        let rows = branch_rect.height.saturating_sub(1) as usize;
        follow(&mut view.branch_scroll, view.branch, rows);
        for (offset, (index, branch)) in view
            .data
            .branches
            .iter()
            .enumerate()
            .skip(view.branch_scroll)
            .take(rows)
            .enumerate()
        {
            let selected = index == view.branch;
            let shown = view.only.as_deref() == Some(branch.name.as_str());
            let mut style = Style::default().fg(if branch.remote { secondary } else { fg });
            if branch.current {
                style = style.fg(accent).add_modifier(Modifier::BOLD);
            }
            let fill = if selected && focused {
                Style::default().bg(selection)
            } else {
                Style::default()
            };
            let marker = if branch.current {
                "● "
            } else if shown {
                "▸ "
            } else {
                "  "
            };
            let mut spans = vec![
                Span::styled(format!(" {marker}"), style.patch(fill)),
                Span::styled(branch.name.clone(), style.patch(fill)),
            ];
            let state = track(&branch.track);
            if !state.is_empty() {
                spans.push(Span::styled(
                    format!(" {state}"),
                    Style::default().fg(warning).patch(fill),
                ));
            }
            let right = Span::styled(
                format!("{} ", gitgraph::age(branch.time)),
                Style::default().fg(muted).patch(fill),
            );
            frame.render_widget(
                Paragraph::new(fit_line(spans, right, branch_rect.width as usize, fill)),
                Rect::new(
                    branch_rect.x,
                    branch_rect.y + 1 + offset as u16,
                    branch_rect.width,
                    1,
                ),
            );
        }
    }

    // Commit graph: one color per lane, refs as badges, author and age on the right.
    let rows = commit_rect.height as usize;
    view.height = rows;
    follow(&mut view.scroll, view.commit, rows);
    let lanes = lane_colors(theme);
    let graph_width = view
        .data
        .graph
        .iter()
        .skip(view.scroll)
        .take(rows)
        .map(Vec::len)
        .max()
        .unwrap_or(0)
        .min((commit_rect.width as usize / 3).max(8));
    for (offset, (index, commit)) in view
        .data
        .commits
        .iter()
        .enumerate()
        .skip(view.scroll)
        .take(rows)
        .enumerate()
    {
        let selected = index == view.commit;
        let fill = if selected {
            Style::default().bg(selection)
        } else {
            Style::default()
        };
        let head = commit.hash == view.data.head;
        let mut spans = vec![Span::styled(" ", fill)];
        let cells = view.data.graph.get(index).map(Vec::as_slice).unwrap_or(&[]);
        for (column, (glyph, lane)) in cells.iter().enumerate().take(graph_width) {
            let glyph = if *glyph == '●' && head {
                '◉'
            } else {
                *glyph
            };
            let glyph = if column + 1 == graph_width && cells.len() > graph_width {
                '…'
            } else {
                glyph
            };
            let mut style = Style::default().fg(lanes[lane % lanes.len()]).patch(fill);
            if glyph == '◉' || glyph == '●' {
                style = style.add_modifier(Modifier::BOLD);
            }
            spans.push(Span::styled(glyph.to_string(), style));
        }
        spans.push(Span::styled(
            " ".repeat(graph_width.saturating_sub(cells.len()) + 1),
            fill,
        ));
        spans.push(Span::styled(
            format!("{} ", commit.short),
            Style::default().fg(muted).patch(fill),
        ));
        for r in &commit.refs {
            let (label, style) = match r.kind {
                RefKind::Head => (
                    format!(" ◉ {} ", r.name),
                    Style::default()
                        .fg(background)
                        .bg(accent)
                        .add_modifier(Modifier::BOLD),
                ),
                RefKind::Local => (
                    format!(" {} ", r.name),
                    Style::default()
                        .fg(background)
                        .bg(secondary)
                        .add_modifier(Modifier::BOLD),
                ),
                RefKind::Remote => (r.name.clone(), Style::default().fg(secondary).patch(fill)),
                RefKind::Tag => (
                    format!("◆ {}", r.name),
                    Style::default()
                        .fg(warning)
                        .add_modifier(Modifier::BOLD)
                        .patch(fill),
                ),
            };
            spans.push(Span::styled(label, style));
            spans.push(Span::styled(" ", fill));
        }
        let mut subject = Style::default().fg(fg).patch(fill);
        if head {
            subject = subject.add_modifier(Modifier::BOLD);
        }
        spans.push(Span::styled(commit.subject.clone(), subject));
        let right = Span::styled(
            format!("{} · {} ", commit.author, gitgraph::age(commit.time)),
            Style::default().fg(muted).patch(fill),
        );
        frame.render_widget(
            Paragraph::new(fit_line(spans, right, commit_rect.width as usize, fill)),
            Rect::new(
                commit_rect.x,
                commit_rect.y + offset as u16,
                commit_rect.width,
                1,
            ),
        );
    }

    // Details of the selected commit: full message, author, date and changed files.
    if detail_height > 1 {
        let rect = Rect::new(
            body.x,
            body.bottom() - detail_height,
            body.width,
            detail_height,
        );
        let title = match view.selected() {
            Some(c) => format!("── {} {}", c.short, "─".repeat(width)),
            None => "─".repeat(width),
        };
        text(
            frame,
            Rect::new(rect.x, rect.y, rect.width, 1),
            title,
            color(&theme.border),
        );
        let lines: Vec<Line> = match (&view.detail, view.selected()) {
            (Some((hash, lines)), Some(c)) if *hash == c.hash => lines
                .iter()
                .map(|line| {
                    if let Some((who, when)) = line.split_once('\u{1f}') {
                        Line::from(vec![
                            Span::styled(format!(" {who}"), Style::default().fg(secondary)),
                            Span::styled(format!("  {when}"), Style::default().fg(muted)),
                        ])
                    } else if let Some((file, bar)) = line.split_once(" | ") {
                        let mut spans = vec![Span::styled(
                            format!(" {file} | "),
                            Style::default().fg(muted),
                        )];
                        for ch in bar.chars() {
                            let tint = match ch {
                                '+' => accent,
                                '-' => warning,
                                _ => muted,
                            };
                            spans.push(Span::styled(ch.to_string(), Style::default().fg(tint)));
                        }
                        Line::from(spans)
                    } else if line.contains(" changed") && line.starts_with(' ') {
                        Line::styled(format!(" {line}"), Style::default().fg(muted))
                    } else {
                        Line::styled(format!(" {line}"), Style::default().fg(fg))
                    }
                })
                .collect(),
            (_, Some(_)) => vec![Line::styled(" Loading…", Style::default().fg(muted))],
            _ => Vec::new(),
        };
        frame.render_widget(
            Paragraph::new(lines),
            Rect::new(rect.x, rect.y + 1, rect.width, rect.height - 1),
        );
    }
}

fn footer(frame: &mut Frame, app: &App, area: Rect) {
    let theme = &app.theme;
    let mode = if app.prefix {
        "PREFIX"
    } else if app.copy.is_some() {
        "COPY"
    } else if app.find.is_some() {
        "FIND"
    } else if app.dock_list.is_some() {
        "DOCK"
    } else if app.resizing {
        "RESIZE"
    } else if app.moving {
        "MOVE"
    } else if app.help && app.help_focus {
        "GUIDE"
    } else if app.sidebar_focus {
        if app.git_focus {
            "GIT"
        } else if app.explorer_search.is_some() {
            "SEARCH"
        } else {
            "FILES"
        }
    } else {
        match app.panes.get(&app.focused) {
            Some(Pane::Terminal(_)) => "TERMINAL",
            Some(Pane::Preview(_)) => "PREVIEW",
            Some(Pane::Ai(_)) => "AI",
            Some(Pane::Git(_)) => "GIT",
            Some(Pane::Changes(_)) => "REVIEW",
            Some(Pane::Sheet(_)) => "SHEET",
            Some(Pane::Hex(_)) => "HEX",
            Some(Pane::Archive(_)) => "ARCHIVE",
            Some(Pane::Docs(_)) => "DOCS",
            _ => match app.mode {
                Mode::Insert => "INSERT",
                Mode::Visual => "VISUAL",
                Mode::VisualLine => "V-LINE",
                Mode::Normal => "NORMAL",
            },
        }
    };
    let mode_color = color(match app.mode {
        Mode::Insert => &theme.warning,
        Mode::Visual | Mode::VisualLine => &theme.secondary,
        Mode::Normal => &theme.accent,
    });
    let lines = Line::from(vec![
        Span::styled(
            format!(" {mode} "),
            Style::default()
                .fg(color(&theme.background))
                .bg(mode_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("  {}", printable(&app.message)),
            Style::default().fg(color(if app.error {
                &theme.warning
            } else {
                &theme.foreground
            })),
        ),
    ]);
    frame.render_widget(
        Paragraph::new(lines),
        Rect::new(area.x, area.y, area.width, 1),
    );
    if let Some(input) = &app.input {
        let prefix = match input.kind {
            InputKind::Command => ":",
            InputKind::Search => "/",
        };
        let text = format!("{prefix}{}", input.text);
        let cols = display_width(text.chars(), 4);
        let skip = cols.saturating_sub(area.width.saturating_sub(1) as usize);
        let mut column = 0;
        let value = clip(&text, &mut column, skip, area.width as usize, 4);
        frame.render_widget(
            Paragraph::new(value).style(Style::default().fg(color(&theme.accent))),
            Rect::new(area.x, area.y + 1, area.width, 1),
        );
        frame.set_cursor_position((area.x + (cols - skip) as u16, area.y + 1));
    } else if let Some(query) = app.copy.as_ref().and_then(|c| c.typing.as_ref()) {
        let value = format!("/{}", printable(query));
        frame.render_widget(
            Paragraph::new(value.clone()).style(Style::default().fg(color(&theme.accent))),
            Rect::new(area.x, area.y + 1, area.width, 1),
        );
        let x = (value.chars().count() as u16).min(area.width.saturating_sub(1));
        frame.set_cursor_position((area.x + x, area.y + 1));
    } else {
        let hints = if app.resizing {
            " ← → ↑ ↓ or h j k l resize the focused pane   Enter or Esc done"
        } else if app.moving {
            " ← → ↑ ↓ or h j k l move the focused pane: trade places, or take that side   Enter or Esc done"
        } else if app.dock_list.is_some() {
            " ↑ ↓ choose   Enter or 1-9 bring back   x close the pane   Esc"
        } else if let Some(find) = &app.find {
            if find.replacing {
                " Enter replace   ^A replace all   ↑ ↓ previous/next   Tab find/replace   ^W whole word   Esc close"
            } else {
                " Enter ↓ next   ↑ previous   Tab or ^H replace   ^W whole word   Esc close (n N keep going)"
            }
        } else if app.copy.is_some() {
            " hjkl/arrows move   w b words   0 $ line   g G top/end   PgUp PgDn   v V select   y copy   / ? search   n N next   q leave"
        } else if app.prefix {
            " % split  \" stack  c shell  a/A AI beside/below  m preview  v review AI changes  t themes  arrows focus  ⇧arrows or w move  space flip  d dock  D docked  y mouse  r resize  z zoom  Z copy view  [ copy mode  +/-/0 text size  x close  ? help"
        } else if app.sidebar_focus && !app.git_focus && app.explorer_search.is_some() {
            " type to search names and text   ↑ ↓ preview   PgUp PgDn page   Enter open at the line   ^O beside   ^U clear   Esc back to the tree"
        } else if app.sidebar_focus && !app.git_focus {
            " ^F search files   j k move   PgUp PgDn page   → expand/open   ← collapse   space fold   c collapse all   E expand all   Enter open   ^O beside   n new   Esc back"
        } else if matches!(app.panes.get(&app.focused), Some(Pane::Git(v)) if v.diff.is_some())
            && !app.sidebar_focus
        {
            " j k scroll   Space PgDn page   n N next/previous file   h l sideways   g G top/end   y copy hash   e AI explains   Esc graph   ^B G maximize"
        } else if matches!(app.panes.get(&app.focused), Some(Pane::Changes(v)) if v.confirm.is_some())
            && !app.sidebar_focus
        {
            " y undo it   any other key keeps it"
        } else if matches!(app.panes.get(&app.focused), Some(Pane::Changes(_)))
            && !app.sidebar_focus
        {
            " j k move   n N next change   ] [ file   y keep   x undo   Y X whole file   A keep all   U undo all   Enter open   s/S AI explains new/all   i notes   q close"
        } else if matches!(app.panes.get(&app.focused), Some(Pane::Docs(v)) if v.choosing.is_some())
            && !app.sidebar_focus
        {
            " ↑↓ j k move   Enter pick   1–9 that one   Esc back   :ask-with asks again later"
        } else if matches!(app.panes.get(&app.focused), Some(Pane::Docs(v)) if v.asking.is_some())
            && !app.sidebar_focus
        {
            " Esc stop   ↑↓ PgUp PgDn scroll   type the next question meanwhile"
        } else if matches!(app.panes.get(&app.focused), Some(Pane::Docs(_))) && !app.sidebar_focus {
            " type or paste a question   Enter ask   Alt-Enter ^J new line   ↑↓ PgUp PgDn scroll   ^Y copy the example   ^U clear   ^B n new topic   Esc back"
        } else if matches!(app.panes.get(&app.focused), Some(Pane::Archive(v)) if v.typing.is_some())
            && !app.sidebar_focus
        {
            " type part of a name or path   Enter find   ^U clear   Esc cancel"
        } else if matches!(app.panes.get(&app.focused), Some(Pane::Archive(_)))
            && !app.sidebar_focus
        {
            " j k move   Enter open file / fold   l → open   h ← close / up   space fold   c E fold all   / n N find   y copy path   q close"
        } else if matches!(app.panes.get(&app.focused), Some(Pane::Hex(v)) if v.typing.is_some())
            && !app.sidebar_focus
        {
            " type text, or bytes in hex (ff d8 ff, 0xcafe)   Enter find   ^U clear   Esc cancel"
        } else if matches!(app.panes.get(&app.focused), Some(Pane::Hex(_))) && !app.sidebar_focus {
            " hjkl move   PgUp PgDn page   g G start/end   0 $ row start/end   / n N find text or hex bytes   y copy row   q close"
        } else if matches!(app.panes.get(&app.focused), Some(Pane::Sheet(v)) if v.typing.is_some())
            && !app.sidebar_focus
        {
            " type to find in the sheet   Enter find   ^U clear   Esc cancel"
        } else if matches!(app.panes.get(&app.focused), Some(Pane::Sheet(v)) if v.reading.is_some())
            && !app.sidebar_focus
        {
            " j k scroll   space PgUp PgDn page   g G top/end   y copy   Esc close"
        } else if matches!(app.panes.get(&app.focused), Some(Pane::Sheet(v)) if v.buffer.is_some())
            && !app.sidebar_focus
        {
            " hjkl move   PgUp PgDn page   g G first/last row   0 $ first/last column   / n N find   y Y copy cell/row   Enter whole cell   w wrap   e edit   ^B m text"
        } else if matches!(app.panes.get(&app.focused), Some(Pane::Sheet(_))) && !app.sidebar_focus
        {
            " hjkl move   PgUp PgDn page   g G first/last row   0 $ first/last column   [ ] sheets   / n N find   y Y copy cell/row   Enter whole cell   w wrap   q close"
        } else if matches!(app.panes.get(&app.focused), Some(Pane::Git(_))) && !app.sidebar_focus {
            " Tab branches/commits   j k move   Enter branch only / commit diff   d details   a all   y copy hash   e AI explains   r refresh   ^B G maximize"
        } else if matches!(app.panes.get(&app.focused), Some(Pane::Preview(_)))
            && !app.sidebar_focus
        {
            " j k scroll   space ^D ^U page   g G top/end   [ ] headings   e edit   ^B m source"
        } else {
            match app.mode {
                Mode::Visual | Mode::VisualLine => {
                    " move to extend   y/^C copy   d/^X cut   p/^V replace   c change   Esc cancel"
                }
                _ => " ^S save  ^F find  ^C ^X ^V copy/cut/paste  v select  ^E files  ^P open  ^B panes  F1 help  ^Q quit",
            }
        };
        text(
            frame,
            Rect::new(area.x, area.y + 1, area.width, 1),
            hints,
            color(&theme.muted),
        );
    }
}

/// Greedy word wrap for plain text.
pub(crate) fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let width = width.max(8);
    let mut lines = vec![String::new()];
    for word in text.split_whitespace() {
        let line = lines.last_mut().expect("one line");
        let used = line.chars().count();
        if used > 0 && used + 1 + word.chars().count() > width {
            lines.push(word.to_string());
        } else {
            if used > 0 {
                line.push(' ');
            }
            line.push_str(word);
        }
    }
    lines
}

fn help(frame: &mut Frame, app: &mut App, rect: Rect) {
    let theme = &app.theme.clone();
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Block::default().style(Style::default().bg(color(&theme.background))),
        rect,
    );
    let title = if rect.width >= 52 {
        if app.help_focus {
            " FIELD GUIDE · ↑↓ scroll · Esc back · F1 closes "
        } else {
            " FIELD GUIDE · F1 to scroll · F1 F1 closes "
        }
    } else {
        " GUIDE · F1 closes "
    };
    let block =
        panel(title, theme, app.help_focus).title_style(Style::default().fg(color(&theme.accent)));
    let inner = block.inner(rect);
    let rows = [
        ("THEMES", "Pick visually — no names to remember"),
        (
            ":themes  or  Ctrl-b t",
            "Open the theme list; ↑↓ previews each theme live",
        ),
        (
            "  type / Enter / Esc",
            "Filter by name / keep and save as default / restore",
        ),
        (":theme name", "Switch directly by name (Tab completes)"),
        (
            "omarchy / omarchy-<name>",
            "Follow the desktop's Omarchy theme / use one of them",
        ),
        ("WORKSPACE", "One prefix. Everything in view."),
        ("Ctrl-b % / \"", "Split side-by-side / top-and-bottom"),
        ("Ctrl-b arrows / h j k l", "Focus adjacent pane; o cycles"),
        (
            "Ctrl-b r, arrows",
            "Resize the pane (Enter done); Ctrl-b Ctrl-arrows too",
        ),
        (
            "Ctrl-b Shift-arrows / HJKL",
            "Move the pane: swap, or take that whole side",
        ),
        (
            "Ctrl-b w, arrows",
            "Move the pane with plain arrows (Enter done)",
        ),
        ("Ctrl-b Space", "Flip split: side by side ↔ stacked"),
        (
            "Ctrl-b d / D",
            "Dock (hide, keeps running) / docked list; click a tab",
        ),
        ("Ctrl-b c / C", "New shell below / beside; :term right"),
        (
            "Ctrl-b a / A",
            "AI launcher beside / below (ai_split sets default)",
        ),
        (
            ":sound",
            "Chime when an AI prompt finishes (ai_sound picks it)",
        ),
        (
            "Ctrl-b z / x / s",
            "Zoom / close pane / toggle sidebar (keep it)",
        ),
        (
            "Ctrl-b + / - / 0",
            "Text bigger / smaller / reset (repeat + or -); :zoom in/out",
        ),
        (
            ":font size 12 / family X",
            "Save font size / family in your terminal; :font list",
        ),
        (
            ":docs / ask your AI agent",
            "Full manual / agents know Raido via its skill (:skill)",
        ),
        (
            "Ctrl-b [  then v V y",
            "Copy mode in a terminal / AI pane: select, y copies",
        ),
        (
            "Ctrl-b Z",
            "Copy view: only this pane's text, for mouse selection",
        ),
        (
            "Ctrl-b y",
            if cfg!(target_os = "macos") {
                "Mouse to the terminal: select + ⌘C; again for the wheel"
            } else {
                "Mouse to the terminal: select + Ctrl-Shift-C; again for the wheel"
            },
        ),
        (
            "Mouse wheel / click",
            "Scroll what's under the pointer / focus, place cursor, open",
        ),
        (
            "Mouse drag / double-click",
            "Select and copy in that pane only / copy a word",
        ),
        (
            if cfg!(target_os = "macos") {
                "Option- or Ctrl-click a link"
            } else {
                "Alt- or Ctrl-click a link"
            },
            "Open it in the browser (double-click too, outside editors)",
        ),
        ("Ctrl-b g", "Focus the Git sidebar"),
        (
            "PgUp / PgDn (Fn-↑/↓)",
            "Scroll a terminal or AI pane half a page; ↑↓ a line, End returns",
        ),
        (
            ":git  or  Ctrl-b G",
            "Git pane: branches, graph; Enter on a commit shows its diff",
        ),
        (
            ":git 7a3a96c",
            "That commit's diff (an id, branch, tag or HEAD~2)",
        ),
        (
            ":changes  or  Ctrl-b v",
            "Review what AI agents changed: y keeps, x undoes a change",
        ),
        (
            "  Y X / A U / Enter",
            "Keep or undo the whole file / every file / open it there",
        ),
        (
            ":mention  or  Ctrl-b i",
            "Type your file and selected lines into the AI pane (@file#L10-20)",
        ),
        (
            ":image  or  Ctrl-b I",
            "The clipboard's image, else your latest screenshot, into the AI pane",
        ),
        (
            ":ai new  or  Ctrl-b n",
            "A new conversation in the AI pane: its agent starts again",
        ),
        (
            ":explain [commit]  or  e in Git",
            "The AI pane's agent explains and reviews a commit",
        ),
        (
            ":ide",
            "Whether Claude Code is connected: it sees your file and selection",
        ),
        (
            ":session [save|forget]",
            "Reopen this project as you left it (.raido/)",
        ),
        ("Ctrl-b b", "Send literal Ctrl-b to a terminal"),
        (
            "FILES + GIT",
            "Ctrl-e focuses Explorer; Tab switches Files / Git",
        ),
        (
            "↑ ↓ / → / ← / Enter",
            "Browse, previewing files / expand / collapse / open",
        ),
        (
            "Ctrl-o",
            "Open it beside your editor, which stays (Ctrl-p too)",
        ),
        (
            "PgUp PgDn / Home End",
            "5 entries up / down, or to the first / last entry",
        ),
        (
            "Space / c / E",
            "Fold folder / collapse all / expand all inside",
        ),
        ("r / n", "Refresh / new file"),
        ("Ctrl-p", "Open a file by a few letters (file:42 to a line)"),
        ("EDITOR", "Vim-inspired, not a full Vim implementation"),
        (
            "i a I A o O / Esc",
            "Insert, append, open line / normal mode",
        ),
        ("h j k l / w b / 0 $", "Move / words / line start-end"),
        ("gg / G / 42G / :42", "Top / bottom / jump to line 42"),
        (
            "15j 15k / 15⏎ 15- / :+15",
            "Relative jump: the numbers shown with :set rnu",
        ),
        (
            "x 3dd D C / 3yy p P",
            "Delete / change / copy lines (3 = count) / paste",
        ),
        (
            "d3j y3k gc3j",
            "Delete / copy / comment this line and 3 below / above",
        ),
        (
            "v / V / Shift-arrows",
            "Select characters / lines; y copy, d cut, p replace",
        ),
        crate::platform::WORD_KEYS,
        (
            "Ctrl-c / Ctrl-x / Ctrl-v",
            "Copy / cut / paste (line if nothing selected)",
        ),
        ("Ctrl-a", "Select the whole file"),
        (
            "Ctrl-/ · gcc · gc",
            "Comment lines out / back in (line, selection)",
        ),
        (
            "LANGUAGE SERVERS",
            "Rust Go Python C/C++ TS/JS shell YAML JSON Docker · :lsp",
        ),
        (
            "K / gd / Ctrl-o",
            "Hover docs / go to definition / jump back",
        ),
        (
            "Ctrl-Space or ^N / ]d [d / :format",
            "Complete (pops up by itself; Tab takes it) / problems / format",
        ),
        (
            "]c / [c",
            "Next / previous change from Git (gutter: ▌ new/changed, ▁ removed)",
        ),
        ("u / Ctrl-r / Ctrl-s", "Undo / redo / atomic save"),
        ("/query / n N", "Find / next / previous; wraps around"),
        (
            "Enter / ( [ { \" '",
            "Indents per language / close themselves; Shift-Tab dedents",
        ),
        (
            "Explorer: Ctrl-f",
            "Search the project: file names and text in files",
        ),
        (
            "Ctrl-f / Ctrl-h",
            "Find bar / find & replace (^W whole word, ^A all)",
        ),
        ("Tab / Shift-Tab", "Cycle open buffers"),
        (
            "MARKDOWN · NOTEBOOK · NMAP",
            ".md, .ipynb and Nmap scans open rendered, live",
        ),
        (
            ":render / Ctrl-b R",
            "A note as written / drawn rendered as you edit",
        ),
        (
            "/ in a note (insert)",
            "Blocks as in Notion: /h2 /todo /code /table /date",
        ),
        (
            "``` / ]( / Tab (a note)",
            "Code languages / link targets / next table cell, nest item",
        ),
        (
            ":preview / Ctrl-b m",
            "Toggle rendered view / source, keeping place",
        ),
        (
            ":preview split / Ctrl-b M",
            "Live preview beside the source",
        ),
        (
            "j k / space ^D ^U / [ ]",
            "Scroll / page / previous-next heading or host",
        ),
        (
            "SPREADSHEETS · CSV · SQLITE",
            ".xlsx .ods and databases read-only; CSV editable",
        ),
        (
            "hjkl / g G / 0 $ / [ ]",
            "Move / first-last row / first-last column / sheets",
        ),
        (
            "/ n N / y Y / Enter",
            "Find / copy the cell, its row / the whole cell",
        ),
        (
            "w / e (CSV) / ^B m",
            "Wrap long text / edit the text / grid or text",
        ),
        (
            "ARCHIVES",
            "zip jar whl tar.gz tar.xz 7z .gz: a tree, read-only",
        ),
        (
            "Enter / h l / c E / / n N",
            "Open a read-only copy, fold / up, in / all / find",
        ),
        (
            "DOCS · Ctrl-b / or :ask",
            "Ask how to do something: the function, an example, its output",
        ),
        (
            "Enter / ^Y / ^B n / Esc",
            "Ask (empty: the name or selection) / copy example / new / back",
        ),
        (
            "Alt-Enter or ^J / Tab",
            "A new line / a tab in the question; pastes keep their lines",
        ),
        (
            ":ask-with [ai]",
            "Which AI answers there (asked the first time, saved)",
        ),
        ("HEX", "Files that aren't text open read-only as hex"),
        (
            "hl jk / g G / / n N / y",
            "Byte, row / start-end / find text or ff d8 / copy",
        ),
        ("COMMANDS", "Ctrl-b : also works inside terminals"),
        (":w [path] / :wa / :wq", "Save / save all / save and close"),
        (":e path / :reload", "Open or create / reload a clean file"),
        (
            ":encoding [utf-8] / :encoding! X",
            "Show / save as UTF-8 / read again as X",
        ),
        (":q / :qa / :qa!", "Close / quit / discard and quit"),
        (
            ":ai codex|claude|gemini|agy|opencode",
            "Run an AI CLI here; add `below` or `right` to place it",
        ),
        (
            ":ai opencode [model]",
            "OpenCode; with Ollama, first lists your models (0: its own)",
        ),
        (
            ":ai claude new",
            "A new conversation, not the one a closed pane was in",
        ),
        (
            ":ai local [model]",
            "Local LLM: [ai.local] in config, else Ollama / LM Studio",
        ),
        (
            ":ai <name> [model]",
            "Any tool you add as [ai.<name>] (keys 7–9 in launcher)",
        ),
        (":run name", "Launch a configured command plugin"),
        (":set rnu / :set nornu", "Relative / absolute line numbers"),
        (
            ":minimap [on|off]",
            "Hide / show the minimap beside editors",
        ),
    ];
    // Keys on the left, descriptions wrapped beside them; a key too long for its
    // column gets its own line.
    let width = inner.width as usize;
    let key_col = if width >= 72 {
        29
    } else {
        (width / 2).clamp(12, 24)
    };
    let key_style = Style::default().fg(color(&theme.accent));
    let text_style = Style::default().fg(color(&theme.foreground));
    let mut lines = Vec::new();
    for (key, description) in rows {
        let heading = key
            .chars()
            .all(|c| c.is_ascii_uppercase() || c == ' ' || c == '+');
        if heading {
            if !lines.is_empty() {
                lines.push(Line::default());
            }
            lines.push(Line::from(Span::styled(
                format!(" {key}"),
                Style::default()
                    .fg(color(&theme.secondary))
                    .add_modifier(Modifier::BOLD),
            )));
            for part in wrap_words(description, width.saturating_sub(2)) {
                lines.push(Line::from(Span::styled(
                    format!(" {part}"),
                    Style::default().fg(color(&theme.muted)),
                )));
            }
            continue;
        }
        let beside = width.saturating_sub(key_col + 2);
        if key.chars().count() < key_col && beside >= 14 {
            for (i, part) in wrap_words(description, beside).into_iter().enumerate() {
                let label = if i == 0 { key } else { "" };
                lines.push(Line::from(vec![
                    Span::styled(format!(" {label:<key_col$}"), key_style),
                    Span::styled(part, text_style),
                ]));
            }
        } else {
            lines.push(Line::from(Span::styled(format!(" {key}"), key_style)));
            for part in wrap_words(description, width.saturating_sub(5)) {
                lines.push(Line::from(Span::styled(format!("    {part}"), text_style)));
            }
        }
    }
    let total = lines.len();
    let max = total.saturating_sub(inner.height as usize);
    app.help_scroll = app.help_scroll.min(max);
    // Say when there is more, and how to reach it.
    let block = if max > 0 {
        let arrows = match (app.help_scroll > 0, app.help_scroll < max) {
            (true, true) => "▲▼",
            (false, _) => "▼",
            (true, false) => "▲",
        };
        block.title_bottom(
            Line::styled(
                format!(
                    " {arrows} more · {} · {}% ",
                    if app.help_focus {
                        "↑↓ PgDn"
                    } else {
                        "F1 then ↑↓"
                    },
                    app.help_scroll * 100 / max
                ),
                Style::default().fg(color(&theme.accent)),
            )
            .right_aligned(),
        )
    } else {
        block
    };
    frame.render_widget(block, rect);
    let visible: Vec<Line> = lines.into_iter().skip(app.help_scroll).collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_review_shows_code_in_its_language_colors() {
        let (_dir, root, mut changes) = crate::review::tests::project();
        crate::review::tests::feature(&mut changes, &root);
        let theme = crate::config::load_theme_from("visual-studio-dark", None).unwrap();
        let syntax = crate::highlight::Syntax::new(&theme);
        let mut view = crate::review::ChangesView::default();
        view.show = true;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 40)).unwrap();
        terminal
            .draw(|f| super::changes_view(f, &changes, &mut view, f.area(), &theme, &syntax))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let row = |text: &str| {
            (0..40)
                .find(|&y| {
                    (0..100)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                        .contains(text)
                })
                .unwrap()
        };
        let fg = |text: &str, word: &str| {
            let y = row(text);
            let line: Vec<&str> = (0..100).map(|x| buffer[(x, y)].symbol()).collect();
            let x = line.concat().find(word).unwrap();
            let x = line.concat()[..x].chars().count() as u16;
            buffer[(x, y)].fg
        };
        let colors = theme.syntax_colors.as_ref().unwrap();
        // An added line in the editor's colors (Rust's `fn` is a storage type), not green.
        assert_eq!(fg("+ fn greet", "fn"), color(&colors.r#type));
        assert_ne!(color(&colors.r#type), change_color(Change::Added, &theme));
        assert_eq!(fg("println!(\"hi", "\"hi"), color(&colors.string));
        // Python in Python's colors, a removed Rust line in Rust's.
        assert_eq!(fg("+ class Door:", "Door"), color(&colors.r#type));
        assert_eq!(fg("-     two();", "two"), color(&colors.function));
        // The summary under the file and at the end.
        row("+ function greet — Says hello to `name`.");
        row("Summary");
    }

    #[test]
    fn the_review_lays_out_tab_indented_code_as_spaces() {
        let (_dir, root, mut changes) = crate::review::tests::project();
        crate::review::tests::turn(&mut changes, "Claude", |_| {
            std::fs::write(
                root.join("main.go"),
                "package main\n\nimport (\n\t\"fmt\"\n)\n\n// Greet says hi.\nfunc Greet() {\n\tif true {\n\t\tfmt.Println(\"hi\")\n\t}\n}\n",
            )
            .unwrap();
        });
        let theme = crate::config::load_theme_from("visual-studio-dark", None).unwrap();
        let syntax = crate::highlight::Syntax::new(&theme);
        let mut view = crate::review::ChangesView::default();
        view.show = true;
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 40)).unwrap();
        terminal
            .draw(|f| super::changes_view(f, &changes, &mut view, f.area(), &theme, &syntax))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let shown: Vec<String> = (0..40)
            .map(|y| (0..100).map(|x| buffer[(x, y)].symbol()).collect())
            .collect();
        let all = shown.join("\n");
        assert!(!all.contains('�') && !all.contains('?'), "{all}");
        // Tab stops every 4 columns, counted from the start of the code.
        let line = |code: &str| shown.iter().find(|l| l.contains(code)).expect(code).clone();
        let at = |l: &str, s: &str| l.find(s).unwrap() - l.find('+').unwrap();
        let open = line("func Greet");
        let nested = line("if true");
        let deeper = line("fmt.Println");
        assert_eq!(at(&nested, "if") - at(&open, "func"), 4, "{nested}");
        assert_eq!(at(&deeper, "fmt") - at(&open, "func"), 8, "{deeper}");
    }

    #[test]
    fn icon_colors_stay_visible_on_light_backgrounds() {
        let dark = crate::config::load_theme_from("visual-studio-dark", None).unwrap();
        let light = crate::config::load_theme_from("visual-studio-light", None).unwrap();
        let markdown = Color::Rgb(0xdd, 0xdd, 0xdd);
        assert_eq!(legible(markdown, &dark), markdown, "fine on dark");
        let Color::Rgb(r, _, _) = legible(markdown, &light) else {
            panic!("rgb")
        };
        assert!(r < 0x90, "darkened toward black text on white: {r:#x}");
        let rust = Color::Rgb(0xde, 0xa5, 0x84);
        assert_ne!(legible(rust, &light), Color::Rgb(0, 0, 0), "keeps its hue");
    }
    #[test]
    fn popups_open_below_the_cursor_unless_there_is_hardly_room() {
        // (rows below, rows above)
        assert!(popup_below(8, (8, 20)), "fits below");
        assert!(
            popup_below(8, (5, 20)),
            "a short list below beats covering the code above"
        );
        assert!(!popup_below(8, (2, 20)), "no room below: above");
        assert!(popup_below(3, (3, 1)), "small enough to fit");
        let rect = popup_rect((10, 10), 20, 8, Rect::new(0, 0, 40, 16));
        assert_eq!(
            (rect.y, rect.height),
            (11, 5),
            "below, shortened to the room"
        );
    }
    #[test]
    fn explorer_hint_always_fits() {
        for width in 0..40 {
            assert!(super::explorer_hint(width).chars().count() <= width);
        }
        // The default sidebar (29 columns, 27 inside the border) names search, fold
        // and collapse / expand all; the status line has the rest.
        assert_eq!(super::explorer_hint(27), " ^F search ←→ fold c/E all");
    }

    use super::*;
    #[test]
    fn terminal_palette_maps_ansi_but_preserves_extended_and_truecolor() {
        let theme = crate::config::load_theme_from("visual-studio-dark", None).unwrap();
        let fallback = color(&theme.foreground);
        assert_eq!(
            term_color(vt100::Color::Default, fallback, &theme),
            fallback
        );
        for index in 0..16 {
            assert_eq!(
                term_color(vt100::Color::Idx(index), fallback, &theme),
                color(&theme.ansi.as_ref().unwrap()[index as usize])
            );
        }
        assert_eq!(
            term_color(vt100::Color::Idx(200), fallback, &theme),
            Color::Indexed(200)
        );
        assert_eq!(
            term_color(vt100::Color::Rgb(1, 2, 3), fallback, &theme),
            Color::Rgb(1, 2, 3)
        );
        assert_eq!(
            term_color(vt100::Color::Idx(1), fallback, &Theme::default()),
            Color::Indexed(1)
        );
    }
    #[test]
    fn clipping_handles_tabs_and_wide_chars_without_splitting_cells() {
        let mut column = 0;
        assert_eq!(clip("a\t界z", &mut column, 2, 4, 4), "  界");
        assert_eq!(display_width("a\t界z".chars(), 4), 7);
    }
}
