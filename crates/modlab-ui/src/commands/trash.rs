//! « Vider la corbeille » (Réglages → Confidentialité → Suppression).
//!
//! Thin wrappers around `modlab_core::trash`: the Core decides and journals,
//! this file only adds what only the host knows (a mod operation, a transfer
//! or the background pass is running), the Windows recycle bin
//! (`win_recycler`), the thread (never the UI thread) and the DTOs.
//!
//! Four commands:
//! - `trash_summary`: how many items, how big. Reads the disk, no lock.
//! - `trash_preview`: before anything happens, what would go to the Windows
//!   bin and what cannot (too big, no room, no bin), with the reasons. Sends
//!   and deletes nothing.
//! - `empty_trash`: every top-level item goes to the Windows recycle bin.
//!   Nothing is deleted. Items the bin cannot take stay and come back in
//!   `tooBig`.
//! - `delete_unrecyclable_trash`: the one permanent deletion of the project,
//!   for names listed in `tooBig` that the user confirmed in a dedicated
//!   dialog. The Core re-checks that each item is really unrecyclable.
//!
//! `empty_trash` and `delete_unrecyclable_trash` hold the whole app's busy
//! claim (`AppState::claim_trash_run`) from the checks to the end, so no mod
//! operation can start in between. The folder sizes are measured before the
//! database lock is taken, not under it.

use crate::reconcile::ReconcileTask;
use crate::win_recycler::WindowsRecycler;
use crate::{off_ui, AppState};
use modlab_core::trash::{self, ItemOutcome, Recycler};
use serde::Serialize;
use tauri::{AppHandle, Manager};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TrashSummaryDto {
    pub items: usize,
    pub bytes: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TrashItemDto {
    pub name: String,
    pub bytes: u64,
    pub reason: Option<String>,
}

impl From<ItemOutcome> for TrashItemDto {
    fn from(item: ItemOutcome) -> Self {
        Self {
            name: item.name,
            bytes: item.bytes,
            reason: item.reason,
        }
    }
}

fn dtos(items: Vec<ItemOutcome>) -> Vec<TrashItemDto> {
    items.into_iter().map(TrashItemDto::from).collect()
}

/// What `trash_preview` found.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TrashPreviewDto {
    pub items: usize,
    pub bytes: u64,
    pub going_items: usize,
    pub going_bytes: u64,
    /// Items the Windows bin cannot receive, each with its reason.
    pub blocked: Vec<TrashItemDto>,
    /// Items the bin would take if it had room (full, or filled by the items
    /// before). Never offered for deletion: empty the Windows bin, try again.
    pub no_room: Vec<TrashItemDto>,
    /// What could not be read while listing (a trash skipped), in French.
    pub warnings: Vec<String>,
}

/// What `empty_trash` did. `too_big` is what the interface offers to delete
/// for good, after its own second confirmation. `lost` is an incident: items
/// that left the trash without reaching the Windows bin.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EmptyTrashDto {
    pub sent: Vec<TrashItemDto>,
    pub stayed: Vec<TrashItemDto>,
    pub too_big: Vec<TrashItemDto>,
    /// Kept for lack of room in the Windows bin. Never offered for deletion.
    pub no_room: Vec<TrashItemDto>,
    pub vanished: Vec<TrashItemDto>,
    pub lost: Vec<TrashItemDto>,
    pub archives_released: usize,
    pub journal_error: Option<String>,
    pub warnings: Vec<String>,
}

/// What `delete_unrecyclable_trash` did.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DeleteTrashDto {
    pub deleted: Vec<TrashItemDto>,
    pub sent: Vec<TrashItemDto>,
    pub kept: Vec<TrashItemDto>,
    pub vanished: Vec<String>,
    pub lost: Vec<TrashItemDto>,
    pub archives_released: usize,
    pub journal_error: Option<String>,
    pub warnings: Vec<String>,
}

/// How many items the internal trash holds and how big they are. Walks every
/// folder, so off the UI thread. Takes no lock on the database.
#[tauri::command]
pub(crate) async fn trash_summary(app: AppHandle) -> Result<TrashSummaryDto, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        let summary = trash::summary(&state.data_root).map_err(|e| e.to_string())?;
        Ok(TrashSummaryDto {
            items: summary.items,
            bytes: summary.bytes,
        })
    })
    .await
}

/// What emptying would do, without doing anything. Reads the disk, the
/// registry and the size of the Windows bin; takes no lock.
#[tauri::command]
pub(crate) async fn trash_preview(app: AppHandle) -> Result<TrashPreviewDto, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        // COM is initialized on this worker thread and undone when it drops.
        let recycler = WindowsRecycler::new();
        run_preview(&state, &recycler)
    })
    .await
}

