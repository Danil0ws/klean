//! Tool caches (uv, npm, cargo, Maven, …): detect them and their size. The
//! shared `Cleaner` removes the detected directory. The tools' own commands are
//! not used: `uv cache clean` blocks while any uv process runs, and
//! `brew cleanup -s` / `pnpm store prune` leave most of the cache behind.
//! Docker is intentionally excluded: pruning images/volumes is not a cache
//! cleanup and can destroy state the user still needs.

use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub struct CacheEntry {
    pub id: &'static str,
    pub name: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    /// Something still relies on it: running uv tools, linked pnpm packages.
    pub in_use: bool,
}

impl CacheEntry {
    pub fn size_string(&self) -> String {
        humansize::format_size(self.size_bytes, humansize::BINARY)
    }
}

struct Spec {
    id: &'static str,
    name: &'static str,
    /// Candidate paths relative to $HOME; every non-empty one is listed.
    paths: &'static [&'static str],
}

const SPECS: &[Spec] = &[
    Spec {
        id: "uv",
        name: "uv",
        paths: &[".cache/uv", "Library/Caches/uv"],
    },
    Spec {
        id: "npm",
        name: "npm",
        paths: &[".npm/_cacache", "Library/Caches/npm"],
    },
    Spec {
        id: "pnpm",
        name: "pnpm store",
        paths: &[
            ".local/share/pnpm/store",
            "Library/pnpm/store",
            ".pnpm-store",
        ],
    },
    Spec {
        id: "yarn",
        name: "yarn",
        paths: &[".cache/yarn", "Library/Caches/Yarn"],
    },
    Spec {
        id: "pip",
        name: "pip",
        paths: &[".cache/pip", "Library/Caches/pip"],
    },
    Spec {
        id: "cargo",
        name: "cargo registry",
        paths: &[".cargo/registry/cache"],
    },
    Spec {
        id: "cargo-git",
        name: "cargo git checkouts",
        paths: &[".cargo/git"],
    },
    Spec {
        id: "maven",
        name: "maven local repository",
        paths: &[".m2/repository"],
    },
    Spec {
        id: "gradle",
        name: "gradle",
        paths: &[".gradle/caches"],
    },
    Spec {
        id: "go",
        name: "go build cache",
        paths: &[".cache/go-build", "Library/Caches/go-build"],
    },
    Spec {
        id: "brew",
        name: "homebrew",
        paths: &["Library/Caches/Homebrew", ".cache/Homebrew"],
    },
    Spec {
        id: "bun",
        name: "bun",
        paths: &[".bun/install/cache"],
    },
    Spec {
        id: "deno",
        name: "deno",
        paths: &[".cache/deno", "Library/Caches/deno"],
    },
    Spec {
        id: "composer",
        name: "composer",
        paths: &[".cache/composer", ".composer/cache"],
    },
    Spec {
        id: "nuget",
        name: "nuget",
        paths: &[".nuget/packages"],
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
        for path in spec.paths.iter().map(|p| home.join(p)) {
            // Resolved, so a symlinked cache frees its target and is listed once.
            let Ok(path) = path.canonicalize() else {
                continue;
            };
            if entries.iter().any(|e: &CacheEntry| e.path == path) {
                continue;
            }
            let size_bytes = dir_size(&path);
            if size_bytes == 0 {
                continue;
            }
            entries.push(CacheEntry {
                id: spec.id,
                name: spec.name.to_string(),
                in_use: match spec.id {
                    "uv" => uv_in_use(&path),
                    "pnpm" => pnpm_has_links(&path),
                    _ => false,
                },
                path,
                size_bytes,
            });
        }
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

/// Every running uv process holds a shared lock on the cache; `uvx` tools even
/// run from inside it.
fn uv_in_use(cache: &Path) -> bool {
    File::open(cache.join(".lock"))
        .is_ok_and(|lock| matches!(lock.try_lock(), Err(TryLockError::WouldBlock)))
}

/// pnpm's global virtual store: packages symlinked from here, not copied.
fn pnpm_has_links(store: &Path) -> bool {
    std::fs::read_dir(store).is_ok_and(|versions| {
        versions
            .flatten()
            .any(|version| dir_size(&version.path().join("links")) > 0)
    })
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
    fn lists_every_location_once_and_skips_empty_ones() {
        let home = tempfile::tempdir().unwrap();
        for dir in [".cache/pip", "Library/Caches/pip", "Library/Caches/uv"] {
            std::fs::create_dir_all(home.path().join(dir)).unwrap();
        }
        // An empty first candidate must not hide the real cache.
        std::fs::write(home.path().join("Library/Caches/pip/wheel"), "x").unwrap();
        std::fs::write(home.path().join("Library/Caches/uv/wheel"), "xy").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            home.path().join("Library/Caches/uv"),
            home.path().join(".cache/uv"),
        )
        .unwrap();

        let entries = scan_caches_with_progress(home.path(), |_, _| {});
        let ids: Vec<_> = entries.iter().map(|e| e.id).collect();
        assert_eq!(ids, ["uv", "pip"]);
    }

    #[test]
    fn a_locked_uv_cache_is_reported_in_use() {
        let home = fake_home();
        let lock = File::create(home.path().join(".cache/uv/.lock")).unwrap();
        let in_use = || {
            scan_caches_with_progress(home.path(), |_, _| {})
                .iter()
                .any(|e| e.id == "uv" && e.in_use)
        };
        assert!(!in_use());
        lock.lock_shared().unwrap();
        assert!(in_use());
    }
}
