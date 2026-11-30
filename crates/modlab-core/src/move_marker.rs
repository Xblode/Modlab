//! A move that copies to another disk works in a staging folder next to the
//! destination (`…-.modlab-moving-<name>`, see [`crate::relocate`]). If the app
//! stops during the copy, that folder stays behind, possibly very large. This
//! module remembers each destination BEFORE the copy starts, in a small file
//! beside `settings.json` (it cannot live in the database: a data move carries
//! the database away), so that the next start can find and set aside what a
//! crash left. Nothing is ever deleted: a leftover goes to the internal trash
//! of its own disk, or stays and is reported with its path and size.

use std::fs;
use std::path::{Path, PathBuf};

use crate::{data_root, files, Result};

const FILE_NAME: &str = "moves-in-progress.json";
const FIELD: &str = "pending";

/// The marker file that goes with a settings file.
#[must_use]
pub fn file_beside(settings_file: &Path) -> PathBuf {
    settings_file.with_file_name(FILE_NAME)
}

fn read(marker: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(marker) else {
        return Vec::new();
    };
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|json| {
            json.get(FIELD)?.as_array().map(|list| {
                list.iter()
                    .filter_map(|item| item.as_str().map(str::to_string))
                    .collect()
            })
        })
        .unwrap_or_default()
}

fn write(marker: &Path, pending: &[String]) -> Result<()> {
    if let Some(parent) = marker.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut tmp = marker.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    fs::write(&tmp, serde_json::json!({ FIELD: pending }).to_string())?;
    fs::rename(&tmp, marker)?;
    Ok(())
}

/// Remember that a copy towards `to` is about to start.
pub fn record(marker: &Path, to: &Path) -> Result<()> {
    let mut pending = read(marker);
    let text = to.to_string_lossy().into_owned();
    if !pending.contains(&text) {
        pending.push(text);
    }
    write(marker, &pending)
}

/// The staging folders a copy towards `to` may have left, next to `to`.
#[must_use]
pub fn staging_folders(to: &Path) -> Vec<PathBuf> {
    let (Some(parent), Some(name)) = (to.parent(), to.file_name()) else {
        return Vec::new();
    };
    let suffix = format!(".modlab-moving-{}", name.to_string_lossy());
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            entry.file_name().to_string_lossy().ends_with(&suffix)
                && entry.file_type().is_ok_and(|kind| kind.is_dir())
        })
        .map(|entry| entry.path())
        .collect()
}

/// The move towards `to` is over: forget it. Best effort.
pub fn forget(marker: &Path, to: &Path) {
    let text = to.to_string_lossy().into_owned();
    let mut pending = read(marker);
    let before = pending.len();
    pending.retain(|kept| *kept != text);
    if pending.len() != before {
        let _ = write(marker, &pending);
    }
}

/// The move towards `to` failed: forget it unless a staging folder is still
/// there (the person was told where; the next start reports it again).
pub fn settle(marker: &Path, to: &Path) {
    if staging_folders(to).is_empty() {
        forget(marker, to);
    }
}

/// What a start found of an interrupted copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leftover {
    pub path: PathBuf,
    pub bytes: u64,
    /// Where it went (the internal trash of its disk). `None`: it stayed.
    pub kept_in: Option<PathBuf>,
    /// Why it stayed (French), when `kept_in` is `None`.
    pub stayed: Option<String>,
}

/// At start-up: for every remembered destination, send the staging folders
/// that a crash left to the internal trash of their own disk (`data_root` is
/// the root in use). A destination with nothing left is forgotten; one whose
/// leftover could not be set aside stays remembered and is reported again.
pub fn recover(marker: &Path, data_root: &Path) -> Vec<Leftover> {
    let pending = read(marker);
    let mut report = Vec::new();
    let mut still = Vec::new();
    for text in pending {
        let to = PathBuf::from(&text);
        let mut kept_back = false;
        for staging in staging_folders(&to) {
            let bytes = data_root::folder_size(&staging);
            match files::move_to_trash(data_root, &staging) {
                Ok(kept) => report.push(Leftover {
                    path: staging,
                    bytes,
                    kept_in: Some(kept),
                    stayed: None,
                }),
                Err(err) => {
                    kept_back = true;
                    report.push(Leftover {
                        path: staging,
                        bytes,
                        kept_in: None,
                        stayed: Some(err.to_string()),
                    });
                }
            }
        }
        if kept_back {
            still.push(text);
        }
    }
    if read(marker).len() != still.len() {
        let _ = write(marker, &still);
    }
    report
}

