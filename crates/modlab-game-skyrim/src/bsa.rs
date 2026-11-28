//! Bethesda archives (`.bsa`, `.ba2`) the enabled mods provide.

use modlab_core::conflicts::{self, DirectoryEntry};
use modlab_core::loadout::LoadoutEntryRow;
use std::path::Path;

/// Extensions of the game's own archive formats.
pub const ARCHIVE_EXTENSIONS: &[&str] = &["bsa", "ba2"];

fn is_archive(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| {
            ARCHIVE_EXTENSIONS
                .iter()
                .any(|want| e.eq_ignore_ascii_case(want))
        })
}

/// The merged file view filtered to archives: which files exist and which
/// mod provides each, not what is packed inside them (no BSA/BA2 parsing
/// exists here). `rows` are the rows the game will see
/// (`GameAdapter::virtual_rows`).
#[must_use]
pub fn list_archives(rows: &[LoadoutEntryRow]) -> Vec<DirectoryEntry> {
    conflicts::merged_view_for_entries(rows)
        .into_iter()
        .filter(|entry| is_archive(&entry.relative_path))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn row(mod_id: i64, name: &str, dir: &Path, enabled: bool) -> LoadoutEntryRow {
        LoadoutEntryRow {
            mod_id,
            name: name.to_string(),
            source_path: dir.to_path_buf(),
            enabled,
            position: mod_id,
            version: None,
            status: modlab_core::loadout::STATUS_INSTALLED.to_string(),
            category: None,
            archive_path: None,
            source_host: None,
            page_url: None,
            game_versions: Vec::new(),
            dependencies: Vec::new(),
            loaders: Vec::new(),
            category_raw: None,
            category_nexus_id: None,
            nexus_mod_id: None,
            author: None,
            website: None,
            size_bytes: None,
            installed_at: None,
            downloaded_at: None,
        }
    }

    #[test]
    fn archives_keep_bsa_and_ba2_case_insensitively_from_enabled_mods_only() {
        let a = tempfile::tempdir().unwrap();
        let off = tempfile::tempdir().unwrap();
        fs::write(a.path().join("Mine.bsa"), b"a").unwrap();
        fs::write(a.path().join("Other.BA2"), b"a").unwrap();
        fs::write(a.path().join("Backup.bsa.bak"), b"a").unwrap();
        fs::write(a.path().join("Plugin.esp"), b"a").unwrap();
        fs::write(off.path().join("Hidden.bsa"), b"a").unwrap();
        let gone = a.path().join("not-here");
        let rows = vec![
            row(1, "A", a.path(), true),
            row(2, "Off", off.path(), false),
            row(3, "Gone", &gone, true),
        ];

        let mut names: Vec<String> = list_archives(&rows)
            .into_iter()
            .map(|e| e.relative_path)
            .collect();
        names.sort();

        assert_eq!(names, vec!["Mine.bsa", "Other.BA2"]);
    }
}