/// Send the content of the internal trash to the Windows recycle bin.
#[tauri::command]
pub(crate) async fn empty_trash(app: AppHandle) -> Result<EmptyTrashDto, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        let background = app
            .try_state::<ReconcileTask>()
            .is_some_and(|task| task.is_running());
        let recycler = WindowsRecycler::new();
        run_empty(&state, &recycler, background)
    })
    .await
}

/// Delete for good the named items of `tooBig` the user confirmed. See
/// `modlab_core::trash::delete_unrecyclable` for the safeguards.
#[tauri::command]
pub(crate) async fn delete_unrecyclable_trash(
    app: AppHandle,
    names: Vec<String>,
) -> Result<DeleteTrashDto, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        let background = app
            .try_state::<ReconcileTask>()
            .is_some_and(|task| task.is_running());
        let recycler = WindowsRecycler::new();
        run_delete(&state, &recycler, background, &names)
    })
    .await
}

/// Refuse while something may still need a file back from the trash: the
/// rollback guards of a download's verification put their file back from
/// there, and the background pass moves duplicates there. (A mod operation is
/// refused by `claim_trash_run`, which the caller already holds.)
pub(crate) fn refuse_if_busy(state: &AppState, background_pass: bool) -> Result<(), String> {
    let transferring = state
        .in_flight
        .lock()
        .map_err(|e| e.to_string())?
        .iter()
        .next()
        .is_some();
    if transferring {
        return Err("Un téléchargement est en cours : réessaie quand il est fini.".into());
    }
    if background_pass {
        return Err(
            "La vérification des archives en arrière-plan n'est pas terminée : réessaie dans un moment."
                .into(),
        );
    }
    Ok(())
}

/// The body of `trash_preview`, without the Tauri wrapper.
pub(crate) fn run_preview(
    state: &AppState,
    recycler: &dyn Recycler,
) -> Result<TrashPreviewDto, String> {
    let preview = trash::preview(&state.data_root, recycler).map_err(|e| e.to_string())?;
    Ok(TrashPreviewDto {
        items: preview.total.items,
        bytes: preview.total.bytes,
        going_items: preview.going.items,
        going_bytes: preview.going.bytes,
        blocked: dtos(preview.blocked),
        no_room: dtos(preview.no_room),
        warnings: preview.warnings,
    })
}

/// The body of `empty_trash`, without the Tauri wrapper. The busy claim is
/// held from the first check to the end (no mod operation can start); the
/// sizes are measured BEFORE the database lock is taken, which is held only
/// for the sends and the journal (a rename on one volume is short).
pub(crate) fn run_empty(
    state: &AppState,
    recycler: &dyn Recycler,
    background_pass: bool,
) -> Result<EmptyTrashDto, String> {
    let _run = state.claim_trash_run()?;
    refuse_if_busy(state, background_pass)?;
    let (items, warnings) =
        trash::list_with_warnings(&state.data_root).map_err(|e| e.to_string())?;
    let core = state.core.lock().map_err(|e| e.to_string())?;
    let report = trash::empty_listed(&core, recycler, &items).map_err(|e| e.to_string())?;
    eprintln!(
        "[trash] vidage : {} envoyé(s), {} resté(s), {} trop gros, {} sans place, {} disparu(s), {} PERDU(S)",
        report.sent.len(),
        report.stayed.len(),
        report.too_big.len(),
        report.no_room.len(),
        report.vanished.len(),
        report.lost.len()
    );
    for item in report
        .stayed
        .iter()
        .chain(&report.too_big)
        .chain(&report.lost)
    {
        eprintln!(
            "[trash]   {} : {}",
            item.name,
            item.reason.as_deref().unwrap_or("?")
        );
    }
    Ok(EmptyTrashDto {
        sent: dtos(report.sent),
        stayed: dtos(report.stayed),
        too_big: dtos(report.too_big),
        no_room: dtos(report.no_room),
        vanished: dtos(report.vanished),
        lost: dtos(report.lost),
        archives_released: report.archives_released,
        journal_error: report.journal_error,
        warnings,
    })
}

