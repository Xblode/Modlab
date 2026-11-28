//! The vanilla check as the UI reads it: [`crate::vanilla`] does the walk,
//! this module turns its answer into the JSON the Réglages page shows and
//! works out which folders to walk from the game's effective path slots.
//!
//! Read-only. Nothing is deleted or written.

use std::path::{Path, PathBuf};

use modlab_core::game_adapter::{PathKind, SlotPath};
use serde::Serialize;

use crate::vanilla;

/// One top-level `Data/` name that is not part of a vanilla Skyrim install.
/// A directory is not expanded; config files inside it are in `configs`.
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VanillaExtraDto {
    /// Relative to `Data/`, `/`-separated.
    pub path: String,
    pub kind: PathKind,
}

/// Where a config path is relative to.
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum VanillaLocation {
    Data,
    Documents,
    Install,
}

/// A config file kept apart from [`VanillaExtraDto`].
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VanillaConfigDto {
    /// Relative to `location`, `/`-separated.
    pub path: String,
    pub location: VanillaLocation,
}

/// One path the scan could not read.
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VanillaUnreadableDto {
    pub path: String,
    pub location: VanillaLocation,
    pub reason: String,
}

/// Read-only vanilla check. `scanned` is false when no `Data/` path is
/// known, which is distinct from a scan that found nothing.
/// `documents_scanned` is false when the INI folder could not be opened.
/// Neither list is a promise that stock files are present.
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VanillaScanDto {
    pub scanned: bool,
    pub documents_scanned: bool,
    pub extras: Vec<VanillaExtraDto>,
    pub configs: Vec<VanillaConfigDto>,
    pub unreadable: Vec<VanillaUnreadableDto>,
}

impl VanillaScanDto {
    fn not_scanned() -> Self {
        Self {
            scanned: false,
            documents_scanned: false,
            extras: Vec::new(),
            configs: Vec::new(),
            unreadable: Vec::new(),
        }
    }
}

fn location(location: vanilla::Location) -> VanillaLocation {
    match location {
        vanilla::Location::Data => VanillaLocation::Data,
        vanilla::Location::Documents => VanillaLocation::Documents,
        vanilla::Location::Install => VanillaLocation::Install,
    }
}

/// The walk's answer in the shape the UI reads.
#[must_use]
pub fn scan_dto(scan: vanilla::VanillaScan) -> VanillaScanDto {
    VanillaScanDto {
        scanned: true,
        documents_scanned: scan.documents_scanned,
        extras: scan
            .extras
            .into_iter()
            .map(|extra| VanillaExtraDto {
                path: extra.path,
                kind: match extra.kind {
                    vanilla::ExtraKind::Dir => PathKind::Dir,
                    vanilla::ExtraKind::File => PathKind::File,
                },
            })
            .collect(),
        configs: scan
            .configs
            .into_iter()
            .map(|config| VanillaConfigDto {
                path: config.path,
                location: location(config.location),
            })
            .collect(),
        unreadable: scan
            .unreadable
            .into_iter()
            .map(|entry| VanillaUnreadableDto {
                path: entry.path,
                location: location(entry.location),
                reason: match entry.problem {
                    vanilla::ReadProblem::Io(err) => format!("Lecture impossible : {err}"),
                    vanilla::ReadProblem::EscapesRoot => "Hors du dossier analysé".to_string(),
                },
            })
            .collect(),
    }
}

