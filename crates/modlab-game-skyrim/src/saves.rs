//! Skyrim save files (`.ess`) found on disk.

use std::path::Path;

use serde::Serialize;

/// One save file, as found on disk. There is no revision here: the Core has
/// no way yet to know which loadout revision was active when a save was
/// written, so this only ever lists what is on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveFile {
    pub file_name: String,
    pub size_bytes: u64,
    /// Unix seconds. The client formats it for display.
    pub modified_at: Option<i64>,
}

/// The `.ess` files directly inside `dir`, last file name first (plain,
/// case-sensitive string order). A missing or unreadable folder is an empty
/// list, not an error: a fresh install has no saves yet.
#[must_use]
pub fn list_saves(dir: &Path) -> Vec<SaveFile> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut saves: Vec<SaveFile> = entries
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.path()
                .extension()
                .and_then(|x| x.to_str())
                .is_some_and(|x| x.eq_ignore_ascii_case("ess"))
        })
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            let modified_at = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
            Some(SaveFile {
                file_name: e.file_name().to_string_lossy().into_owned(),
                size_bytes: meta.len(),
                modified_at,
            })
        })
        .collect();
    saves.sort_by(|a, b| b.file_name.cmp(&a.file_name));
    saves
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn saves_keep_ess_files_and_sort_by_name_descending() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        fs::write(path.join("save2.ess"), b"22").unwrap();
        fs::write(path.join("Save10.ESS"), b"1").unwrap();
        fs::write(path.join("autosave.ess"), b"333").unwrap();
        fs::write(path.join("x.skse"), b"x").unwrap();
        fs::write(path.join("y.txt"), b"y").unwrap();
        fs::write(path.join("noext"), b"z").unwrap();
        fs::create_dir_all(path.join("folder.ess")).unwrap();

        let saves = list_saves(path);

        let names: Vec<&str> = saves.iter().map(|s| s.file_name.as_str()).collect();
        // Plain string order, case-sensitive, last name first.
        assert_eq!(
            names,
            vec!["save2.ess", "folder.ess", "autosave.ess", "Save10.ESS"]
        );
        let save2 = saves.iter().find(|s| s.file_name == "save2.ess").unwrap();
        assert_eq!(save2.size_bytes, 2);
        assert!(save2.modified_at.is_some_and(|secs| secs > 1_000_000_000));
        assert!(list_saves(&path.join("missing")).is_empty());
    }

    #[test]
    fn a_save_serializes_in_camel_case() {
        let save = SaveFile {
            file_name: "s.ess".into(),
            size_bytes: 5,
            modified_at: None,
        };
        assert_eq!(
            serde_json::to_value(&save).unwrap(),
            serde_json::json!({"fileName": "s.ess", "sizeBytes": 5, "modifiedAt": null})
        );
    }
}
