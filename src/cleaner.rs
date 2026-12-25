use crate::scanner::{is_sensitive_system_path, Artifact};
use crate::trash;
use anyhow::{anyhow, Context, Result};
use indicatif::{ProgressBar, ProgressStyle};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanerAction {
    Delete,
    Backup,
    /// Move into the klean trash so `klean undo` can bring it back.
    Trash,
}

pub struct Cleaner {
    action: CleanerAction,
    backup_dir: Option<PathBuf>,
    allow_system_paths: bool,
    root: Option<PathBuf>,
    /// No progress bar and no warnings on stdout/stderr: the TUI owns the
    /// screen, and indicatif drawing over it leaves the bar printed on top.
    silent: bool,
    /// Live feed of what is being removed (the TUI's cleaning screen).
    progress: Option<CleanProgressFn>,
    /// Checked between artifacts: an artifact is never left half-deleted.
    cancel: Option<Arc<AtomicBool>>,
    /// Replaces the plain delete for items a tool must uninstall (npm, brew…).
    remover: Option<Remover>,
}

/// One step of a clean run, as it happens.
#[derive(Debug)]
pub enum CleanEvent<'a> {
    /// Artifact `index` (position in the list passed to `clean`) starts.
    Started {
        index: usize,
        artifact: &'a Artifact,
    },
    /// A top-level entry inside the artifact is about to be removed.
    Entry {
        path: &'a Path,
        done: usize,
        total: usize,
    },
    /// A line printed by the command removing the current item.
    Output(&'a str),
    /// Artifact `index` is gone, or `error` says why it is not.
    Finished {
        index: usize,
        error: Option<&'a str>,
    },
}

/// Removes one item, streaming the output of whatever command it runs.
pub type Remover = Arc<dyn Fn(&Artifact, &mut dyn FnMut(String)) -> Result<()> + Send + Sync>;

