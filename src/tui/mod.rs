use crate::cleaner::{CleanEvent, CleanResult, CleanerAction, Remover};
use crate::scanner::Artifact;
use ratatui::{
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Clear, Gauge, Paragraph, Row, Table, TableState},
    Frame,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub mod caches;
pub mod globals;
pub mod ia;
pub mod interactive;
pub mod kind;
pub mod menu;
pub mod stats;
pub mod undo;

pub use caches::run_caches;
pub use globals::run_globals;
pub use ia::run_ia;
pub use interactive::{InteractiveMode, SessionReport};
pub use kind::ListKind;
pub use menu::{run_menu, MenuChoice};
pub use stats::run_stats;
pub use undo::run_undo;

/// How long a toggled row stays lit.
const FLASH: Duration = Duration::from_millis(450);
/// How long a footer toast stays up.
const TOAST: Duration = Duration::from_millis(2500);
/// How long the "confirmed" badge stays on the cleaning screen.
const CONFIRMED_BADGE: Duration = Duration::from_millis(1500);

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq)]
pub enum InputMode {
    Normal,
    Selection,
    Confirmation,
    /// The scan runs on a worker thread and the loading screen is up.
    Scanning,
    /// A clean runs on a worker thread and its live feed is on screen.
    Cleaning,
    /// Last clean result is on screen; any key returns to the list.
    Summary,
    Exiting,
}

/// Buttons of the confirmation dialog, in screen order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmChoice {
    /// Delete for good (or move to the backup dir when one is configured).
    Clean,
    Trash,
    Cancel,
}

impl ConfirmChoice {
    const ALL: [ConfirmChoice; 3] = [
        ConfirmChoice::Clean,
        ConfirmChoice::Trash,
        ConfirmChoice::Cancel,
    ];

    fn position(self) -> usize {
        Self::ALL.iter().position(|c| *c == self).unwrap_or(0)
    }

    /// Next button, stepping over Trash when the selection cannot go there.
    pub fn next(self, can_trash: bool) -> Self {
        match Self::ALL[(self.position() + 1) % Self::ALL.len()] {
            ConfirmChoice::Trash if !can_trash => ConfirmChoice::Cancel,
            choice => choice,
        }
    }

    pub fn previous(self, can_trash: bool) -> Self {
        match Self::ALL[(self.position() + Self::ALL.len() - 1) % Self::ALL.len()] {
            ConfirmChoice::Trash if !can_trash => ConfirmChoice::Clean,
            choice => choice,
        }
    }
}

/// Looks up newer versions: item path → latest version.
pub type UpdateCheck = Arc<dyn Fn() -> HashMap<PathBuf, String> + Send + Sync>;

/// Everything the TUI needs to clean without leaving the screen.
pub struct CleanContext {
    pub kind: ListKind,
    pub backup_dir: Option<PathBuf>,
    /// Shortens displayed paths and names the run in the history.
    pub root: PathBuf,
    pub allow_system_paths: bool,
    /// Go through the motions without removing anything.
    pub dry_run: bool,
    /// How items that are not plain paths are removed.
    pub remover: Option<Remover>,
    /// `U` on the list, when the screen supports it.
    pub updates: Option<UpdateCheck>,
}

impl CleanContext {
    pub fn new(kind: ListKind, root: PathBuf) -> Self {
        CleanContext {
            kind,
            backup_dir: None,
            root,
            allow_system_paths: false,
            dry_run: false,
            remover: None,
            updates: None,
        }
    }
}

/// Numbers of one clean run, kept on screen until the user dismisses them.
#[derive(Debug, Clone)]
pub struct LastResult {
    pub action: CleanerAction,
    pub deleted: usize,
    pub backed_up: usize,
    pub failed: usize,
    pub freed: u64,
    /// Items sitting in the klean trash: `U` can bring them back.
    pub trashed: usize,
    pub errors: Vec<String>,
    pub elapsed: Duration,
    /// Items the run was asked to clean (more than were touched if cancelled).
    pub planned: usize,
    pub cancelled: bool,
    /// Distinct projects among the items removed.
    pub projects: usize,
    /// (artifact name, count, bytes) of what was removed, biggest first.
    pub breakdown: Vec<(String, usize, u64)>,
    /// Location and size of the biggest item removed.
    pub largest: Option<(String, u64)>,
}

impl LastResult {
    /// Items that really left their place (deleted, backed up or trashed).
    pub fn removed(&self) -> usize {
        self.deleted + self.backed_up + self.trashed
    }
}

/// How a finished run went, as seen from the cleaning screen.
#[derive(Debug, Clone)]
pub struct CleanRun {
    pub action: CleanerAction,
    pub elapsed: Duration,
    pub planned: usize,
    pub cancelled: bool,
    /// Artifacts that were removed successfully.
    pub cleaned: Vec<Artifact>,
}

/// Live scan progress: written by the worker thread, read once per frame.
#[derive(Debug)]
pub struct ScanFeed {
    pub started: std::time::Instant,
    /// Directory being read right now.
    pub current: Option<PathBuf>,
    pub dirs: usize,
    pub done: bool,
    /// Artifacts, or the message to show instead of a list.
    pub outcome: Option<Result<Vec<Artifact>, String>>,
    /// Set to true from the UI thread to abort the scan early.
    pub cancel: Arc<AtomicBool>,
}

impl Default for ScanFeed {
    fn default() -> Self {
        ScanFeed::new()
    }
}

impl ScanFeed {
    pub fn new() -> Self {
        ScanFeed {
            started: std::time::Instant::now(),
            current: None,
            dirs: 0,
            done: false,
            outcome: None,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn elapsed(&self) -> std::time::Duration {
        self.started.elapsed()
    }
}

/// What the loading screen shows: logo, stage, counter with rate, current item.
#[derive(Debug, Clone)]
pub struct LoadingFeed {
    pub started: Instant,
    pub stage: String,
    /// Unit counted in the counter line (e.g. "folders", "managers").
    pub unit: &'static str,
    pub count: usize,
    pub current: Option<String>,
}

impl LoadingFeed {
    pub fn new(stage: impl Into<String>, unit: &'static str) -> Self {
        Self {
            started: Instant::now(),
            stage: stage.into(),
            unit,
            count: 0,
            current: None,
        }
    }
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }
}

/// Live clean progress: written by the worker thread, read once per frame.
pub struct CleanFeed {
    pub started: Instant,
    pub action: CleanerAction,
    pub items: Vec<Artifact>,
    pub total_bytes: u64,
    /// Index into `items` of the artifact being removed right now.
    pub current: Option<usize>,
    /// Entry inside the current artifact that is going right now.
    pub entry: Option<PathBuf>,
    pub entry_done: usize,
    pub entry_total: usize,
    /// Last line printed by the command removing the current item.
    pub output: Option<String>,
    /// Finished artifacts in completion order, with the error when one failed.
    pub finished: Vec<(usize, Option<String>)>,
    /// Bytes of the artifacts removed so far.
    pub freed: u64,
    /// Bytes of the artifacts finished so far, failed or not (drives the gauge).
    processed: u64,
    /// Set by Esc: the worker stops before the next artifact.
    pub cancel: Arc<AtomicBool>,
    pub done: bool,
    pub outcome: Option<Result<CleanResult, String>>,
    ended: Option<Duration>,
}

impl CleanFeed {
    pub fn new(action: CleanerAction, items: Vec<Artifact>) -> Self {
        CleanFeed {
            started: Instant::now(),
            action,
            total_bytes: items.iter().map(|a| a.size).sum(),
            items,
            current: None,
            entry: None,
            entry_done: 0,
            entry_total: 0,
            output: None,
            finished: Vec::new(),
            freed: 0,
            processed: 0,
            cancel: Arc::new(AtomicBool::new(false)),
            done: false,
            outcome: None,
            ended: None,
        }
    }

    pub fn record(&mut self, event: CleanEvent<'_>) {
        match event {
            CleanEvent::Started { index, .. } => {
                self.current = Some(index);
                self.entry = None;
                self.entry_done = 0;
                self.entry_total = 0;
                self.output = None;
            }
            CleanEvent::Output(line) => self.output = Some(line.to_string()),
            CleanEvent::Entry { path, done, total } => {
                self.entry = Some(path.to_path_buf());
                self.entry_done = done;
                self.entry_total = total;
            }
            CleanEvent::Finished { index, error } => {
                let size = self.items.get(index).map_or(0, |a| a.size);
                self.processed += size;
                if error.is_none() {
                    self.freed += size;
                }
                self.finished.push((index, error.map(String::from)));
                self.current = None;
                self.entry = None;
            }
        }
    }

    pub fn finish(&mut self, outcome: Result<CleanResult, String>) {
        self.ended = Some(self.started.elapsed());
        self.outcome = Some(outcome);
        self.done = true;
    }

    pub fn elapsed(&self) -> Duration {
        self.ended.unwrap_or_else(|| self.started.elapsed())
    }

