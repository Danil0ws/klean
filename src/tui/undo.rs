//! Undo TUI in the build-artifacts pattern: trash sessions biggest/newest
//! first, restore any session, empty the trash. Esc always returns to the
//! menu. Artifacts removed to trash restore from here; packages/caches are
//! not in the trash (reinstall / regenerate), which the screen says plainly.

use anyhow::Result;
use crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Clear, Paragraph, Row, TableState, Wrap},
    Frame, Terminal,
};
use std::io::stdout;
use std::time::Duration;

use super::Tui;
use crate::history::run_size;
use crate::trash::{self, SessionDetail};

struct TermGuard;
impl Drop for TermGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(stdout(), DisableMouseCapture, LeaveAlternateScreen);
    }
}

#[derive(PartialEq)]
enum Ui {
    Listing,
    ConfirmRestore,
    ConfirmEmpty,
}

/// Returns true when Esc asked for the menu, false on Q (exit).
pub fn run_undo() -> Result<bool> {
    let mut sessions = trash::list_sessions()?;
    let mut table = TableState::default();
    table.select(Some(0));
    let mut ui = Ui::Listing;
    let mut status = String::new();
    enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen, EnableMouseCapture)?;
    let _guard = TermGuard;
    let backend = CrosstermBackend::new(stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;
    loop {
        terminal.draw(|f| render(f, &sessions, &mut table, &ui, &status))?;
        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        if let Event::Key(key) = event::read()? {
            match ui {
                Ui::Listing => match key.code {
                    KeyCode::Esc => return Ok(true),
                    KeyCode::Char('q') => return Ok(false),
                    KeyCode::Down | KeyCode::Char('j') => {
                        let max = sessions.len().saturating_sub(1);
                        let cur = table.selected().unwrap_or(0);
                        table.select(Some((cur + 1).min(max)));
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        let cur = table.selected().unwrap_or(0);
                        table.select(Some(cur.saturating_sub(1)));
                    }
                    KeyCode::Enter | KeyCode::Char('u') | KeyCode::Char('U')
                        if !sessions.is_empty() =>
                    {
                        ui = Ui::ConfirmRestore;
                    }
                    KeyCode::Char('e') | KeyCode::Char('E') if !sessions.is_empty() => {
                        ui = Ui::ConfirmEmpty;
                    }
                    _ => {}
                },
                Ui::ConfirmRestore => match key.code {
                    KeyCode::Char('y') | KeyCode::Enter => {
                        if let Some(session) = table.selected().and_then(|i| sessions.get(i)) {
                            match trash::undo_session(session.stamp) {
                                Ok(Some(report)) => {
                                    status = format!(
                                        "✓ {} item(s) restaurado(s) · {}{}",
                                        report.restored.len(),
                                        run_size(report.bytes),
                                        if report.failed.is_empty() {
                                            String::new()
                                        } else {
                                            format!(
                                                " · {} falhou(aram) (já existe de novo)",
                                                report.failed.len()
                                            )
                                        }
                                    );
                                }
                                Ok(None) => status = "sessão não encontrada".to_string(),
                                Err(error) => status = format!("✗ {error}"),
                            }
                        }
                        sessions = trash::list_sessions()?;
                        table.select(Some(0));
                        ui = Ui::Listing;
                    }
                    KeyCode::Char('n') | KeyCode::Esc => ui = Ui::Listing,
                    _ => {}
                },
                Ui::ConfirmEmpty => match key.code {
                    KeyCode::Char('y') | KeyCode::Enter => {
                        match trash::empty() {
                            Ok((count, bytes)) => {
                                status = format!(
                                    "🧹 lixeira esvaziada: {count} sessão(ões) · {}",
                                    run_size(bytes)
                                );
                            }
                            Err(error) => status = format!("✗ {error}"),
                        }
                        sessions = trash::list_sessions()?;
                        table.select(Some(0));
                        ui = Ui::Listing;
                    }
                    KeyCode::Char('n') | KeyCode::Esc => ui = Ui::Listing,
                    _ => {}
                },
            }
        }
    }
}

