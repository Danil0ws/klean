//! What differs between the list screens. Everything else (loading, list,
//! confirmation, cleaning, summary) is the artifact screen itself.

use crate::scanner::Artifact;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListKind {
    Artifacts,
    Caches,
    Globals,
    AI,
}

type Filter = (&'static str, fn(&Artifact) -> bool);

impl ListKind {
    pub fn noun(self) -> &'static str {
        match self {
            ListKind::Artifacts => "artifacts",
            ListKind::Caches => "caches",
            ListKind::Globals => "packages",
            ListKind::AI => "AI items",
        }
    }

    /// What items are grouped by in the counters (singular).
    pub fn group(self) -> &'static str {
        match self {
            ListKind::Artifacts => "project",
            ListKind::Caches => "tool",
            ListKind::Globals => "manager",
            ListKind::AI => "type",
        }
    }

    /// Titles of the name and location columns.
    pub fn headers(self) -> (&'static str, &'static str) {
        match self {
            ListKind::Artifacts => ("ARTIFACT", "PROJECT / PATH"),
            ListKind::Caches => ("CACHE", "PATH"),
            ListKind::Globals => ("PACKAGE", "MANAGER / VERSION"),
            ListKind::AI => ("ITEM", "TYPE / VERSION"),
        }
    }

    /// Stage line and counted unit of the loading screen.
    pub fn loading(self) -> (&'static str, &'static str) {
        match self {
            ListKind::Artifacts => ("reading folders and files", "folders"),
            ListKind::Caches => ("reading tool caches", "caches"),
            ListKind::Globals => ("reading global packages", "managers"),
            ListKind::AI => ("reading AI environment", "areas"),
        }
    }

    /// What `is_safe == false` means here, after the count of such items.
    pub fn caution(self) -> &'static str {
        match self {
            ListKind::Artifacts => {
                "may be source code, not build output (bin, out, Library…) — double check"
            }
            ListKind::Caches => "in use — running uvx tools or linked pnpm packages may break",
            ListKind::Globals => "need a double check",
            ListKind::AI => "duplicated — make sure one copy stays",
        }
    }

    /// Items are plain paths: gone from disk means gone from the list.
    pub fn on_disk(self) -> bool {
        matches!(self, ListKind::Artifacts | ListKind::Caches)
    }

    /// Only plain files and folders can be moved to the trash; the rest is
    /// uninstalled by its package manager.
    pub fn can_trash(self, item: &Artifact) -> bool {
        match self {
            ListKind::Artifacts | ListKind::Caches => true,
            ListKind::Globals => matches!(item.pattern_name.as_str(), "binary" | "runtime"),
            ListKind::AI => item.pattern_name != "cli",
        }
    }

    /// Views `F` cycles through; empty when the screen has no filter.
    pub fn filters(self) -> &'static [Filter] {
        match self {
            ListKind::Artifacts | ListKind::Caches => &[],
            ListKind::Globals => &[
                ("all", |_| true),
                ("packages", |a| a.pattern_name != "runtime"),
                ("runtimes", |a| a.pattern_name == "runtime"),
            ],
            ListKind::AI => &[
                ("all", |_| true),
                ("skills", |a| a.pattern_name == "skill"),
                ("clis", |a| a.pattern_name == "cli"),
                ("mcp", |a| a.pattern_name == "mcp-server"),
                ("dupes", |a| !a.is_safe),
            ],
        }
    }
}
