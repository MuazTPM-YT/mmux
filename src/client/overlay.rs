//! Client-side session switcher overlays (rendered on the client's own terminal,
//! composited over the attached session which is repainted on close).
//!
//! Rename/new are edited **inline** in the list: `R` turns the selected row into
//! an input field pre-filled with its name; `N` adds a fresh input row. No popup.
//!
//! Delete/Rename act on live servers via control messages (`Shutdown`/`Rename`),
//! so they work on active sessions — not just passive ones.

use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;

use crate::protocol::{self, ClientMsg};
use crate::session::{self, SessionInfo};
use crate::ui::{centered, popup_block, truncate, ACCENT, MUTED};

/// What the switcher wants the client to do after a keystroke.
pub enum Nav {
    Stay,
    Close,
    /// Attach to this session (creating it if it doesn't exist).
    Switch(String),
    /// The current session was renamed — keep the connection, update the name.
    Renamed(String),
}

/// Session names are capped at this length by `session::sanitize`, so there is
/// no point letting the input field grow past it.
const MAX_NAME: usize = 64;

/// An in-progress inline edit. `target = Some(old)` renames; `None` creates.
pub struct Edit {
    input: String,
    target: Option<String>,
}

pub enum Overlay {
    List {
        entries: Vec<SessionInfo>,
        sel: usize,
        editing: Option<Edit>,
    },
    Search {
        query: String,
        results: Vec<SessionInfo>,
        sel: usize,
    },
}

impl Overlay {
    /// Session list, with the selection defaulting to the current session.
    pub fn list(current: &str) -> Self {
        let entries = session::list();
        let sel = entries.iter().position(|e| e.name == current).unwrap_or(0);
        Overlay::List { entries, sel, editing: None }
    }

    pub fn search(current: &str) -> Self {
        let results = session::list();
        let sel = results.iter().position(|e| e.name == current).unwrap_or(0);
        Overlay::Search { query: String::new(), results, sel }
    }
}

fn clamp(sel: &mut usize, len: usize) {
    if len == 0 {
        *sel = 0;
    } else if *sel >= len {
        *sel = len - 1;
    }
}

fn wait_until(mut cond: impl FnMut() -> bool, max_ms: u64) {
    let mut waited = 0;
    while waited < max_ms && !cond() {
        std::thread::sleep(Duration::from_millis(20));
        waited += 20;
    }
}

/// Perform a rename (active → control message + rebind; passive → record move).
fn do_rename(old: &str, new: &str) {
    if session::is_active(old) {
        let _ = protocol::send_control(old, &ClientMsg::Rename(new.to_string()));
        wait_until(|| session::is_active(new), 800);
    } else {
        session::rename(old, new);
    }
}

pub fn handle_key(ov: &mut Overlay, key: KeyEvent, current: &str) -> Nav {
    match ov {
        Overlay::List { entries, sel, editing } => {
            // ---- inline editing mode -------------------------------------
            if editing.is_some() {
                return match key.code {
                    KeyCode::Esc => {
                        *editing = None;
                        Nav::Stay
                    }
                    KeyCode::Enter => {
                        let Some(edit) = editing.take() else {
                            return Nav::Stay;
                        };
                        let new = session::sanitize(&edit.input);
                        if edit.input.trim().is_empty() {
                            *editing = Some(edit); // don't commit empty
                            return Nav::Stay;
                        }
                        match edit.target {
                            None => Nav::Switch(new), // create + switch
                            Some(old) => {
                                if new != old {
                                    do_rename(&old, &new);
                                }
                                if old == current {
                                    Nav::Renamed(new)
                                } else {
                                    *entries = session::list();
                                    clamp(sel, entries.len());
                                    Nav::Stay
                                }
                            }
                        }
                    }
                    KeyCode::Backspace => {
                        if let Some(e) = editing {
                            e.input.pop();
                        }
                        Nav::Stay
                    }
                    KeyCode::Char(c) => {
                        if let Some(e) = editing {
                            if e.input.chars().count() < MAX_NAME {
                                e.input.push(c);
                            }
                        }
                        Nav::Stay
                    }
                    _ => Nav::Stay,
                };
            }

            // ---- normal navigation ---------------------------------------
            match key.code {
                KeyCode::Esc => Nav::Close,
                KeyCode::Up | KeyCode::Char('w') => {
                    *sel = sel.saturating_sub(1);
                    Nav::Stay
                }
                KeyCode::Down | KeyCode::Char('s') => {
                    *sel += 1;
                    clamp(sel, entries.len());
                    Nav::Stay
                }
                KeyCode::Enter => match entries.get(*sel) {
                    Some(e) => Nav::Switch(e.name.clone()),
                    None => Nav::Close,
                },
                KeyCode::Char('D') => {
                    if let Some(e) = entries.get(*sel) {
                        if e.name != current {
                            let target = e.name.clone();
                            if e.active {
                                let _ = protocol::send_control(&target, &ClientMsg::Shutdown);
                                wait_until(|| !session::is_active(&target), 800);
                            }
                            session::delete(&target);
                        }
                    }
                    *entries = session::list();
                    clamp(sel, entries.len());
                    Nav::Stay
                }
                // Inline rename: the selected row becomes an input, pre-filled.
                KeyCode::Char('R') => {
                    if let Some(e) = entries.get(*sel) {
                        *editing = Some(Edit {
                            input: e.name.clone(),
                            target: Some(e.name.clone()),
                        });
                    }
                    Nav::Stay
                }
                // Inline new: a fresh input row.
                KeyCode::Char('N') => {
                    *editing = Some(Edit { input: String::new(), target: None });
                    Nav::Stay
                }
                _ => Nav::Stay,
            }
        }
        Overlay::Search { query, results, sel } => match key.code {
            KeyCode::Esc => Nav::Close,
            KeyCode::Enter => match results.get(*sel) {
                Some(e) => Nav::Switch(e.name.clone()),
                None if !query.trim().is_empty() => Nav::Switch(session::sanitize(query)),
                None => Nav::Close,
            },
            KeyCode::Up => {
                *sel = sel.saturating_sub(1);
                Nav::Stay
            }
            KeyCode::Down => {
                *sel += 1;
                clamp(sel, results.len());
                Nav::Stay
            }
            KeyCode::Backspace => {
                query.pop();
                *results = filter(query);
                *sel = 0;
                Nav::Stay
            }
            KeyCode::Char(c) => {
                if query.chars().count() < MAX_NAME {
                    query.push(c);
                    *results = filter(query);
                    *sel = 0;
                }
                Nav::Stay
            }
            _ => Nav::Stay,
        },
    }
}

