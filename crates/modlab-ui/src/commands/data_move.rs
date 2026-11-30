//! « Déplacer les données » : move the whole data root to another folder.
//!
//! Thin wrappers around `modlab_core::data_move`: the Core decides what may
//! move and does it; this file adds what only the host knows (a game, an
//! install, a transfer, the background pass or another move is running; the
//! real disks; the Windows recycle bin; the settings file; the restart), the
//! thread (never the UI thread) and the DTOs.
//!
//! Two commands:
//! - `data_move_preview`: the dry run. Changes nothing.
//! - `data_move_run`: the move. Holds the app-wide « move » claim from the
//!   checks to the end. The database of the old root is closed (replaced by an
//!   empty in-memory one) while the folder moves, because Windows will not
//!   rename a folder that holds an open file, and the screen must show a
//!   blocking progress meanwhile (`data-move://progress`). On failure the old
//!   root is opened again and everything is as it was. On success the claim is
//!   NEVER released: every other operation stays refused until the app has
//!   restarted by itself (decision of lot D), so nothing can run on the old
//!   state.
//!
//! The old root is not released here: the app restarts first. The start that
//! follows (`release_old_root_at_start`, called by `start_engine` once the
//! engine runs on the new root) sends it to the Windows recycle bin by itself,
//! once (decision of 2026-11-30); a refusal keeps it and is said in the start-up
//! notice. Never deleted for good.

use crate::commands::instance_move::{host_ops, old_folder_sentence, refuse_while_busy};
use crate::reconcile::ReconcileTask;
use crate::{off_ui, AppState};
use modlab_core::data_move::{self, DataMovePlan, PhaseFn};
use modlab_core::data_root;
use modlab_core::move_marker;
use modlab_core::relocate::TransferOps;
use modlab_core::trash::{format_size, Recycler};
use serde::Serialize;
use std::path::Path;
use tauri::{AppHandle, Manager};

/// What the dry run found, and the sentences the confirmation shows.
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DataMovePreviewDto {
    pub from: String,
    pub to: String,
    pub files: u64,
    pub bytes: u64,
    /// Of `bytes`, the internal trash.
    pub trash_bytes: u64,
    pub same_volume: bool,
    pub free_bytes: Option<u64>,
    pub needed_bytes: u64,
    /// Hard links between two files of the root that a copy recreates.
    pub relinked_files: u64,
    pub relinked_bytes: u64,
    /// Files linked to something outside the root: they become plain copies.
    pub unlinked_files: u64,
    pub unlinked_bytes: u64,
    /// French. Why the move cannot go ahead; `None` when it can.
    pub refusal: Option<String>,
    /// French. The report the confirmation shows.
    pub report: String,
}

/// What `data_move_run` did. The app restarts right after.
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DataMoveResultDto {
    pub from: String,
    pub to: String,
    /// A copy leaves the old root in place; the next start sends it to the Windows bin.
    pub kept_old: bool,
    /// French. What happened and what is left to do.
    pub message: String,
}

