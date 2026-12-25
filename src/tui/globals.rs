//! Global npm/cargo/pip/brew/binary packages on the shared list screen.

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::{CleanContext, InteractiveMode, ListKind, SessionReport};
use crate::globals::{check_updates, scan_all_with_progress, uninstall_with_log, GlobalPackage};
use crate::scanner::Artifact;

pub fn run_globals(dry_run: bool) -> Result<SessionReport> {
    // Rows only carry what the screen shows; the package behind each one is
    // looked up by its key.
    let packages: Arc<Mutex<HashMap<PathBuf, GlobalPackage>>> = Arc::default();
    let (for_scan, for_updates) = (Arc::clone(&packages), Arc::clone(&packages));

    let ctx = CleanContext {
        dry_run,
        allow_system_paths: true,
        remover: Some(Arc::new(move |row, on_line| {
            let package = packages.lock().unwrap().get(&row.path).cloned();
            uninstall_with_log(&package.context("unknown package")?, false, on_line)
        })),
        updates: Some(Arc::new(move || {
            let packages: Vec<_> = for_updates.lock().unwrap().values().cloned().collect();
            check_updates(&packages)
                .into_iter()
                .map(|(key, version)| (PathBuf::from(key), version))
                .collect()
        })),
        ..CleanContext::new(ListKind::Globals, PathBuf::from("global packages"))
    };
    InteractiveMode::run(ctx, move |progress, _| {
        let found = scan_all_with_progress(|_, name| progress(Path::new(name)));
        let mut packages = for_scan.lock().unwrap();
        Ok(found
            .into_iter()
            .map(|package| {
                let row = to_row(&package);
                packages.insert(row.path.clone(), package);
                row
            })
            .collect())
    })
}

/// The path is the real one when there is a file to remove, otherwise the
/// `manager:name` key update checks use.
fn to_row(package: &GlobalPackage) -> Artifact {
    Artifact {
        path: package
            .path
            .clone()
            .unwrap_or_else(|| PathBuf::from(package.update_key())),
        size: package.size_bytes,
        name: package.name.clone(),
        pattern_name: package.manager.label().to_string(),
        modified: None,
        is_safe: true,
        project: PathBuf::from(format!("{} {}", package.manager.icon(), package.version)),
    }
}
