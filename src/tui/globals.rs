//! Interactive TUI for managing global npm/cargo/pip/brew/binary packages.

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
use std::collections::{BTreeSet, HashMap};
use std::io::stdout;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{LoadingFeed, RemoveFeed, Tui};
use crate::globals::{
    check_updates, scan_all_with_progress, uninstall_with_log, GlobalPackage, Manager,
};

pub struct GlobalsReport {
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

#[derive(Debug, Clone, PartialEq)]
enum FilterMode {
    All,
    Packages,
    Runtimes,
}

struct State {
    packages: Vec<GlobalPackage>,
    selected: BTreeSet<usize>,
    table: TableState,
    ui: UiState,
    remove_feed: Option<Arc<Mutex<RemoveFeed>>>,
    esc_to_menu: bool,
    report: GlobalsReport,
    filter: FilterMode,
    search: String,
    search_mode: bool,
    updates: HashMap<String, String>,
    update_scan: Arc<Mutex<Option<HashMap<String, String>>>>,
    update_scan_done: Arc<AtomicBool>,
    update_scanning: bool,
    feed: Arc<Mutex<LoadingFeed>>,
}

impl State {
    fn new() -> Self {
        let mut table = TableState::default();
        table.select(Some(0));
        Self {
            packages: Vec::new(),
            selected: BTreeSet::new(),
            table,
            ui: UiState::Scanning,
            remove_feed: None,
            esc_to_menu: false,
            report: GlobalsReport {
                removed: 0,
                freed: 0,
                back_to_menu: false,
                open_undo: false,
            },
            filter: FilterMode::All,
            search: String::new(),
            search_mode: false,
            updates: HashMap::new(),
            update_scan: Arc::new(Mutex::new(None)),
            update_scan_done: Arc::new(AtomicBool::new(false)),
            update_scanning: false,
            feed: Arc::new(Mutex::new(LoadingFeed::new(
                "reading global packages",
                "managers",
            ))),
        }
    }

    fn toggle_current(&mut self) {
        let filtered = self.filtered_indices();
        if let Some(pos) = self.table.selected() {
            if let Some(&orig) = filtered.get(pos) {
                if self.selected.contains(&orig) {
                    self.selected.remove(&orig);
                } else {
                    self.selected.insert(orig);
                }
            }
        }
    }