pub type CleanProgressFn = Box<dyn Fn(CleanEvent<'_>) + Send + Sync>;

impl Cleaner {
    pub fn new(
        action: CleanerAction,
        backup_dir: Option<PathBuf>,
        allow_system_paths: bool,
    ) -> Self {
        Cleaner {
            action,
            backup_dir,
            allow_system_paths,
            root: None,
            silent: false,
            progress: None,
            cancel: None,
            remover: None,
        }
    }

    /// Scan root the artifacts came from. When that root itself lives under a
    /// sensitive prefix (e.g. `/private/var/...` on macOS), the user explicitly
    /// asked for that path, so the refusal is lifted for this scan — exactly
    /// like the scanner does. Without it, scanning `/tmp` finds artifacts and
    /// then refuses to clean all of them.
    pub fn with_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.root = Some(root.into());
        self
    }

    /// Keep the terminal alone (progress bar and warnings off).
    pub fn with_silent(mut self, silent: bool) -> Self {
        self.silent = silent;
        self
    }

    /// Report every artifact (and every entry inside it) as it is removed.
    pub fn with_progress(mut self, progress: CleanProgressFn) -> Self {
        self.progress = Some(progress);
        self
    }

    /// Stop before the next artifact once `cancel` turns true.
    pub fn with_cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Delete through `remover` instead of removing `artifact.path`.
    pub fn with_remover(mut self, remover: Option<Remover>) -> Self {
        self.remover = remover;
        self
    }

    fn report(&self, event: CleanEvent<'_>) {
        if let Some(progress) = &self.progress {
            progress(event);
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|cancel| cancel.load(Ordering::Relaxed))
    }

    fn root_is_sensitive(&self) -> bool {
        self.root.as_deref().is_some_and(is_sensitive_system_path)
    }

    /// Check if an artifact is safe to delete (its project has marker files)
    pub fn is_safe_to_delete(&self, artifact: &Artifact) -> bool {
        if !artifact.is_safe {
            return false;
        }

        // Check for known marker files that indicate a regenerable directory.
        let parent = artifact.path.parent().unwrap_or_else(|| Path::new("."));
        let markers = [
            "package.json",     // Node.js
            "Cargo.toml",       // Rust
            "pom.xml",          // Maven
            "build.gradle",     // Gradle
            ".csproj",          // C#
            "go.mod",           // Go
            "requirements.txt", // Python
            "setup.py",         // Python
            "Gemfile",          // Ruby
        ];

        markers
            .iter()
            .any(|marker| parent.join(marker).exists() || artifact.project.join(marker).exists())
    }

    /// Verify if it's safe to proceed with cleaning
    pub fn verify_safety(&self, artifacts: &[Artifact]) -> Result<()> {
        // Check if we're about to delete too much
        let total_size: u64 = artifacts.iter().map(|a| a.size).sum();

        if total_size > 50 * 1024 * 1024 * 1024 {
            // More than 50GB
            return Err(anyhow!(
                "Attempting to delete more than 50GB - please confirm manually"
            ));
        }

        // The remover never deletes `artifact.path` blindly, so the path checks
        // below do not apply to it.
        if self.remover.is_some() && self.action == CleanerAction::Delete {
            return Ok(());
        }

        // Nested targets would delete a directory twice (parent first, then a
        // child that no longer exists). The scanner never produces them; refuse
        // if something else does.
        for (i, a) in artifacts.iter().enumerate() {
            for b in artifacts.iter().skip(i + 1) {
                if b.path.starts_with(&a.path) || a.path.starts_with(&b.path) {
                    return Err(anyhow!(
                        "Refusing to clean nested artifacts: {} and {} overlap",
                        a.path.display(),
                        b.path.display()
                    ));
                }
            }
        }

        // Warn about unsafe deletions
        let unsafe_count = artifacts
            .iter()
            .filter(|artifact| !self.is_safe_to_delete(artifact))
            .count();
        if unsafe_count > 0 && !self.silent {
            eprintln!(
                "⚠️  Warning: {} artifacts marked as potentially unsafe",
                unsafe_count
            );
        }

        if !self.allow_system_paths && !self.root_is_sensitive() {
            let sensitive = artifacts
                .iter()
                .filter(|artifact| is_sensitive_system_path(&artifact.path))
                .count();

            if sensitive > 0 {
                return Err(anyhow!(
                    "Refusing to clean {} artifact(s) in sensitive system paths. Use --allow-system-paths to override.",
                    sensitive
                ));
            }
        }

        Ok(())
    }

    /// Clean artifacts (either delete or backup)
    pub fn clean(&self, artifacts: Vec<Artifact>, dry_run: bool) -> Result<CleanResult> {
        let total_items = artifacts.len();
        let pb = if self.silent {
            ProgressBar::hidden()
        } else {
            ProgressBar::new(total_items as u64)
        };
        if !self.silent {
            pb.set_style(
                ProgressStyle::default_bar()
                    .template("[{bar:40.cyan/blue}] {pos}/{len} {msg}")
                    .context("Failed to set progress style")?,
            );
        }

        let mut result = CleanResult {
            deleted: 0,
            backed_up: 0,
            trashed: 0,
            failed: 0,
            total_size_freed: 0,
            errors: Vec::new(),
        };
        // Opened lazily: a run that only deletes never creates a session.
        let mut trash_session: Option<trash::Session> = None;

        for (index, artifact) in artifacts.into_iter().enumerate() {
            if self.cancelled() {
                break;
            }
            self.report(CleanEvent::Started {
                index,
                artifact: &artifact,
            });
            let errors_before = result.errors.len();

            if dry_run {
                result.deleted += 1;
                result.total_size_freed += artifact.size;
                pb.inc(1);
                pb.set_message(format!("[DRY RUN] {}", artifact.path.display()));
                self.report(CleanEvent::Finished { index, error: None });
                continue;
            }

            match &self.action {
                CleanerAction::Delete => match self.delete_artifact(&artifact) {
                    Ok(_) => {
                        result.deleted += 1;
                        result.total_size_freed += artifact.size;
                    }
                    Err(e) => {
                        result.failed += 1;
                        result
                            .errors
                            .push(format!("{}: {}", artifact.path.display(), e));
                    }
                },
                CleanerAction::Backup => {
                    if let Some(backup) = &self.backup_dir {
                        match self.backup_artifact(&artifact, backup) {
                            Ok(_) => {
                                result.backed_up += 1;
                                result.total_size_freed += artifact.size;
                            }
                            Err(e) => {
                                result.failed += 1;
                                result
                                    .errors
                                    .push(format!("{}: {}", artifact.path.display(), e));
                            }
                        }
                    }
                }
                CleanerAction::Trash => {
                    let session = match &mut trash_session {
                        Some(session) => session,
                        None => trash_session.insert(trash::Session::open()?),
                    };
                    match session.store(&artifact.path, artifact.size) {
                        Ok(()) => {
                            result.trashed += 1;
                            result.total_size_freed += artifact.size;
                        }
                        Err(e) => {
                            result.failed += 1;
                            result
                                .errors
                                .push(format!("{}: {}", artifact.path.display(), e));
                        }
                    }
                }
            }

            self.report(CleanEvent::Finished {
                index,
                error: result.errors.get(errors_before).map(String::as_str),
            });
            pb.inc(1);
            pb.set_message(artifact.name.clone());
        }

        if let Some(session) = &trash_session {
            session.finish()?;
        }

        pb.finish_with_message("✓ Cleaning complete!");

        Ok(result)
    }

    /// Delete an artifact permanently
    fn delete_artifact(&self, artifact: &Artifact) -> Result<()> {
        if let Some(remover) = &self.remover {
            return remover(artifact, &mut |line| {
                self.report(CleanEvent::Output(&line));
            });
        }

        // `symlink_metadata` does not follow links: a symlinked artifact takes
        // the plain path below, which removes the link and never its target.
        let real_dir = fs::symlink_metadata(&artifact.path).is_ok_and(|meta| meta.is_dir());
        if real_dir && self.progress.is_some() {
            return self.delete_entries(&artifact.path);
        }

        if artifact.path.is_dir() {
            fs::remove_dir_all(&artifact.path)
                .context(format!("Failed to delete directory: {:?}", artifact.path))
        } else {
            fs::remove_file(&artifact.path)
                .context(format!("Failed to delete file: {:?}", artifact.path))
        }
    }

    /// Remove a directory one top-level entry at a time so the progress feed can
    /// name what is going. Each entry goes through `remove_dir_all` /
    /// `remove_file`, neither of which follows symlinks.
    fn delete_entries(&self, dir: &Path) -> Result<()> {
        let entries = fs::read_dir(dir)
            .and_then(|entries| entries.collect::<std::io::Result<Vec<_>>>())
            .context(format!("Failed to read directory: {:?}", dir))?;
        let total = entries.len();

        for (done, entry) in entries.iter().enumerate() {
            let path = entry.path();
            self.report(CleanEvent::Entry {
                path: &path,
                done,
                total,
            });
            let file_type = entry.file_type();
            let removed = if file_type.as_ref().is_ok_and(|t| t.is_dir()) {
                fs::remove_dir_all(&path)
            } else {
                // A symlink to a directory needs `remove_dir` on Windows.
                fs::remove_file(&path).or_else(|error| match file_type {
                    Ok(t) if t.is_symlink() => fs::remove_dir(&path),
                    _ => Err(error),
                })
            };
            removed.context(format!("Failed to delete: {:?}", path))?;
        }

        fs::remove_dir(dir).context(format!("Failed to delete directory: {:?}", dir))
    }

    /// Backup an artifact by moving it
    fn backup_artifact(&self, artifact: &Artifact, backup_dir: &Path) -> Result<()> {
        fs::create_dir_all(backup_dir).context(format!(
            "Failed to create backup directory: {:?}",
            backup_dir
        ))?;

        let backup_name = artifact.path.file_name().context("Invalid artifact path")?;
        let backup_path = backup_dir.join(backup_name);

        // Handle naming conflicts
        let final_backup_path = self.find_unique_path(&backup_path)?;

        std::fs::rename(&artifact.path, &final_backup_path).context(format!(
            "Failed to move {:?} to {:?}",
            artifact.path, final_backup_path
        ))
    }

    /// Find a unique path for backup (avoid overwriting)
    fn find_unique_path(&self, path: &Path) -> Result<PathBuf> {
        if !path.exists() {
            return Ok(path.to_path_buf());
        }

        let parent = path.parent().context("Invalid path")?;
        let stem = path.file_stem().context("Invalid path")?;
        let ext = path.extension();

        let mut counter = 1;
        loop {
            let new_name = if let Some(ext) = ext {
                format!(
                    "{}_{}.{}",
                    stem.to_string_lossy(),
                    counter,
                    ext.to_string_lossy()
                )
            } else {
                format!("{}_{}", stem.to_string_lossy(), counter)
            };

            let new_path = parent.join(&new_name);
            if !new_path.exists() {
                return Ok(new_path);
            }
            counter += 1;
        }
    }
}

