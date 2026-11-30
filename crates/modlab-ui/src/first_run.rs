//! First launch: where the data goes.
//!
//! The host starts without an engine when no data folder is known yet
//! (`MODLAB_DATA_ROOT` unset and no `settings.json`). The window then shows
//! only the small « Où ranger les données de ModLab ? » dialog; nothing else
//! calls the host until [`confirm_data_root`] has opened the database, written
//! the setting and managed the engine state. These three commands are the only
//! ones that work before that point: none of them reads `AppState`.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use modlab_core::data_root::{self, Drive};
use serde::Serialize;
use tauri::{AppHandle, Manager};

use crate::{off_ui, AppState};

/// Facts the start-up keeps for the window: an error that stopped the engine
/// from opening the remembered folder, and a notice to show once.
#[derive(Default)]
pub(crate) struct StartupFacts {
    pub error: Mutex<Option<String>>,
    pub notice: Mutex<Option<String>>,
}

/// What start-up decided about the data folder.
pub(crate) struct Startup {
    /// The folder to open now. `None`: the window asks first.
    pub root: Option<PathBuf>,
    pub facts: StartupFacts,
}

/// The folder to open at start-up, from the process environment and the
/// remembered setting.
pub(crate) fn startup() -> Startup {
    startup_from(data_root::resolve_with_source())
}

/// A remembered folder (the setting) that is gone, or holds no database, is
/// NOT opened: `open_at` would create a new empty database there without a
/// word. The window is shown with « Le dossier de données « X » est
/// introuvable. » and an empty database is made only if the person picks a
/// folder in it. `MODLAB_DATA_ROOT` (development, tests) is the person's
/// explicit choice for that run and keeps the automatic creation.
fn startup_from(resolved: Option<data_root::Resolved>) -> Startup {
    let facts = StartupFacts::default();
    let root = match resolved {
        None => None,
        Some(found) if found.from_env => Some(found.root),
        Some(found) => match data_root::remembered_root_problem(&found.root) {
            None => Some(found.root),
            Some(problem) => {
                eprintln!("[données] {problem}");
                if let Ok(mut slot) = facts.error.lock() {
                    *slot = Some(problem);
                }
                None
            }
        },
    };
    Startup { root, facts }
}

/// A folder and what the person needs to judge it.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RootChoiceDto {
    path: String,
    /// ModLab data (a database) is already there.
    existing_data: bool,
    /// Size of what is in the folder now, 0 when empty or missing.
    size_bytes: u64,
    /// Room left on the disk that holds the folder.
    free_bytes: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DataRootStatus {
    /// The engine is open: the rest of the app can be shown.
    ready: bool,
    data_root: Option<String>,
    /// The folder to offer when not ready (absent only with no disk found).
    proposal: Option<RootChoiceDto>,
    /// Why the remembered folder could not be opened, in French.
    error: Option<String>,
}

fn describe(path: &Path) -> RootChoiceDto {
    RootChoiceDto {
        path: path.display().to_string(),
        existing_data: data_root::database_present(path),
        size_bytes: data_root::folder_size(path),
        free_bytes: free_bytes_at(path),
    }
}

fn launch_dir() -> PathBuf {
    std::env::current_dir().unwrap_or_default()
}

/// What to show when the engine is not open.
fn build_status(remembered: Option<PathBuf>, error: Option<String>) -> DataRootStatus {
    let proposal = match remembered {
        // The folder holds data but could not be opened: show that one. A
        // folder that is gone or empty is not proposed again: the person picks.
        Some(root) if data_root::database_present(&root) => Some(describe(&root)),
        _ => data_root::propose(
            &data_root::legacy_candidates(&launch_dir()),
            &local_drives(),
        )
        .map(|found| describe(&found.path)),
    };
    DataRootStatus {
        ready: false,
        data_root: None,
        proposal,
        error,
    }
}

/// Is the engine open, and if not, what should the dialog offer.
#[tauri::command]
pub(crate) async fn data_root_status(app: AppHandle) -> Result<DataRootStatus, String> {
    if let Some(state) = app.try_state::<AppState>() {
        return Ok(DataRootStatus {
            ready: true,
            data_root: Some(state.data_root.display().to_string()),
            proposal: None,
            error: None,
        });
    }
    let error = app
        .try_state::<StartupFacts>()
        .and_then(|facts| facts.error.lock().ok().and_then(|slot| slot.clone()));
    off_ui(move || Ok(build_status(data_root::resolve_data_root(), error))).await
}

/// Size and free room of a folder the person picked with « Changer… ».
#[tauri::command]
pub(crate) async fn describe_data_root(path: String) -> Result<RootChoiceDto, String> {
    off_ui(move || {
        let path = data_root::absolute(Path::new(path.trim())).map_err(|e| e.to_string())?;
        Ok(describe(&path))
    })
    .await
}

/// « Continuer » : open the database in the chosen folder, remember the
/// folder, and start the engine. The setting is written only once the folder
/// has been opened successfully.
#[tauri::command]
pub(crate) async fn confirm_data_root(app: AppHandle, path: String) -> Result<(), String> {
    off_ui(move || {
        if app.try_state::<AppState>().is_some() {
            return Err("Les données sont déjà ouvertes.".to_string());
        }
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return Err("Choisis un dossier.".to_string());
        }
        let root = data_root::absolute(Path::new(trimmed)).map_err(|e| e.to_string())?;
        crate::ipc_paths::validate_chosen_folder(&root)?;
        // Prove the folder works before remembering it.
        drop(crate::open_core(&root)?);
        let file = data_root::settings_file().ok_or_else(|| {
            "Impossible de retenir le dossier : %LOCALAPPDATA% est introuvable.".to_string()
        })?;
        data_root::write_setting(&file, &root).map_err(|e| e.to_string())?;
        crate::start_engine(&app, root)
    })
    .await
}

