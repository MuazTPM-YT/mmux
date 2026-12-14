//! All rendering. Reads world state and paints it into ratatui's back buffer:
//! the Spaces tab bar, the pane layout tree (blitting each [`crate::screen::Screen`]
//! cell-for-cell, edge to edge with no frames), a status bar that appears only
//! while renaming or scrolling, and the `Alt+h` keybinding popup.

use ratatui::layout::{Alignment, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Padding, Paragraph};
use ratatui::Frame;

use crate::app::Mode;
use crate::state::Manager;

pub fn draw(f: &mut Frame, mgr: &mut Manager, mode: &Mode, session: &str) {
    let area = f.area();
    let tabs = Rect { height: area.height.min(1), ..area };
    let body = Rect {
        y: area.y + tabs.height,
        height: area.height - tabs.height,
        ..area
    };

    draw_tabs(f, mgr, session, tabs);
    // The real terminal cursor, not a painted cell: that way it is the user's
    // own shape, colour and blink. Left unset, ratatui hides it.
    let mut cursor = draw_panes(f, mgr, body);
    // The status bar is drawn *over* the last pane row rather than given a row
    // of its own: reserving space would resize every pane (and SIGWINCH its
    // app) each time the bar came or went.
    if let Some((bar, bar_cursor)) = status_bar(mgr, mode) {
        if body.height > 0 {
            let row = Rect { y: body.bottom() - 1, height: 1, ..body };
            f.render_widget(Clear, row);
            f.render_widget(bar, row);
            match bar_cursor {
                Some(x) => cursor = Some(Position::new(row.x + x.min(row.width.saturating_sub(1)), row.y)),
                None if cursor.is_some_and(|c| c.y == row.y) => cursor = None,
                None => {}
            }
        }
    }
    if matches!(mode, Mode::Help) {
        draw_help(f, body);
        cursor = None;
    }
    if let Some(pos) = cursor {
        f.set_cursor_position(pos);
    }
}

/// A `w`x`h` rect centred in `area`, shrunk to fit if `area` is smaller.
pub fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

/// Accent for mmux's own chrome. Only the terminal's 16 palette colours are
/// used, so the bars and popups follow whatever theme the user runs.
pub const ACCENT: Color = Color::Cyan;
/// Secondary text: hints, separators, inactive tab numbers.
pub const MUTED: Style = Style::new().fg(Color::DarkGray);

/// Session badge, then the spaces, then the focused pane's title on the right.
/// Too many spaces to fit? The strip slides so the active one stays visible.
fn draw_tabs(f: &mut Frame, mgr: &Manager, session: &str, area: Rect) {
    let badge = Span::styled(
        format!(" {session} "),
        Style::new().fg(Color::Black).bg(ACCENT).add_modifier(Modifier::BOLD),
    );
    let tabs: Vec<Vec<Span>> = mgr
        .spaces
        .iter()
        .enumerate()
        .map(|(i, space)| {
            if i == mgr.active {
                let on = Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD);
                vec![Span::styled(format!(" {} {} ", i + 1, space.name), on)]
            } else {
                vec![
                    Span::styled(format!(" {}", i + 1), MUTED),
                    Span::raw(format!(" {} ", space.name)),
                ]
            }
        })
        .collect();

    let width = |spans: &[Span]| spans.iter().map(Span::width).sum::<usize>();
    let more = Span::styled("… ", MUTED);
    let room = (area.width as usize).saturating_sub(badge.width() + 1 + more.width());
    let widths: Vec<usize> = tabs.iter().map(|t| width(t)).collect();
    let first = first_visible_tab(&widths, mgr.active, room);

    let mut line = vec![badge, Span::raw(" ")];
    if first > 0 {
        line.push(more);
    }
    line.extend(tabs.into_iter().skip(first).flatten());
    let used = width(&line);
    f.render_widget(Paragraph::new(Line::from(line)), area);

    // What the focused program calls itself (OSC 0/2), when there is room.
    let title = mgr
        .focused_id()
        .and_then(|id| mgr.panes.get(&id))
        .and_then(|p| p.screen.title.as_deref())
        .unwrap_or("");
    let free = (area.width as usize).saturating_sub(used + 2);
    if !title.is_empty() && free >= 8 {
        let rect = Rect { x: area.right() - free as u16, width: free as u16, ..area };
        let text = Line::styled(format!("{} ", truncate(title, free - 1)), MUTED);
        f.render_widget(Paragraph::new(text).right_aligned(), rect);
    }
}

/// First tab to draw so that tab `active` ends inside `room` columns.
fn first_visible_tab(widths: &[usize], active: usize, room: usize) -> usize {
    let active = active.min(widths.len().saturating_sub(1));
    let mut first = 0;
    while first < active && widths[first..=active].iter().sum::<usize>() > room {
        first += 1;
    }
    first
}