    pub fn cancel_requested(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// 0.0..=1.0 by bytes, counting the share of the current artifact whose
    /// entries are already gone, so a single huge `node_modules` still moves.
    pub fn ratio(&self) -> f64 {
        if self.total_bytes == 0 {
            if self.items.is_empty() {
                return 1.0;
            }
            return self.finished.len() as f64 / self.items.len() as f64;
        }
        let partial = match self.current {
            Some(index) if self.entry_total > 0 => {
                self.items.get(index).map_or(0.0, |a| a.size as f64)
                    * (self.entry_done as f64 / self.entry_total as f64)
            }
            _ => 0.0,
        };
        ((self.processed as f64 + partial) / self.total_bytes as f64).clamp(0.0, 1.0)
    }

    pub fn run(&self) -> CleanRun {
        CleanRun {
            action: self.action,
            elapsed: self.elapsed(),
            planned: self.items.len(),
            cancelled: self.cancel_requested() && self.finished.len() < self.items.len(),
            cleaned: self
                .finished
                .iter()
                .filter(|(_, error)| error.is_none())
                .filter_map(|(index, _)| self.items.get(*index).cloned())
                .collect(),
        }
    }
}

pub struct TuiState {
    pub kind: ListKind,
    pub dry_run: bool,
    /// Index into `kind.filters()`.
    pub filter: usize,
    pub search: String,
    /// Keys go to the search box instead of the list.
    pub search_mode: bool,
    /// Update check: `None` never asked, `Some(None)` running, then the count.
    pub updates: Option<Option<usize>>,
    /// Items the filter or search hides, with their marks. Nothing hidden is
    /// ever counted or cleaned.
    parked: Vec<(Artifact, bool)>,
    /// Items the last run moved to the trash, to put the same rows back.
    trashed: Vec<Artifact>,
    pub selected: usize,
    pub artifacts: Vec<Artifact>,
    pub selected_artifacts: Vec<bool>,
    pub input_mode: InputMode,
    pub total_selected_size: u64,
    pub table_state: TableState,
    /// Root used to shorten displayed paths.
    pub root: std::path::PathBuf,
    /// Rows that fit in the table; refreshed on every render so paging moves
    /// exactly one screenful.
    pub page_size: usize,
    /// Where the table was drawn last, so a click can find its row.
    pub table_area: Rect,
    /// What the last clean run freed, shown over the list.
    pub last_result: Option<LastResult>,
    /// Bytes freed and items removed since the TUI opened.
    pub session_freed: u64,
    pub session_cleaned: usize,
    /// A clean that could not even start (safety refusal, IO error).
    pub notice: Option<String>,
    /// Short-lived feedback line in the footer ("✓ marcado node_modules").
    pub toast: Option<(String, Color, Instant)>,
    /// Row that was just toggled; it lights up for a moment.
    pub flash: Option<(usize, Instant)>,
    /// Focused button of the confirmation dialog.
    pub confirm_choice: ConfirmChoice,
}

impl TuiState {
    pub fn new(mut artifacts: Vec<Artifact>, root: std::path::PathBuf) -> Self {
        // Always biggest first, like every other list.
        artifacts.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.path.cmp(&b.path)));
        let count = artifacts.len();
        let mut table_state = TableState::default();
        table_state.select(if count == 0 { None } else { Some(0) });
        TuiState {
            kind: ListKind::Artifacts,
            dry_run: false,
            filter: 0,
            search: String::new(),
            search_mode: false,
            updates: None,
            parked: Vec::new(),
            trashed: Vec::new(),
            selected: 0,
            artifacts,
            selected_artifacts: vec![false; count],
            input_mode: InputMode::Normal,
            total_selected_size: 0,
            table_state,
            root,
            page_size: 10,
            table_area: Rect::default(),
            last_result: None,
            session_freed: 0,
            session_cleaned: 0,
            notice: None,
            toast: None,
            flash: None,
            confirm_choice: ConfirmChoice::Clean,
        }
    }

    pub fn for_context(artifacts: Vec<Artifact>, ctx: &CleanContext) -> Self {
        TuiState {
            kind: ctx.kind,
            dry_run: ctx.dry_run,
            ..TuiState::new(artifacts, ctx.root.clone())
        }
    }

    /// Next view of `F`, then show what matches.
    pub fn cycle_filter(&mut self) {
        let filters = self.kind.filters();
        if !filters.is_empty() {
            self.filter = (self.filter + 1) % filters.len();
            self.refilter();
        }
    }

    /// Re-split the items into listed and parked after a filter/search change.
    pub fn refilter(&mut self) {
        let mut all: Vec<(Artifact, bool)> = std::mem::take(&mut self.artifacts)
            .into_iter()
            .zip(std::mem::take(&mut self.selected_artifacts))
            .chain(std::mem::take(&mut self.parked))
            .collect();
        all.sort_by(|(a, _), (b, _)| b.size.cmp(&a.size).then_with(|| a.path.cmp(&b.path)));

        let query = self.search.to_lowercase();
        let filter = self.kind.filters().get(self.filter);
        let (listed, parked): (Vec<_>, Vec<_>) = all.into_iter().partition(|(item, _)| {
            filter.is_none_or(|(_, matches)| matches(item))
                && item.name.to_lowercase().contains(&query)
        });
        self.parked = parked;
        (self.artifacts, self.selected_artifacts) = listed.into_iter().unzip();
        self.selected = 0;
        self.flash = None;
        self.table_state
            .select((!self.artifacts.is_empty()).then_some(0));
        self.update_total_size();
    }

    /// Mark exactly the duplicated items.
    pub fn select_duplicates(&mut self) {
        self.selected_artifacts = self.artifacts.iter().map(|a| !a.is_safe).collect();
        self.update_total_size();
        let count = self.selected_count();
        self.show_toast(format!("✓ {count} duplicates selected"), Color::Green);
    }

    /// Show the newer versions next to the installed ones.
    pub fn apply_updates(&mut self, updates: &HashMap<PathBuf, String>) {
        let mut count = 0;
        let parked = self.parked.iter_mut().map(|(item, _)| item);
        for item in self.artifacts.iter_mut().chain(parked) {
            if let Some(version) = updates.get(&item.path) {
                let shown = item.project.display().to_string();
                let installed = shown.split(" → ").next().unwrap_or_default();
                item.project = PathBuf::from(format!("{installed} → {version}"));
                count += 1;
            }
        }
        self.updates = Some(Some(count));
    }

    /// Everything selected can go to the trash.
    pub fn can_trash(&self) -> bool {
        self.get_selected_artifacts()
            .iter()
            .all(|item| self.kind.can_trash(item))
    }

    pub fn show_toast(&mut self, text: impl Into<String>, color: Color) {
        self.toast = Some((text.into(), color, Instant::now()));
    }

    /// Something on screen is moving: the loop redraws faster while it lasts.
    pub fn animating(&self) -> bool {
        self.input_mode == InputMode::Cleaning
            || self.flash.is_some_and(|(_, at)| at.elapsed() < FLASH)
            || self
                .toast
                .as_ref()
                .is_some_and(|(_, _, at)| at.elapsed() < TOAST)
    }

    pub fn select_all(&mut self) {
        self.selected_artifacts.iter_mut().for_each(|s| *s = true);
        self.update_total_size();
        if !self.artifacts.is_empty() {
            self.show_toast(
                format!(
                    "✓ all {} selected · {}",
                    self.artifacts.len(),
                    bytes(self.total_selected_size)
                ),
                Color::Green,
            );
        }
    }

    pub fn deselect_all(&mut self) {
        let had = self.selected_count();
        self.selected_artifacts.iter_mut().for_each(|s| *s = false);
        self.total_selected_size = 0;
        if had > 0 {
            self.show_toast(format!("○ {had} deselected"), Color::Yellow);
        }
    }

    pub fn invert_selection(&mut self) {
        self.selected_artifacts.iter_mut().for_each(|s| *s = !*s);
        self.update_total_size();
        self.show_toast(
            format!(
                "⇄ selection inverted · {} selected · {}",
                self.selected_count(),
                bytes(self.total_selected_size)
            ),
            Color::Cyan,
        );
    }

    pub fn toggle_selected(&mut self) {
        if self.selected < self.selected_artifacts.len() {
            let marked = !self.selected_artifacts[self.selected];
            self.selected_artifacts[self.selected] = marked;
            self.update_total_size();
            self.flash = Some((self.selected, Instant::now()));

            let artifact = &self.artifacts[self.selected];
            let text = format!(
                "{} {} · {} — {}",
                if marked {
                    "✓ selected"
                } else {
                    "○ deselected"
                },
                artifact.name,
                artifact.size_string(),
                location(artifact, &self.root)
            );
            self.show_toast(text, if marked { Color::Green } else { Color::Yellow });
        }
    }