/// The notice start-up left for the person (once), if any.
#[tauri::command]
pub(crate) fn startup_notice(app: AppHandle) -> Option<String> {
    let facts = app.try_state::<StartupFacts>()?;
    let mut slot = facts.notice.lock().ok()?;
    slot.take()
}

/// Local fixed disks and their free room, for the suggestion.
#[cfg(windows)]
fn local_drives() -> Vec<Drive> {
    use windows::core::HSTRING;
    use windows::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives,
    };

    const DRIVE_FIXED: u32 = 3;
    // SAFETY: reads the system's drive list.
    let mask = unsafe { GetLogicalDrives() };
    let mut drives = Vec::new();
    for index in 0..26u8 {
        if mask & (1 << index) == 0 {
            continue;
        }
        let root = format!("{}:\\", char::from(b'A' + index));
        let wide = HSTRING::from(root.as_str());
        // SAFETY: reads the system, the string outlives the call.
        if unsafe { GetDriveTypeW(&wide) } != DRIVE_FIXED {
            continue;
        }
        let mut free = 0u64;
        // SAFETY: reads the system, writes one local.
        if unsafe { GetDiskFreeSpaceExW(&wide, Some(&mut free), None, None) }.is_ok() {
            drives.push(Drive {
                root: PathBuf::from(root),
                free_bytes: free,
            });
        }
    }
    drives
}

#[cfg(not(windows))]
fn local_drives() -> Vec<Drive> {
    Vec::new()
}

/// Free room on the disk holding `path` (or its nearest existing parent).
#[cfg(windows)]
pub(crate) fn free_bytes_at(path: &Path) -> Option<u64> {
    use windows::core::HSTRING;
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let mut probe = path;
    while !probe.is_dir() {
        probe = probe.parent()?;
    }
    let wide = HSTRING::from(probe.as_os_str());
    let mut free = 0u64;
    // SAFETY: reads the system, writes one local.
    unsafe { GetDiskFreeSpaceExW(&wide, Some(&mut free), None, None) }
        .ok()
        .map(|()| free)
}

#[cfg(not(windows))]
pub(crate) fn free_bytes_at(_path: &Path) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describing_a_folder_with_data_reports_size_and_the_database() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("db")).unwrap();
        std::fs::write(dir.path().join("db").join("modlab.db"), vec![0u8; 8]).unwrap();
        std::fs::write(dir.path().join("a.bin"), vec![0u8; 4]).unwrap();
        let found = describe(dir.path());
        assert!(found.existing_data);
        assert_eq!(found.size_bytes, 12);
    }

    fn resolved(root: &Path, from_env: bool) -> Option<data_root::Resolved> {
        Some(data_root::Resolved {
            root: root.to_path_buf(),
            from_env,
        })
    }

    #[test]
    fn a_remembered_folder_that_is_gone_is_not_created_and_the_window_is_told() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("data");
        let startup = startup_from(resolved(&gone, false));
        assert!(startup.root.is_none(), "the engine is not started");
        assert!(!gone.exists(), "no folder and no database were created");
        assert_eq!(
            startup.facts.error.lock().unwrap().as_deref(),
            Some(
                format!(
                    "Le dossier de données « {} » est introuvable.",
                    gone.display()
                )
                .as_str()
            )
        );
        // An existing folder without a database is the same story.
        std::fs::create_dir_all(&gone).unwrap();
        let startup = startup_from(resolved(&gone, false));
        assert!(startup.root.is_none());
        assert!(!gone.join("db").exists());
        // The dialog does not propose the missing folder again.
        let status = build_status(
            Some(gone.clone()),
            startup.facts.error.lock().unwrap().clone(),
        );
        assert!(status
            .proposal
            .is_none_or(|p| p.path != gone.display().to_string()));
        assert!(status.error.is_some());
    }

    #[test]
    fn a_remembered_folder_with_data_and_the_env_variable_still_open() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(data.join("db")).unwrap();
        std::fs::write(data.join("db").join("modlab.db"), b"x").unwrap();
        let startup = startup_from(resolved(&data, false));
        assert_eq!(startup.root, Some(data));
        assert!(startup.facts.error.lock().unwrap().is_none());
        // MODLAB_DATA_ROOT keeps the automatic creation, even when absent.
        let fresh = dir.path().join("dev");
        let startup = startup_from(resolved(&fresh, true));
        assert_eq!(startup.root, Some(fresh));
        assert!(startup.facts.error.lock().unwrap().is_none());
        assert!(startup_from(None).root.is_none());
    }

    #[test]
    fn describing_a_folder_that_does_not_exist_yet_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let found = describe(&dir.path().join("ModLab"));
        assert!(!found.existing_data);
        assert_eq!(found.size_bytes, 0);
    }

    #[cfg(windows)]
    #[test]
    fn this_machine_has_a_local_disk_with_a_free_space_reading() {
        let dir = tempfile::tempdir().unwrap();
        assert!(free_bytes_at(dir.path()).is_some());
        assert!(!local_drives().is_empty());
    }
}
