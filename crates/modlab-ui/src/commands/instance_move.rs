//! « Déplacer l'instance… » (menu clic droit d'une instance Minecraft).
//!
//! Thin wrappers around `modlab_core::instance_move`: the Core decides what may
//! move and does it; this file adds what only the host knows (a game, an
//! install, a transfer or the background pass is running; the real disks; the
//! Windows recycle bin), the thread (never the UI thread) and the DTOs.
//!
//! Two commands:
//! - `instance_move_preview`: the dry run. Changes nothing.
//! - `instance_move_run`: the move. Holds the app-wide « move » claim (shared
//!   with « Déplacer les données ») from the checks to the end, so no mod operation can start in
//!   between. The database is locked only for the planning and for the switch,
//!   never during the copy. After a copy between disks that went through
//!   (verified, database switched) the old folder is sent AUTOMATICALLY to the
//!   Windows recycle bin (decision of 2026-11-30); when Windows refuses it is
//!   kept and the final message says where. Never deleted for good.

use crate::commands::trash::refuse_if_busy;
use crate::reconcile::ReconcileTask;
use crate::win_recycler::WindowsRecycler;
use crate::{off_ui, registry, AppState};
use modlab_core::instance_move::{self, MovePlan, ReleasedFolder};
use modlab_core::move_marker;
use modlab_core::progress::ProgressFn;
use modlab_core::relocate::{Transfer, TransferOps};
use modlab_core::trash::{format_size, Recycler};
use serde::Serialize;
use std::path::Path;
use std::sync::atomic::Ordering;
use tauri::{AppHandle, Manager};

/// What the dry run found, and the sentences the confirmation shows.
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MovePreviewDto {
    pub from: String,
    pub to: String,
    pub files: u64,
    pub bytes: u64,
    pub same_volume: bool,
    pub free_bytes: Option<u64>,
    pub needed_bytes: u64,
    pub unlinked_files: u64,
    pub unlinked_bytes: u64,
    /// French. Why the move cannot go ahead; `None` when it can.
    pub refusal: Option<String>,
    /// French. The report the confirmation shows.
    pub report: String,
}

/// What `instance_move_run` did.
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MoveResultDto {
    pub from: String,
    pub to: String,
    /// A copy leaves the old folder in place, then it goes to the Windows bin.
    pub kept_old: bool,
    /// French. What happened and what is left to do.
    pub message: String,
}

/// The sentence that says what became of the old folder(s) after a move; `None`
/// when there was nothing to release. `subject` is « L'ancien dossier » or
/// « L'ancien dossier des données ».
pub(crate) fn old_folder_sentence(subject: &str, report: &[ReleasedFolder]) -> Option<String> {
    if report.is_empty() {
        return None;
    }
    let parts: Vec<String> = report
        .iter()
        .map(|folder| match &folder.stayed {
            None => format!("{subject} a été envoyé à la corbeille Windows."),
            Some(why) => format!(
                "{subject} n'a pas pu aller dans la corbeille Windows : il est gardé ici : {} ({why}).",
                folder.path.display()
            ),
        })
        .collect();
    Some(parts.join(" "))
}

/// The real disks: free room and hard-link counts come from Windows.
pub(crate) fn host_ops() -> TransferOps<'static> {
    let mut ops = TransferOps::system();
    ops.free_bytes = Box::new(crate::first_run::free_bytes_at);
    #[cfg(windows)]
    {
        ops.link_count = Box::new(windows_link_count);
        ops.file_identity = Box::new(windows_file_identity);
    }
    ops
}

/// What Windows says about a file: its names and which file it is.
#[cfg(windows)]
fn windows_file_info(
    path: &std::path::Path,
) -> Option<windows::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };

    let file = std::fs::File::open(path).ok()?;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle belongs to `file`, which outlives the call; `info` is a local.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
        .ok()
        .map(|()| info)
}

/// How many names the file has (`nNumberOfLinks`).
#[cfg(windows)]
fn windows_link_count(path: &std::path::Path) -> Option<u64> {
    windows_file_info(path).map(|info| u64::from(info.nNumberOfLinks))
}