fn report_of(plan: &DataMovePlan) -> String {
    let mut text = format!(
        "Les données de ModLab : {} fichier(s), {} (dont {} dans la corbeille de ModLab), iront de {} vers {}. ",
        plan.files,
        format_size(plan.bytes),
        format_size(plan.trash_bytes),
        plan.from.display(),
        plan.to.display()
    );
    if plan.same_volume {
        text.push_str(
            "Les deux dossiers sont sur le même disque : le dossier est simplement renommé, \
             rien n'est copié et les liens entre téléchargements et instances sont conservés. ",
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
        if plan.relinked_files > 0 {
            text.push_str(&format!(
                "{} fichier(s) partagés entre les téléchargements et les instances restent liés dans la copie : {} ne sont pas comptés deux fois. ",
                plan.relinked_files,
                format_size(plan.relinked_bytes)
            ));
        }
        if plan.unlinked_files > 0 {
            text.push_str(&format!(
                "{} fichier(s) liés à un fichier hors des données de ModLab deviendront de vraies copies ({}). ",
                plan.unlinked_files,
                format_size(plan.unlinked_bytes)
            ));
        }
        text.push_str(
            "Une fois la copie vérifiée, la bascule faite et ModLab relancé sans erreur, l'ancien dossier part tout seul à la corbeille Windows (il n'est jamais supprimé pour de bon ; si Windows refuse, il est gardé et le message te dit où). ",
        );
    }
    text.push_str(
        "La base est copiée avec les données, ses chemins sont réécrits dans la copie et une base de secours est gardée. \
         ModLab se relance ensuite tout seul. Aucune partie, installation ni téléchargement ne doit être en cours.",
    );
    text
}

fn preview_dto(plan: &DataMovePlan) -> DataMovePreviewDto {
    DataMovePreviewDto {
        from: plan.from.display().to_string(),
        to: plan.to.display().to_string(),
        files: plan.files,
        bytes: plan.bytes,
        trash_bytes: plan.trash_bytes,
        same_volume: plan.same_volume,
        free_bytes: plan.free_bytes,
        needed_bytes: plan.needed_bytes,
        relinked_files: plan.relinked_files,
        relinked_bytes: plan.relinked_bytes,
        unlinked_files: plan.unlinked_files,
        unlinked_bytes: plan.unlinked_bytes,
        refusal: plan.refusal.clone(),
        report: report_of(plan),
    }
}

/// `MODLAB_DATA_ROOT` wins over the setting at every start: moving the data
/// while it is set would move them and then reopen the old folder.
fn refuse_if_forced_by_env(var: Option<std::ffi::OsString>) -> Result<(), String> {
    if var.is_some_and(|value| !value.is_empty()) {
        return Err(
            "Le dossier de données est imposé par la variable MODLAB_DATA_ROOT : le déplacer n'aurait aucun effet au prochain lancement."
                .into(),
        );
    }
    Ok(())
}

/// The dry run. Changes nothing.
#[tauri::command]
pub(crate) async fn data_move_preview(
    app: AppHandle,
    destination: String,
) -> Result<DataMovePreviewDto, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        run_preview(&state, &destination, &host_ops())
    })
    .await
}

/// Move the data root, then restart the app.
#[tauri::command]
pub(crate) async fn data_move_run(
    app: AppHandle,
    destination: String,
) -> Result<DataMoveResultDto, String> {
    let for_job = app.clone();
    let result = off_ui(move || {
        let state = for_job.state::<AppState>();
        let background = for_job
            .try_state::<ReconcileTask>()
            .is_some_and(|task| task.is_running());
        refuse_if_forced_by_env(std::env::var_os("MODLAB_DATA_ROOT"))?;
        let settings = data_root::settings_file().ok_or_else(|| {
            "Impossible de retenir le nouveau dossier : %LOCALAPPDATA% est introuvable.".to_string()
        })?;
        let report = crate::move_progress::data_reporter(&for_job);
        run_move(
            &state,
            background,
            &destination,
            &settings,
            &host_ops(),
            Some(&report),
        )
    })
    .await?;
    schedule_restart(app);
    Ok(result)
}

/// The app starts again by itself a moment after the move, so the window has
/// the time to show the result. The new process reads the new setting.
fn schedule_restart(app: AppHandle) {
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(1500));
        app.restart();
    });
}

/// The body of `data_move_preview`, without the Tauri wrapper.
pub(crate) fn run_preview(
    state: &AppState,
    destination: &str,
    ops: &TransferOps<'_>,
) -> Result<DataMovePreviewDto, String> {
    if state.move_running() {
        return Err("Un déplacement est en cours.".into());
    }
    let core = state.core.lock().map_err(|e| e.to_string())?;
    let plan = data_move::plan_data_move(&core, &state.data_root, destination, ops)
        .map_err(|e| e.to_string())?;
    Ok(preview_dto(&plan))
}

