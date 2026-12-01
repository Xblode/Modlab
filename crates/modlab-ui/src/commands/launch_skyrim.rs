//! Jouer for Skyrim, host side: the commands, the session access, the thread,
//! the events. The launch itself (SKSE, USVFS, `plugins.txt`, stop, report)
//! is the Skyrim adapter's (`modlab_game_skyrim::launch`); the session itself
//! (single access, stop, report, events) is `session.rs`.

use crate::AppState;
use modlab_core::Core;
use serde::Serialize;
use std::path::PathBuf;
use tauri::State;
#[cfg(windows)]
use {
    super::session::{begin_session, finish_session, hold_while_game_runs},
    modlab_core::game_adapter::{GameAdapter, LaunchContext, LaunchOutcome},
    modlab_core::transaction,
    modlab_game_skyrim::SkyrimAdapter,
    tauri::Manager,
};

/// Is SKSE really in the game folder, and does it match the game's version?
/// (`modlab_game_skyrim::skse::detect`.) This is what the sidebar's SKSE
/// indicator shows — read from the files, not guessed from a mod's name.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkseStatusDto {
    /// `"ok"`, `"wrong_version"`, `"missing"` or `"unverifiable"`.
    pub state: &'static str,
    pub game_version: Option<String>,
    pub expected_dll: Option<String>,
    pub loader_present: bool,
    pub dlls_found: Vec<String>,
    /// One French sentence saying what is wrong, or that all is well.
    pub message: String,
}

impl From<modlab_game_skyrim::skse::SkseStatus> for SkseStatusDto {
    fn from(s: modlab_game_skyrim::skse::SkseStatus) -> Self {
        Self {
            state: s.state.code(),
            message: s.message(),
            game_version: s.game_version,
            expected_dll: s.expected_dll,
            loader_present: s.loader_present,
            dlls_found: s.dlls_found,
        }
    }
}

/// Where the game's install root and executable are, honouring the
/// Réglages → Jeux overrides (the adapter's own lookup).
pub(crate) fn skyrim_install_paths(core: &Core) -> Option<(PathBuf, PathBuf)> {
    modlab_game_skyrim::launch::install_paths(core)
}

/// Read-only (Lecture tier, §7.2). `None` when Skyrim is not installed.
#[tauri::command]
pub(crate) fn skse_status(state: State<AppState>) -> Result<Option<SkseStatusDto>, String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    Ok(skyrim_install_paths(&core)
        .map(|(root, exe)| modlab_game_skyrim::skse::detect(&root, &exe).into()))
}

#[tauri::command]
pub(crate) async fn launch_skse(app: tauri::AppHandle, loadout_id: i64) -> Result<(), String> {
    #[cfg(not(windows))]
    {
        let _ = (app, loadout_id);
        return Err("le lancement SKSE n'est disponible que sous Windows".into());
    }
    #[cfg(windows)]
    {
        let (started_tx, started_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        std::thread::Builder::new()
            .name("modlab-game-session".into())
            .spawn(move || run_game_session(&app, loadout_id, &started_tx))
            .map_err(|e| e.to_string())?;
        tauri::async_runtime::spawn_blocking(move || started_rx.recv())
            .await
            .map_err(|e| e.to_string())?
            .map_err(|_| "La session de jeu s'est arrêtée avant d'avoir démarré.".to_string())?
    }
}

/// The whole life of one session, on its own thread: take the single access,
/// prepare and start the game through the adapter (reporting the outcome of
/// the start on `started`), follow it until it has fully exited while the
/// session tracks its real processes, then let the adapter finish (confirmed
/// teardown, SKSE's journals) and tell the window.
#[cfg(windows)]
fn run_game_session(
    app: &tauri::AppHandle,
    loadout_id: i64,
    started: &std::sync::mpsc::Sender<Result<(), String>>,
) {
    let state = app.state::<AppState>();
    // One session at a time, claimed here and released when the guard goes —
    // on every path. While it is held `ai_ask` refuses to run the local LLM
    // (§6) and the engine mod's files are not touched.
    let session = match begin_session(&state, loadout_id) {
        Ok(session) => session,
        Err(why) => {
            let _ = started.send(Err(why));
            return;
        }
    };
    let adapter = SkyrimAdapter;

    let prepared = {
        let core = match state.core.lock() {
            Ok(core) => core,
            Err(e) => {
                let _ = started.send(Err(e.to_string()));
                return;
            }
        };
        adapter.prepare_launch(&LaunchContext {
            core: &core,
            data_root: &state.data_root,
            loadout_id,
            options: serde_json::Value::Null,
        })
    };
    // A refusal costs nothing: the adapter undid what it had done. A stop
    // asked while preparing is checked right before the start: the game never
    // starts, the preparation is undone, the session goes back to free.
    let started_game = prepared.and_then(|p| {
        state
            .session
            .start_unless_stopped(p, |p| adapter.start_launch(p))
    });
    let mut running = match started_game {
        Ok(running) => running,
        Err(e) => {
            let _ = started.send(Err(e));
            return;
        }
    };
    session.set_running();
    let _ = started.send(Ok(()));

    let outcome = adapter
        .follow_launch_tracking(
            &mut *running,
            state.session.stop_flag(),
            &mut |_| {},
            &mut |pids| session.set_pids(pids),
        )
        .unwrap_or_else(|e| LaunchOutcome {
            stopped: false,
            exit_code: None,
            error: Some(e),
        });
    if outcome.stopped {
        // A stop that came before the game was seen: close what is there now.
        let _ = adapter.stop_launch(&running.pids());
    }
    // The follow may have ended with the game still up (it failed, or the
    // stop did not reach it): the session is not over until it has gone.
    hold_while_game_runs(app, &state);
    let report = adapter.finish_launch(running, outcome, loadout_id);

    if !report.journal.is_empty() {
        if let Ok(core) = state.core.lock() {
            let mut tx = transaction::Transaction::new(&core, format!("{}.session", report.kind));
            for step in &report.journal {
                tx.step(step.clone());
            }
            let _ = tx.commit();
        }
    }
    finish_session(app, &state, session, &report);
}