    /// Mouse click on a table row: move the cursor there and toggle it.
    pub fn click(&mut self, column: u16, row: u16) {
        let area = self.table_area;
        // Border + header above the first row, border below the last one.
        let first_row = area.y + 2;
        let inside = column > area.x
            && column < area.x + area.width.saturating_sub(1)
            && row >= first_row
            && row < area.y + area.height.saturating_sub(1);
        if !inside {
            return;
        }
        let index = self.table_state.offset() + usize::from(row - first_row);
        if index < self.artifacts.len() {
            self.selected = index;
            self.sync_selection();
            self.toggle_selected();
        }
    }

    pub fn selected_count(&self) -> usize {
        self.selected_artifacts.iter().filter(|s| **s).count()
    }

    /// How many of the selected artifacts are heuristic matches (`bin`, `out`,
    /// `Library`, ...) that may hold hand-written work instead of build output.
    pub fn selected_unsafe_count(&self) -> usize {
        self.artifacts
            .iter()
            .enumerate()
            .filter(|(i, _)| self.selected_artifacts.get(*i).copied().unwrap_or(false))
            .filter(|(_, artifact)| !artifact.is_safe)
            .count()
    }

    /// Number of distinct projects in the current list.
    pub fn project_count(&self) -> usize {
        self.distinct_groups(self.artifacts.iter())
    }

    /// Number of distinct projects among the selected artifacts.
    pub fn selected_project_count(&self) -> usize {
        self.distinct_groups(
            self.artifacts
                .iter()
                .enumerate()
                .filter(|(i, _)| self.selected_artifacts.get(*i).copied().unwrap_or(false))
                .map(|(_, a)| a),
        )
    }

    /// Distinct projects, or tools / managers / types on the other screens.
    fn distinct_groups<'a>(&self, artifacts: impl Iterator<Item = &'a Artifact>) -> usize {
        let mut projects: Vec<&Path> = artifacts
            .map(|a| match self.kind {
                ListKind::Artifacts => a.project.as_path(),
                _ => Path::new(&a.pattern_name),
            })
            .collect();
        projects.sort();
        projects.dedup();
        projects.len()
    }

    fn update_total_size(&mut self) {
        self.total_selected_size = self
            .artifacts
            .iter()
            .enumerate()
            .filter(|(i, _)| self.selected_artifacts.get(*i).copied().unwrap_or(false))
            .map(|(_, a)| a.size)
            .sum();
    }

    fn sync_selection(&mut self) {
        self.table_state.select(Some(self.selected));
    }

    pub fn move_up(&mut self) {
        if self.selected > 0 {
            self.selected -= 1;
            self.sync_selection();
        }
    }

    pub fn move_down(&mut self) {
        if self.selected < self.artifacts.len().saturating_sub(1) {
            self.selected += 1;
            self.sync_selection();
        }
    }

    /// One screenful up/down: PgUp/PgDn and the mouse wheel.
    pub fn move_page(&mut self, down: bool) {
        let last = self.artifacts.len().saturating_sub(1);
        let step = self.page_size.max(1);
        self.selected = if down {
            (self.selected + step).min(last)
        } else {
            self.selected.saturating_sub(step)
        };
        self.sync_selection();
    }

    pub fn move_to_first(&mut self) {
        self.selected = 0;
        self.sync_selection();
    }

    pub fn move_to_last(&mut self) {
        self.selected = self.artifacts.len().saturating_sub(1);
        self.sync_selection();
    }

    pub fn get_selected_artifacts(&self) -> Vec<Artifact> {
        self.artifacts
            .iter()
            .enumerate()
            .filter(|(i, _)| self.selected_artifacts.get(*i).copied().unwrap_or(false))
            .map(|(_, a)| a.clone())
            .collect()
    }

    /// Drop whatever is gone (no longer on disk, or uninstalled) and clear the marks: the run is over,
    /// and leaving everything marked makes the whole list look deleted (and
    /// Enter would clean it again).
    pub fn prune_missing(&mut self, cleaned: &[Artifact]) {
        if self.kind.on_disk() {
            self.artifacts.retain(|artifact| artifact.path.exists());
        } else if !self.dry_run {
            self.artifacts
                .retain(|artifact| !cleaned.iter().any(|gone| gone.path == artifact.path));
        }
        let count = self.artifacts.len();
        self.selected_artifacts = vec![false; count];
        self.selected = self.selected.min(count.saturating_sub(1));
        if count == 0 {
            self.table_state.select(None);
        } else {
            self.sync_selection();
        }
        self.total_selected_size = 0;
        self.flash = None;
    }

    /// Fold a finished clean run back into the screen: whatever is still on
    /// disk failed, so it stays listed for a retry, and the freed total
    /// accumulates for the rest of the session.
    pub fn apply_clean_result(&mut self, result: &CleanResult, run: CleanRun) {
        self.prune_missing(&run.cleaned);
        if !self.dry_run {
            self.session_freed += result.total_size_freed;
            self.session_cleaned += result.deleted + result.backed_up;
        }
        self.notice = None;
        self.toast = None;

        let mut breakdown: Vec<(String, usize, u64)> = Vec::new();
        for artifact in &run.cleaned {
            // Packages all have different names: group them by manager / type.
            let label = if self.kind.on_disk() {
                &artifact.name
            } else {
                &artifact.pattern_name
            };
            match breakdown.iter_mut().find(|(name, _, _)| name == label) {
                Some((_, count, size)) => {
                    *count += 1;
                    *size += artifact.size;
                }
                None => breakdown.push((label.clone(), 1, artifact.size)),
            }
        }
        breakdown.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));

        let largest = run.cleaned.iter().max_by_key(|a| a.size).map(|a| {
            let shown = if self.kind.on_disk() {
                a.relative_to(&self.root).display().to_string()
            } else {
                a.name.clone()
            };
            (shown, a.size)
        });

        self.last_result = Some(LastResult {
            action: run.action,
            deleted: result.deleted,
            backed_up: result.backed_up,
            failed: result.failed,
            freed: result.total_size_freed,
            trashed: result.trashed,
            errors: result.errors.clone(),
            elapsed: run.elapsed,
            planned: run.planned,
            cancelled: run.cancelled,
            projects: self.distinct_groups(run.cleaned.iter()),
            breakdown,
            largest,
        });
        if run.action == CleanerAction::Trash {
            self.trashed = run.cleaned;
        }
        self.input_mode = InputMode::Summary;
    }

    /// After an undo (`U`): the restored items go back into the list and the
    /// session totals give back what they had taken.
    pub fn apply_undo(&mut self, restored: &[(PathBuf, u64)]) {
        let freed: u64 = restored.iter().map(|(_, size)| size).sum();

        for (path, size) in restored {
            if let Some(row) = self.trashed.iter().position(|a| a.path == *path) {
                self.artifacts.push(self.trashed.swap_remove(row));
                continue;
            }
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("item")
                .to_string();
            self.artifacts.push(Artifact {
                path: path.clone(),
                size: *size,
                pattern_name: name.clone(),
                name,
                modified: None,
                is_safe: true,
                project: path.parent().unwrap_or(path.as_path()).to_path_buf(),
            });
        }

        self.artifacts
            .sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.path.cmp(&b.path)));
        self.selected_artifacts = vec![false; self.artifacts.len()];
        self.selected = self.selected.min(self.artifacts.len().saturating_sub(1));
        if self.artifacts.is_empty() {
            self.table_state.select(None);
        } else {
            self.sync_selection();
        }
        self.total_selected_size = 0;
        self.session_freed = self.session_freed.saturating_sub(freed);
        self.session_cleaned = self.session_cleaned.saturating_sub(restored.len());
        self.last_result = None;
        self.show_toast(
            format!("↩ {} item(s) restored · {}", restored.len(), bytes(freed)),
            Color::Cyan,
        );
        self.input_mode = InputMode::Normal;
    }
}

/// Six-line logo; a narrow terminal gets the plain word instead.
const LOGO: [&str; 6] = [
    r" ██╗  ██╗██╗     ███████╗ █████╗ ███╗   ██╗",
    r" ██║ ██╔╝██║     ██╔════╝██╔══██╗████╗  ██║",
    r" █████╔╝ ██║     █████╗  ███████║██╔██╗ ██║",
    r" ██╔═██╗ ██║     ██╔══╝  ██╔══██║██║╚██╗██║",
    r" ██║  ██╗███████╗███████╗██║  ██║██║ ╚████║",
    r" ╚═╝  ╚═╝╚══════╝╚══════╝╚═╝  ╚═╝╚═╝  ╚═══╝",
];

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub struct Tui;