/// The body of `data_move_run`, without the Tauri wrapper or the restart.
///
/// Holds the « move » claim from the first check to the end. On success the
/// claim is forgotten on purpose (see the module documentation).
pub(crate) fn run_move(
    state: &AppState,
    background_pass: bool,
    destination: &str,
    settings_file: &Path,
    ops: &TransferOps<'_>,
    progress: Option<&PhaseFn<'_>>,
) -> Result<DataMoveResultDto, String> {
    let run = state.claim_move_run()?;
    refuse_while_busy(state, background_pass)?;
    let plan = {
        let core = state.core.lock().map_err(|e| e.to_string())?;
        data_move::plan_data_move(&core, &state.data_root, destination, ops)
            .map_err(|e| e.to_string())?
    };
    if let Some(why) = &plan.refusal {
        return Err(why.clone());
    }
    // The destination is remembered before any copy: a crash then leaves a
    // trace the next start can act on (`move_marker`).
    let marker = move_marker::file_beside(settings_file);
    move_marker::record(&marker, &plan.to).map_err(|e| {
        format!(
            "Impossible de noter le déplacement avant de le lancer ({e}) : rien n'a été modifié."
        )
    })?;
    // Close the database of the old root: its file must not be open while the
    // folder moves. The lock is not kept during the copy (the window must not
    // freeze), the placeholder holds nothing worth reading.
    {
        let mut core = state.core.lock().map_err(|e| e.to_string())?;
        *core = modlab_core::Core::open_in_memory().map_err(|e| e.to_string())?;
    }
    let moved = data_move::transfer_data_root(&plan, ops, progress)
        .and_then(|how| data_move::commit_data_move(&plan, how, settings_file, ops, progress));
    match &moved {
        Ok(_) => move_marker::forget(&marker, &plan.to),
        Err(_) => move_marker::settle(&marker, &plan.to),
    }
    match moved {
        Ok(outcome) => {
            eprintln!(
                "[déplacement] données : {} -> {} ({}, {} valeur(s) réécrite(s))",
                outcome.from.display(),
                outcome.to.display(),
                if outcome.kept_old {
                    "copié"
                } else {
                    "renommé"
                },
                outcome.rows
            );
            // The app restarts: nothing may run on the old state meanwhile.
            std::mem::forget(run);
            let message = if outcome.kept_old {
                format!(
                    "Les données sont maintenant dans {}. ModLab se relance ; l'ancien dossier ({}) partira à la corbeille Windows une fois le redémarrage réussi.",
                    outcome.to.display(),
                    outcome.from.display()
                )
            } else {
                format!(
                    "Les données sont maintenant dans {}. ModLab se relance.",
                    outcome.to.display()
                )
            };
            Ok(DataMoveResultDto {
                from: outcome.from.display().to_string(),
                to: outcome.to.display().to_string(),
                kept_old: outcome.kept_old,
                message,
            })
        }
        Err(err) => reopen_after_failure(state, run, &err.to_string()),
    }
}

/// A move failed and the old root should be intact: open its database again.
/// NEVER creates a database: when none is there (the folder is gone or was
/// carried away and could not be put back) the engine stays closed on the empty
/// placeholder, the claim is kept so nothing runs, and the person is told to
/// restart ModLab (the first-launch window then deals with a folder without a
/// database).
fn reopen_after_failure<T>(
    state: &AppState,
    run: crate::ModBusyGuard<'_>,
    err: &str,
) -> Result<T, String> {
    if !data_root::database_present(&state.data_root) {
        std::mem::forget(run);
        return Err(format!(
            "{err} Les données ne sont plus à leur place habituelle ({}) : relance ModLab, il te demandera où elles sont.",
            state.data_root.display()
        ));
    }
    match crate::open_core(&state.data_root) {
        Ok(core) => {
            *state.core.lock().map_err(|e| e.to_string())? = core;
            Err(err.to_string())
        }
        Err(open_err) => {
            // Keep the claim: nothing may run on the empty placeholder.
            std::mem::forget(run);
            Err(format!(
                "{err} Les données n'ont pas bougé, mais elles n'ont pas pu être rouvertes ({open_err}) : relance ModLab."
            ))
        }
    }
}