pub struct CleanResult {
    pub deleted: usize,
    pub backed_up: usize,
    /// Moved into the klean trash, reversible with `klean undo`.
    pub trashed: usize,
    pub failed: usize,
    pub total_size_freed: u64,
    pub errors: Vec<String>,
}

impl CleanResult {
    pub fn print_summary(&self) {
        println!("\n╔════════════════════════════════════╗");
        println!("║          CLEANING SUMMARY          ║");
        println!("╠════════════════════════════════════╣");
        println!("║ Deleted:       {:>18} ║", self.deleted);
        println!("║ Backed up:     {:>18} ║", self.backed_up);
        if self.trashed > 0 {
            println!("║ In trash:      {:>18} ║", self.trashed);
        }
        println!("║ Failed:        {:>18} ║", self.failed);

        // Nothing was really freed while the items sit in the trash.
        let size_label = if self.deleted + self.backed_up == 0 && self.trashed > 0 {
            "Size moved:"
        } else {
            "Size freed:"
        };
        println!(
            "║ {:<15}{:>18} ║",
            size_label,
            humansize::format_size(self.total_size_freed, humansize::BINARY)
        );
        println!("╚════════════════════════════════════╝");

        if self.trashed > 0 {
            println!(
                "🗑  {} item(s) moved to trash — `klean undo` restores them, `klean trash --empty` frees space permanently",
                self.trashed
            );
        }

        if !self.errors.is_empty() {
            println!("\n⚠️  Errors encountered:");
            for error in &self.errors {
                println!("  • {}", error);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_find_unique_path() {
        let temp_dir = TempDir::new().unwrap();
        let path = temp_dir.path().join("test.txt");

        // Create initial file
        fs::write(&path, "test").unwrap();

        let cleaner = Cleaner::new(CleanerAction::Delete, None, false);
        let unique_path = cleaner.find_unique_path(&path).unwrap();

        assert_ne!(unique_path, path);
        assert!(unique_path.to_string_lossy().contains("_1"));
    }

    #[test]
    fn test_delete_artifact() {
        let temp_dir = TempDir::new().unwrap();
        let test_file = temp_dir.path().join("test_file");
        fs::create_dir(&test_file).unwrap();

        let artifact = Artifact {
            path: test_file.clone(),
            size: 1024,
            name: "test".to_string(),
            pattern_name: "test".to_string(),
            modified: None,
            is_safe: true,
            project: temp_dir.path().to_path_buf(),
        };

        let cleaner = Cleaner::new(CleanerAction::Delete, None, false);
        assert!(cleaner.delete_artifact(&artifact).is_ok());
        assert!(!test_file.exists());
    }

    fn artifact(path: &Path, project: &Path) -> Artifact {
        Artifact {
            path: path.to_path_buf(),
            size: 10,
            name: "node_modules".to_string(),
            pattern_name: "node_modules".to_string(),
            modified: None,
            is_safe: true,
            project: project.to_path_buf(),
        }
    }

    #[test]
    fn progress_names_each_entry_and_never_follows_symlinks() {
        let temp_dir = TempDir::new().unwrap();
        let modules = temp_dir.path().join("app/node_modules");
        fs::create_dir_all(modules.join("react/lib")).unwrap();
        fs::write(modules.join("react/lib/index.js"), "x").unwrap();
        fs::write(modules.join(".package-lock.json"), "{}").unwrap();

        // A link inside the artifact pointing at work that must survive.
        let precious = temp_dir.path().join("precious");
        fs::create_dir_all(&precious).unwrap();
        fs::write(precious.join("keep.txt"), "keep").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&precious, modules.join("linked")).unwrap();

        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let cleaner =
            Cleaner::new(CleanerAction::Delete, None, true).with_progress(Box::new(move |event| {
                let line = match event {
                    CleanEvent::Started { index, .. } => format!("start {index}"),
                    CleanEvent::Entry { path, total, .. } => format!(
                        "entry {} of {total}",
                        path.file_name().unwrap().to_string_lossy()
                    ),
                    CleanEvent::Output(line) => line.to_string(),
                    CleanEvent::Finished { index, error } => {
                        format!("done {index} {}", error.is_some())
                    }
                };
                sink.lock().unwrap().push(line);
            }));

        let result = cleaner
            .clean(
                vec![artifact(&modules, &temp_dir.path().join("app"))],
                false,
            )
            .unwrap();

        assert_eq!(result.deleted, 1);
        assert!(!modules.exists());
        assert!(
            precious.join("keep.txt").exists(),
            "symlink target survives"
        );

        let events = events.lock().unwrap();
        assert_eq!(events.first().map(String::as_str), Some("start 0"));
        assert_eq!(events.last().map(String::as_str), Some("done 0 false"));
        assert!(events.iter().any(|e| e.starts_with("entry react of")));
    }

    #[test]
    fn a_remover_replaces_the_delete_and_streams_its_output() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = temp_dir.path().join("tool");
        fs::write(&path, "binary").unwrap();
        let output = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&output);
        let cleaner = Cleaner::new(CleanerAction::Delete, None, true)
            .with_silent(true)
            .with_remover(Some(Arc::new(|_, on_line| {
                on_line("not installed".to_string());
                Err(anyhow!("refused"))
            })))
            .with_progress(Box::new(move |event| {
                if let CleanEvent::Output(line) = event {
                    sink.lock().unwrap().push(line.to_string());
                }
            }));

        let result = cleaner
            .clean(vec![artifact(&path, temp_dir.path())], false)
            .unwrap();

        assert_eq!((result.deleted, result.failed), (0, 1));
        assert!(path.exists(), "only the remover may touch the item");
        assert_eq!(*output.lock().unwrap(), ["not installed"]);
    }

    #[test]
    fn a_cancelled_run_stops_before_the_next_artifact() {
        let temp_dir = TempDir::new().unwrap();
        let first = temp_dir.path().join("a/node_modules");
        let second = temp_dir.path().join("b/node_modules");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let trigger = Arc::clone(&cancel);
        let cleaner = Cleaner::new(CleanerAction::Delete, None, true)
            .with_cancel(Arc::clone(&cancel))
            .with_progress(Box::new(move |event| {
                if matches!(event, CleanEvent::Finished { .. }) {
                    trigger.store(true, Ordering::Relaxed);
                }
            }));

        let result = cleaner
            .clean(
                vec![
                    artifact(&first, &temp_dir.path().join("a")),
                    artifact(&second, &temp_dir.path().join("b")),
                ],
                false,
            )
            .unwrap();

        assert_eq!(result.deleted, 1);
        assert!(!first.exists());
        assert!(second.exists(), "the second artifact is left untouched");
    }
}