fn render(
    f: &mut Frame,
    sessions: &[SessionDetail],
    table: &mut TableState,
    ui: &Ui,
    status: &str,
) {
    let area = f.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(5),
            Constraint::Length(5),
            Constraint::Length(4),
        ])
        .split(area);
    let total: u64 = sessions.iter().map(|s| s.bytes).sum();
    let rows: Vec<Row> = sessions
        .iter()
        .map(|session| {
            let preview = session
                .entries
                .first()
                .map(|(path, _)| path.display().to_string())
                .unwrap_or_default();
            Row::new(vec![
                Cell::from(trash::human_age(session.age_secs)),
                Cell::from(session.entries.len().to_string()),
                Cell::from(run_size(session.bytes)),
                Cell::from(preview),
            ])
        })
        .collect();
    Tui::render_table(
        f,
        chunks[0],
        table,
        Row::new(vec![
            "WHEN",
            "ITEMS",
            "SIZE",
            "BIGGEST ITEM (original path)",
        ]),
        rows,
        &[
            Constraint::Length(16),
            Constraint::Length(7),
            Constraint::Length(13),
            Constraint::Min(10),
        ],
        Color::Cyan,
        Some(Tui::pattern_title(format!(
            "undo · {} sessão(ões) na lixeira · {}",
            sessions.len(),
            run_size(total)
        ))),
    );

    // Detail of the selected session, biggest first.
    let detail: Vec<Line> = match table.selected().and_then(|i| sessions.get(i)) {
        Some(session) => session
            .entries
            .iter()
            .take(3)
            .map(|(path, size)| {
                Line::from(format!("  {:>11}  {}", run_size(*size), path.display()))
            })
            .collect(),
        None => vec![Line::from(Span::styled(
            "  lixeira vazia — nada para desfazer. Limpezas com \"move to trash\" aparecem aqui.",
            Style::default().fg(Color::DarkGray),
        ))],
    };
    f.render_widget(
        Paragraph::new(detail).wrap(Wrap { trim: false }).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(" Sessão selecionada "),
        ),
        chunks[1],
    );

    let footer = Paragraph::new(vec![
        Line::from(Span::styled(
            "↑↓ move   Enter/U restaurar sessão   E esvaziar lixeira   Esc menu   Q quit",
            Style::default().fg(Color::DarkGray),
        )),
        Line::from(Span::styled(
            if status.is_empty() {
                format!(
                    "sessões expiram em {} dia(s) · pacotes/caches não vão pra lixeira (reinstalar/regenerar)",
                    trash::KEEP_DAYS
                )
            } else {
                status.to_string()
            },
            Style::default().fg(Color::Green),
        )),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    f.render_widget(footer, chunks[2]);

    if *ui != Ui::Listing {
        let (title, body) = if *ui == Ui::ConfirmRestore {
            (" Restaurar sessão? ", "Os itens voltam para os caminhos originais.\n\n[y/Enter] Confirm    [n/Esc] Cancel")
        } else {
            (" Esvaziar lixeira? ", "Apaga todas as sessões para sempre — sem undo depois.\n\n[y/Enter] Confirm    [n/Esc] Cancel")
        };
        let w = 58.min(area.width.saturating_sub(4));
        let h = 7.min(area.height.saturating_sub(2));
        let rect = ratatui::layout::Rect {
            x: area.x + (area.width - w) / 2,
            y: area.y + (area.height - h) / 2,
            width: w,
            height: h,
        };
        f.render_widget(Clear, rect);
        f.render_widget(
            Paragraph::new(body).wrap(Wrap { trim: false }).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Yellow))
                    .title(Span::styled(
                        title,
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    )),
            ),
            rect,
        );
    }
}