/// Which file it is: the volume serial number and the file index. Two paths
/// with the same answer are two names of one file (hard links).
#[cfg(windows)]
fn windows_file_identity(path: &std::path::Path) -> Option<(u64, u64)> {
    windows_file_info(path).map(|info| {
        (
            u64::from(info.dwVolumeSerialNumber),
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        )
    })
}

fn instance_of(state: &AppState, loadout_id: i64) -> Result<(i64, String), String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    modlab_core::loadout::list(&core)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|branch| branch.id == loadout_id)
        .map(|branch| (branch.instance_id, branch.instance_name))
        .ok_or_else(|| "Instance introuvable.".to_string())
}

fn report_of(name: &str, plan: &MovePlan) -> String {
    let mut text = format!(
        "« {name} » : {} fichier(s), {}, iront de {} vers {}. ",
        plan.files,
        format_size(plan.bytes),
        plan.from.display(),
        plan.to.display()
    );
    if plan.same_volume {
        text.push_str(
            "Les deux dossiers sont sur le même disque : le dossier est simplement renommé, \
             rien n'est copié et les liens avec les téléchargements sont conservés. ",
        );
    } else {
        text.push_str(
            "Autre disque : les fichiers sont copiés puis vérifiés un par un (taille et empreinte) \
             avant de basculer. ",
        );
        match plan.free_bytes {
            Some(free) => text.push_str(&format!(
                "Il faut {} de libre sur le disque de destination, il reste {}. ",
                format_size(plan.needed_bytes),
                format_size(free)
            )),
            None => text.push_str(&format!(
                "Il faut {} de libre sur le disque de destination (la place restante n'a pas pu être lue). ",
                format_size(plan.needed_bytes)
            )),
        }
        if plan.unlinked_files > 0 {
            text.push_str(&format!(
                "{} fichier(s) liés aux téléchargements deviendront de vraies copies : {} en plus sur le disque. ",
                plan.unlinked_files,
                format_size(plan.unlinked_bytes)
            ));
        }
        text.push_str(
            "Une fois la copie vérifiée et la bascule faite, l'ancien dossier part tout seul à la corbeille Windows (il n'est jamais supprimé pour de bon ; si Windows refuse, il est gardé et je te dis où). ",
        );
    }
    text.push_str("Une base de secours est faite avant la bascule. Aucune partie, installation ni téléchargement ne doit être en cours.");
    text
}

fn dto_of(name: &str, plan: &MovePlan) -> MovePreviewDto {
    MovePreviewDto {
        from: plan.from.display().to_string(),
        to: plan.to.display().to_string(),
        files: plan.files,
        bytes: plan.bytes,
        same_volume: plan.same_volume,
        free_bytes: plan.free_bytes,
        needed_bytes: plan.needed_bytes,
        unlinked_files: plan.unlinked_files,
        unlinked_bytes: plan.unlinked_bytes,
        refusal: plan.refusal.clone(),
        report: report_of(name, plan),
    }
}

/// The dry run. Changes nothing.
#[tauri::command]
pub(crate) async fn instance_move_preview(
    app: AppHandle,
    loadout_id: i64,
    destination: String,
) -> Result<MovePreviewDto, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        run_preview(&state, loadout_id, &destination, &host_ops())
    })
    .await
}

/// Move the instance folder, then the database.
#[tauri::command]
pub(crate) async fn instance_move_run(
    app: AppHandle,
    loadout_id: i64,
    destination: String,
) -> Result<MoveResultDto, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        let background = app
            .try_state::<ReconcileTask>()
            .is_some_and(|task| task.is_running());
        let report = crate::move_progress::instance_reporter(&app, loadout_id);
        let recycler = WindowsRecycler::new();
        let marker = modlab_core::data_root::settings_file()
            .map(|file| modlab_core::move_marker::file_beside(&file));
        run_move(
            &state,
            background,
            loadout_id,
            &destination,
            &host_ops(),
            &recycler,
            Some(&report),
            marker.as_deref(),
        )
    })
    .await
}

