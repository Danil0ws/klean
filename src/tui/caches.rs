//! Interactive TUI for tool caches (uv, npm, cargo, Maven, …), in the same
//! pattern as the artifact screen: header badge + counts, ○/● selection,
//! pattern footer, KLEAN loading screen. Nothing is cleaned without explicit
//! selection + confirmation; dry-run never deletes.

use anyhow::Result;
use crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::Line,
    widgets::{Block, Borders, Cell, Clear, Gauge, Paragraph, Row, TableState},
    Frame, Terminal,
};
use std::collections::BTreeSet;
use std::io::stdout;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{LoadingFeed, Tui};
use crate::caches::{clean_cache, home_dir, scan_caches_with_progress, CacheEntry};

pub struct CachesReport {
    pub removed: usize,
    pub freed: u64,
}

#[derive(Debug, Clone, PartialEq)]
enum UiState {
    Scanning,
    Listing,
    Confirming,
    Removing,
    Done,
}

struct State {
    entries: Vec<CacheEntry>,
    selected: BTreeSet<usize>,
    table: TableState,
    ui: UiState,
    remove_log: Vec<String>,
    remove_idx: usize,
    report: CachesReport,
    feed: Arc<Mutex<LoadingFeed>>,
}

impl State {
    fn new() -> Self {
        let mut table = TableState::default();
        table.select(Some(0));
        Self {
            entries: Vec::new(),
            selected: BTreeSet::new(),
            table,
            ui: UiState::Scanning,
            remove_log: Vec::new(),
            remove_idx: 0,
            report: CachesReport {
                removed: 0,
                freed: 0,
            },
            feed: Arc::new(Mutex::new(LoadingFeed::new(
                "reading tool caches",
                "caches",
            ))),
        }
    }

    fn toggle_current(&mut self) {
        if let Some(i) = self.table.selected() {
            if !self.selected.remove(&i) {
                self.selected.insert(i);
            }
        }
    }

    fn select_all(&mut self) {
        self.selected = (0..self.entries.len()).collect();
    }

    fn invert_selection(&mut self) {
        for i in 0..self.entries.len() {
            if !self.selected.remove(&i) {
                self.selected.insert(i);
            }
        }
    }

    fn move_cursor(&mut self, delta: i64) {
        if self.entries.is_empty() {
            return;
        }
        let cur = self.table.selected().unwrap_or(0) as i64;
        let next = (cur + delta).rem_euclid(self.entries.len() as i64) as usize;
        self.table.select(Some(next));
    }

    fn selected_entries(&self) -> Vec<CacheEntry> {
        self.selected
            .iter()
            .filter_map(|&i| self.entries.get(i).cloned())
            .collect()
    }
}

struct TermGuard;

impl Drop for TermGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(stdout(), DisableMouseCapture, LeaveAlternateScreen);
    }
}

