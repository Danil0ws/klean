//! AI environment (skills, CLIs, MCP servers) on the shared list screen.

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::{CleanContext, InteractiveMode, ListKind, SessionReport};
use crate::ia::{remove_item_with_log, scan_all_with_progress, AIItem};
use crate::scanner::Artifact;

pub fn run_ia(dry_run: bool) -> Result<SessionReport> {
    let items: Arc<Mutex<HashMap<PathBuf, AIItem>>> = Arc::default();
    let for_scan = Arc::clone(&items);

    let ctx = CleanContext {
        dry_run,
        allow_system_paths: true,
        remover: Some(Arc::new(move |row, on_line| {
            let item = items.lock().unwrap().get(&row.path).cloned();
            remove_item_with_log(&item.context("unknown item")?, false, on_line)
        })),
        ..CleanContext::new(ListKind::AI, PathBuf::from("AI environment"))
    };
    InteractiveMode::run(ctx, move |progress, _| {
        let found = scan_all_with_progress(|_, name| progress(Path::new(name)));
        let mut items = for_scan.lock().unwrap();
        Ok(found
            .into_iter()
            .map(|item| {
                let row = to_row(&item);
                items.insert(row.path.clone(), item);
                row
            })
            .collect())
    })
}

fn to_row(item: &AIItem) -> Artifact {
    Artifact {
        path: item.path.clone(),
        size: item.size_bytes,
        name: item.name.clone(),
        pattern_name: item.item_type.label().to_string(),
        modified: None,
        is_safe: !item.is_duplicate,
        project: PathBuf::from(format!(
            "{} {} {}",
            item.item_type.icon(),
            item.item_type.label(),
            item.version
        )),
    }
}
