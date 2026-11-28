//! One folder, listed for the Répertoire tab. Read-only and not recursive.
//! Deciding which folder may be listed is the host's job (`ipc_paths`):
//! this module lists the one it is given.

use std::path::Path;

use crate::game_adapter::PathKind;
use crate::{CoreError, Result};

/// One child of a folder.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DirEntryDto {
    pub name: String,
    pub kind: PathKind,
}

/// Immediate children of a directory. Directories first, then files, each
/// group ordered by name (case-insensitive). Not recursive.
pub fn list_dir(dir: &Path) -> Result<Vec<DirEntryDto>> {
    if !dir.is_dir() {
        return Err(CoreError::Message(format!(
            "Pas un dossier : {}",
            dir.display()
        )));
    }
    let unreadable = |e: std::io::Error| CoreError::Message(format!("Lecture impossible : {e}"));
    let mut rows = Vec::new();
    for entry in std::fs::read_dir(dir).map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        let Ok(ty) = entry.file_type() else {
            continue;
        };
        rows.push(DirEntryDto {
            name: entry.file_name().to_string_lossy().into_owned(),
            kind: if ty.is_dir() {
                PathKind::Dir
            } else {
                PathKind::File
            },
        });
    }
    rows.sort_by(|a, b| {
        let rank = |kind: PathKind| match kind {
            PathKind::Dir => 0,
            PathKind::File => 1,
        };
        rank(a.kind)
            .cmp(&rank(b.kind))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_come_first_then_files_each_ordered_by_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Zed.exe"), b"x").unwrap();
        std::fs::write(dir.path().join("b.txt"), b"b").unwrap();
        std::fs::create_dir(dir.path().join("Data")).unwrap();

        let rows = list_dir(dir.path()).unwrap();

        let names: Vec<_> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["Data", "b.txt", "Zed.exe"]);
        assert_eq!(rows[0].kind, PathKind::Dir);
        assert_eq!(rows[1].kind, PathKind::File);
        let json = serde_json::to_value(&rows[0]).unwrap();
        assert_eq!(json["name"], "Data");
        assert_eq!(json["kind"], "dir");
    }

    #[test]
    fn a_file_or_a_missing_folder_is_refused_in_french() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, b"x").unwrap();
        for bad in [file, dir.path().join("nope")] {
            let err = list_dir(&bad).unwrap_err();
            assert!(err.to_string().starts_with("Pas un dossier : "), "{err}");
        }
    }
}
