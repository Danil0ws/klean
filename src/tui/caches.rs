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
    widgets::{Block, Borders, Cell, Clear, Paragraph, Row, TableState},
    Frame, Terminal,
};
use std::collections::BTreeSet;
use std::io::stdout;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{LoadingFeed, RemoveFeed, Tui};
use crate::caches::{clean_cache_with_log, home_dir, scan_caches_with_progress, CacheEntry};

pub struct CachesReport {
    pub removed: usize,
    pub freed: u64,
    /// Esc pressed: caller returns to the menu instead of exiting.
    pub back_to_menu: bool,
    /// U on the Done screen: caller opens the undo TUI, then the menu.
    pub open_undo: bool,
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
    remove_feed: Option<Arc<Mutex<RemoveFeed>>>,
    esc_to_menu: bool,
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
            remove_feed: None,
            esc_to_menu: false,
            report: CachesReport {
                removed: 0,
                freed: 0,
                back_to_menu: false,
                open_undo: false,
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
    // Fresh buffer diffs against blank; without clear, the previous
    // screen bleeds through every cell the new frame leaves empty.
    terminal.clear()?;

    loop {
        terminal.draw(|f| render(f, &mut state))?;

        if state.ui == UiState::Scanning && scan_done.load(Ordering::SeqCst) {
            if let Ok(mut guard) = scan_result.lock() {
                if let Some(mut entries) = guard.take() {
                    // Always biggest first — the artifact-screen order.
                    entries.sort_by(|a, b| {
                        b.size_bytes
                            .cmp(&a.size_bytes)
                            .then_with(|| a.name.cmp(&b.name))
                    });
                    state.entries = entries;
                    state.ui = UiState::Listing;
                }
            }
        }

        // Cleaning runs on a worker; fold its feed in when finished.
        if state.ui == UiState::Removing {
            let finished = state
                .remove_feed
                .as_ref()
                .map(|f| f.lock().unwrap().finished)
                .unwrap_or(true);
            if finished {
                if let Some(feed) = state.remove_feed.take() {
                    let feed = feed.lock().unwrap();
                    state.report.removed = feed.removed;
                    state.report.freed = feed.freed;
                }
                if state.esc_to_menu {
                    state.report.back_to_menu = true;
                    return Ok(state.report);
                }
                state.ui = UiState::Done;
            }
        }

        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        if let Event::Key(key) = event::read()? {
            match state.ui {
                UiState::Scanning => match key.code {
                    KeyCode::Esc => {
                        state.report.back_to_menu = true;
                        return Ok(state.report);
                    }
                    KeyCode::Char('q') => return Ok(state.report),
                    _ => {}
                },
                UiState::Listing => match key.code {
                    KeyCode::Esc => {
                        state.report.back_to_menu = true;
                        return Ok(state.report);
                    }
                    KeyCode::Char('q') => return Ok(state.report),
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
                        start_removal(&mut state, dry_run);
                    }
                    KeyCode::Char('n') | KeyCode::Esc => state.ui = UiState::Listing,
                    _ => {}
                },
                UiState::Done => match key.code {
                    KeyCode::Esc => {
                        state.report.back_to_menu = true;
                        return Ok(state.report);
                    }
                    KeyCode::Char('u') | KeyCode::Char('U') => {
                        state.report.open_undo = true;
                        state.report.back_to_menu = true;
                        return Ok(state.report);
                    }
                    KeyCode::Enter | KeyCode::Char('q') => return Ok(state.report),
                    _ => {}
                },
                UiState::Removing => {
                    if key.code == KeyCode::Esc {
                        state.esc_to_menu = true;
                    }
                }
            }
        }
    }
}

/// Spawn the cleaning worker: captured output streams into the feed the
/// Removing/Log screen renders. Nothing writes to the terminal directly.
fn start_removal(state: &mut State, dry_run: bool) {
    let targets = state.selected_entries();
    let feed = Arc::new(Mutex::new(RemoveFeed::new(targets.len())));
    state.remove_feed = Some(Arc::clone(&feed));
    state.esc_to_menu = false;
    state.ui = UiState::Removing;
    std::thread::spawn(move || {
        for entry in &targets {
            {
                let mut feed = feed.lock().unwrap();
                feed.push(format!("$ {} — {}", entry.name, entry.action));
            }
            let log_feed = Arc::clone(&feed);
            let result = clean_cache_with_log(entry, dry_run, &mut |line| {
                log_feed.lock().unwrap().push(format!("  {line}"));
            });
            let mut feed = feed.lock().unwrap();
            match result {
                Ok(()) => {
                    feed.removed += 1;
                    feed.freed += entry.size_bytes;
                    feed.push(format!("✓ {} — {}", entry.name, entry.action));
                }
                Err(e) => feed.push(format!("✗ {} — {e}", entry.name)),
            }
            feed.done += 1;
        }
        feed.lock().unwrap().finished = true;
    });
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
        UiState::Removing => {
            if let Some(feed) = &state.remove_feed {
                let feed = feed.lock().unwrap();
                Tui::render_removing(f, chunks[0], "caches", &feed);
            }
        }
        UiState::Done => Tui::render_done(
            f,
            chunks[0],
            format!(
                "{} cache(s) cleaned · {} freed",
                state.report.removed,
                Tui::bytes(state.report.freed)
            ),
        ),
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
        (state.ui == UiState::Removing)
            .then(|| "cleaning… output captured in the log · Esc — menu when finished".to_string()),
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