impl Tui {
    /// Reusable table renderer shared by every list screen, in the artifact
    /// pattern: dark border, cyan header, ▶ cursor.
    #[allow(clippy::too_many_arguments)]
    pub fn render_table(
        f: &mut Frame,
        area: Rect,
        state: &mut TableState,
        header: Row<'static>,
        rows: Vec<Row<'static>>,
        widths: &[Constraint],
        header_color: Color,
        title: Option<Line<'static>>,
    ) {
        let header = header
            .style(
                Style::default()
                    .fg(header_color)
                    .add_modifier(Modifier::BOLD),
            )
            .height(1);
        let mut block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray));
        if let Some(t) = title {
            block = block.title(t);
        }
        let table = Table::new(rows, widths)
            .header(header)
            .block(block)
            .highlight_style(
                Style::default()
                    .bg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▶ ");
        f.render_stateful_widget(table, area, state);
    }

    /// Pattern title: ` klean ` badge + counts, as on the artifact screen.
    pub fn pattern_title(summary: String) -> Line<'static> {
        Line::from(vec![
            Span::styled(
                " klean ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(" {summary} ")),
        ])
    }

    /// Loading screen in the artifact pattern: logo, stage, counter with
    /// rate and elapsed clock, current item, Esc/Q.
    pub fn render_loading(f: &mut Frame, feed: &LoadingFeed) {
        let area = f.area();
        let elapsed = feed.elapsed();
        let frame = spinner(elapsed);
        let mut lines: Vec<Line> = Vec::new();
        if area.width >= 50 && area.height >= 14 {
            lines.extend(
                LOGO.iter()
                    .map(|line| Line::from(Span::styled(*line, Style::default().fg(Color::Cyan)))),
            );
            lines.push(Line::from(""));
        } else {
            lines.push(Line::from(Span::styled(
                "klean",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(""));
        }
        lines.push(Line::from(vec![
            Span::styled(format!("{frame} "), Style::default().fg(Color::Cyan)),
            Span::raw(feed.stage.clone()),
        ]));
        let seconds = elapsed.as_secs_f32();
        let rate = if seconds >= 0.5 && feed.count > 3 {
            format!(" · {:.0} {}/s", feed.count as f32 / seconds, feed.unit)
        } else {
            String::new()
        };
        lines.push(Line::from(Span::styled(
            format!("{} {}{rate} · {}", feed.count, feed.unit, clock(elapsed)),
            Style::default().fg(Color::DarkGray),
        )));
        lines.push(Line::from(""));
        if let Some(current) = &feed.current {
            lines.push(Line::from(Span::styled(
                truncate_middle(current, area.width.saturating_sub(8) as usize),
                Style::default().fg(Color::Gray),
            )));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Esc — back to menu  ·  Q — quit",
            Style::default().fg(Color::DarkGray),
        )));
        let rect = centered_rect(
            area,
            64.min(area.width.saturating_sub(2)).max(20),
            (lines.len() as u16 + 2).min(area.height),
        );
        f.render_widget(Clear, rect);
        f.render_widget(Paragraph::new(lines).alignment(Alignment::Center), rect);
    }

    pub fn render_scanning(f: &mut Frame, feed: &ScanFeed, root: &Path, kind: ListKind) {
        let (stage, unit) = kind.loading();
        let current = feed
            .current
            .as_ref()
            .map(|c| c.strip_prefix(root).unwrap_or(c).display().to_string());
        let loading = LoadingFeed {
            started: feed.started,
            stage: stage.to_string(),
            unit,
            count: feed.dirs,
            current,
        };
        Self::render_loading(f, &loading);
    }

    pub fn render_list(f: &mut Frame, state: &mut TuiState) {
        let unsafe_selected = state.selected_unsafe_count();
        let toast = state
            .toast
            .as_ref()
            .filter(|(_, _, at)| at.elapsed() < TOAST)
            .cloned();

        let view = view_line(state);

        // The footer gains a line per extra message (toast, session, notice).
        let extra_lines = usize::from(toast.is_some())
            + usize::from(view.is_some())
            + usize::from(state.session_cleaned > 0)
            + usize::from(state.notice.is_some())
            + usize::from(unsafe_selected > 0);
        let footer_height = (4 + extra_lines) as u16;

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .margin(1)
            .constraints([Constraint::Min(3), Constraint::Length(footer_height)])
            .split(f.area());
        state.table_area = chunks[0];

        // Borders (2) + header (1) are not rows: keep the offset inside the rows
        // that are really visible, so paging lands on whole screens and the
        // highlight never hides behind the footer.
        let visible = usize::from(chunks[0].height.saturating_sub(3)).max(1);
        state.page_size = visible;
        if state.artifacts.len() > visible {
            let offset = state.table_state.offset_mut();
            if state.selected < *offset {
                *offset = state.selected;
            } else if state.selected >= *offset + visible {
                *offset = state.selected + 1 - visible;
            }
        }

        let bold = Style::default().add_modifier(Modifier::BOLD);
        let (name_header, location_header) = state.kind.headers();
        let header = Row::new(vec![
            Cell::from(" "),
            Cell::from(name_header).style(bold),
            Cell::from(Line::from("SIZE").alignment(Alignment::Right)).style(bold),
            Cell::from(""),
            Cell::from(location_header).style(bold),
        ])
        .style(Style::default().fg(Color::Cyan))
        .height(1);

        let largest = state.artifacts.iter().map(|a| a.size).max().unwrap_or(0);
        let flash = state.flash.filter(|(_, at)| at.elapsed() < FLASH);

        let rows: Vec<Row> = state
            .artifacts
            .iter()
            .enumerate()
            .map(|(i, artifact)| {
                let is_selected = state.selected_artifacts.get(i).copied().unwrap_or(false);
                let flashing = flash.is_some_and(|(row, _)| row == i);

                let style = match (flashing, is_selected) {
                    (true, true) => Style::default()
                        .bg(Color::Green)
                        .fg(Color::Black)
                        .add_modifier(Modifier::BOLD),
                    (true, false) => Style::default().bg(Color::Yellow).fg(Color::Black),
                    (false, true) => Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                    (false, false) => Style::default(),
                };
                let bar_style = if flashing {
                    style
                } else if is_selected {
                    Style::default().fg(Color::Green)
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                let fraction = if largest == 0 {
                    0.0
                } else {
                    artifact.size as f64 / largest as f64
                };

                Row::new(vec![
                    Cell::from(if is_selected { "●" } else { "○" }),
                    Cell::from(if artifact.is_safe || state.kind == ListKind::Artifacts {
                        artifact.name.clone()
                    } else {
                        format!("⚠ {}", artifact.name)
                    }),
                    Cell::from(Line::from(size_label(artifact)).alignment(Alignment::Right)),
                    Cell::from(Span::styled(size_bar(fraction, 8), bar_style)),
                    Cell::from(location(artifact, &state.root)),
                ])
                .style(style)
            })
            .collect();

        let total: u64 = state.artifacts.iter().map(|a| a.size).sum();
        let title = Line::from(vec![
            Span::styled(
                " klean ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!(
                " {} {} · {} {}s · {} ",
                state.artifacts.len(),
                state.kind.noun(),
                state.project_count(),
                state.kind.group(),
                bytes(total)
            )),
        ]);

        let table = Table::new(
            rows,
            [
                Constraint::Length(1),
                Constraint::Min(16),
                Constraint::Length(11),
                Constraint::Length(8),
                Constraint::Min(20),
            ],
        )
        .header(header)
        .block(
            Block::default()
                .title(title)
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray)),
        )
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");

        f.render_stateful_widget(table, chunks[0], &mut state.table_state);

        if state.artifacts.is_empty() {
            let inner = Block::default().borders(Borders::ALL).inner(chunks[0]);
            f.render_widget(Clear, inner);
            f.render_widget(
                Paragraph::new(if state.parked.is_empty() {
                    "✨ nothing left to clean — Q to quit"
                } else {
                    "no match — change the filter (F) or the search (/)"
                })
                .alignment(Alignment::Center)
                .style(Style::default().fg(Color::Green)),
                inner,
            );
        }

        let keys = [
            ("↑↓", "move"),
            ("Space", "mark"),
            ("A", "all"),
            ("I", "invert"),
            ("D", "none"),
            ("Enter", "clean"),
            ("Q", "quit"),
            ("Esc", "menu"),
        ];
        let mut status_text = vec![Line::from(
            keys.into_iter()
                .flat_map(|(key, label)| key_hint(key, label))
                .collect::<Vec<_>>(),
        )];

        let count = state.selected_count();
        status_text.push(if count == 0 {
            Line::from(Span::styled(
                "○ nothing selected — Space marks the row, A marks all, click also selects",
                Style::default().fg(Color::DarkGray),
            ))
        } else {
            let fraction = if total == 0 {
                0.0
            } else {
                state.total_selected_size as f64 / total as f64
            };
            Line::from(vec![
                Span::styled(
                    format!(
                        "● {count} selected in {} {}(s) · {} ",
                        state.selected_project_count(),
                        state.kind.group(),
                        bytes(state.total_selected_size)
                    ),
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("of {} ", bytes(total)),
                    Style::default().fg(Color::DarkGray),
                ),
                Span::styled(size_bar(fraction, 12), Style::default().fg(Color::Green)),
                Span::styled(
                    format!(" {:.0}%", fraction * 100.0),
                    Style::default().fg(Color::DarkGray),
                ),
            ])
        });

        status_text.extend(view);

        if let Some((text, color, _)) = toast {
            status_text.push(Line::from(Span::styled(text, Style::default().fg(color))));
        }

        if state.session_cleaned > 0 {
            status_text.push(Line::from(Span::styled(
                format!(
                    "✓ {} freed this session ({} items)",
                    bytes(state.session_freed),
                    state.session_cleaned
                ),
                Style::default().fg(Color::Green),
            )));
        }

        if unsafe_selected > 0 {
            status_text.push(Line::from(Span::styled(
                format!("⚠ {unsafe_selected} selected {}", state.kind.caution()),
                Style::default().fg(Color::Yellow),
            )));
        }

        if let Some(notice) = &state.notice {
            status_text.push(Line::from(Span::styled(
                notice.clone(),
                Style::default().fg(Color::Red),
            )));
        }

        let status = Paragraph::new(status_text)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::DarkGray)),
            )
            .alignment(Alignment::Left);

        f.render_widget(status, chunks[1]);
    }

    /// The question before anything is touched: what goes, how much, and three
    /// buttons whose focus changes the headline so the choice reads clearly.
    pub fn render_confirmation(f: &mut Frame, state: &TuiState, backup: bool) {
        let area = f.area();
        let width = 74.min(area.width.saturating_sub(2)).max(24);
        let inner_width = usize::from(width.saturating_sub(4));
        let choice = state.confirm_choice;
        let count = state.selected_count();
        let projects = state.selected_project_count();
        let unsafe_selected = state.selected_unsafe_count();
        let group = state.kind.group();
        let can_trash = state.can_trash();

        let (headline, accent) = match choice {
            ConfirmChoice::Clean if backup => (
                format!("Move {count} item(s) from {projects} {group}(s) to backup?"),
                Color::Yellow,
            ),
            ConfirmChoice::Clean if state.dry_run => (
                format!("Dry run: simulate removing {count} item(s)?"),
                Color::Cyan,
            ),
            ConfirmChoice::Clean => (
                format!("Permanently delete {count} item(s) from {projects} {group}(s)?"),
                Color::Red,
            ),
            ConfirmChoice::Trash => (
                format!("Move {count} item(s) to trash? (U to undo)"),
                Color::Cyan,
            ),
            ConfirmChoice::Cancel => (
                "Go back to the list without touching anything".to_string(),
                Color::Gray,
            ),
        };

        let mut lines = vec![
            Line::from(""),
            Line::from(Span::styled(
                headline,
                Style::default().add_modifier(Modifier::BOLD),
            ))
            .alignment(Alignment::Center),
            Line::from(Span::styled(
                bytes(state.total_selected_size),
                Style::default().fg(accent).add_modifier(Modifier::BOLD),
            ))
            .alignment(Alignment::Center),
            Line::from(""),
        ];

        // Biggest first, as many as fit; the rest is folded into one line.
        let mut selected = state.get_selected_artifacts();
        selected.sort_by_key(|a| std::cmp::Reverse(a.size));
        let room = usize::from(area.height.saturating_sub(16)).clamp(1, 6);
        for artifact in selected.iter().take(room) {
            lines.push(item_line(
                "●",
                Color::Green,
                artifact,
                &state.root,
                inner_width,
                None,
            ));
        }
        if selected.len() > room {
            let rest: u64 = selected.iter().skip(room).map(|a| a.size).sum();
            lines.push(Line::from(Span::styled(
                format!("  … and {} more · {}", selected.len() - room, bytes(rest)),
                Style::default().fg(Color::DarkGray),
            )));
        }

        if unsafe_selected > 0 {
            lines.push(Line::from(""));
            lines.push(
                Line::from(Span::styled(
                    truncate_middle(
                        &format!("⚠ {unsafe_selected} {}", state.kind.caution()),
                        inner_width,
                    ),
                    Style::default().fg(Color::Yellow),
                ))
                .alignment(Alignment::Center),
            );
        }

        lines.push(Line::from(""));
        let buttons: Vec<Span> = ConfirmChoice::ALL
            .iter()
            .filter(|button| can_trash || **button != ConfirmChoice::Trash)
            .flat_map(|button| {
                let (key, label, color) = match button {
                    ConfirmChoice::Clean if backup => ("Y", "Backup", Color::Yellow),
                    ConfirmChoice::Clean => ("Y", "Delete", Color::Red),
                    ConfirmChoice::Trash => ("T", "Trash", Color::Cyan),
                    ConfirmChoice::Cancel => ("N", "Cancel", Color::Gray),
                };
                let span = if *button == choice {
                    Span::styled(
                        format!(" ▸ {label} ({key}) "),
                        Style::default()
                            .bg(color)
                            .fg(Color::Black)
                            .add_modifier(Modifier::BOLD),
                    )
                } else {
                    Span::styled(format!("   {label} ({key}) "), Style::default().fg(color))
                };
                [span, Span::raw("  ")]
            })
            .collect();
        lines.push(Line::from(buttons).alignment(Alignment::Center));
        lines.push(
            Line::from(Span::styled(
                "←→ choose · Enter confirm · Esc cancel",
                Style::default().fg(Color::DarkGray),
            ))
            .alignment(Alignment::Center),
        );

        fit_lines(&mut lines, area.height, 2);
        let height = (lines.len() as u16 + 3)
            .min(area.height.saturating_sub(2))
            .max(5);
        let dialog_area = centered_rect(area, width, height);
        let dialog = Paragraph::new(lines).block(
            Block::default()
                .title(Span::styled(
                    " Confirm cleanup ",
                    Style::default().fg(accent).add_modifier(Modifier::BOLD),
                ))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(accent)),
        );

        // Clear the area behind the dialog so the table does not bleed through.
        f.render_widget(Clear, dialog_area);
        f.render_widget(dialog, dialog_area);
    }

    /// Live view of a running clean: gauge, the artifact and entry going right
    /// now, and a log of what is already gone.
    pub fn render_cleaning(f: &mut Frame, feed: &CleanFeed, root: &Path) {
        let area = f.area();
        let width = 78.min(area.width.saturating_sub(2)).max(24);
        let height = 22.min(area.height.saturating_sub(2)).max(12);
        let dialog_area = centered_rect(area, width, height);
        let inner_width = usize::from(width.saturating_sub(4));
        let elapsed = feed.elapsed();

        let (title, accent) = match feed.action {
            CleanerAction::Delete => ("Deleting", Color::Red),
            CleanerAction::Trash => ("Moving to trash", Color::Cyan),
            CleanerAction::Backup => ("Moving to backup", Color::Yellow),
        };
        let block = Block::default()
            .title(Span::styled(
                format!(" {} {title} ", spinner(elapsed)),
                Style::default().fg(accent).add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(accent));
        let inner = block.inner(dialog_area);
        f.render_widget(Clear, dialog_area);
        f.render_widget(block, dialog_area);

        let parts = Layout::default()
            .direction(Direction::Vertical)
            .horizontal_margin(1)
            .constraints([
                Constraint::Length(2), // badge + scope
                Constraint::Length(1), // gauge
                Constraint::Length(2), // numbers
                Constraint::Length(3), // current item
                Constraint::Min(1),    // log
                Constraint::Length(1), // hint
            ])
            .split(inner);

        let mut header = Vec::new();
        if feed.started.elapsed() < CONFIRMED_BADGE {
            header.push(Span::styled(
                " ✓ CONFIRMED ",
                Style::default()
                    .bg(Color::Green)
                    .fg(Color::Black)
                    .add_modifier(Modifier::BOLD),
            ));
            header.push(Span::raw("  "));
        }
        header.push(Span::raw(format!(
            "{} item(s) · {}",
            feed.items.len(),
            bytes(feed.total_bytes)
        )));
        f.render_widget(Paragraph::new(Line::from(header)), parts[0]);

        let ratio = feed.ratio();
        f.render_widget(
            Gauge::default()
                .gauge_style(Style::default().fg(accent))
                .use_unicode(true)
                .ratio(ratio)
                .label(Span::styled(
                    format!("{:.0}%", ratio * 100.0),
                    Style::default().add_modifier(Modifier::BOLD),
                )),
            parts[1],
        );

        let seconds = elapsed.as_secs_f64();
        let rate = if seconds >= 0.5 && feed.freed > 0 {
            format!(" · {}/s", bytes((feed.freed as f64 / seconds) as u64))
        } else {
            String::new()
        };
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(
                    "{} of {} items · {} of {} · {}{rate}",
                    feed.finished.len(),
                    feed.items.len(),
                    bytes(feed.freed),
                    bytes(feed.total_bytes),
                    clock(elapsed)
                ),
                Style::default().fg(Color::Gray),
            ))),
            parts[2],
        );

        let mut current = Vec::new();
        if let Some(artifact) = feed.current.and_then(|index| feed.items.get(index)) {
            current.push(item_line(
                spinner(elapsed),
                accent,
                artifact,
                root,
                inner_width,
                None,
            ));
            if let Some(entry) = &feed.entry {
                let shown = entry.strip_prefix(&artifact.path).unwrap_or(entry);
                current.push(Line::from(vec![
                    Span::styled("  └ ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        truncate_middle(
                            &shown.display().to_string(),
                            inner_width.saturating_sub(20),
                        ),
                        Style::default().fg(Color::Gray),
                    ),
                    Span::styled(
                        format!("  {}/{}", feed.entry_done + 1, feed.entry_total),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]));
            } else if let Some(output) = &feed.output {
                current.push(Line::from(vec![
                    Span::styled("  └ ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        truncate_middle(output, inner_width.saturating_sub(4)),
                        Style::default().fg(Color::Gray),
                    ),
                ]));
            }
        } else if !feed.done {
            current.push(Line::from(Span::styled(
                format!("{} preparing…", spinner(elapsed)),
                Style::default().fg(Color::DarkGray),
            )));
        }
        f.render_widget(Paragraph::new(current), parts[3]);

        // Newest at the bottom; only what fits.
        let room = usize::from(parts[4].height);
        let log: Vec<Line> = feed
            .finished
            .iter()
            .skip(feed.finished.len().saturating_sub(room))
            .filter_map(|(index, error)| {
                let artifact = feed.items.get(*index)?;
                Some(match error {
                    None => item_line("✓", Color::Green, artifact, root, inner_width, None),
                    Some(error) => {
                        item_line("✗", Color::Red, artifact, root, inner_width, Some(error))
                    }
                })
            })
            .collect();
        f.render_widget(Paragraph::new(log), parts[4]);

        let hint = if feed.cancel_requested() {
            Span::styled(
                "⏸ stopping after current item…",
                Style::default().fg(Color::Yellow),
            )
        } else {
            Span::styled(
                "Esc stops after the current item (no item left half-done)",
                Style::default().fg(Color::DarkGray),
            )
        };
        f.render_widget(Paragraph::new(Line::from(hint)), parts[5]);
    }

    /// What the run just did, on screen until the user presses a key.
    pub fn render_summary(f: &mut Frame, state: &TuiState) {
        let Some(result) = &state.last_result else {
            return;
        };

        let area = f.area();
        let width = 70.min(area.width.saturating_sub(2)).max(24);
        let inner_width = usize::from(width.saturating_sub(4));
        let removed = result.removed();

        let (icon, headline, accent) = if state.dry_run {
            (
                "✓",
                "Dry run — nothing was removed".to_string(),
                Color::Cyan,
            )
        } else if result.cancelled {
            ("⏸", "Cleanup interrupted".to_string(), Color::Yellow)
        } else if removed == 0 && result.failed > 0 {
            ("✗", "Nothing removed".to_string(), Color::Red)
        } else if result.failed > 0 {
            (
                "✓",
                format!("Completed with {} failure(s)", result.failed),
                Color::Yellow,
            )
        } else {
            ("✓", "Cleanup complete".to_string(), Color::Green)
        };

        let verb = match result.action {
            _ if state.dry_run => "would be freed",
            CleanerAction::Delete => "freed",
            CleanerAction::Trash => "moved to trash (U to undo)",
            CleanerAction::Backup => "moved to backup",
        };

        let mut scope = format!(
            "in {} · {} item(s) · {} {}(s)",
            human_duration(result.elapsed),
            removed,
            result.projects,
            state.kind.group()
        );
        if result.cancelled {
            scope.push_str(&format!(
                " · {} of {} done",
                removed + result.failed,
                result.planned
            ));
        }

        let mut lines = vec![
            Line::from(""),
            Line::from(Span::styled(
                format!("{icon} {headline}"),
                Style::default().fg(accent).add_modifier(Modifier::BOLD),
            ))
            .alignment(Alignment::Center),
            Line::from(""),
            Line::from(vec![
                Span::styled(
                    format!(" {} ", bytes(result.freed)),
                    Style::default()
                        .bg(accent)
                        .fg(Color::Black)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!(" {verb}"), Style::default().fg(accent)),
            ])
            .alignment(Alignment::Center),
            Line::from(Span::styled(scope, Style::default().fg(Color::Gray)))
                .alignment(Alignment::Center),
        ];

        if !result.breakdown.is_empty() {
            lines.push(Line::from(""));
            let name_width = result
                .breakdown
                .iter()
                .map(|(name, _, _)| name.chars().count())
                .max()
                .unwrap_or(0)
                .min(24);
            let biggest = result.breakdown.first().map_or(0, |(_, _, size)| *size);
            // name, ×count, size, bar: one block, centered as a whole.
            let block_width = name_width + 2 + 5 + 11 + 2 + 14;
            let pad = " ".repeat(inner_width.saturating_sub(block_width) / 2);
            for (name, count, size) in result.breakdown.iter().take(6) {
                let fraction = if biggest == 0 {
                    0.0
                } else {
                    *size as f64 / biggest as f64
                };
                lines.push(Line::from(vec![
                    Span::raw(pad.clone()),
                    Span::styled(
                        format!("{:<name_width$}  ", truncate_middle(name, name_width)),
                        Style::default().add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!("×{count:<4}"), Style::default().fg(Color::Gray)),
                    Span::raw(format!("{:>11}  ", bytes(*size))),
                    Span::styled(size_bar(fraction, 14), Style::default().fg(accent)),
                ]));
            }
            if result.breakdown.len() > 6 {
                lines.push(
                    Line::from(Span::styled(
                        format!("… and {} more type(s)", result.breakdown.len() - 6),
                        Style::default().fg(Color::DarkGray),
                    ))
                    .alignment(Alignment::Center),
                );
            }
        }

        lines.push(Line::from(""));
        if let Some((path, size)) = &result.largest {
            lines.push(
                Line::from(vec![
                    Span::styled("largest: ", Style::default().fg(Color::DarkGray)),
                    Span::raw(truncate_middle(path, inner_width.saturating_sub(22))),
                    Span::styled(
                        format!(" · {}", bytes(*size)),
                        Style::default().fg(Color::Gray),
                    ),
                ])
                .alignment(Alignment::Center),
            );
        }

        if result.failed > 0 {
            lines.push(
                Line::from(Span::styled(
                    format!(
                        "✗ {} failure(s) — still in the list to retry",
                        result.failed
                    ),
                    Style::default().fg(Color::Red),
                ))
                .alignment(Alignment::Center),
            );
            for error in result.errors.iter().take(2) {
                lines.push(
                    Line::from(Span::styled(
                        truncate_middle(error, inner_width),
                        Style::default().fg(Color::Red),
                    ))
                    .alignment(Alignment::Center),
                );
            }
        }

        lines.push(
            Line::from(Span::styled(
                format!("session total: {}", bytes(state.session_freed)),
                Style::default().fg(Color::Gray),
            ))
            .alignment(Alignment::Center),
        );

        lines.push(Line::from(""));
        let mut keys = key_hint("Enter", "back to list");
        if result.trashed > 0 {
            keys.extend(key_hint(
                "U",
                &format!("undo ({} restored)", result.trashed),
            ));
        }
        keys.extend(key_hint("Q", "quit"));
        lines.push(Line::from(keys).alignment(Alignment::Center));

        fit_lines(&mut lines, area.height, 1);
        let height = (lines.len() as u16 + 3)
            .min(area.height.saturating_sub(2))
            .max(7);
        let dialog_area = centered_rect(area, width, height);
        let dialog = Paragraph::new(lines).block(
            Block::default()
                .title(Span::styled(
                    " Summary ",
                    Style::default().fg(accent).add_modifier(Modifier::BOLD),
                ))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(accent)),
        );

        f.render_widget(Clear, dialog_area);
        f.render_widget(dialog, dialog_area);
    }
}