fn filter(query: &str) -> Vec<SessionInfo> {
    let q = query.to_lowercase();
    session::list()
        .into_iter()
        .filter(|s| s.name.to_lowercase().contains(&q))
        .collect()
}

// ---- rendering ------------------------------------------------------------

/// Draw the overlay. `error`, when set, replaces the hint line.
pub fn render(f: &mut Frame, ov: &Overlay, current: &str, error: Option<&str>) {
    match ov {
        Overlay::List { entries, sel, editing } => {
            render_list(f, entries, *sel, current, editing, error)
        }
        Overlay::Search { query, results, sel } => {
            render_search(f, query, results, *sel, current, error)
        }
    }
}

/// First line to show so that line `focus` is inside a view `height` tall.
fn scroll_to(focus: usize, height: u16) -> u16 {
    (focus + 1).saturating_sub(height as usize).min(u16::MAX as usize) as u16
}

fn hint_line(error: Option<&str>, hint: &'static str) -> Line<'static> {
    match error {
        Some(msg) => Line::styled(msg.to_string(), Style::new().fg(Color::Red)),
        None => Line::styled(hint, MUTED),
    }
}

/// Popup size shared by both overlays: wide enough for the hint line, tall
/// enough for `rows` lines of content plus borders, spacer and hint, never
/// bigger than most of the screen.
fn popup_area(full: Rect, rows: usize) -> Rect {
    let w = (full.width / 3 * 2).clamp(72.min(full.width), 96);
    let h = u16::try_from(rows).unwrap_or(u16::MAX).saturating_add(4);
    centered(full, w, h.clamp(6, (full.height / 5 * 4).max(6)))
}

fn glyph_of(active: bool) -> Span<'static> {
    if active {
        Span::styled("●", Style::new().fg(Color::Green))
    } else {
        Span::styled("○", MUTED)
    }
}

/// Widest name in the list, so the spaces column lines up. Capped so one
/// long name can't push everything else off the popup.
fn name_width(entries: &[SessionInfo]) -> usize {
    entries.iter().map(|e| e.name.len()).max().unwrap_or(0).min(24)
}

fn session_line(e: &SessionInfo, selected: bool, is_current: bool, nw: usize) -> Line<'static> {
    let name = format!(" {:<nw$} ", truncate(&e.name, nw));
    let name_style = if selected {
        Style::new().fg(Color::Black).bg(ACCENT).add_modifier(Modifier::BOLD)
    } else if is_current {
        Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)
    } else {
        Style::new()
    };
    let mut spans = vec![
        Span::styled(if selected { "▸ " } else { "  " }, Style::new().fg(ACCENT)),
        glyph_of(e.active),
        Span::styled(name, name_style),
        Span::styled(format!("  {}", truncate(&e.spaces.join(" · "), 40)), MUTED),
    ];
    if is_current {
        spans.push(Span::styled("  current", Style::new().fg(ACCENT)));
    }
    Line::from(spans)
}

/// An inline input row (rename or new). The real cursor goes at its end,
/// which is `Line::width`.
fn edit_line(glyph: Span<'static>, input: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled("▸ ", Style::new().fg(ACCENT)),
        glyph,
        Span::styled(format!(" {input}"), Style::new().add_modifier(Modifier::BOLD)),
    ])
}