/// The body of `delete_unrecyclable_trash`, without the Tauri wrapper. Same
/// claim and same order as [`run_empty`].
pub(crate) fn run_delete(
    state: &AppState,
    recycler: &dyn Recycler,
    background_pass: bool,
    names: &[String],
) -> Result<DeleteTrashDto, String> {
    let _run = state.claim_trash_run()?;
    refuse_if_busy(state, background_pass)?;
    let (items, warnings) =
        trash::list_with_warnings(&state.data_root).map_err(|e| e.to_string())?;
    let core = state.core.lock().map_err(|e| e.to_string())?;
    let report = trash::delete_listed(&core, &state.data_root, recycler, &items, names)
        .map_err(|e| e.to_string())?;
    Ok(DeleteTrashDto {
        deleted: dtos(report.deleted),
        sent: dtos(report.sent),
        kept: dtos(report.kept),
        vanished: report.vanished,
        lost: dtos(report.lost),
        archives_released: report.archives_released,
        journal_error: report.journal_error,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use modlab_core::trash::{RecycleError, Refusal};
    use modlab_core::Core;
    use std::collections::HashSet;
    use std::fs;
    use std::path::Path;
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

    /// Moves items into a folder that plays the Windows bin; says « too big »
    /// in advance for names starting with `huge`.
    struct FakeBin(std::path::PathBuf);

    impl Recycler for FakeBin {
        fn refusal_in_advance(&self, path: &Path, _bytes: u64, _sent: u64) -> Option<Refusal> {
            path.file_name()?
                .to_string_lossy()
                .contains("huge")
                .then(|| Refusal::Unrecyclable("trop gros".to_string()))
                .or_else(|| {
                    path.file_name()?
                        .to_string_lossy()
                        .contains("full")
                        .then(|| Refusal::NoRoom("Pas assez de place".to_string()))
                })
        }
        fn recycle(&self, path: &Path) -> Result<(), RecycleError> {
            fs::create_dir_all(&self.0).map_err(|e| RecycleError::Failed(e.to_string()))?;
            fs::rename(path, self.0.join(path.file_name().unwrap()))
                .map_err(|e| RecycleError::Failed(e.to_string()))
        }
    }

    fn put(data: &Path, name: &str) {
        let trash = modlab_core::files::trash_dir(data);
        fs::create_dir_all(&trash).unwrap();
        fs::write(trash.join(name), b"bytes").unwrap();
    }

    fn left(data: &Path) -> Vec<String> {
        trash::list_items(data)
            .unwrap()
            .into_iter()
            .map(|i| i.name)
            .collect()
    }

    #[test]
    fn an_idle_app_empties_the_trash_into_the_bin_and_lists_what_the_bin_refuses() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        put(data.path(), "a.zip");
        put(data.path(), "huge.7z");
        let bin = FakeBin(data.path().join("bin"));

        let dto = run_empty(&state, &bin, false).unwrap();

        assert_eq!(dto.sent.len(), 1);
        assert_eq!(dto.too_big.len(), 1);
        assert_eq!(dto.too_big[0].name, "huge.7z");
        assert_eq!(left(data.path()), ["huge.7z"]);
    }

    #[test]
    fn a_mod_operation_in_progress_refuses_to_empty_and_moves_nothing() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        put(data.path(), "a.zip");
        let _claim = state.claim_mod(7).unwrap();
        let bin = FakeBin(data.path().join("bin"));

        let err = run_empty(&state, &bin, false).err().unwrap();

        assert!(err.contains("Un mod est en cours"), "{err}");
        assert_eq!(left(data.path()), ["a.zip"]);
        assert!(run_delete(&state, &bin, false, &["a.zip".into()]).is_err());
    }

    /// A recycler that, while it is sending, tries to start a mod operation
    /// (what a click in the interface would do at that moment).
    struct Racer<'a> {
        state: &'a AppState,
        inner: FakeBin,
        refusals: std::cell::RefCell<Vec<String>>,
    }

    impl Recycler for Racer<'_> {
        fn refusal_in_advance(&self, path: &Path, bytes: u64, sent: u64) -> Option<Refusal> {
            self.inner.refusal_in_advance(path, bytes, sent)
        }
        fn recycle(&self, path: &Path) -> Result<(), RecycleError> {
            if let Err(why) = self.state.claim_mod(42) {
                self.refusals.borrow_mut().push(why);
            }
            self.inner.recycle(path)
        }
    }

    #[test]
    fn no_mod_operation_can_start_while_the_trash_is_being_emptied() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        put(data.path(), "a.zip");
        put(data.path(), "b.zip");
        let racer = Racer {
            state: &state,
            inner: FakeBin(data.path().join("bin")),
            refusals: Default::default(),
        };

        let dto = run_empty(&state, &racer, false).unwrap();

        assert_eq!(dto.sent.len(), 2);
        let refusals = racer.refusals.borrow();
        assert_eq!(refusals.len(), 2, "refused at every send");
        assert!(
            refusals[0].contains("en train d'être vidée"),
            "{refusals:?}"
        );
        // Released afterwards: a mod operation can start again.
        assert!(state.claim_mod(42).is_ok());
    }

    #[test]
    fn the_claim_is_released_even_when_the_run_is_refused() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        put(data.path(), "a.zip");
        let bin = FakeBin(data.path().join("bin"));
        assert!(run_empty(&state, &bin, true).is_err());
        assert!(state.claim_mod(1).is_ok(), "no claim left behind");
    }

    #[test]
    fn two_runs_cannot_overlap() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        let _first = state.claim_trash_run().unwrap();
        assert!(state.claim_trash_run().is_err());
    }
    #[test]
    fn a_download_in_progress_refuses_to_empty() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        put(data.path(), "a.zip");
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
        let bin = FakeBin(data.path().join("bin"));

        let err = run_empty(&state, &bin, false).err().unwrap();

        assert!(err.contains("téléchargement"), "{err}");
        assert_eq!(left(data.path()), ["a.zip"]);
    }

    #[test]
    fn the_background_pass_refuses_to_empty_and_to_delete() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        put(data.path(), "huge.7z");
        let bin = FakeBin(data.path().join("bin"));

        assert!(run_empty(&state, &bin, true)
            .err()
            .unwrap()
            .contains("vérification des archives"));
        assert!(run_delete(&state, &bin, true, &["huge.7z".into()]).is_err());
        assert_eq!(left(data.path()), ["huge.7z"]);
    }

    #[test]
    fn an_item_short_of_room_is_listed_apart_and_never_deleted_by_the_delete_command() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        put(data.path(), "full-one.zip");
        put(data.path(), "huge.7z");
        let bin = FakeBin(data.path().join("bin"));

        let preview = run_preview(&state, &bin).unwrap();
        assert_eq!(preview.blocked.len(), 1);
        assert_eq!(preview.blocked[0].name, "huge.7z");
        assert_eq!(preview.no_room.len(), 1);
        assert_eq!(preview.no_room[0].name, "full-one.zip");

        let dto = run_empty(&state, &bin, false).unwrap();
        assert_eq!(dto.too_big.len(), 1);
        assert_eq!(dto.no_room.len(), 1);

        let del = run_delete(&state, &bin, false, &["full-one.zip".to_string()]).unwrap();
        assert!(del.deleted.is_empty());
        assert_eq!(del.kept.len(), 1);
        assert_eq!(left(data.path()), ["full-one.zip", "huge.7z"]);
    }
    #[test]
    fn the_delete_command_removes_only_what_the_bin_refuses_and_the_user_named() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        put(data.path(), "huge.7z");
        put(data.path(), "huge-other.7z");
        put(data.path(), "fine.zip");
        let bin = FakeBin(data.path().join("bin"));

        // fine.zip is named too, but the bin takes it: it goes to the bin.
        let dto = run_delete(
            &state,
            &bin,
            false,
            &["huge.7z".to_string(), "fine.zip".to_string()],
        )
        .unwrap();

        assert_eq!(dto.deleted.len(), 1);
        assert_eq!(dto.deleted[0].name, "huge.7z");
        assert_eq!(dto.sent.len(), 1);
        assert_eq!(dto.sent[0].name, "fine.zip");
        assert_eq!(left(data.path()), ["huge-other.7z"], "not named: untouched");
    }

    /// End to end with the REAL Windows recycler, on a data root that sits on a
    /// volume with no recycle bin (a `subst` drive, `MODLAB_TRIAL_NOBIN_ROOT`):
    /// emptying must keep the item and list it as unrecyclable, and only the
    /// dedicated deletion may remove it. Nothing reaches the real bin.
    #[cfg(windows)]
    #[test]
    #[ignore = "needs a data root on a volume without a recycle bin"]
    fn trial_real_recycler_on_a_volume_without_a_bin() {
        let Ok(root) = std::env::var("MODLAB_TRIAL_NOBIN_ROOT") else {
            return;
        };
        let root = std::path::PathBuf::from(root);
        // Never run this on a real data root.
        assert!(
            !modlab_core::files::trash_dir(&root).exists(),
            "the trial root must have no trash folder yet"
        );
        let state = state(&root);
        put(&root, "modlab-essai-corbeille-e2e-a.txt");
        put(&root, "modlab-essai-corbeille-e2e-b.txt");
        let recycler = WindowsRecycler::new();

        let dto = run_empty(&state, &recycler, false).unwrap();
        assert!(dto.sent.is_empty(), "nothing may be reported as sent");
        assert_eq!(dto.too_big.len(), 2, "both are listed as unrecyclable");
        assert_eq!(left(&root).len(), 2, "both are still in the trash");

        let del = run_delete(
            &state,
            &recycler,
            false,
            &["modlab-essai-corbeille-e2e-a.txt".to_string()],
        )
        .unwrap();
        assert_eq!(del.deleted.len(), 1);
        assert_eq!(left(&root), ["modlab-essai-corbeille-e2e-b.txt"]);
        // Tidy up the two throwaway names created above, nothing else.
        let trash = modlab_core::files::trash_dir(&root);
        let _ = fs::remove_file(trash.join("modlab-essai-corbeille-e2e-b.txt"));
        let _ = fs::remove_dir(&trash);
    }
}
