//! « Libérer de l'espace » (Réglages → Confidentialité → Suppression).
//!
//! Thin wrappers around `modlab_core::free_space`: the Core decides which
//! archives are no longer needed (every line installed, a game that extracts
//! its archives), moves them to the internal trash and journals; this file only
//! adds what only the host knows (a mod operation, a transfer or the background
//! pass is running), the thread (never the UI thread) and the DTOs.
//!
//! Two commands:
//! - `free_space_preview`: « N archives, X Go récupérables ». Moves nothing.
//! - `free_space_run`: moves the archives the person confirmed (by id). Holds
//!   the same app-wide claim as « Vider la corbeille » (`claim_free_space_run`)
//!   from the checks to the end, so no mod operation can start in between.

use crate::commands::trash::refuse_if_busy;
use crate::reconcile::ReconcileTask;
use crate::{off_ui, registry, AppState};
use modlab_core::free_space::{self, FreeItem, Left};
use serde::Serialize;
use tauri::{AppHandle, Manager};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FreeItemDto {
    pub archive_id: i64,
    pub file_name: String,
    pub bytes: u64,
}

impl From<FreeItem> for FreeItemDto {
    fn from(item: FreeItem) -> Self {
        Self {
            archive_id: item.archive_id,
            file_name: item.file_name,
            bytes: item.bytes,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LeftDto {
    pub archive_id: i64,
    pub file_name: String,
    pub reason: String,
}

impl From<Left> for LeftDto {
    fn from(left: Left) -> Self {
        Self {
            archive_id: left.archive_id,
            file_name: left.file_name,
            reason: left.reason,
        }
    }
}

/// What freeing would do, measured on the disk.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FreePreviewDto {
    pub items: Vec<FreeItemDto>,
    pub bytes: u64,
}

/// What `free_space_run` did.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FreeReportDto {
    pub freed: Vec<FreeItemDto>,
    pub freed_bytes: u64,
    /// No longer concerned when their turn came: nothing changed.
    pub skipped: Vec<LeftDto>,
    /// The move or the write failed: the file is back, the row unchanged.
    pub failed: Vec<LeftDto>,
    pub journal_error: Option<String>,
}

/// « N archives, X Go récupérables ». Reads the database briefly, then the
/// disk without the lock; moves nothing.
#[tauri::command]
pub(crate) async fn free_space_preview(app: AppHandle) -> Result<FreePreviewDto, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        run_preview(&state)
    })
    .await
}

/// Move the confirmed archives to the internal trash.
#[tauri::command]
pub(crate) async fn free_space_run(
    app: AppHandle,
    archive_ids: Vec<i64>,
) -> Result<FreeReportDto, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        let background = app
            .try_state::<ReconcileTask>()
            .is_some_and(|task| task.is_running());
        run_free(&state, background, &archive_ids)
    })
    .await
}

/// The body of `free_space_preview`, without the Tauri wrapper.
pub(crate) fn run_preview(state: &AppState) -> Result<FreePreviewDto, String> {
    let found = {
        let core = state.core.lock().map_err(|e| e.to_string())?;
        free_space::candidates(&core, registry()).map_err(|e| e.to_string())?
    };
    // The files are measured with the database free.
    let preview = free_space::measure(&found);
    Ok(FreePreviewDto {
        bytes: preview.bytes,
        items: preview.items.into_iter().map(FreeItemDto::from).collect(),
    })
}