pub fn run_caches(dry_run: bool) -> Result<CachesReport> {
    let mut state = State::new();
    let scan_result: Arc<Mutex<Option<Vec<CacheEntry>>>> = Arc::new(Mutex::new(None));
    let scan_done = Arc::new(AtomicBool::new(false));
    {
        let result = Arc::clone(&scan_result);
        let done = Arc::clone(&scan_done);
        let feed = Arc::clone(&state.feed);
        std::thread::spawn(move || {
            let entries = match home_dir() {
                Some(home) => scan_caches_with_progress(&home, |count, current| {
                    if let Ok(mut feed) = feed.lock() {
                        feed.count = count;
                        feed.current = Some(current.to_string());
                    }
                }),
                None => Vec::new(),
            };
            *result.lock().unwrap() = Some(entries);
            done.store(true, Ordering::SeqCst);
        });
    }

    enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen, EnableMouseCapture)?;
    let _guard = TermGuard;
    let backend = CrosstermBackend::new(stdout());
    let mut terminal = Terminal::new(backend)?;

    loop {
        terminal.draw(|f| render(f, &mut state))?;

        if state.ui == UiState::Scanning && scan_done.load(Ordering::SeqCst) {
            if let Ok(mut guard) = scan_result.lock() {
                if let Some(entries) = guard.take() {
                    state.entries = entries;
                    state.ui = UiState::Listing;
                }
            }
        }

        if state.ui == UiState::Removing {
            let targets = state.selected_entries();
            if state.remove_idx < targets.len() {
                let entry = targets[state.remove_idx].clone();
                match clean_cache(&entry, dry_run) {
                    Ok(_) => {
                        state.report.removed += 1;
                        state.report.freed += entry.size_bytes;
                        state
                            .remove_log
                            .push(format!("✓ {} — {}", entry.name, entry.action));
                    }
                    Err(e) => state.remove_log.push(format!("✗ {} — {e}", entry.name)),
                }
                state.remove_idx += 1;
            } else {
                state.ui = UiState::Done;
            }
            continue;
        }

        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        if let Event::Key(key) = event::read()? {
            match state.ui {
                UiState::Scanning => {
                    if key.code == KeyCode::Char('q') || key.code == KeyCode::Esc {
                        return Ok(CachesReport {
                            removed: 0,
                            freed: 0,
                        });
                    }
                }
                UiState::Listing => match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => return Ok(state.report),
                    KeyCode::Down | KeyCode::Char('j') => state.move_cursor(1),
                    KeyCode::Up | KeyCode::Char('k') => state.move_cursor(-1),
                    KeyCode::Char(' ') => state.toggle_current(),
                    KeyCode::Char('a') | KeyCode::Char('A') => state.select_all(),
                    KeyCode::Char('I') => state.invert_selection(),
                    KeyCode::Char('D') => state.selected.clear(),
                    KeyCode::Enter if !state.selected.is_empty() => {
                        state.ui = UiState::Confirming;
                    }
                    _ => {}
                },
                UiState::Confirming => match key.code {
                    KeyCode::Char('y') | KeyCode::Enter => {
                        state.ui = UiState::Removing;
                        state.remove_idx = 0;
                    }
                    KeyCode::Char('n') | KeyCode::Esc => state.ui = UiState::Listing,
                    _ => {}
                },
                UiState::Done => return Ok(state.report),
                UiState::Removing => {}
            }
        }
    }
}

fn render(f: &mut Frame, state: &mut State) {
    let size = f.area();
    if size.width == 0 || size.height == 0 {
        return;
    }
    if state.ui == UiState::Scanning {
        let feed = state.feed.lock().unwrap().clone();
        Tui::render_loading(f, &feed);
        return;
    }
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .margin(1)
        .constraints([Constraint::Min(3), Constraint::Length(4)])
        .split(size);
    match &state.ui {
        UiState::Scanning => unreachable!(),
        UiState::Listing => render_list(f, state, chunks[0]),
        UiState::Confirming => {
            render_list(f, state, chunks[0]);
            render_confirm_dialog(f, state, size);
        }
        UiState::Removing => render_removing(f, state, chunks[0]),
        UiState::Done => render_done(f, state, chunks[0]),
    }
    let total: u64 = state.entries.iter().map(|e| e.size_bytes).sum();
    let selected_size: u64 = state.selected_entries().iter().map(|e| e.size_bytes).sum();
    Tui::render_pattern_footer(
        f,
        chunks[1],
        "clean",
        &[],
        state.selected.len(),
        selected_size,
        total,
        None,
    );
}

