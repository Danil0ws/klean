//! Statistics TUI in the build-artifacts pattern: ` klean ` badge header,
//! totals, bars per project and per month, recent-runs table, pattern
//! footer. Esc always returns to the menu; Q quits.

use anyhow::Result;
use crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Paragraph, Row, TableState},
    Frame, Terminal,
};
use std::io::stdout;
use std::path::Path;
use std::time::Duration;

use super::Tui;
use crate::history::{self, Stats};

struct TermGuard;
impl Drop for TermGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(stdout(), DisableMouseCapture, LeaveAlternateScreen);
    }
}

/// Returns true when Esc asked for the menu, false on Q/Enter (exit).
pub fn run_stats(path: &Path) -> Result<bool> {
    let stats = history::aggregate(history::read_all(path));
    enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen, EnableMouseCapture)?;
    let _guard = TermGuard;
    let backend = CrosstermBackend::new(stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;
    let mut table = TableState::default();
    table.select(Some(0));
    loop {
        terminal.draw(|f| render(f, &stats, path, &mut table))?;
        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        if let Event::Key(key) = event::read()? {
            match key.code {
                KeyCode::Esc => return Ok(true),
                KeyCode::Char('q') | KeyCode::Enter => return Ok(false),
                KeyCode::Down | KeyCode::Char('j') => {
                    let max = stats.runs.len().saturating_sub(1);
                    let cur = table.selected().unwrap_or(0);
                    table.select(Some((cur + 1).min(max)));
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    let cur = table.selected().unwrap_or(0);
                    table.select(Some(cur.saturating_sub(1)));
                }
                _ => {}
            }
        }
    }
}

fn bar(freed: u64, max: u64, width: usize) -> String {
    if max == 0 {
        return " ".repeat(width);
    }
    let filled = ((freed as f64 / max as f64) * width as f64).round() as usize;
    format!(
        "{}{}",
        "█".repeat(filled.min(width)),
        "░".repeat(width - filled.min(width))
    )
}

fn render(f: &mut Frame, stats: &Stats, path: &Path, table: &mut TableState) {
    let area = f.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(5),
            Constraint::Percentage(38),
            Constraint::Min(5),
            Constraint::Length(4),
        ])
        .split(area);

    let biggest = stats
        .biggest()
        .map(|r| {
            format!(
                "{} ({}, {})",
                history::run_size(r.freed),
                history::run_timestamp(r),
                r.root
            )
        })
        .unwrap_or_else(|| "—".to_string());
    let summary = vec![
        Line::from(vec![
            Span::styled("  Total liberado  ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                history::run_size(stats.total),
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    "   ·   {} run(s)   ·   média {}   ·   {} projeto(s)",
                    stats.runs.len(),
                    history::run_size(stats.average()),
                    stats.projects.len()
                ),
                Style::default().fg(Color::Gray),
            ),
        ]),
        Line::from(vec![
            Span::styled("  Maior run       ", Style::default().fg(Color::DarkGray)),
            Span::raw(biggest),
        ]),
        Line::from(Span::styled(
            format!("  {}", path.display()),
            Style::default().fg(Color::DarkGray),
        )),
    ];
    f.render_widget(
        Paragraph::new(summary).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(Tui::pattern_title(format!(
                    "statistics · {} run(s) · {} liberado",
                    stats.runs.len(),
                    history::run_size(stats.total)
                ))),
        ),
        chunks[0],
    );

    // Bars: projects (biggest first) left, months right.
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(58), Constraint::Percentage(42)])
        .split(chunks[1]);
    render_bars(f, cols[0], " Por projeto ", &stats.projects);
    let months: Vec<(String, u64, usize)> = stats.months.iter().rev().take(12).cloned().collect();
    render_bars(f, cols[1], " Por mês ", &months);

    // Recent runs, newest first; cursor scrolls the table.
    let rows: Vec<Row> = stats
        .runs
        .iter()
        .rev()
        .map(|run| {
            Row::new(vec![
                Cell::from(history::run_timestamp(run)),
                Cell::from(history::run_size(run.freed)),
                Cell::from(run.items.to_string()),
                Cell::from(run.action.clone()),
                Cell::from(run.root.clone()),
            ])
        })
        .collect();
    let header = Row::new(vec!["WHEN", "FREED", "ITEMS", "ACTION", "ROOT"]);
    Tui::render_table(
        f,
        chunks[2],
        table,
        header,
        rows,
        &[
            Constraint::Length(17),
            Constraint::Length(13),
            Constraint::Length(7),
            Constraint::Length(10),
            Constraint::Min(10),
        ],
        Color::Cyan,
        Some(Tui::pattern_title("últimos runs".to_string())),
    );

    let footer = Paragraph::new(vec![
        Line::from(Span::styled(
            "↑↓ move   Esc menu   Q quit",
            Style::default().fg(Color::DarkGray),
        )),
        Line::from(Span::styled(
            if stats.runs.is_empty() {
                "○ sem histórico ainda — cada limpeza real registra uma linha aqui".to_string()
            } else {
                format!(
                    "● {} liberado em {} run(s)",
                    history::run_size(stats.total),
                    stats.runs.len()
                )
            },
            Style::default().fg(Color::Green),
        )),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    f.render_widget(footer, chunks[3]);
}

fn render_bars(f: &mut Frame, area: Rect, title: &str, data: &[(String, u64, usize)]) {
    let max = data.iter().map(|d| d.1).max().unwrap_or(0);
    let label_w = (area.width as usize).saturating_sub(34).clamp(10, 42);
    let lines: Vec<Line> = data
        .iter()
        .take(area.height.saturating_sub(2) as usize)
        .map(|(label, freed, count)| {
            let mut text = label.clone();
            if text.chars().count() > label_w {
                text = format!(
                    "…{}",
                    text.chars()
                        .skip(text.chars().count() - label_w + 1)
                        .collect::<String>()
                );
            }
            Line::from(vec![
                Span::raw(format!(" {text:<label_w$} ")),
                Span::styled(bar(*freed, max, 14), Style::default().fg(Color::Cyan)),
                Span::styled(
                    format!(" {:>11} ({count})", history::run_size(*freed)),
                    Style::default().fg(Color::Gray),
                ),
            ])
        })
        .collect();
    f.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray))
                .title(Tui::pattern_title(title.trim().to_string())),
        ),
        area,
    );
}
