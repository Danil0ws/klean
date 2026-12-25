//! Tool caches (uv, npm, cargo, Maven, …) on the shared list screen.

use anyhow::{Context, Result};
use std::path::Path;

use super::{CleanContext, InteractiveMode, ListKind, SessionReport};
use crate::caches::{home_dir, scan_caches_with_progress, CacheEntry};
use crate::scanner::Artifact;

pub fn run_caches(dry_run: bool) -> Result<SessionReport> {
    let home = home_dir().context("HOME is not set")?;
    let ctx = CleanContext {
        dry_run,
        // Only the fixed cache locations are ever listed.
        allow_system_paths: true,
        ..CleanContext::new(ListKind::Caches, home.clone())
    };
    InteractiveMode::run(ctx, move |progress, _| {
        let entries = scan_caches_with_progress(&home, |_, name| progress(Path::new(name)));
        Ok(entries.into_iter().map(to_row).collect())
    })
}

fn to_row(entry: CacheEntry) -> Artifact {
    Artifact {
        project: entry.path.clone(),
        path: entry.path,
        size: entry.size_bytes,
        name: entry.name,
        pattern_name: entry.id.to_string(),
        modified: None,
        is_safe: !entry.in_use,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cleaner::{Cleaner, CleanerAction};

    #[test]
    fn cleaning_a_row_removes_that_cache_and_nothing_else() {
        let home = tempfile::tempdir().unwrap();
        for dir in [".cache/uv/archive", ".npm/_cacache", ".npm/keep"] {
            std::fs::create_dir_all(home.path().join(dir)).unwrap();
            std::fs::write(home.path().join(dir).join("blob"), "data").unwrap();
        }
        let rows: Vec<_> = scan_caches_with_progress(home.path(), |_, _| {})
            .into_iter()
            .map(to_row)
            .filter(|row| row.name == "uv")
            .collect();
        let cleaner = Cleaner::new(CleanerAction::Delete, None, true).with_silent(true);

        cleaner.clean(rows.clone(), true).unwrap();
        assert!(home.path().join(".cache/uv").exists(), "dry run deletes");

        let result = cleaner.clean(rows, false).unwrap();
        assert_eq!((result.deleted, result.failed), (1, 0));
        assert!(!home.path().join(".cache/uv").exists());
        assert!(home.path().join(".npm/_cacache/blob").exists());
        assert!(home.path().join(".npm/keep/blob").exists());
    }
}