/// On a short terminal, drop lines from the middle of a dialog so the last
/// `keep_tail` lines (buttons, key hints) are never the ones cut off.
fn fit_lines(lines: &mut Vec<Line>, screen_height: u16, keep_tail: usize) {
    // Two rows of margin around the dialog, three for its borders and padding.
    let max = usize::from(screen_height.saturating_sub(5));
    while lines.len() > max && lines.len() > keep_tail + 1 {
        lines.remove(lines.len() - keep_tail - 1);
    }
}

/// Filter, search and update keys, each with its current state, on the screens
/// that have them.
fn view_line(state: &TuiState) -> Option<Line<'static>> {
    let (filter, _) = state.kind.filters().get(state.filter)?;
    let mut spans = key_hint("F", &format!("filter: {filter}"));
    spans.extend(key_hint(
        "/",
        &if state.search_mode {
            format!("search: {}▏ (Enter to finish)", state.search)
        } else if state.search.is_empty() {
            "search".to_string()
        } else {
            format!("search: {}", state.search)
        },
    ));
    match state.kind {
        ListKind::Globals => spans.extend(key_hint(
            "U",
            &match state.updates {
                None => "check updates".to_string(),
                Some(None) => "⟳ checking updates…".to_string(),
                Some(Some(count)) => format!("⬆ {count} update(s) available"),
            },
        )),
        ListKind::AI => {
            let dupes = state.artifacts.iter().filter(|a| !a.is_safe).count();
            spans.extend(key_hint("d", &format!("mark {dupes} duplicate(s)")));
        }
        _ => {}
    }
    Some(Line::from(spans))
}