/// `Data/`, the install root (for `Skyrim.ccc`) and the INI folder from the
/// effective path slots (override else detection). The INI folder is the
/// parent of the `prefs_ini` slot, otherwise `my_games_dir()`: the same
/// rule the game page uses.
///
/// No `Data/` path is an empty scan (`scanned: false`), not an error. A
/// `Data/` path that is not a folder is an error.
pub fn scan_from_slots(slots: &[SlotPath]) -> Result<VanillaScanDto, String> {
    let slot = |id: &str| -> Option<&Path> {
        slots
            .iter()
            .find(|slot| slot.id == id)
            .map(|slot| slot.path.as_path())
    };
    let documents: Option<PathBuf> = slot("prefs_ini")
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .or_else(crate::my_games_dir);
    let Some(data_dir) = slot("data_dir") else {
        return Ok(VanillaScanDto::not_scanned());
    };
    if !data_dir.is_dir() {
        return Err(format!("Pas un dossier : {}", data_dir.display()));
    }
    vanilla::scan(data_dir, slot("root"), documents.as_deref())
        .map(scan_dto)
        .map_err(|e| format!("Lecture impossible : {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(id: &str, path: &Path) -> SlotPath {
        SlotPath {
            id: id.to_string(),
            path: path.to_path_buf(),
        }
    }

    #[test]
    fn read_problems_are_translated_for_the_ui() {
        let dto = scan_dto(vanilla::VanillaScan {
            extras: Vec::new(),
            configs: Vec::new(),
            documents_scanned: false,
            unreadable: vec![
                vanilla::Unreadable {
                    path: "link".into(),
                    location: vanilla::Location::Data,
                    problem: vanilla::ReadProblem::EscapesRoot,
                },
                vanilla::Unreadable {
                    path: "SKSE".into(),
                    location: vanilla::Location::Documents,
                    problem: vanilla::ReadProblem::Io("access denied".into()),
                },
            ],
        });
        assert!(dto.scanned);
        assert_eq!(dto.unreadable[0].reason, "Hors du dossier analysé");
        assert_eq!(
            dto.unreadable[1].reason,
            "Lecture impossible : access denied"
        );
        let wire = serde_json::to_value(&dto).unwrap();
        assert_eq!(wire["unreadable"][0]["location"], "data");
        assert_eq!(wire["unreadable"][1]["location"], "documents");
        assert_eq!(wire["unreadable"][0]["path"], "link");
    }

    #[test]
    fn no_data_folder_is_an_empty_scan_and_a_file_is_an_error() {
        let empty = scan_from_slots(&[]).unwrap();
        let wire = serde_json::to_value(&empty).unwrap();
        assert_eq!(wire["scanned"], false);
        assert_eq!(wire["documentsScanned"], false);
        assert_eq!(wire["extras"], serde_json::json!([]));

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("Data");
        std::fs::write(&file, b"x").unwrap();
        let err = scan_from_slots(&[slot("data_dir", &file)]).unwrap_err();
        assert!(err.starts_with("Pas un dossier"), "{err}");
    }

    #[test]
    fn the_ini_folder_follows_the_prefs_slot() {
        let game = tempfile::tempdir().unwrap();
        let docs = tempfile::tempdir().unwrap();
        let data = game.path().join("Data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(game.path().join("Skyrim.ccc"), b"ccFromCcc.esl\r\n").unwrap();
        std::fs::write(data.join("Skyrim.esm"), b"vanilla").unwrap();
        std::fs::write(data.join("ccFromCcc.esl"), b"cc").unwrap();
        std::fs::write(data.join("OnlyInFixture.esp"), b"mod").unwrap();
        std::fs::write(data.join("custom.ini"), b"cfg").unwrap();
        std::fs::write(docs.path().join("Skyrim.ini"), b"ini").unwrap();
        std::fs::write(docs.path().join("extra.ini"), b"extra").unwrap();

        let dto = scan_from_slots(&[
            slot("root", game.path()),
            slot("data_dir", &data),
            slot("prefs_ini", &docs.path().join("SkyrimPrefs.ini")),
        ])
        .unwrap();

        assert!(dto.scanned && dto.documents_scanned);
        assert_eq!(
            dto.extras,
            vec![VanillaExtraDto {
                path: "OnlyInFixture.esp".into(),
                kind: PathKind::File,
            }]
        );
        assert_eq!(
            dto.configs,
            vec![
                VanillaConfigDto {
                    path: "custom.ini".into(),
                    location: VanillaLocation::Data,
                },
                VanillaConfigDto {
                    path: "extra.ini".into(),
                    location: VanillaLocation::Documents,
                },
            ]
        );
        let wire = serde_json::to_value(&dto).unwrap();
        assert_eq!(wire["extras"][0]["kind"], "file");
        assert_eq!(wire["configs"][1]["location"], "documents");
    }
}
