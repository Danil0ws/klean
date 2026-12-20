//! Tool caches (uv, npm, cargo, Maven, …): detect size, clean only what the
//! user explicitly selected. Official clean commands are preferred; directory
//! removal is the fallback for caches without one (cargo registry, ~/.m2, …).
//! Docker is intentionally excluded: pruning images/volumes is not a cache
//! cleanup and can destroy state the user still needs.

use anyhow::Result;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, PartialEq)]
pub struct CacheEntry {
    pub id: &'static str,
    pub name: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    /// Human-readable clean action shown in the TUI (e.g. `uv cache clean`).
    pub action: String,
    command: Option<(&'static str, &'static [&'static str])>,
}

impl CacheEntry {
    pub fn size_string(&self) -> String {
        humansize::format_size(self.size_bytes, humansize::BINARY)
    }
}

struct Spec {
    id: &'static str,
    name: &'static str,
    /// Candidate paths relative to $HOME; first existing one wins.
    paths: &'static [&'static str],
    command: Option<(&'static str, &'static [&'static str])>,
}

const SPECS: &[Spec] = &[
    Spec {
        id: "uv",
        name: "uv",
        paths: &[".cache/uv", "Library/Caches/uv"],
        command: Some(("uv", &["cache", "clean"])),
    },
    Spec {
        id: "npm",
        name: "npm",
        paths: &[".npm/_cacache", "Library/Caches/npm"],
        command: Some(("npm", &["cache", "clean", "--force"])),
    },
    Spec {
        id: "pnpm",
        name: "pnpm store",
        paths: &[
            ".local/share/pnpm/store",
            "Library/pnpm/store",
            ".pnpm-store",
        ],
        command: Some(("pnpm", &["store", "prune"])),
    },
    Spec {
        id: "yarn",
        name: "yarn",
        paths: &[".cache/yarn", "Library/Caches/Yarn"],
        command: Some(("yarn", &["cache", "clean"])),
    },
    Spec {
        id: "pip",
        name: "pip",
        paths: &[".cache/pip", "Library/Caches/pip"],
        command: Some(("pip", &["cache", "purge"])),
    },
    Spec {
        id: "cargo",
        name: "cargo registry",
        paths: &[".cargo/registry/cache"],
        command: None,
    },
    Spec {
        id: "cargo-git",
        name: "cargo git checkouts",
        paths: &[".cargo/git"],
        command: None,
    },
    Spec {
        id: "maven",
        name: "maven local repository",
        paths: &[".m2/repository"],
        command: None,
    },
    Spec {
        id: "gradle",
        name: "gradle",
        paths: &[".gradle/caches"],
        command: None,
    },
    Spec {
        id: "go",
        name: "go build cache",
        paths: &[".cache/go-build", "Library/Caches/go-build"],
        command: Some(("go", &["clean", "-cache"])),
    },
    Spec {
        id: "brew",
        name: "homebrew",
        paths: &["Library/Caches/Homebrew", ".cache/Homebrew"],
        command: Some(("brew", &["cleanup", "-s"])),
    },
    Spec {
        id: "bun",
        name: "bun",
        paths: &[".bun/install/cache"],
        command: None,
    },
    Spec {
        id: "deno",
        name: "deno",
        paths: &[".cache/deno", "Library/Caches/deno"],
        command: None,
    },
    Spec {
        id: "composer",
        name: "composer",
        paths: &[".cache/composer", ".composer/cache"],
        command: Some(("composer", &["clear-cache"])),
    },
    Spec {
        id: "nuget",
        name: "nuget",
        paths: &[".nuget/packages"],
        command: Some(("dotnet", &["nuget", "locals", "all", "--clear"])),
    },
];

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// Scan known tool caches under `home`, reporting progress as
/// (checked_count, current_cache_name). Only existing, non-empty caches return.
pub fn scan_caches_with_progress(
    home: &Path,
    mut progress: impl FnMut(usize, &str),
) -> Vec<CacheEntry> {
    let mut entries = Vec::new();
    for (i, spec) in SPECS.iter().enumerate() {
        progress(i + 1, spec.name);
        let Some(path) = spec.paths.iter().map(|p| home.join(p)).find(|p| p.is_dir()) else {
            continue;
        };
        let size_bytes = dir_size(&path);
        if size_bytes == 0 {
            continue;
        }
        let action = match spec.command {
            Some((bin, args)) => format!("{bin} {}", args.join(" ")),
            None => format!("remove {}", path.display()),
        };
        entries.push(CacheEntry {
            id: spec.id,
            name: spec.name.to_string(),
            path,
            size_bytes,
            action,
            command: spec.command,
        });
    }
    entries.sort_by_key(|e| std::cmp::Reverse(e.size_bytes));
    entries
}

pub fn scan_caches() -> Vec<CacheEntry> {
    match home_dir() {
        Some(home) => scan_caches_with_progress(&home, |_, _| {}),
        None => Vec::new(),
    }
}

/// Clean one cache. Dry-run never touches anything. When an official command
/// exists it is used; if the binary is missing we fall back to removing the
/// cache directory itself (never anything outside the detected path).
pub fn clean_cache(entry: &CacheEntry, dry_run: bool) -> Result<()> {
    clean_cache_with_log(entry, dry_run, &mut |_| {})
}

/// Same, streaming captured command output line by line (TUI log panel).
pub fn clean_cache_with_log(
    entry: &CacheEntry,
    dry_run: bool,
    on_line: &mut dyn FnMut(String),
) -> Result<()> {
    if dry_run {
        return Ok(());
    }
    if let Some((bin, args)) = entry.command {
        // Captured, never inherited: output must not paint over the TUI.
        // A missing binary falls through to removing the directory itself.
        let available = Command::new(bin)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok();
        if available {
            return crate::runner::run_captured(bin, args, on_line);
        }
    }
    if entry.path.is_dir() {
        std::fs::remove_dir_all(&entry.path)?;
    }
    Ok(())
}

fn dir_size(path: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in read.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_home() -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        for (rel, bytes) in [
            (".cache/uv/pkg.bin", 2048),
            (".npm/_cacache/blob", 1024),
            (".cargo/registry/cache/crate.crate", 4096),
            (".m2/repository/lib.jar", 512),
        ] {
            let path = home.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, vec![0u8; bytes]).unwrap();
        }
        home
    }

    #[test]
    fn scans_only_existing_caches_sorted_by_size() {
        let home = fake_home();
        let mut seen = Vec::new();
        let entries =
            scan_caches_with_progress(home.path(), |n, name| seen.push((n, name.to_string())));
        let ids: Vec<_> = entries.iter().map(|e| e.id).collect();
        assert_eq!(ids, ["cargo", "uv", "npm", "maven"]);
        assert_eq!(entries[0].size_bytes, 4096);
        assert_eq!(seen.len(), SPECS.len());
    }

    #[test]
    fn dry_run_never_deletes_and_clean_removes_dir_cache() {
        let home = fake_home();
        let entries = scan_caches_with_progress(home.path(), |_, _| {});
        let cargo = entries.iter().find(|e| e.id == "cargo").unwrap();
        clean_cache(cargo, true).unwrap();
        assert!(cargo.path.is_dir(), "dry-run must not delete");
        clean_cache(cargo, false).unwrap();
        assert!(!cargo.path.exists());
        // Sibling caches untouched: only the selected one is cleaned.
        assert!(home.path().join(".cache/uv").is_dir());
    }
}
