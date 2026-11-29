//! After a download ended and was verified: sort it by its content, and
//! install a pack by itself.
//!
//! The host decides nothing about games. It asks the loadout's adapter
//! (through `modlab_core::download_page`) which page the file belongs to; when
//! that is the Packs page it runs the same cycle as the Install button
//! (inspect, prepare, commit: plan, verification, rollback), so the result is
//! undone by Désinstaller like any other install. A failure leaves the line in
//! the Mods table, archived, with a message, and breaks nothing.

use modlab_core::download_page::{self, Placement};
use modlab_core::install_flow;
use modlab_core::loadout::{self, STATUS_ARCHIVED};
use tauri::{AppHandle, Emitter};

use crate::{commands, registry, AppState};

/// What happened to a download once its content was read. Emitted as
/// `download://placed` so the shell refreshes and can say so.
#[derive(serde::Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DownloadPlaced {
    pub mod_id: i64,
    pub loadout_id: i64,
    pub file_name: String,
    /// `"installed"` (a pack, installed by itself), `"failed"` (a pack whose
    /// automatic install did not work: the line stays in Mods, archived),
    /// `"unclassified"` (the game could not tell: Mods, not installed) or
    /// `"mods"` (a plain mod: nothing to say).
    pub outcome: String,
    /// The French sentence the shell shows, when there is one.
    pub message: Option<String>,
}

/// Judge the finished download of `mod_id` and, for a pack, install it.
/// Runs on the thread that follows a download, with no lock held on entry.
pub(crate) fn settle(app: &AppHandle, state: &AppState, mod_id: i64, loadout_id: i64) {
    let Some(placed) = settle_now(state, mod_id, loadout_id) else {
        return;
    };
    eprintln!(
        "[dl] {} : {}{}",
        placed.file_name,
        placed.outcome,
        placed
            .message
            .as_deref()
            .map(|m| format!(" ({m})"))
            .unwrap_or_default()
    );
    let _ = app.emit("download://placed", placed);
}

/// How long an install waits for the content hash of its archive: the
/// install refuses an archive that is being verified, and the verification of
/// a big file can still be running when another way in (a file added by hand,
/// a capture filed later) reaches this point.
const VERIFY_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

fn wait_for_verification(state: &AppState, mod_id: i64) {
    let started = std::time::Instant::now();
    loop {
        let busy = state
            .core
            .lock()
            .ok()
            .and_then(|core| modlab_core::archives::verifying_mods(&core).ok())
            .is_some_and(|set| set.contains(&mod_id));
        if !busy || started.elapsed() >= VERIFY_WAIT {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
}

/// The whole decision and the install, without the event. `None`: the game
/// does not sort downloads, or the line is gone, or it is not an archive.
pub(crate) fn settle_now(state: &AppState, mod_id: i64, loadout_id: i64) -> Option<DownloadPlaced> {
    wait_for_verification(state, mod_id);
    let (row, placement) = {
        let core = state.core.lock().ok()?;
        let adapter = registry().for_loadout(&core, loadout_id).ok()??;
        let row = loadout::entries(&core, loadout_id)
            .ok()?
            .into_iter()
            .find(|row| row.mod_id == mod_id)?;
        if row.status != STATUS_ARCHIVED {
            return None;
        }
        let placement = download_page::judge_row(&core, adapter, &row)
            .map_err(|e| eprintln!("[dl] page non déterminée : {e}"))
            .ok()??;
        (row, placement)
    };
    let name = row.name;
    let (outcome, message) = match placement {
        Placement::Mods => ("mods", None),
        Placement::Unclassified => ("unclassified", None),
        Placement::Packs => match install_pack(state, mod_id, loadout_id) {
            Ok(()) => (
                "installed",
                Some(format!("« {name} » installé automatiquement.")),
            ),
            Err(err) => {
                eprintln!("[dl] installation automatique de {name} impossible : {err}");
                if let Ok(core) = state.core.lock() {
                    let _ = download_page::mark(&core, mod_id, Placement::Unclassified);
                }
                (
                    "failed",
                    Some(format!(
                        "« {name} » est un pack, mais son installation automatique a échoué : {err} Il reste dans Mods."
                    )),
                )
            }
        },
    };
    Some(DownloadPlaced {
        mod_id,
        loadout_id,
        file_name: name,
        outcome: outcome.to_string(),
        message,
    })
}

/// The Install button's cycle, with no wizard: inspect, then prepare and commit.
pub(crate) fn install_pack(state: &AppState, mod_id: i64, loadout_id: i64) -> Result<(), String> {
    let _busy = state.claim_mod(mod_id)?;
    let inspection = {
        let core = state.core.lock().map_err(|e| e.to_string())?;
        install_flow::begin_inspection(&core, registry(), mod_id)?
    };
    let staged = match inspection.stage(&state.data_root, mod_id, None) {
        Ok(staged) => staged,
        Err(err) => {
            discard_stage(state, mod_id);
            return Err(err);
        }
    };
    if let Some(refusal) = staged.refusal {
        discard_stage(state, mod_id);
        return Err(refusal);
    }
    let content_root = staged.content_root.display().to_string();
    let installed =
        commands::mods::run_install(state, mod_id, loadout_id, &content_root, &[], false, None);
    if installed.is_err() {
        discard_stage(state, mod_id);
    }
    installed.map(|_| ())
}

fn discard_stage(state: &AppState, mod_id: i64) {
    let staging = install_flow::staging_dir(&state.data_root, mod_id);
    if staging.exists() {
        let _ = modlab_core::files::move_to_trash(&state.data_root, &staging);
    }
}

#[cfg(test)]
#[path = "pack_install_tests.rs"]
mod tests;