/// At the start that follows a successful move: send the old data root(s)
/// to the Windows recycle bin, once. Called with the core of the root that is
/// now in use, after the engine started without error. Returns the sentence
/// for the start-up notice, `None` when nothing was pending. A failure to read
/// the journal is said, never hidden. The active root is never touched.
pub(crate) fn release_old_root_at_start(
    core: &modlab_core::Core,
    active_root: &Path,
    recycler: &dyn Recycler,
) -> Option<String> {
    match data_move::release_old_data_root(core, active_root, recycler) {
        Ok(report) => old_folder_sentence("L'ancien dossier des données", &report),
        Err(e) => Some(format!(
            "L'ancien dossier des données n'a pas pu être envoyé à la corbeille Windows : il est gardé tel quel ({e})."
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use modlab_core::Core;
    use std::collections::HashSet;
    use std::fs;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    /// A state over a real data root in a temporary folder.
    fn state(data: &Path) -> AppState {
        AppState {
            core: Mutex::new(modlab_core::open_at(data).unwrap()),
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

    fn same_disk() -> TransferOps<'static> {
        let mut ops = TransferOps::system();
        ops.same_volume = Box::new(|_, _| true);
        ops
    }

    struct Fx {
        _tmp: tempfile::TempDir,
        data: std::path::PathBuf,
        dest: std::path::PathBuf,
        settings: std::path::PathBuf,
        state: AppState,
    }

    fn fx() -> Fx {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let state = state(&data);
        fs::create_dir_all(data.join("downloads")).unwrap();
        fs::write(data.join("downloads").join("a.jar"), b"jar").unwrap();
        {
            let core = state.core.lock().unwrap();
            core.log_event(modlab_core::path_repair::MARKER, "{}")
                .unwrap();
            let made = modlab_core::loadout::create(&core, "minecraft", "Pack").unwrap();
            modlab_core::instance_root::ensure_instance_root(
                &core,
                &state.data_root,
                made.instance_id,
                crate::adapter_by_id("minecraft")
                    .unwrap()
                    .instance_root_policy(),
            )
            .unwrap()
            .unwrap();
        }
        let settings = tmp.path().join("local").join("settings.json");
        data_root::write_setting(&settings, &data).unwrap();
        let dest = tmp.path().join("elsewhere").join("ModLab");
        Fx {
            _tmp: tmp,
            data,
            dest,
            settings,
            state,
        }
    }

    impl Fx {
        fn dest(&self) -> String {
            self.dest.to_string_lossy().into_owned()
        }

        fn run(&self, background: bool) -> Result<DataMoveResultDto, String> {
            run_move(
                &self.state,
                background,
                &self.dest(),
                &self.settings,
                &same_disk(),
                None,
            )
        }

        fn untouched(&self) {
            assert!(self.data.join("downloads").join("a.jar").is_file());
            assert!(!self.dest.exists());
            assert_eq!(
                data_root::read_setting(&self.settings),
                Some(self.data.clone())
            );
            let mods = modlab_core::loadout::list(&self.state.core.lock().unwrap())
                .unwrap()
                .len();
            assert_eq!(mods, 1, "the engine still reads the old database");
        }
    }

    #[test]
    fn a_data_move_is_refused_while_anything_runs_and_changes_nothing() {
        let fx = fx();
        // A mod operation.
        let claim = fx.state.claim_mod(7).unwrap();
        assert!(fx.run(false).is_err());
        drop(claim);
        // A game.
        fx.state.game_running.store(true, Ordering::SeqCst);
        let err = fx.run(false).err().unwrap();
        assert!(err.contains("partie"), "{err}");
        fx.state.game_running.store(false, Ordering::SeqCst);
        // A transfer.
        fx.state
            .in_flight
            .lock()
            .unwrap()
            .push(crate::downloads::InFlight {
                download_id: 1,
                loadout_id: 1,
                file_name: "x.zip".into(),
                url: "https://example.test/x".into(),
                path: fx.data.join("x.zip"),
                expected_size: None,
            });
        let err = fx.run(false).err().unwrap();
        assert!(err.contains("téléchargement"), "{err}");
        fx.state.in_flight.lock().unwrap().clear();
        // The background pass.
        let err = fx.run(true).unwrap_err();
        assert!(err.contains("arrière-plan"), "{err}");
        // The trash being emptied, space being freed, another move.
        let trash = fx.state.claim_trash_run().unwrap();
        assert!(fx.run(false).err().unwrap().contains("corbeille"));
        drop(trash);
        let free = fx.state.claim_free_space_run().unwrap();
        assert!(fx.run(false).err().unwrap().contains("espace"));
        drop(free);
        let other = fx.state.claim_move_run().unwrap();
        assert!(fx.run(false).err().unwrap().contains("déjà en cours"));
        assert!(fx.state.claim_mod(1).err().unwrap().contains("déplacement"));
        assert!(fx.state.claim_trash_run().is_err());
        assert!(fx.state.claim_free_space_run().is_err());
        drop(other);

        fx.untouched();
        assert!(fx.state.claim_mod(1).is_ok(), "no claim left behind");
    }

    #[test]
    fn the_instance_move_and_the_data_move_share_one_claim_with_its_own_message() {
        let fx = fx();
        let held = fx.state.claim_move_run().unwrap();
        let err = fx.state.claim_free_space_run().err().unwrap();
        assert!(!err.contains("libéré"), "wrong message: {err}");
        assert!(err.contains("déplacement"), "{err}");
        drop(held);
        let free = fx.state.claim_free_space_run().unwrap();
        let err = fx.state.claim_move_run().err().unwrap();
        assert!(err.contains("libéré"), "{err}");
        drop(free);
    }

    #[test]
    fn the_preview_changes_nothing_and_refuses_a_destination_inside_the_data() {
        let fx = fx();
        let preview = run_preview(&fx.state, &fx.dest(), &same_disk()).unwrap();
        assert_eq!(preview.refusal, None);
        assert!(preview.same_volume);
        assert!(
            preview.report.contains("simplement renommé"),
            "{}",
            preview.report
        );
        fx.untouched();
        let inside = fx.data.join("sub").to_string_lossy().into_owned();
        let preview = run_preview(&fx.state, &inside, &same_disk()).unwrap();
        assert!(preview.refusal.is_some());
        let err =
            run_move(&fx.state, false, &inside, &fx.settings, &same_disk(), None).unwrap_err();
        assert!(err.contains("dedans"), "{err}");
        fx.untouched();
        assert!(fx.state.claim_mod(1).is_ok(), "no claim left behind");
    }

    #[test]
    fn a_failed_move_opens_the_old_data_again_and_releases_the_claim() {
        let fx = fx();
        let mut ops = same_disk();
        ops.rename =
            Box::new(|_, _| Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)));
        let err = run_move(&fx.state, false, &fx.dest(), &fx.settings, &ops, None).unwrap_err();
        assert!(err.contains("renommé"), "{err}");
        fx.untouched();
        assert!(fx.state.claim_mod(1).is_ok(), "the app is usable again");
        assert!(!fx.state.move_running());
    }

    #[test]
    fn a_move_that_went_through_leaves_the_app_closed_to_every_operation_until_restart() {
        let fx = fx();
        let seen = std::cell::RefCell::new(Vec::new());
        let report = |phase: data_move::DataPhase, done: u64, total: u64| {
            seen.borrow_mut().push((phase, done, total));
        };
        let out = run_move(
            &fx.state,
            false,
            &fx.dest(),
            &fx.settings,
            &same_disk(),
            Some(&report),
        )
        .unwrap();
        assert!(!out.kept_old);
        assert!(out.message.contains("se relance"));
        assert!(!fx.data.exists());
        assert!(fx.dest.join("downloads").join("a.jar").is_file());
        assert_eq!(data_root::read_setting(&fx.settings), Some(fx.dest.clone()));
        assert_eq!(
            seen.borrow().last().copied(),
            Some((data_move::DataPhase::Database, 1, 1))
        );
        // Until the restart nothing starts on the old state.
        assert!(fx.state.move_running());
        assert!(fx.state.claim_mod(1).is_err());
        assert!(run_preview(&fx.state, &fx.dest(), &same_disk()).is_err());
        assert!(fx.run(false).is_err());
    }

    #[test]
    fn the_variable_that_forces_the_folder_refuses_the_move() {
        assert!(refuse_if_forced_by_env(None).is_ok());
        assert!(refuse_if_forced_by_env(Some("".into())).is_ok());
        let err = refuse_if_forced_by_env(Some("D:\\dev".into())).unwrap_err();
        assert!(err.contains("MODLAB_DATA_ROOT"), "{err}");
    }

    #[test]
    fn a_failure_never_creates_a_database_where_there_is_none() {
        let fx = fx();
        let nowhere = fx._tmp.path().join("nowhere");
        let mut st = state(&fx._tmp.path().join("scratch"));
        st.data_root = nowhere.clone();
        let run = st.claim_move_run().unwrap();
        let msg = reopen_after_failure::<()>(&st, run, "Échec.").unwrap_err();
        assert!(msg.contains("relance ModLab"), "{msg}");
        assert!(!nowhere.exists(), "no folder and no database were made");
        assert!(st.move_running(), "the claim is kept: nothing may run");
        // With a database in place the old data are opened again and the claim goes.
        let run = fx.state.claim_move_run().unwrap();
        let msg = reopen_after_failure::<()>(&fx.state, run, "Échec.").unwrap_err();
        assert_eq!(msg, "Échec.");
        assert!(!fx.state.move_running());
    }

    #[test]
    fn the_destination_is_remembered_during_the_copy_and_forgotten_after() {
        let fx = fx();
        let marker = move_marker::file_beside(&fx.settings);
        let dest_text = fx.dest.to_string_lossy().replace('\\', "\\\\");
        let seen = std::cell::RefCell::new(String::new());
        let mut ops = same_disk();
        let marker_for_rename = marker.clone();
        ops.rename = Box::new({
            let seen = &seen;
            move |_, _| {
                *seen.borrow_mut() = fs::read_to_string(&marker_for_rename).unwrap_or_default();
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            }
        });
        let err = run_move(&fx.state, false, &fx.dest(), &fx.settings, &ops, None).unwrap_err();
        assert!(err.contains("renommé"), "{err}");
        assert!(
            seen.borrow().contains(&dest_text),
            "remembered before the move: {}",
            seen.borrow()
        );
        let after = fs::read_to_string(&marker).unwrap_or_default();
        assert!(
            !after.contains(&dest_text),
            "forgotten after a failure: {after}"
        );

        // A move that goes through forgets it too.
        fx.run(false).unwrap();
        let after = fs::read_to_string(&marker).unwrap_or_default();
        assert!(
            !after.contains(&dest_text),
            "forgotten after success: {after}"
        );
    }

    #[test]
    fn nothing_starts_while_a_move_holds_its_claim() {
        let fx = fx();
        assert!(fx.state.refuse_if_moving().is_ok());
        let held = fx.state.claim_move_run().unwrap();
        let err = fx.state.refuse_if_moving().unwrap_err();
        assert!(err.contains("Un déplacement est en cours"), "{err}");
        drop(held);
        assert!(fx.state.refuse_if_moving().is_ok());
    }

    struct CountingBin {
        refuse: Option<String>,
        asked: std::cell::RefCell<Vec<std::path::PathBuf>>,
        aside: std::path::PathBuf,
    }
    impl Recycler for CountingBin {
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

    fn journal_old_root(core: &Core, from: &Path) {
        let payload = serde_json::json!({ "from": from.to_string_lossy(), "keptOld": true });
        core.log_event(data_move::MOVED, &payload.to_string())
            .unwrap();
    }

    #[test]
    fn at_the_next_start_the_old_root_goes_to_the_bin_once_and_the_active_root_never() {
        let fx = fx();
        let old = fx._tmp.path().join("old-root");
        fs::create_dir_all(old.join("downloads")).unwrap();
        let core = fx.state.core.lock().unwrap();
        journal_old_root(&core, &old);
        // A journal that (wrongly) names the active root too.
        journal_old_root(&core, &fx.data);
        let bin = CountingBin {
            refuse: None,
            asked: Default::default(),
            aside: fx._tmp.path().join("bin-old"),
        };
        let first = release_old_root_at_start(&core, &fx.data, &bin).unwrap();
        assert!(first.contains("envoyé à la corbeille Windows"), "{first}");
        assert_eq!(bin.asked.borrow().as_slice(), std::slice::from_ref(&old));
        assert!(!old.exists());
        assert!(fx.data.join("downloads").is_dir(), "the active root stays");
        // The next start has nothing left to do.
        assert!(release_old_root_at_start(&core, &fx.data, &bin).is_none());
        assert_eq!(bin.asked.borrow().len(), 1, "no double release");
    }

    #[test]
    fn when_windows_refuses_the_old_root_is_kept_said_with_its_path_and_not_tried_again() {
        let fx = fx();
        let old = fx._tmp.path().join("old-root");
        fs::create_dir_all(old.join("downloads")).unwrap();
        let core = fx.state.core.lock().unwrap();
        journal_old_root(&core, &old);
        let bin = CountingBin {
            refuse: Some("trop gros pour la corbeille".into()),
            asked: Default::default(),
            aside: fx._tmp.path().join("bin-old"),
        };
        let text = release_old_root_at_start(&core, &fx.data, &bin).unwrap();
        assert!(
            text.contains(&format!(
                "n'a pas pu aller dans la corbeille Windows : il est gardé ici : {}",
                old.display()
            )),
            "{text}"
        );
        assert!(old.join("downloads").is_dir(), "never deleted");
        assert!(release_old_root_at_start(&core, &fx.data, &bin).is_none());
        assert!(bin.asked.borrow().is_empty());
    }
}