/// The body of `instance_move_preview`, without the Tauri wrapper.
pub(crate) fn run_preview(
    state: &AppState,
    loadout_id: i64,
    destination: &str,
    ops: &TransferOps<'_>,
) -> Result<MovePreviewDto, String> {
    let (instance_id, name) = instance_of(state, loadout_id)?;
    let plan = {
        let core = state.core.lock().map_err(|e| e.to_string())?;
        instance_move::plan_instance_move(
            &core,
            registry(),
            &state.data_root,
            instance_id,
            destination,
            ops,
        )
        .map_err(|e| e.to_string())?
    };
    Ok(dto_of(&name, &plan))
}

/// Refuse while a game, an install, a transfer or the background pass runs.
pub(crate) fn refuse_while_busy(state: &AppState, background_pass: bool) -> Result<(), String> {
    if state.game_running.load(Ordering::SeqCst) {
        return Err("Une partie est en cours : réessaie quand elle est finie.".into());
    }
    refuse_if_busy(state, background_pass)
}

/// The body of `instance_move_run`, without the Tauri wrapper. The busy claim
/// is held from the first check to the end, the release of the old folder
/// included.
///
/// `marker`: the file that remembers the destination while a copy runs, so a
/// crash leaves a trace the next start can act on (`move_marker`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_move(
    state: &AppState,
    background_pass: bool,
    loadout_id: i64,
    destination: &str,
    ops: &TransferOps<'_>,
    recycler: &dyn Recycler,
    progress: Option<&ProgressFn<'_>>,
    marker: Option<&Path>,
) -> Result<MoveResultDto, String> {
    let _run = state.claim_move_run()?;
    refuse_while_busy(state, background_pass)?;
    let (instance_id, name) = instance_of(state, loadout_id)?;
    let plan = {
        let core = state.core.lock().map_err(|e| e.to_string())?;
        instance_move::plan_instance_move(
            &core,
            registry(),
            &state.data_root,
            instance_id,
            destination,
            ops,
        )
        .map_err(|e| e.to_string())?
    };
    if let Some(why) = &plan.refusal {
        return Err(why.clone());
    }
    if let Some(marker) = marker {
        move_marker::record(marker, &plan.to).map_err(|e| {
            format!("Impossible de noter le déplacement avant de le lancer ({e}) : rien n'a été modifié.")
        })?;
    }
    let settle = || {
        if let Some(marker) = marker {
            move_marker::settle(marker, &plan.to);
        }
    };
    // The long part, without the database.
    let how = match instance_move::transfer_instance_folder(&state.data_root, &plan, ops, progress)
    {
        Ok(how) => how,
        Err(e) => {
            settle();
            return Err(e.to_string());
        }
    };
    let committed = state
        .core
        .lock()
        .map_err(|e| e.to_string())
        .and_then(|core| {
            instance_move::commit_instance_move(&core, &state.data_root, &plan, how, ops)
                .map_err(|e| e.to_string())
        });
    let outcome = match committed {
        Ok(outcome) => outcome,
        Err(e) => {
            settle();
            return Err(e);
        }
    };
    if let Some(marker) = marker {
        move_marker::forget(marker, &plan.to);
    }
    eprintln!(
        "[déplacement] « {name} » : {} -> {} ({}, {} valeur(s) réécrite(s))",
        outcome.from.display(),
        outcome.to.display(),
        if how == Transfer::Renamed {
            "renommé"
        } else {
            "copié"
        },
        outcome.rows
    );
    let mut message = format!("L'instance est maintenant dans {}.", outcome.to.display());
    if outcome.registers_unwritten > 0 {
        message.push_str(&format!(
            " {} registre(s) de mods n'ont pas pu être mis à jour tout de suite : relance ModLab, il les remettra en ordre.",
            outcome.registers_unwritten
        ));
    }
    if outcome.kept_old {
        // The copy was verified and the database switched: the old folder goes
        // to the Windows bin by itself. A refusal keeps it, and says where.
        let released = state
            .core
            .lock()
            .map_err(|e| e.to_string())
            .and_then(|core| {
                instance_move::release_old_folders(&core, &state.data_root, instance_id, recycler)
                    .map_err(|e| e.to_string())
            });
        let sentence = match released {
            Ok(report) => old_folder_sentence("L'ancien dossier", &report),
            Err(why) => Some(format!(
                "L'ancien dossier n'a pas pu aller dans la corbeille Windows : il est gardé ici : {} ({why}).",
                outcome.from.display()
            )),
        };
        if let Some(sentence) = sentence {
            message.push(' ');
            message.push_str(&sentence);
        }
    }
    Ok(MoveResultDto {
        from: outcome.from.display().to_string(),
        to: outcome.to.display().to_string(),
        kept_old: outcome.kept_old,
        message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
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

    /// A Minecraft instance with one file in its folder.
    fn instance(state: &AppState) -> (i64, std::path::PathBuf) {
        let core = state.core.lock().unwrap();
        // The base was repaired at start-up (a move refuses one that was not).
        core.log_event(modlab_core::path_repair::MARKER, "{}")
            .unwrap();
        let made = modlab_core::loadout::create(&core, "minecraft", "Pack").unwrap();
        let root = modlab_core::instance_root::ensure_instance_root(
            &core,
            &state.data_root,
            made.instance_id,
            crate::adapter_by_id("minecraft")
                .unwrap()
                .instance_root_policy(),
        )
        .unwrap()
        .unwrap();
        fs::write(root.join("mods").join("a.jar"), b"jar").unwrap();
        (made.id, root)
    }

    /// A recycle bin that must not be asked.
    struct NoBin;
    impl Recycler for NoBin {
        fn refusal_in_advance(
            &self,
            _: &Path,
            _: u64,
            _: u64,
        ) -> Option<modlab_core::trash::Refusal> {
            None
        }
        fn recycle(&self, _: &Path) -> Result<(), modlab_core::trash::RecycleError> {
            panic!("nothing should be recycled");
        }
    }

    /// A bin that takes the folder (moved aside) or refuses it, and counts.
    struct FakeBin {
        aside: std::path::PathBuf,
        refuse: Option<String>,
        asked: std::cell::RefCell<Vec<std::path::PathBuf>>,
    }
    impl Recycler for FakeBin {
        fn refusal_in_advance(
            &self,
            _: &Path,
            _: u64,
            _: u64,
        ) -> Option<modlab_core::trash::Refusal> {
            self.refuse
                .clone()
                .map(modlab_core::trash::Refusal::Unrecyclable)
        }
        fn recycle(&self, path: &Path) -> Result<(), modlab_core::trash::RecycleError> {
            self.asked.borrow_mut().push(path.to_path_buf());
            fs::rename(path, &self.aside)
                .map_err(|e| modlab_core::trash::RecycleError::Failed(e.to_string()))
        }
    }

    /// Another disk: the rename of the whole folder crosses devices.
    fn other_disk<'a>(from: &'a Path, to: &'a Path) -> TransferOps<'a> {
        let mut ops = TransferOps::system();
        ops.rename = Box::new(move |a, b| {
            if a == from && b == to {
                Err(std::io::Error::from(std::io::ErrorKind::CrossesDevices))
            } else {
                fs::rename(a, b)
            }
        });
        ops.same_volume = Box::new(|_, _| false);
        ops
    }

    #[test]
    fn a_copy_to_another_disk_sends_the_old_folder_to_the_bin_once_and_says_so() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        let (id, root) = instance(&state);
        let dest = data.path().join("elsewhere").join("pack");
        let bin = FakeBin {
            aside: data.path().join("bin-old"),
            refuse: None,
            asked: Default::default(),
        };
        let ops = other_disk(&root, &dest);
        let done = run_move(
            &state,
            false,
            id,
            &dest.to_string_lossy(),
            &ops,
            &bin,
            None,
            None,
        )
        .unwrap();
        assert!(done.kept_old);
        assert!(
            done.message.contains("corbeille Windows"),
            "{}",
            done.message
        );
        assert!(!done.message.contains("n'a pas pu"), "{}", done.message);
        assert_eq!(bin.asked.borrow().as_slice(), std::slice::from_ref(&root));
        assert!(!root.exists());
        assert!(dest.join("mods").join("a.jar").is_file());
        // Never the folder the instance now uses.
        assert!(!bin.asked.borrow().contains(&dest));
    }

    #[test]
    fn when_windows_refuses_the_old_folder_is_kept_and_the_message_gives_its_path() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        let (id, root) = instance(&state);
        let dest = data.path().join("elsewhere").join("pack");
        let bin = FakeBin {
            aside: data.path().join("bin-old"),
            refuse: Some("trop gros pour la corbeille".into()),
            asked: Default::default(),
        };
        let ops = other_disk(&root, &dest);
        let done = run_move(
            &state,
            false,
            id,
            &dest.to_string_lossy(),
            &ops,
            &bin,
            None,
            None,
        )
        .unwrap();
        assert!(
            done.message.contains(&format!(
                "L'ancien dossier n'a pas pu aller dans la corbeille Windows : il est gardé ici : {}",
                root.display()
            )),
            "{}",
            done.message
        );
        assert!(root.join("mods").join("a.jar").is_file(), "never deleted");
        assert!(bin.asked.borrow().is_empty());
        assert!(dest.join("mods").join("a.jar").is_file());
    }

    #[test]
    fn a_copy_is_remembered_while_it_runs_and_forgotten_once_the_base_is_switched() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        let (id, root) = instance(&state);
        let dest = data.path().join("elsewhere").join("pack");
        let marker = data.path().join("local").join("moves-in-progress.json");
        let seen = std::cell::RefCell::new(String::new());
        let mut ops = other_disk(&root, &dest);
        ops.copy_file = Box::new({
            let marker = marker.clone();
            let seen = &seen;
            move |from, to, on| {
                *seen.borrow_mut() = fs::read_to_string(&marker).unwrap_or_default();
                modlab_core::files::copy_file_with_progress(from, to, on)
            }
        });
        let bin = FakeBin {
            aside: data.path().join("bin-old"),
            refuse: None,
            asked: Default::default(),
        };
        run_move(
            &state,
            false,
            id,
            &dest.to_string_lossy(),
            &ops,
            &bin,
            None,
            Some(&marker),
        )
        .unwrap();
        let dest_text = dest.to_string_lossy().replace('\\', "\\\\");
        assert!(seen.borrow().contains(&dest_text), "{}", seen.borrow());
        let after = fs::read_to_string(&marker).unwrap_or_default();
        assert!(!after.contains(&dest_text), "{after}");
    }

    #[test]
    fn a_failed_copy_forgets_the_destination_once_the_partial_is_in_the_trash() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        let (id, root) = instance(&state);
        let dest = data.path().join("elsewhere").join("pack");
        let marker = data.path().join("local").join("moves-in-progress.json");
        let mut ops = other_disk(&root, &dest);
        ops.copy_file = Box::new(|_, _, _| Err(std::io::Error::other("disk full")));
        let err = run_move(
            &state,
            false,
            id,
            &dest.to_string_lossy(),
            &ops,
            &NoBin,
            None,
            Some(&marker),
        )
        .unwrap_err();
        assert!(err.contains("a échoué"), "{err}");
        let after = fs::read_to_string(&marker).unwrap_or_default();
        assert!(!after.contains("pack"), "{after}");
        assert!(root.join("mods").join("a.jar").is_file());
    }

    fn same_disk() -> TransferOps<'static> {
        let mut ops = TransferOps::system();
        ops.same_volume = Box::new(|_, _| true);
        ops
    }

    #[test]
    fn a_move_is_refused_while_something_else_runs_and_changes_nothing() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        let (id, root) = instance(&state);
        let dest = data.path().join("elsewhere").join("pack");
        let dest_str = dest.to_string_lossy().into_owned();

        // A mod operation.
        let claim = state.claim_mod(7).unwrap();
        assert!(run_move(
            &state,
            false,
            id,
            &dest_str,
            &same_disk(),
            &NoBin,
            None,
            None
        )
        .is_err());
        drop(claim);
        // A game.
        state.game_running.store(true, Ordering::SeqCst);
        let err = run_move(
            &state,
            false,
            id,
            &dest_str,
            &same_disk(),
            &NoBin,
            None,
            None,
        )
        .unwrap_err();
        assert!(err.contains("partie"), "{err}");
        state.game_running.store(false, Ordering::SeqCst);
        // A transfer.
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
        let err = run_move(
            &state,
            false,
            id,
            &dest_str,
            &same_disk(),
            &NoBin,
            None,
            None,
        )
        .unwrap_err();
        assert!(err.contains("téléchargement"), "{err}");
        state.in_flight.lock().unwrap().clear();
        // The trash being emptied, space being freed, the background pass.
        let trash = state.claim_trash_run().unwrap();
        assert!(run_move(
            &state,
            false,
            id,
            &dest_str,
            &same_disk(),
            &NoBin,
            None,
            None
        )
        .is_err());
        drop(trash);
        let err = run_move(
            &state,
            true,
            id,
            &dest_str,
            &same_disk(),
            &NoBin,
            None,
            None,
        )
        .unwrap_err();
        assert!(err.contains("arrière-plan"), "{err}");

        assert!(root.join("mods").join("a.jar").is_file());
        assert!(!dest.exists());
        assert!(state.claim_mod(1).is_ok(), "no claim left behind");

        // While a move holds the claim, nothing else may start.
        let held = state.claim_move_run().unwrap();
        assert!(state.claim_mod(2).is_err());
        drop(held);
    }

    #[test]
    fn the_preview_changes_nothing_and_the_move_goes_through_when_nothing_runs() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        let (id, root) = instance(&state);
        let dest = data.path().join("elsewhere").join("pack");
        let dest_str = dest.to_string_lossy().into_owned();

        let preview = run_preview(&state, id, &dest_str, &same_disk()).unwrap();
        assert_eq!(preview.refusal, None);
        assert_eq!(preview.files, 1);
        assert!(preview.same_volume);
        assert!(
            preview.report.contains("simplement renommé"),
            "{}",
            preview.report
        );
        assert!(root.is_dir() && !dest.exists());

        let done = run_move(
            &state,
            false,
            id,
            &dest_str,
            &same_disk(),
            &NoBin,
            None,
            None,
        )
        .unwrap();
        assert!(!done.kept_old);
        assert!(dest.join("mods").join("a.jar").is_file());
        assert!(!root.exists());
    }

    #[test]
    fn a_game_without_an_instance_folder_is_refused() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        let id = {
            let core = state.core.lock().unwrap();
            modlab_core::loadout::create(&core, "skyrimse", "Skyrim")
                .unwrap()
                .id
        };
        let err = run_preview(&state, id, "C:\\x", &same_disk())
            .err()
            .unwrap();
        assert!(err.contains("pas de dossier"), "{err}");
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::{windows_file_identity, windows_link_count};

    #[test]
    fn a_hard_linked_file_has_two_names_and_a_plain_one_has_one() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.jar");
        let b = dir.path().join("b.jar");
        std::fs::write(&a, b"x").unwrap();
        assert_eq!(windows_link_count(&a), Some(1));
        std::fs::hard_link(&a, &b).unwrap();
        assert_eq!(windows_link_count(&a), Some(2));
        assert_eq!(windows_link_count(&b), Some(2));
        assert_eq!(windows_file_identity(&a), windows_file_identity(&b));
        assert!(windows_file_identity(&a).is_some());
        let c = dir.path().join("c.jar");
        std::fs::write(&c, b"x").unwrap();
        assert_ne!(windows_file_identity(&a), windows_file_identity(&c));
    }
}
