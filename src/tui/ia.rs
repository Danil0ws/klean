//! Interactive TUI for managing AI environment (skills, CLIs, MCP servers).

use anyhow::Result;
use crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use humansize::format_size;
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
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
use crate::ia::{remove_item_with_log, scan_all_with_progress, AIItem, AIType};

pub struct IAReport {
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
    items: Vec<AIItem>,
    selected: BTreeSet<usize>,
    table: TableState,
    ui: UiState,
    remove_feed: Option<Arc<Mutex<RemoveFeed>>>,
    esc_to_menu: bool,
    report: IAReport,
    filter: FilterMode,
    search: String,
    search_mode: bool,
    feed: Arc<Mutex<LoadingFeed>>,
}

#[derive(Debug, Clone, PartialEq)]
enum FilterMode {
    All,
    Skills,
    CLIs,
    MCPServers,
    Duplicates,
}

impl State {
    fn new() -> Self {
        let mut table = TableState::default();
        table.select(Some(0));
        Self {
            items: Vec::new(),
            selected: BTreeSet::new(),
            table,
            ui: UiState::Scanning,
            remove_feed: None,
            esc_to_menu: false,
            report: IAReport {
                removed: 0,
                freed: 0,
                back_to_menu: false,
                open_undo: false,
            },
            filter: FilterMode::All,
            search: String::new(),
            search_mode: false,
            feed: Arc::new(Mutex::new(LoadingFeed::new(
                "reading AI environment",
                "areas",
            ))),
        }
    }

    fn toggle_current(&mut self) {
        if let Some(i) = self.table.selected() {
            if self.selected.contains(&i) {
                self.selected.remove(&i);
            } else {
                self.selected.insert(i);
            }
        }
    }

    fn select_all(&mut self) {
        self.selected = (0..self.filtered_items().len()).collect();
    }

    fn invert_selection(&mut self) {
        for i in 0..self.filtered_items().len() {
            if !self.selected.remove(&i) {
                self.selected.insert(i);
            }
        }
    }

    fn select_none(&mut self) {
        self.selected.clear();
    }

    fn select_all_duplicates(&mut self) {
        self.selected.clear();
        for (i, item) in self.filtered_items().iter().enumerate() {
            if item.is_duplicate {
                self.selected.insert(i);
            }
        }
    }

    fn move_cursor(&mut self, delta: i64) {
        let len = self.filtered_items().len();
        if len == 0 {
            return;
        }
        let cur = self.table.selected().unwrap_or(0) as i64;
        let next = ((cur + delta).rem_euclid(len as i64)) as usize;
        self.table.select(Some(next));
    }

    fn filtered_items(&self) -> Vec<AIItem> {
        let q = self.search.to_lowercase();
        let base: Vec<AIItem> = match self.filter {
            FilterMode::All => self.items.clone(),
            FilterMode::Skills => self
                .items
                .iter()
                .filter(|i| i.item_type == AIType::Skill)
                .cloned()
                .collect(),
            FilterMode::CLIs => self
                .items
                .iter()
                .filter(|i| i.item_type == AIType::CLI)
                .cloned()
                .collect(),
            FilterMode::MCPServers => self
                .items
                .iter()
                .filter(|i| i.item_type == AIType::MCPServer)
                .cloned()
                .collect(),
            FilterMode::Duplicates => self
                .items
                .iter()
                .filter(|i| i.is_duplicate)
                .cloned()
                .collect(),
        };
        if q.is_empty() {
            base
        } else {
            base.into_iter()
                .filter(|i| i.name.to_lowercase().contains(&q))
                .collect()
        }
    }

    fn selected_items(&self) -> Vec<AIItem> {
        let filtered = self.filtered_items();
        self.selected
            .iter()
            .filter_map(|&i| filtered.get(i).cloned())
            .collect()
    }

    fn sort_items(&mut self) {
        // Always biggest first — the artifact-screen order.
        self.items.sort_by(|a, b| {
            b.size_bytes
                .cmp(&a.size_bytes)
                .then_with(|| a.name.cmp(&b.name))
        });
        self.selected.clear();
        self.table.select(if self.filtered_items().is_empty() {
            None
        } else {
            Some(0)
        });
    }

    fn cycle_filter(&mut self) {
        self.filter = match self.filter {
            FilterMode::All => FilterMode::Skills,
            FilterMode::Skills => FilterMode::CLIs,
            FilterMode::CLIs => FilterMode::MCPServers,
            FilterMode::MCPServers => FilterMode::Duplicates,
            FilterMode::Duplicates => FilterMode::All,
        };
        self.selected.clear();
        self.table.select(if self.filtered_items().is_empty() {
            None
        } else {
            Some(0)
        });
    }
}

struct TermGuard;