/// At most `max` columns of `s`, with an ellipsis when cut. Control
/// characters are dropped: the text comes from programs, and a stray C1 code
/// would be sent to the real terminal as part of the frame.
pub fn truncate(s: &str, max: usize) -> String {
    use unicode_width::UnicodeWidthChar;
    let mut out = String::new();
    let mut w = 0;
    let mut chars = s.chars().filter(|c| !c.is_control()).peekable();
    while let Some(c) = chars.next() {
        let cw = c.width().unwrap_or(0);
        let reserve = if chars.peek().is_some() { 1 } else { 0 };
        if w + cw + reserve > max {
            out.push('…');
            break;
        }
        out.push(c);
        w += cw;
    }
    out
}

/// Draw the active space's panes; returns where the focused pane's cursor is.
fn draw_panes(f: &mut Frame, mgr: &mut Manager, area: Rect) -> Option<Position> {
    // Snapshot the leaf rects and split seams, then release the borrow on `mgr`.
    let mut rects: Vec<(u64, Rect)> = Vec::new();
    let mut dividers = Vec::new();
    let space = mgr.active_space()?;
    space.root.compute_layout(area, &mut rects, &mut dividers);
    mgr.dividers = dividers;
    let focused = mgr.focused_id();

    // Panes tile the body edge to edge — no frame. The focused pane is the one
    // showing a cursor.
    let mut cursor = None;
    for (id, rect) in rects {
        let Some(pane) = mgr.panes.get_mut(&id) else {
            continue;
        };
        // Recorded for focus navigation, PTY resize and mouse hit-testing.
        pane.rect = rect;
        blit_screen(f, &pane.screen, rect);
        if Some(id) == focused {
            cursor = pane_cursor(&pane.screen, rect);
        }
    }
    cursor
}

/// Where the terminal cursor goes for this pane, if it should show at all.
///
/// Parked on the left half of a wide glyph, never its continuation cell. None
/// while scrolled back (the cursor belongs to the live screen) or when the app
/// hid it, and none outside `rect` — a screen not yet resized to a new layout
/// can be bigger than its pane for one frame.
fn pane_cursor(screen: &crate::screen::Screen, rect: Rect) -> Option<Position> {
    if !screen.cursor_visible || screen.view_offset != 0 {
        return None;
    }
    let cx = match screen.cell(screen.cx, screen.cy) {
        Some(c) if c.width == 0 => screen.cx.saturating_sub(1),
        _ => screen.cx,
    };
    (cx < rect.width && screen.cy < rect.height)
        .then(|| Position::new(rect.x + cx, rect.y + screen.cy))
}

/// Copy a screen's cell grid directly into the ratatui buffer.
///
/// Double-width glyphs need care in both directions: the continuation cell must
/// be emitted as an empty symbol (ratatui's diff then skips the column the glyph
/// already covers), and a glyph whose second half would land outside `inner` is
/// replaced by a space so it cannot bleed into the neighbouring pane.
fn blit_screen(f: &mut Frame, screen: &crate::screen::Screen, inner: Rect) {
    let buf = f.buffer_mut();
    for y in 0..inner.height {
        for x in 0..inner.width {
            let Some(dst) = buf.cell_mut((inner.x + x, inner.y + y)) else {
                continue;
            };
            let Some(sc) = screen.view_cell(x, y) else {
                dst.set_char(' ');
                dst.set_style(Style::default());
                continue;
            };

            let style = {
                let mut style = Style::default().fg(sc.fg).bg(sc.bg);
                if sc.bold {
                    style = style.add_modifier(Modifier::BOLD);
                }
                if sc.dim {
                    style = style.add_modifier(Modifier::DIM);
                }
                if sc.italic {
                    style = style.add_modifier(Modifier::ITALIC);
                }
                if sc.underline {
                    style = style.add_modifier(Modifier::UNDERLINED);
                }
                if sc.blink {
                    style = style.add_modifier(Modifier::SLOW_BLINK);
                }
                if sc.reverse {
                    style = style.add_modifier(Modifier::REVERSED);
                }
                if sc.strike {
                    style = style.add_modifier(Modifier::CROSSED_OUT);
                }
                style
            };

            match sc.width {
                // Right half of a wide glyph: an empty symbol, which ratatui's
                // diff skips because the lead cell already claimed this column.
                0 => dst.set_symbol(""),
                2 if x + 1 >= inner.width => dst.set_char(' '),
                _ => dst.set_char(sc.ch),
            };
            dst.set_style(style);
        }
    }
}