/// Size of a row; pip does not report one, and those rows have no real path.
fn size_label(artifact: &Artifact) -> String {
    if artifact.size == 0 && !artifact.path.is_absolute() {
        "—".to_string()
    } else {
        artifact.size_string()
    }
}

fn bytes(size: u64) -> String {
    humansize::format_size(size, humansize::BINARY)
}

fn spinner(elapsed: Duration) -> &'static str {
    SPINNER[(elapsed.as_millis() / 90) as usize % SPINNER.len()]
}

/// A key in reverse video followed by what it does.
fn key_hint(key: &str, label: &str) -> Vec<Span<'static>> {
    vec![
        Span::styled(
            format!(" {key} "),
            Style::default()
                .bg(Color::DarkGray)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" {label}  "), Style::default().fg(Color::Gray)),
    ]
}

/// Project (and the folder inside it) an artifact lives in, relative to root.
fn location(artifact: &Artifact, root: &Path) -> String {
    let project = artifact.project_relative_to(root);
    // Path of the artifact's parent inside the project (usually the project
    // root itself, in which case only the project is shown).
    let inside = artifact
        .path
        .parent()
        .and_then(|p| p.strip_prefix(&artifact.project).ok())
        .filter(|p| !p.as_os_str().is_empty());

    match (project.as_os_str().is_empty(), inside) {
        (true, Some(inside)) => inside.display().to_string(),
        (true, None) => artifact.relative_to(root).display().to_string(),
        (false, Some(inside)) => format!("{} / {}", project.display(), inside.display()),
        (false, None) => project.display().to_string(),
    }
}