    fn filtered_indices(&self) -> Vec<usize> {
        let q = self.search.to_lowercase();
        self.packages
            .iter()
            .enumerate()
            .filter(|(_, pkg)| {
                let type_ok = match self.filter {
                    FilterMode::All => true,
                    FilterMode::Packages => pkg.manager != Manager::Runtime,
                    FilterMode::Runtimes => pkg.manager == Manager::Runtime,
                };
                let search_ok = q.is_empty() || pkg.name.to_lowercase().contains(&q);
                type_ok && search_ok
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn select_all(&mut self) {
        self.selected = self.filtered_indices().into_iter().collect();
    }

    fn invert_selection(&mut self) {
        for i in self.filtered_indices() {
            if !self.selected.remove(&i) {
                self.selected.insert(i);
            }
        }
    }

    fn select_none(&mut self) {
        self.selected.clear();
    }

    fn move_cursor(&mut self, delta: i64) {
        let len = self.filtered_indices().len();
        if len == 0 {
            return;
        }
        let cur = self.table.selected().unwrap_or(0) as i64;
        let next = ((cur + delta).rem_euclid(len as i64)) as usize;
        self.table.select(Some(next));
    }

    fn selected_packages(&self) -> Vec<GlobalPackage> {
        self.selected
            .iter()
            .filter_map(|&i| self.packages.get(i).cloned())
            .collect()
    }

    fn cycle_filter(&mut self) {
        self.filter = match self.filter {
            FilterMode::All => FilterMode::Packages,
            FilterMode::Packages => FilterMode::Runtimes,
            FilterMode::Runtimes => FilterMode::All,
        };
        self.table.select(Some(0));
    }

    fn sort_packages(&mut self) {
        // Always biggest first — the artifact-screen order.
        self.packages.sort_by(|a, b| {
            b.size_bytes
                .cmp(&a.size_bytes)
                .then_with(|| a.name.cmp(&b.name))
        });
        self.selected.clear();
        self.table.select(if self.packages.is_empty() {
            None
        } else {
            Some(0)
        });
    }

    fn start_update_check(&mut self) {
        if self.update_scanning {
            return;
        }
        self.update_scanning = true;
        self.update_scan_done.store(false, Ordering::SeqCst);
        let packages_clone = self.packages.clone();
        let result = Arc::clone(&self.update_scan);
        let done = Arc::clone(&self.update_scan_done);
        std::thread::spawn(move || {
            let updates = check_updates(&packages_clone);
            *result.lock().unwrap() = Some(updates);
            done.store(true, Ordering::SeqCst);
        });
    }

    fn apply_updates_to_packages(&mut self) {
        for pkg in &mut self.packages {
            if let Some(latest) = self.updates.get(&pkg.update_key()) {
                pkg.update_available = Some(latest.clone());
            }
        }
    }
}

struct TermGuard;

impl Drop for TermGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(stdout(), DisableMouseCapture, LeaveAlternateScreen);
    }
}

pub fn run_globals(dry_run: bool) -> Result<GlobalsReport> {
    let mut state = State::new();
    let scan_result: Arc<Mutex<Option<Vec<GlobalPackage>>>> = Arc::new(Mutex::new(None));
    let scan_done = Arc::new(AtomicBool::new(false));
    {
        let result = Arc::clone(&scan_result);
        let done = Arc::clone(&scan_done);
        let feed = Arc::clone(&state.feed);
        std::thread::spawn(move || {
            let packages = scan_all_with_progress(|count, current| {
                if let Ok(mut feed) = feed.lock() {
                    feed.count = count;
                    feed.current = Some(current.to_string());
                }
            });
            *result.lock().unwrap() = Some(packages);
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
                if let Some(pkgs) = guard.take() {
                    state.packages = pkgs;
                    state.sort_packages();
                    state.ui = UiState::Listing;
                }
            }
        }

        // Absorb update check result when ready
        if state.update_scanning && state.update_scan_done.load(Ordering::SeqCst) {
            let updates = state.update_scan.lock().ok().and_then(|mut g| g.take());
            if let Some(updates) = updates {
                state.updates = updates;
                state.apply_updates_to_packages();
                state.update_scanning = false;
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
                            KeyCode::Esc | KeyCode::Enter => state.search_mode = false,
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
                            KeyCode::Char('/') => state.search_mode = true,
                            KeyCode::Down | KeyCode::Char('j') => state.move_cursor(1),
                            KeyCode::Up | KeyCode::Char('k') => state.move_cursor(-1),
                            KeyCode::Char(' ') => state.toggle_current(),
                            KeyCode::Char('a') | KeyCode::Char('A') => state.select_all(),
                            KeyCode::Char('I') => state.invert_selection(),
                            KeyCode::Char('D') => state.select_none(),
                            KeyCode::Char('f') => state.cycle_filter(),
                            KeyCode::Char('u') => state.start_update_check(),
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
                // A command in flight is never killed mid-uninstall; Esc
                // returns to the menu as soon as the run finishes.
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
    let targets = state.selected_packages();
    let feed = Arc::new(Mutex::new(RemoveFeed::new(targets.len())));
    state.remove_feed = Some(Arc::clone(&feed));
    state.esc_to_menu = false;
    state.ui = UiState::Removing;
    std::thread::spawn(move || {
        for pkg in &targets {
            {
                let mut feed = feed.lock().unwrap();
                feed.push(format!("$ {} uninstall {}", pkg.manager.label(), pkg.name));
            }
            let log_feed = Arc::clone(&feed);
            let result = uninstall_with_log(pkg, dry_run, &mut |line| {
                log_feed.lock().unwrap().push(format!("  {line}"));
            });
            let mut feed = feed.lock().unwrap();
            match result {
                Ok(()) => {
                    feed.removed += 1;
                    feed.freed += pkg.size_bytes;
                    feed.push(format!(
                        "✓ {} {} ({})",
                        pkg.manager.icon(),
                        pkg.name,
                        pkg.version
                    ));
                }
                Err(e) => feed.push(format!("✗ {} {} — {e}", pkg.manager.icon(), pkg.name)),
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
                Tui::render_removing(f, chunks[0], "packages", &feed);
            }
        }
        UiState::Done => Tui::render_done(
            f,
            chunks[0],
            format!(
                "{} package(s) removed · {} freed",
                state.report.removed,
                Tui::bytes(state.report.freed)
            ),
        ),
    }
    let total: u64 = state.packages.iter().map(|p| p.size_bytes).sum();
    let selected_size: u64 = state
        .selected
        .iter()
        .filter_map(|&i| state.packages.get(i))
        .map(|p| p.size_bytes)
        .sum();
    let note = if state.ui == UiState::Removing {
        Some("removing… output captured in the log · Esc — menu when finished".to_string())
    } else if state.search_mode {
        Some(format!("search: {} (Enter/Esc to finish)", state.search))
    } else if state.update_scanning {
        Some("⟳ checking updates…".to_string())
    } else {
        let updates = state
            .packages
            .iter()
            .filter(|p| p.update_available.is_some())
            .count();
        (updates > 0).then(|| format!("⬆ {updates} update(s) available"))
    };
    Tui::render_pattern_footer(
        f,
        chunks[1],
        "clean",
        &[("F", "filter"), ("/", "search"), ("U", "updates")],
        state.selected.len(),
        selected_size,
        total,
        note,
    );
}

fn render_list(f: &mut Frame, state: &mut State, area: Rect) {
    if state.packages.is_empty() {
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
        Cell::from("PACKAGE").style(Style::default().add_modifier(Modifier::BOLD)),
        Cell::from(Line::from("SIZE").alignment(ratatui::layout::Alignment::Right))
            .style(Style::default().add_modifier(Modifier::BOLD)),
        Cell::from(""),
        Cell::from("MANAGER / VERSION").style(Style::default().add_modifier(Modifier::BOLD)),
    ]);

    let filtered = state.filtered_indices();
    let largest = state
        .packages
        .iter()
        .map(|p| p.size_bytes)
        .max()
        .unwrap_or(0);
    let rows: Vec<Row> = filtered
        .iter()
        .map(|&i| {
            let pkg = &state.packages[i];
            let is_sel = state.selected.contains(&i);
            let checkbox = if is_sel { "●" } else { "○" };
            let mgr_color = match pkg.manager {
                Manager::Npm => Color::Red,
                Manager::Cargo => Color::Yellow,
                Manager::Pip => Color::Blue,
                Manager::Brew => Color::Green,
                Manager::Binary => Color::Magenta,
                Manager::Runtime => Color::Cyan,
            };
            let row_style = if is_sel {
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };

            let manager_version = if let Some(ref latest) = pkg.update_available {
                format!("{} {} → {}", pkg.manager.icon(), pkg.version, latest)
            } else {
                format!("{} {}", pkg.manager.icon(), pkg.version)
            };

            Row::new(vec![
                Cell::from(checkbox),
                Cell::from(pkg.name.clone()),
                Cell::from(
                    Line::from(pkg.size_string()).alignment(ratatui::layout::Alignment::Right),
                )
                .style(Style::default().fg(Color::Cyan)),
                Cell::from(Tui::size_bar(
                    if largest == 0 {
                        0.0
                    } else {
                        pkg.size_bytes as f64 / largest as f64
                    },
                    8,
                ))
                .style(Style::default().fg(if is_sel {
                    Color::Green
                } else {
                    Color::DarkGray
                })),
                Cell::from(manager_version).style(Style::default().fg(mgr_color)),
            ])
            .style(row_style)
        })
        .collect();

    let managers = state
        .packages
        .iter()
        .map(|p| p.manager.label())
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    let total: u64 = state.packages.iter().map(|p| p.size_bytes).sum();
    let title = Tui::pattern_title(format!(
        "{} packages · {} managers · {}",
        state.packages.len(),
        managers,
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
    let freed: u64 = state
        .selected
        .iter()
        .filter_map(|&i| state.packages.get(i))
        .map(|p| p.size_bytes)
        .sum();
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
        "\n  Remove {} package(s)?\n  Space freed: {}\n\n  [y/Enter] Confirm    [n/Esc] Cancel",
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