fn render_list(f: &mut Frame, state: &mut State, area: Rect) {
    if state.entries.is_empty() {
        let p = Paragraph::new("✨ nothing left to clean — Q to quit")
            .alignment(Alignment::Center)
            .style(Style::default().fg(Color::Green))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::DarkGray)),
            );
        f.render_widget(p, area);
        return;
    }
    let header = Row::new(vec![
        Cell::from(" "),
        Cell::from("CACHE").style(Style::default().add_modifier(Modifier::BOLD)),
        Cell::from(Line::from("SIZE").alignment(Alignment::Right))
            .style(Style::default().add_modifier(Modifier::BOLD)),
        Cell::from(""),
        Cell::from("PATH / ACTION").style(Style::default().add_modifier(Modifier::BOLD)),
    ]);
    let largest = state
        .entries
        .iter()
        .map(|e| e.size_bytes)
        .max()
        .unwrap_or(0);
    let rows: Vec<Row> = state
        .entries
        .iter()
        .enumerate()
        .map(|(i, entry)| {
            let is_sel = state.selected.contains(&i);
            let row_style = if is_sel {
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            Row::new(vec![
                Cell::from(if is_sel { "●" } else { "○" }),
                Cell::from(entry.name.clone()),
                Cell::from(Line::from(entry.size_string()).alignment(Alignment::Right))
                    .style(Style::default().fg(Color::Cyan)),
                Cell::from(Tui::size_bar(
                    if largest == 0 {
                        0.0
                    } else {
                        entry.size_bytes as f64 / largest as f64
                    },
                    8,
                ))
                .style(Style::default().fg(if is_sel {
                    Color::Green
                } else {
                    Color::DarkGray
                })),
                Cell::from(format!("{} · {}", entry.path.display(), entry.action)),
            ])
            .style(row_style)
        })
        .collect();
    let total: u64 = state.entries.iter().map(|e| e.size_bytes).sum();
    let title = Tui::pattern_title(format!(
        "{} caches · {} tools · {}",
        state.entries.len(),
        state.entries.len(),
        Tui::bytes(total)
    ));
    let widths = [
        Constraint::Length(1),
        Constraint::Min(16),
        Constraint::Length(11),
        Constraint::Length(8),
        Constraint::Min(20),
    ];
    Tui::render_table(
        f,
        area,
        &mut state.table,
        header,
        rows,
        &widths,
        Color::Cyan,
        Some(title),
    );
}

fn render_confirm_dialog(f: &mut Frame, state: &State, area: Rect) {
    let count = state.selected.len();
    let freed: u64 = state.selected_entries().iter().map(|e| e.size_bytes).sum();
    let dialog_w = 56u16.min(area.width.saturating_sub(4));
    let dialog_h = 7u16;
    let dialog_area = Rect::new(
        area.x + (area.width.saturating_sub(dialog_w)) / 2,
        area.y + (area.height.saturating_sub(dialog_h)) / 2,
        dialog_w,
        dialog_h,
    );
    f.render_widget(Clear, dialog_area);
    let text = format!(
        "\n  Clean {count} cache(s)?\n  Space freed: {}\n\n  [y/Enter] Confirm    [n/Esc] Cancel",
        Tui::bytes(freed)
    );
    let dialog = Paragraph::new(text)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Confirm clean ")
                .border_style(Style::default().fg(Color::Red)),
        )
        .style(Style::default().fg(Color::White));
    f.render_widget(dialog, dialog_area);
}

fn render_removing(f: &mut Frame, state: &State, area: Rect) {
    let total = state.selected.len();
    let done = state.remove_idx.min(total);
    let percent = (done * 100).checked_div(total).unwrap_or(100) as u16;
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(0)])
        .split(area);
    let gauge = Gauge::default()
        .block(Block::default().borders(Borders::ALL).title(" Cleaning "))
        .gauge_style(Style::default().fg(Color::Red))
        .percent(percent)
        .label(format!("{done}/{total}"));
    f.render_widget(gauge, chunks[0]);
    let visible = chunks[1].height.saturating_sub(2) as usize;
    let log_lines: Vec<Line> = state
        .remove_log
        .iter()
        .rev()
        .take(visible)
        .map(|l| Line::from(l.as_str()))
        .collect();
    let log =
        Paragraph::new(log_lines).block(Block::default().borders(Borders::ALL).title(" Log "));
    f.render_widget(log, chunks[1]);
}

fn render_done(f: &mut Frame, state: &State, area: Rect) {
    let text = format!(
        "\n\n  ✓ {} cache(s) cleaned  •  {} freed\n\n  Press any key to exit.",
        state.report.removed,
        Tui::bytes(state.report.freed)
    );
    let p = Paragraph::new(text)
        .block(Block::default().borders(Borders::ALL).title(" Done "))
        .style(Style::default().fg(Color::Green));
    f.render_widget(p, area);
}