/// `mark name  size  location` on one line, with an optional error tail.
fn item_line(
    mark: &str,
    color: Color,
    artifact: &Artifact,
    root: &Path,
    width: usize,
    error: Option<&str>,
) -> Line<'static> {
    let name = truncate_middle(&artifact.name, 18);
    let used = 3 + 18 + 2 + 10 + 2;
    let rest = width.saturating_sub(used);
    let tail = match error {
        Some(error) => truncate_middle(error, rest),
        None => truncate_middle(&location(artifact, root), rest),
    };
    Line::from(vec![
        Span::styled(format!(" {mark} "), Style::default().fg(color)),
        Span::styled(
            format!("{name:<18}  "),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!("{:>10}  ", size_label(artifact))),
        Span::styled(
            tail,
            Style::default().fg(if error.is_some() {
                Color::Red
            } else {
                Color::DarkGray
            }),
        ),
    ])
}

/// Horizontal bar with eighth-block precision, `width` cells wide.
fn size_bar(fraction: f64, width: usize) -> String {
    const PARTS: [char; 8] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉'];
    let eighths = (fraction.clamp(0.0, 1.0) * (width * 8) as f64).round() as usize;
    let mut bar = "█".repeat(eighths / 8);
    if !eighths.is_multiple_of(8) {
        bar.push(PARTS[eighths % 8]);
    }
    // Something non-zero never renders as an empty bar.
    if bar.is_empty() && fraction > 0.0 {
        bar.push('▏');
    }
    format!("{bar:<width$}")
}

/// `0.4s`, `12.3s`, then `mm:ss`.
fn human_duration(elapsed: Duration) -> String {
    if elapsed.as_secs() < 60 {
        format!("{:.1}s", elapsed.as_secs_f64())
    } else {
        clock(elapsed)
    }
}