impl Drop for TermGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(stdout(), DisableMouseCapture, LeaveAlternateScreen);
    }
}

pub fn run_ia(dry_run: bool) -> Result<IAReport> {
    let mut state = State::new();
    let scan_result: Arc<Mutex<Option<Vec<AIItem>>>> = Arc::new(Mutex::new(None));
    let scan_done = Arc::new(AtomicBool::new(false));
    {
        let result = Arc::clone(&scan_result);
        let done = Arc::clone(&scan_done);
        let feed = Arc::clone(&state.feed);
        std::thread::spawn(move || {
            let items = scan_all_with_progress(|count, current| {
                if let Ok(mut feed) = feed.lock() {
                    feed.count = count;
                    feed.current = Some(current.to_string());
                }
            });
            *result.lock().unwrap() = Some(items);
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

        // Absorb scan result when ready
        if state.ui == UiState::Scanning && scan_done.load(Ordering::SeqCst) {
            if let Ok(mut guard) = scan_result.lock() {
                if let Some(items) = guard.take() {
                    state.items = items;
                    state.sort_items();
                    state.ui = UiState::Listing;
                }
            }
        }

        // Removal runs on a worker; fold its feed in when finished.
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
                UiState::Listing => {
                    if state.search_mode {
                        match key.code {
                            KeyCode::Esc | KeyCode::Enter => {
                                state.search_mode = false;
                            }
                            KeyCode::Backspace => {
                                state.search.pop();
                                state.table.select(Some(0));
                            }
                            KeyCode::Char(c) => {
                                state.search.push(c);
                                state.table.select(Some(0));
                            }
                            _ => {}
                        }
                    } else {
                        match key.code {
                            KeyCode::Esc => {
                                state.report.back_to_menu = true;
                                return Ok(state.report);
                            }
                            KeyCode::Char('q') => return Ok(state.report),
                            KeyCode::Char('/') => {
                                state.search_mode = true;
                            }
                            KeyCode::Down | KeyCode::Char('j') => state.move_cursor(1),
                            KeyCode::Up | KeyCode::Char('k') => state.move_cursor(-1),
                            KeyCode::Char(' ') => state.toggle_current(),
                            KeyCode::Char('a') | KeyCode::Char('A') => state.select_all(),
                            KeyCode::Char('I') => state.invert_selection(),
                            KeyCode::Char('D') => state.select_none(),
                            KeyCode::Char('d') => state.select_all_duplicates(),
                            KeyCode::Char('f') => state.cycle_filter(),
                            KeyCode::Enter if !state.selected.is_empty() => {
                                state.ui = UiState::Confirming;
                            }
                            _ => {}
                        }
                    }
                }
                UiState::Confirming => match key.code {
                    KeyCode::Char('y') | KeyCode::Enter => {
                        start_removal(&mut state, dry_run);
                    }
                    KeyCode::Char('n') | KeyCode::Esc => {
                        state.ui = UiState::Listing;
                    }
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

/// Spawn the removal worker: captured output streams into the feed the
/// Removing/Log screen renders. Nothing writes to the terminal directly.
fn start_removal(state: &mut State, dry_run: bool) {
    let targets = state.selected_items();
    let feed = Arc::new(Mutex::new(RemoveFeed::new(targets.len())));
    state.remove_feed = Some(Arc::clone(&feed));
    state.esc_to_menu = false;
    state.ui = UiState::Removing;
    std::thread::spawn(move || {
        for item in &targets {
            {
                let mut feed = feed.lock().unwrap();
                feed.push(format!(
                    "$ remove {} ({})",
                    item.name,
                    item.item_type.label()
                ));
            }
            let log_feed = Arc::clone(&feed);
            let result = remove_item_with_log(item, dry_run, &mut |line| {
                log_feed.lock().unwrap().push(format!("  {line}"));
            });
            let mut feed = feed.lock().unwrap();
            match result {
                Ok(()) => {
                    feed.removed += 1;
                    feed.freed += item.size_bytes;
                    feed.push(format!(
                        "✓ {} {} ({})",
                        item.item_type.icon(),
                        item.name,
                        item.version
                    ));
                }
                Err(e) => feed.push(format!("✗ {} {} — {e}", item.item_type.icon(), item.name)),
            }
            feed.done += 1;
        }
        feed.lock().unwrap().finished = true;
    });
}

// ── rendering ─────────────────────────────────────────────────────────────────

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
        .constraints([Constraint::Min(3), Constraint::Length(5)])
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
                Tui::render_removing(f, chunks[0], "AI items", &feed);
            }
        }
        UiState::Done => Tui::render_done(
            f,
            chunks[0],
            format!(
                "{} AI item(s) removed · {} freed",
                state.report.removed,
                Tui::bytes(state.report.freed)
            ),
        ),
    }
    let filtered = state.filtered_items();
    let total: u64 = filtered.iter().map(|i| i.size_bytes).sum();
    let selected_size: u64 = state.selected_items().iter().map(|i| i.size_bytes).sum();
    let filter_label = match state.filter {
        FilterMode::All => "all",
        FilterMode::Skills => "skills",
        FilterMode::CLIs => "clis",
        FilterMode::MCPServers => "mcp",
        FilterMode::Duplicates => "dupes",
    };
    let note = if state.ui == UiState::Removing {
        Some("removing… output captured in the log · Esc — menu when finished".to_string())
    } else if state.search_mode {
        Some(format!("search: {} (Enter/Esc to finish)", state.search))
    } else {
        let dupes = filtered.iter().filter(|i| i.is_duplicate).count();
        Some(format!(
            "filter: {filter_label}{}",
            if dupes > 0 {
                format!(" · ⚠ {dupes} duplicates (d marks them)")
            } else {
                String::new()
            }
        ))
    };
    Tui::render_pattern_footer(
        f,
        chunks[1],
        "clean",
        &[("F", "filter"), ("/", "search")],
        state.selected.len(),
        selected_size,
        total,
        note,
    );
}

fn render_list(f: &mut Frame, state: &mut State, area: Rect) {
    let filtered = state.filtered_items();

    if filtered.is_empty() {
        let p = Paragraph::new("✨ nothing left to clean — Q to quit")
            .alignment(ratatui::layout::Alignment::Center)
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
        Cell::from("ARTIFACT").style(Style::default().add_modifier(Modifier::BOLD)),
        Cell::from(Line::from("SIZE").alignment(ratatui::layout::Alignment::Right))
            .style(Style::default().add_modifier(Modifier::BOLD)),
        Cell::from(""),
        Cell::from("TYPE / VERSION").style(Style::default().add_modifier(Modifier::BOLD)),
    ]);

    let largest = filtered.iter().map(|i| i.size_bytes).max().unwrap_or(0);
    let rows: Vec<Row> = filtered
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let is_sel = state.selected.contains(&i);
            let checkbox = if is_sel { "●" } else { "○" };
            let type_color = match item.item_type {
                AIType::Skill => Color::Cyan,
                AIType::CLI => Color::Green,
                AIType::MCPServer => Color::Magenta,
            };
            let mut row_style = if is_sel {
                Style::default().fg(Color::Green)
            } else {
                Style::default()
            };

            let name_display = if item.is_duplicate {
                format!("⚠ {}", item.name)
            } else {
                item.name.clone()
            };

            if item.is_duplicate {
                row_style = row_style.fg(Color::Yellow);
            }

            let type_version = format!(
                "{} {} {}",
                item.item_type.icon(),
                item.item_type.label(),
                item.version
            );

            Row::new(vec![
                Cell::from(checkbox),
                Cell::from(name_display),
                Cell::from(
                    Line::from(item.size_string()).alignment(ratatui::layout::Alignment::Right),
                )
                .style(Style::default().fg(Color::Cyan)),
                Cell::from(Tui::size_bar(
                    if largest == 0 {
                        0.0
                    } else {
                        item.size_bytes as f64 / largest as f64
                    },
                    8,
                ))
                .style(Style::default().fg(if is_sel {
                    Color::Green
                } else {
                    Color::DarkGray
                })),
                Cell::from(type_version).style(Style::default().fg(type_color)),
            ])
            .style(row_style)
        })
        .collect();

    let total: u64 = filtered.iter().map(|i| i.size_bytes).sum();
    let title = Tui::pattern_title(format!(
        "{} items · 3 areas · {}",
        filtered.len(),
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
    let freed: u64 = state.selected_items().iter().map(|i| i.size_bytes).sum();
    let freed_str = if freed > 0 {
        format_size(freed, humansize::BINARY)
    } else {
        "unknown size".to_string()
    };

    let dialog_w = 52u16.min(area.width.saturating_sub(4));
    let dialog_h = 7u16;
    let x = area.x + (area.width.saturating_sub(dialog_w)) / 2;
    let y = area.y + (area.height.saturating_sub(dialog_h)) / 2;
    let dialog_area = Rect::new(x, y, dialog_w, dialog_h);

    f.render_widget(Clear, dialog_area);

    let text = format!(
        "\n  Remove {} AI item(s)?\n  Space freed: {}\n\n  [y/Enter] Confirm    [n/Esc] Cancel",
        count, freed_str
    );
    let dialog = Paragraph::new(text)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Confirm removal ")
                .border_style(Style::default().fg(Color::Red)),
        )
        .style(Style::default().fg(Color::White));
    f.render_widget(dialog, dialog_area);
}