/// The body of `free_space_run`, without the Tauri wrapper. The busy claim is
/// held from the first check to the end.
pub(crate) fn run_free(
    state: &AppState,
    background_pass: bool,
    archive_ids: &[i64],
) -> Result<FreeReportDto, String> {
    let _run = state.claim_free_space_run()?;
    refuse_if_busy(state, background_pass)?;
    let core = state.core.lock().map_err(|e| e.to_string())?;
    let report = free_space::free(&core, &state.data_root, registry(), archive_ids)
        .map_err(|e| e.to_string())?;
    eprintln!(
        "[espace] {} archive(s) à la corbeille ({} octets), {} ignorée(s), {} en échec",
        report.freed.len(),
        report.freed_bytes(),
        report.skipped.len(),
        report.failed.len()
    );
    for left in report.failed.iter().chain(&report.skipped) {
        eprintln!("[espace]   {} : {}", left.file_name, left.reason);
    }
    Ok(FreeReportDto {
        freed_bytes: report.freed_bytes(),
        freed: report.freed.into_iter().map(FreeItemDto::from).collect(),
        skipped: report.skipped.into_iter().map(LeftDto::from).collect(),
        failed: report.failed.into_iter().map(LeftDto::from).collect(),
        journal_error: report.journal_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use modlab_core::download::{attach_to_loadout, capture_unmerged_with_origin};
    use modlab_core::{download, install, loadout, Core};
    use std::collections::HashSet;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicBool;
    use std::sync::Mutex;

    fn state(data: &Path) -> AppState {
        AppState {
            core: Mutex::new(Core::open_in_memory().unwrap()),
            data_root: data.to_path_buf(),
            game_running: AtomicBool::new(false),
            session_stop: AtomicBool::new(false),
            minecraft_pid: Mutex::new(None),
            active_session_loadout: Mutex::new(None),
            active_game: Mutex::new(None),
            active_loadout: Mutex::new(None),
            in_flight: Mutex::new(Vec::new()),
            browser_page: Mutex::new(None),
            pending_origins: Mutex::new(Vec::new()),
            last_session: Mutex::new(None),
            busy_mods: Mutex::new(HashSet::new()),
            msa_pending: Mutex::new(None),
        }
    }

    /// An installed line of `game` on a real archive file.
    fn installed_line(state: &AppState, game: &str, file_name: &str) -> (i64, i64, PathBuf) {
        let core = state.core.lock().unwrap();
        let lo = loadout::create(&core, game, file_name).unwrap().id;
        let path = state.data_root.join("downloads").join(file_name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"archive bytes").unwrap();
        let id =
            capture_unmerged_with_origin(&core, "https://x.test/a", file_name, &path, None, None)
                .unwrap()
                .id();
        let mod_id = attach_to_loadout(&core, id, lo, None).unwrap();
        let dir = install::mod_dir(&state.data_root, mod_id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.txt"), b"x").unwrap();
        download::mark_installed(&core, mod_id, &dir).unwrap();
        (lo, mod_id, path)
    }

    #[test]
    fn skyrim_archives_are_offered_and_minecraft_archives_never() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        let (_, _, skyrim) = installed_line(&state, "skyrimse", "lux.7z");
        let (_, _, minecraft) = installed_line(&state, "minecraft", "sodium.jar");

        let preview = run_preview(&state).unwrap();

        assert_eq!(preview.items.len(), 1);
        assert_eq!(preview.items[0].file_name, "lux.7z");
        assert_eq!(preview.bytes, 13);
        let report = run_free(&state, false, &[preview.items[0].archive_id]).unwrap();
        assert_eq!(report.freed.len(), 1);
        assert_eq!(report.freed_bytes, 13);
        assert!(!skyrim.exists());
        assert!(minecraft.is_file(), "Minecraft keeps its archives");
        // Nothing is left to free.
        assert!(run_preview(&state).unwrap().items.is_empty());
    }

    #[test]
    fn a_mod_operation_in_progress_refuses_and_moves_nothing() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        let (_, mod_id, path) = installed_line(&state, "skyrimse", "lux.7z");
        let id = run_preview(&state).unwrap().items[0].archive_id;
        let _claim = state.claim_mod(mod_id + 100).unwrap();

        let err = run_free(&state, false, &[id]).err().unwrap();

        assert!(err.contains("Un mod est en cours"), "{err}");
        assert!(path.is_file());
    }

    #[test]
    fn while_space_is_freed_no_mod_operation_and_no_trash_run_can_start() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        let _run = state.claim_free_space_run().unwrap();

        assert!(state
            .claim_mod(1)
            .err()
            .unwrap()
            .contains("espace est en train d'être libéré"));
        assert!(state.claim_trash_run().is_err());
        assert!(state.claim_free_space_run().is_err());
        drop(_run);
        // Released afterwards.
        assert!(state.claim_mod(1).is_ok());
    }

    #[test]
    fn the_trash_run_blocks_it_too_and_the_claim_is_released_after_a_refusal() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        {
            let _trash = state.claim_trash_run().unwrap();
            let err = state.claim_free_space_run().err().unwrap();
            assert!(err.contains("corbeille"), "{err}");
        }
        let (_, _, path) = installed_line(&state, "skyrimse", "lux.7z");
        let id = run_preview(&state).unwrap().items[0].archive_id;
        // The background pass is still running: refused, and the claim goes.
        assert!(run_free(&state, true, &[id]).is_err());
        assert!(state.claim_mod(1).is_ok(), "no claim left behind");
        assert!(path.is_file());
    }

    #[test]
    fn a_download_in_progress_refuses() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        let (_, _, path) = installed_line(&state, "skyrimse", "lux.7z");
        let id = run_preview(&state).unwrap().items[0].archive_id;
        state
            .in_flight
            .lock()
            .unwrap()
            .push(crate::downloads::InFlight {
                download_id: 1,
                loadout_id: 1,
                file_name: "x.zip".into(),
                url: "https://example.test/x".into(),
                path: data.path().join("x.zip"),
                expected_size: None,
            });

        let err = run_free(&state, false, &[id]).err().unwrap();

        assert!(err.contains("téléchargement"), "{err}");
        assert!(path.is_file());
    }
}