/// `mm:ss`, hour-aware, for the loading screen.
fn clock(elapsed: std::time::Duration) -> String {
    let total = elapsed.as_secs();
    let (hours, minutes, seconds) = (total / 3600, (total % 3600) / 60, total % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

/// Keep both ends of a long path so the error stays identifiable.
fn truncate_middle(text: &str, max: usize) -> String {
    if max < 8 || text.chars().count() <= max {
        return text.to_string();
    }
    let keep = (max - 1) / 2;
    let head: String = text.chars().take(keep).collect();
    let tail: String = text.chars().skip(text.chars().count() - keep).collect();
    format!("{head}…{tail}")
}

/// Never larger than `area`: a dialog's minimum size must not draw outside a
/// tiny terminal.
fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    let (width, height) = (width.min(area.width), height.min(area.height));
    Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(count: usize) -> TuiState {
        let artifacts = (0..count)
            .map(|i| Artifact {
                path: std::path::PathBuf::from(format!("/tmp/a{i}/node_modules")),
                size: 1,
                name: "node_modules".to_string(),
                pattern_name: "node_modules".to_string(),
                modified: None,
                is_safe: true,
                project: std::path::PathBuf::from(format!("/tmp/a{i}")),
            })
            .collect();
        TuiState::new(artifacts, std::path::PathBuf::from("/tmp"))
    }

    fn run(action: CleanerAction, cleaned: Vec<Artifact>) -> CleanRun {
        CleanRun {
            action,
            elapsed: Duration::from_millis(1200),
            planned: cleaned.len(),
            cancelled: false,
            cleaned,
        }
    }

    #[test]
    fn paging_moves_one_screenful_and_clamps() {
        let mut s = state(30);
        s.page_size = 10;

        s.move_page(true);
        assert_eq!(s.selected, 10);
        assert_eq!(s.table_state.selected(), Some(10));

        s.move_page(true);
        assert_eq!(s.selected, 20);

        // clamping at the last row
        s.move_page(true);
        assert_eq!(s.selected, 29);
        s.move_page(true);
        assert_eq!(s.selected, 29);

        s.move_page(false);
        assert_eq!(s.selected, 19);
        s.move_page(false);
        s.move_page(false);
        assert_eq!(s.selected, 0);
        s.move_page(false);
        assert_eq!(s.selected, 0);
    }

    #[test]
    fn home_and_end_jump_to_the_bounds() {
        let mut s = state(30);
        s.move_to_last();
        assert_eq!(s.selected, 29);
        s.move_to_first();
        assert_eq!(s.selected, 0);
        assert_eq!(s.table_state.selected(), Some(0));
    }

    #[test]
    fn movement_on_an_empty_list_is_a_no_op() {
        let mut s = state(0);
        s.move_down();
        s.move_page(true);
        s.move_to_last();
        assert_eq!(s.selected, 0);
    }

    #[test]
    fn toggling_flashes_the_row_and_says_what_changed() {
        let mut s = state(3);
        s.selected = 1;
        s.toggle_selected();

        assert!(s.selected_artifacts[1]);
        assert_eq!(s.flash.map(|(row, _)| row), Some(1));
        let (text, color, _) = s.toast.clone().expect("a toast confirms the toggle");
        assert!(text.starts_with("✓ selected node_modules"));
        assert_eq!(color, Color::Green);
        assert!(s.animating());

        s.toggle_selected();
        assert!(!s.selected_artifacts[1]);
        assert!(s.toast.unwrap().0.starts_with("○ deselected"));
    }

    #[test]
    fn inverting_flips_every_mark() {
        let mut s = state(3);
        s.selected = 0;
        s.toggle_selected();
        s.invert_selection();
        assert_eq!(s.selected_artifacts, vec![false, true, true]);
        assert_eq!(s.total_selected_size, 2);
    }

    #[test]
    fn a_click_on_a_row_moves_there_and_toggles_it() {
        let mut s = state(5);
        s.table_area = Rect::new(0, 0, 80, 10);
        // Row 4 on screen = border + header + third row.
        s.click(10, 4);
        assert_eq!(s.selected, 2);
        assert!(s.selected_artifacts[2]);

        // Header and borders are not rows.
        s.click(10, 1);
        s.click(0, 3);
        assert_eq!(s.selected_count(), 1);
    }

    #[test]
    fn confirm_focus_cycles_both_ways() {
        let choice = ConfirmChoice::Clean;
        assert_eq!(choice.next(true), ConfirmChoice::Trash);
        assert_eq!(
            choice.next(true).next(true).next(true),
            ConfirmChoice::Clean
        );
        assert_eq!(choice.previous(true), ConfirmChoice::Cancel);
        // Without a trash there are only two buttons.
        assert_eq!(choice.next(false), ConfirmChoice::Cancel);
        assert_eq!(ConfirmChoice::Cancel.previous(false), ConfirmChoice::Clean);
    }

    #[test]
    fn the_feed_tracks_progress_inside_the_current_artifact() {
        let mut items = state(2).artifacts;
        items[0].size = 100;
        items[1].size = 300;
        let mut feed = CleanFeed::new(CleanerAction::Delete, items.clone());
        assert_eq!(feed.ratio(), 0.0);

        feed.record(CleanEvent::Started {
            index: 0,
            artifact: &items[0],
        });
        feed.record(CleanEvent::Finished {
            index: 0,
            error: None,
        });
        assert_eq!(feed.ratio(), 0.25);
        assert_eq!(feed.freed, 100);

        feed.record(CleanEvent::Started {
            index: 1,
            artifact: &items[1],
        });
        feed.record(CleanEvent::Entry {
            path: Path::new("/tmp/a1/node_modules/react"),
            done: 1,
            total: 2,
        });
        assert_eq!(feed.ratio(), 0.625, "half of the second artifact is gone");

        feed.record(CleanEvent::Finished {
            index: 1,
            error: Some("boom"),
        });
        assert_eq!(feed.ratio(), 1.0);
        assert_eq!(feed.freed, 100, "a failure frees nothing");

        let run = feed.run();
        assert_eq!(run.cleaned.len(), 1);
        assert!(!run.cancelled);
    }

    #[test]
    fn a_cancel_before_the_end_marks_the_run_cancelled() {
        let items = state(2).artifacts;
        let mut feed = CleanFeed::new(CleanerAction::Trash, items);
        feed.record(CleanEvent::Finished {
            index: 0,
            error: None,
        });
        feed.cancel.store(true, Ordering::Relaxed);
        let run = feed.run();
        assert!(run.cancelled);
        assert_eq!(run.planned, 2);
    }

    #[test]
    fn a_clean_keeps_only_the_failures_and_accumulates_the_session() {
        let base = std::env::temp_dir().join("klean-tui-apply");
        let _ = std::fs::remove_dir_all(&base);
        let gone = base.join("gone/node_modules");
        let kept = base.join("kept/node_modules");
        std::fs::create_dir_all(&kept).unwrap();

        let mut s = TuiState::new(vec![artifact_at(&gone), artifact_at(&kept)], base.clone());
        s.select_all();

        let result = CleanResult {
            deleted: 1,
            backed_up: 0,
            trashed: 0,
            failed: 1,
            total_size_freed: 4096,
            errors: vec![format!("{}: boom", kept.display())],
        };
        s.apply_clean_result(
            &result,
            run(CleanerAction::Delete, vec![artifact_at(&gone)]),
        );

        assert_eq!(s.artifacts.len(), 1);
        assert_eq!(s.artifacts[0].path, kept);
        assert!(
            !s.selected_artifacts[0],
            "list should not remain fully selected after cleaning"
        );
        assert_eq!(s.selected, 0);
        assert_eq!(s.total_selected_size, 0);
        assert_eq!(s.session_freed, 4096);
        assert_eq!(s.session_cleaned, 1);
        assert_eq!(s.input_mode, InputMode::Summary);
        let last = s.last_result.as_ref().unwrap();
        assert_eq!(last.failed, 1);
        assert_eq!(last.elapsed, Duration::from_millis(1200));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_summary_groups_what_was_removed_by_kind() {
        let mut s = state(0);
        let mut big = artifact_at(Path::new("/tmp/web/node_modules"));
        big.size = 300;
        let mut small = artifact_at(Path::new("/tmp/api/node_modules"));
        small.size = 100;
        let mut target = artifact_at(Path::new("/tmp/cli/target"));
        target.name = "target".to_string();
        target.size = 200;

        let result = CleanResult {
            deleted: 3,
            backed_up: 0,
            trashed: 0,
            failed: 0,
            total_size_freed: 600,
            errors: Vec::new(),
        };
        s.apply_clean_result(
            &result,
            run(CleanerAction::Delete, vec![small, target, big]),
        );

        let last = s.last_result.unwrap();
        assert_eq!(
            last.breakdown,
            vec![
                ("node_modules".to_string(), 2, 400),
                ("target".to_string(), 1, 200)
            ]
        );
        assert_eq!(last.largest, Some(("web/node_modules".to_string(), 300)));
        assert_eq!(last.projects, 3);
        assert_eq!(last.removed(), 3);
    }

    #[test]
    fn size_bars_scale_and_never_hide_a_non_zero_size() {
        assert_eq!(size_bar(1.0, 4), "████");
        assert_eq!(size_bar(0.5, 4), "██  ");
        assert_eq!(size_bar(0.0, 4), "    ");
        assert_eq!(size_bar(0.001, 4), "▏   ");
    }

    #[test]
    fn an_undo_puts_the_items_back_and_gives_the_totals_back() {
        let base = std::env::temp_dir().join("klean-tui-undo");
        let restored = base.join("app/node_modules");
        std::fs::create_dir_all(&restored).unwrap();

        let mut s = state(0);
        s.session_freed = 4096;
        s.session_cleaned = 1;

        s.apply_undo(&[(restored.clone(), 4096)]);

        assert_eq!(s.artifacts.len(), 1);
        assert_eq!(s.artifacts[0].path, restored);
        assert_eq!(s.artifacts[0].name, "node_modules");
        assert_eq!(s.artifacts[0].size, 4096);
        assert_eq!(
            s.session_freed, 0,
            "session total should be zeroed after undo"
        );
        assert_eq!(s.session_cleaned, 0);
        assert!(!s.selected_artifacts[0], "should be deselected after undo");
        assert_eq!(s.input_mode, InputMode::Normal);
        assert!(s.toast.is_some());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn artifacts_are_always_biggest_first() {
        let artifacts = [10u64, 300, 50]
            .iter()
            .enumerate()
            .map(|(i, size)| Artifact {
                path: std::path::PathBuf::from(format!("/tmp/a{i}/node_modules")),
                size: *size,
                name: "node_modules".to_string(),
                pattern_name: "node_modules".to_string(),
                modified: None,
                is_safe: true,
                project: std::path::PathBuf::from(format!("/tmp/a{i}")),
            })
            .collect();
        let s = TuiState::new(artifacts, std::path::PathBuf::from("/tmp"));
        let sizes: Vec<u64> = s.artifacts.iter().map(|a| a.size).collect();
        assert_eq!(sizes, vec![300, 50, 10]);
    }

    fn package(name: &str, manager: &str, size: u64) -> Artifact {
        Artifact {
            path: PathBuf::from(format!("{manager}:{name}")),
            size,
            name: name.to_string(),
            pattern_name: manager.to_string(),
            modified: None,
            is_safe: true,
            project: PathBuf::from("1.0"),
        }
    }

    fn packages(dry_run: bool) -> TuiState {
        let ctx = CleanContext {
            dry_run,
            ..CleanContext::new(ListKind::Globals, PathBuf::from("global packages"))
        };
        let items = vec![
            package("eslint", "npm", 30),
            package("node 20", "runtime", 20),
            package("ripgrep", "cargo", 10),
        ];
        TuiState::for_context(items, &ctx)
    }

    #[test]
    fn hidden_items_keep_their_mark_but_are_never_cleaned() {
        let mut state = packages(false);
        state.select_all();
        state.search = "RIP".to_string();
        state.refilter();
        let selected = state.get_selected_artifacts();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].name, "ripgrep");
        assert_eq!(state.total_selected_size, 10);

        state.search.clear();
        state.cycle_filter();
        assert_eq!(state.artifacts.len(), 2, "runtimes are filtered out");
        state.cycle_filter();
        assert!(state.can_trash(), "a runtime is a plain folder");
        state.cycle_filter();
        assert_eq!(state.selected_count(), 3);
        assert!(!state.can_trash(), "npm packages cannot be trashed");
    }

    #[test]
    fn uninstalled_packages_leave_the_list_and_failures_stay() {
        let result = CleanResult {
            deleted: 1,
            backed_up: 0,
            trashed: 0,
            failed: 1,
            total_size_freed: 30,
            errors: vec!["boom".to_string()],
        };
        for (dry_run, left) in [(false, 2), (true, 3)] {
            let mut state = packages(dry_run);
            let gone = state.artifacts[0].clone();
            state.apply_clean_result(&result, run(CleanerAction::Delete, vec![gone]));
            assert_eq!(state.artifacts.len(), left);
            assert_eq!(state.session_freed, if dry_run { 0 } else { 30 });
        }
    }

    #[test]
    fn updates_are_shown_next_to_the_installed_version() {
        let mut state = packages(false);
        let updates = HashMap::from([(PathBuf::from("npm:eslint"), "2.0".to_string())]);
        state.apply_updates(&updates);
        state.apply_updates(&updates);
        assert_eq!(state.artifacts[0].project, PathBuf::from("1.0 → 2.0"));
        assert_eq!(state.updates, Some(Some(1)));
    }

    fn artifact_at(path: &Path) -> Artifact {
        Artifact {
            path: path.to_path_buf(),
            size: 1,
            name: "node_modules".to_string(),
            pattern_name: "node_modules".to_string(),
            modified: None,
            is_safe: true,
            project: path.parent().unwrap_or(path).to_path_buf(),
        }
    }
}
