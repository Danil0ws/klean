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
    widgets::{Block, Borders, Cell, Clear, Gauge, Paragraph, Row, TableState},
    Frame, Terminal,
};
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};
use std::io::stdout;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{LoadingFeed, Tui};
use crate::globals::{check_updates, scan_all_with_progress, uninstall, GlobalPackage, Manager};

pub struct GlobalsReport {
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
    remove_log: Vec<String>,
    remove_idx: usize,
    report: GlobalsReport,
    sort_by_size: bool,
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
            remove_log: Vec::new(),
            remove_idx: 0,
            report: GlobalsReport {
                removed: 0,
                freed: 0,
            },
            sort_by_size: false,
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
        if self.sort_by_size {
            self.packages.sort_by_key(|p| Reverse(p.size_bytes));
        } else {
            self.packages.sort_by(|a, b| {
                a.manager
                    .label()
                    .cmp(b.manager.label())
                    .then(a.name.cmp(&b.name))
            });
        }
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

        // Step through removal without blocking
        if state.ui == UiState::Removing {
            let targets = state.selected_packages();
            if state.remove_idx < targets.len() {
                let pkg = targets[state.remove_idx].clone();
                match uninstall(&pkg, dry_run) {
                    Ok(_) => {
                        state.report.removed += 1;
                        state.report.freed += pkg.size_bytes;
                        state.remove_log.push(format!(
                            "✓ {} {} ({})",
                            pkg.manager.icon(),
                            pkg.name,
                            pkg.version
                        ));
                    }
                    Err(e) => {
                        state.remove_log.push(format!(
                            "✗ {} {} — {}",
                            pkg.manager.icon(),
                            pkg.name,
                            e
                        ));
                    }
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
                        return Ok(GlobalsReport {
                            removed: 0,
                            freed: 0,
                        });
                    }
                }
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
                            KeyCode::Char('q') | KeyCode::Esc => return Ok(state.report),
                            KeyCode::Char('/') => state.search_mode = true,
                            KeyCode::Down | KeyCode::Char('j') => state.move_cursor(1),
                            KeyCode::Up | KeyCode::Char('k') => state.move_cursor(-1),
                            KeyCode::Char(' ') => state.toggle_current(),
                            KeyCode::Char('a') | KeyCode::Char('A') => state.select_all(),
                            KeyCode::Char('I') => state.invert_selection(),
                            KeyCode::Char('D') => state.select_none(),
                            KeyCode::Char('s') => {
                                state.sort_by_size = !state.sort_by_size;
                                state.sort_packages();
                            }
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
                        state.ui = UiState::Removing;
                        state.remove_idx = 0;
                    }
                    KeyCode::Char('n') | KeyCode::Esc => {
                        state.ui = UiState::Listing;
                    }
                    _ => {}
                },
                UiState::Done => return Ok(state.report),
                UiState::Removing => {}
            }
        }
    }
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
        UiState::Removing => render_removing(f, state, chunks[0]),
        UiState::Done => render_done(f, state, chunks[0]),
    }
    let total: u64 = state.packages.iter().map(|p| p.size_bytes).sum();
    let selected_size: u64 = state
        .selected
        .iter()
        .filter_map(|&i| state.packages.get(i))
        .map(|p| p.size_bytes)
        .sum();
    let note = if state.search_mode {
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
    let sort_label = if state.sort_by_size {
        "↕size"
    } else {
        "↕mgr"
    };
    Tui::render_pattern_footer(
        f,
        chunks[1],
        "clean",
        &[
            ("S", sort_label),
            ("F", "filter"),
            ("/", "search"),
            ("U", "updates"),
        ],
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

fn render_removing(f: &mut Frame, state: &State, area: Rect) {
    let total = state.selected.len();
    let done = state.remove_idx.min(total);
    let percent = done
        .checked_div(total)
        .map(|v| (v * 100) as u16)
        .unwrap_or(100);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(0)])
        .split(area);

    let gauge = Gauge::default()
        .block(Block::default().borders(Borders::ALL).title(" Removing "))
        .gauge_style(Style::default().fg(Color::Red))
        .percent(percent)
        .label(format!("{}/{}", done, total));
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
    let freed = if state.report.freed > 0 {
        format_size(state.report.freed, humansize::BINARY)
    } else {
        "—".to_string()
    };
    let text = format!(
        "\n\n  ✓ {} package(s) removed  •  {} freed\n\n  Press any key to exit.",
        state.report.removed, freed
    );
    let p = Paragraph::new(text)
        .block(Block::default().borders(Borders::ALL).title(" Done "))
        .style(Style::default().fg(Color::Green));
    f.render_widget(p, area);
}