fn render_list(
    f: &mut Frame,
    entries: &[SessionInfo],
    sel: usize,
    current: &str,
    editing: &Option<Edit>,
    error: Option<&str>,
) {
    let creating = matches!(editing, Some(e) if e.target.is_none());
    let renaming = matches!(editing, Some(e) if e.target.is_some());
    let input = editing.as_ref().map_or("", |e| e.input.as_str());
    let nw = name_width(entries);

    let mut lines: Vec<Line> = Vec::new();
    if entries.is_empty() && !creating {
        lines.push(Line::styled("  no sessions yet — press N", MUTED));
    }
    for (i, e) in entries.iter().enumerate() {
        if renaming && i == sel {
            lines.push(edit_line(glyph_of(e.active), input));
        } else {
            lines.push(session_line(e, editing.is_none() && i == sel, e.name == current, nw));
        }
    }
    if creating {
        lines.push(edit_line(Span::styled("+", Style::new().fg(ACCENT)), input));
    }

    let area = popup_area(f.area(), lines.len());
    f.render_widget(Clear, area);
    let block = popup_block(" sessions ");
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [list, _, hint] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(inner);

    // The new-session row comes after every entry.
    let focus = if creating { entries.len() } else { sel };
    let top = scroll_to(focus, list.height);
    let cursor_x = editing.is_some().then(|| lines.get(focus).map_or(0, Line::width));
    f.render_widget(Paragraph::new(lines).scroll((top, 0)), list);
    if let Some(x) = cursor_x {
        let y = focus.saturating_sub(top as usize) as u16;
        if y < list.height && (x as u16) < list.width {
            f.set_cursor_position(Position::new(list.x + x as u16, list.y + y));
        }
    }

    let keys = if editing.is_some() {
        "type a name · Enter save · Esc cancel"
    } else {
        "↑↓/ws move · Enter open · N new · R rename · D delete · Esc close"
    };
    f.render_widget(Paragraph::new(hint_line(error, keys)), hint);
}

fn render_search(
    f: &mut Frame,
    query: &str,
    results: &[SessionInfo],
    sel: usize,
    current: &str,
    error: Option<&str>,
) {
    let nw = name_width(results);
    let mut lines: Vec<Line> = results
        .iter()
        .enumerate()
        .map(|(i, e)| session_line(e, i == sel, e.name == current, nw))
        .collect();
    if results.is_empty() {
        let msg = if query.trim().is_empty() {
            "  no sessions yet — type a name".to_string()
        } else {
            format!("  no match — Enter creates '{}'", session::sanitize(query))
        };
        lines.push(Line::styled(msg, MUTED));
    }

    // + input row and its spacer.
    let area = popup_area(f.area(), lines.len() + 2);
    f.render_widget(Clear, area);
    let block = popup_block(" find session ");
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [input, _, list, _, hint] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(inner);

    let field = Line::from(vec![
        Span::styled("/ ", Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)),
        Span::styled(query.to_string(), Style::new().add_modifier(Modifier::BOLD)),
    ]);
    let x = field.width() as u16;
    f.render_widget(Paragraph::new(field), input);
    if x < input.width {
        f.set_cursor_position(Position::new(input.x + x, input.y));
    }

    let top = scroll_to(sel, list.height);
    f.render_widget(Paragraph::new(lines).scroll((top, 0)), list);
    f.render_widget(
        Paragraph::new(hint_line(error, "type to filter · ↑↓ move · Enter open · Esc close")),
        hint,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn sessions(n: usize) -> Vec<SessionInfo> {
        (0..n)
            .map(|i| SessionInfo { name: format!("sess{i:02}"), spaces: vec![], active: false })
            .collect()
    }

    fn screen_text(term: &Terminal<TestBackend>) -> String {
        term.backend().buffer().content().iter().map(|c| c.symbol()).collect()
    }

    /// More sessions than fit: the selected one must still be on screen.
    #[test]
    fn long_lists_scroll_to_the_selection() {
        let mut term = Terminal::new(TestBackend::new(80, 20)).unwrap();
        let entries = sessions(40);
        let ov = Overlay::List { entries: entries.clone(), sel: 39, editing: None };
        term.draw(|f| render(f, &ov, "x", None)).unwrap();
        assert!(screen_text(&term).contains("sess39"));

        let ov = Overlay::Search { query: String::new(), results: entries, sel: 39 };
        term.draw(|f| render(f, &ov, "x", None)).unwrap();
        assert!(screen_text(&term).contains("sess39"));
    }

    #[test]
    fn errors_are_shown() {
        let mut term = Terminal::new(TestBackend::new(80, 20)).unwrap();
        let ov = Overlay::List { entries: sessions(2), sel: 0, editing: None };
        term.draw(|f| render(f, &ov, "x", Some("boom"))).unwrap();
        assert!(screen_text(&term).contains("boom"));
    }
}