/// The sentence for the start-up notice; `None` when nothing was left.
#[must_use]
pub fn sentence(report: &[Leftover]) -> Option<String> {
    if report.is_empty() {
        return None;
    }
    let parts: Vec<String> = report
        .iter()
        .map(|left| match &left.kept_in {
            Some(kept) => format!(
                "Un déplacement avait été interrompu : la copie incomplète ({}, {}) a été mise dans la corbeille de ModLab ({}). Rien n'a été supprimé.",
                left.path.display(),
                crate::trash::format_size(left.bytes),
                kept.display()
            ),
            None => format!(
                "Un déplacement avait été interrompu : une copie incomplète ({}) est restée ici : {}. À toi de voir s'il faut la supprimer ({}).",
                crate::trash::format_size(left.bytes),
                left.path.display(),
                left.stayed.as_deref().unwrap_or("raison inconnue")
            ),
        })
        .collect();
    Some(parts.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn staging_of(to: &Path) -> PathBuf {
        let name = to.file_name().unwrap().to_string_lossy().into_owned();
        to.parent()
            .unwrap()
            .join(format!("123-456-1-.modlab-moving-{name}"))
    }

    #[test]
    fn a_remembered_destination_is_found_and_forgotten() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = file_beside(&tmp.path().join("local").join("settings.json"));
        let to = tmp.path().join("far").join("pack");
        record(&marker, &to).unwrap();
        record(&marker, &to).unwrap();
        assert_eq!(read(&marker).len(), 1, "once, however many times");
        forget(&marker, &to);
        assert!(read(&marker).is_empty());
    }

    #[test]
    fn a_leftover_staging_folder_goes_to_the_trash_with_its_size_and_nothing_is_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        fs::create_dir_all(&data).unwrap();
        let marker = tmp.path().join("local").join(FILE_NAME);
        let to = tmp.path().join("far").join("pack");
        let staging = staging_of(&to);
        fs::create_dir_all(staging.join("mods")).unwrap();
        fs::write(staging.join("mods").join("a.jar"), b"12345").unwrap();
        // A look-alike for ANOTHER destination is not touched.
        let other = staging_of(&tmp.path().join("far").join("other"));
        fs::create_dir_all(&other).unwrap();
        record(&marker, &to).unwrap();

        let report = recover(&marker, &data);

        assert_eq!(report.len(), 1);
        assert_eq!(report[0].path, staging);
        assert_eq!(report[0].bytes, 5);
        let kept = report[0].kept_in.clone().expect("set aside");
        assert!(!staging.exists());
        assert!(
            kept.join("mods").join("a.jar").is_file(),
            "moved whole, not deleted"
        );
        assert!(other.is_dir());
        assert!(read(&marker).is_empty(), "settled once");
        let text = sentence(&report).unwrap();
        assert!(text.contains("interrompu"), "{text}");
        assert!(recover(&marker, &data).is_empty());
    }

    #[test]
    fn a_destination_with_nothing_left_is_just_forgotten() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join(FILE_NAME);
        record(&marker, &tmp.path().join("far").join("pack")).unwrap();
        assert!(recover(&marker, tmp.path()).is_empty());
        assert!(read(&marker).is_empty());
    }

    #[test]
    fn a_failed_move_keeps_the_memory_while_a_staging_folder_is_still_there() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join(FILE_NAME);
        let to = tmp.path().join("far").join("pack");
        fs::create_dir_all(staging_of(&to)).unwrap();
        record(&marker, &to).unwrap();
        settle(&marker, &to);
        assert_eq!(read(&marker).len(), 1);
        fs::remove_dir(staging_of(&to)).unwrap();
        settle(&marker, &to);
        assert!(read(&marker).is_empty());
    }
}