/// The transient bottom bar: the rename field, or where you are in scrollback.
/// `None` the rest of the time — there is no permanent hint line; `Alt+h` shows
/// the keys on demand. The second value is the column for a text cursor, when
/// the bar is an input field.
fn status_bar(mgr: &Manager, mode: &Mode) -> Option<(Paragraph<'static>, Option<u16>)> {
    let pill = |text: String, bg: Color| {
        Span::styled(text, Style::new().fg(Color::Black).bg(bg).add_modifier(Modifier::BOLD))
    };
    let scroll = |hint: &'static str| {
        let (at, total) = scroll_position(mgr);
        let line = Line::from(vec![
            pill(format!(" SCROLL {at}/{total} "), Color::Yellow),
            Span::styled(format!("  {hint}"), MUTED),
        ]);
        (Paragraph::new(line), None)
    };
    match mode {
        Mode::Rename(buf) => {
            // The real cursor sits after the text, like any other input.
            let line = Line::from(vec![
                pill(" RENAME SPACE ".into(), ACCENT),
                Span::raw(" "),
                Span::styled(buf.clone(), Style::new().add_modifier(Modifier::BOLD)),
            ]);
            let at = line.width() as u16;
            Some((Paragraph::new(line), Some(at)))
        }
        Mode::Scroll => Some(scroll("w/s line · PgUp/PgDn page · g top · G live · Esc exit")),
        // Scrolled back with the wheel: say so, since the view is history.
        Mode::Normal | Mode::Help if scroll_position(mgr).0 > 0 => {
            Some(scroll("wheel or Alt+PgUp to move · type to return to live"))
        }
        Mode::Normal | Mode::Help => None,
    }
}

/// Every binding, client-side chords included, for the `Alt+h` popup.
const HELP: &[(&str, &str)] = &[
    ("", "Panes"),
    ("Alt+w a s d", "focus up / left / down / right"),
    ("Alt+W A S D", "new pane up / left / down / right"),
    ("Alt+q", "close pane"),
    ("", "Spaces"),
    ("Alt+t", "new space"),
    ("Alt+r", "rename space"),
    ("Alt+1..9", "go to space"),
    ("Alt+← →", "previous / next space"),
    ("", "Scrollback"),
    ("Mouse wheel", "scroll history"),
    ("Alt+PgUp", "scroll mode (w/s, PgUp/PgDn, g/G, Esc)"),
    ("", "Sessions"),
    ("Alt+Enter", "detach"),
    ("Alt+.", "session list"),
    ("Alt+/", "session search"),
    ("Alt+h", "this help"),
];

fn draw_help(f: &mut Frame, area: Rect) {
    let key = Style::new().fg(ACCENT).add_modifier(Modifier::BOLD);
    let head = Style::new().add_modifier(Modifier::BOLD);
    let mut lines: Vec<Line> = Vec::new();
    for &(k, what) in HELP {
        if k.is_empty() {
            if !lines.is_empty() {
                lines.push(Line::raw(""));
            }
            lines.push(Line::styled(what, head));
        } else {
            lines.push(Line::from(vec![
                Span::styled(format!("  {k:<13} "), key),
                Span::raw(what),
            ]));
        }
    }
    // Short screen: drop the spacer lines before anything gets cut off.
    if lines.len() + 2 > area.height as usize {
        lines.retain(|l| l.width() > 0);
    }

    // Borders (2) + padding (2) around the widest line.
    let w = lines.iter().map(Line::width).max().unwrap_or(0) as u16 + 4;
    let popup = centered(area, w, lines.len() as u16 + 2);
    if popup.width < 3 || popup.height < 3 {
        return;
    }
    f.render_widget(Clear, popup);
    let block = popup_block(" keys ")
        .title_bottom(Line::styled(" any key closes ", MUTED).centered());
    f.render_widget(Paragraph::new(lines).block(block), popup);
}

/// The frame every mmux popup uses: rounded, muted, a bold centred title.
pub fn popup_block(title: &str) -> Block<'_> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(MUTED)
        .title(Span::styled(title, Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)))
        .title_alignment(Alignment::Center)
        .padding(Padding::horizontal(1))
}

/// How far the focused pane is scrolled back, and how much history it has.
fn scroll_position(mgr: &Manager) -> (usize, usize) {
    mgr.focused_id()
        .and_then(|id| mgr.panes.get(&id))
        .map(|p| (p.screen.view_offset, p.screen.scrollback_len()))
        .unwrap_or((0, 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_tab_always_fits() {
        let w = [10, 10, 10, 10, 10];
        assert_eq!(first_visible_tab(&w, 0, 25), 0);
        assert_eq!(first_visible_tab(&w, 1, 25), 0);
        assert_eq!(first_visible_tab(&w, 4, 25), 3);
        // Even when one tab alone is too wide, never skip past the active one.
        assert_eq!(first_visible_tab(&w, 2, 5), 2);
        assert_eq!(first_visible_tab(&[], 0, 5), 0);
    }

    #[test]
    fn truncate_fits_and_strips_controls() {
        assert_eq!(truncate("vim", 8), "vim");
        assert_eq!(truncate("abcdefghij", 5), "abcd…");
        assert_eq!(truncate("12345", 5), "12345");
        assert_eq!(truncate("a\u{9b}b\x07c", 8), "abc");
        // A wide glyph never overshoots the limit.
        assert_eq!(truncate("日本語です", 5), "日本…");
    }
}
