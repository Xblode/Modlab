//! Jouer and « Tester le lancement » for Minecraft, and the branch-change
//! file sync. What a JVM launch is lives in the Minecraft adapter (the launch
//! contract of `GameAdapter`); the session itself (single access, stop,
//! report) is `session.rs`. This host keeps the commands, the thread, the
//! `game://log` / `game://launch-hint` / `game://ended` events and the
//! Microsoft account.

use super::session::{
    begin_session, finish_session, GameLaunchHintDto, GameLogChunkDto, GAME_LAUNCH_HINT_EVENT,
    GAME_LOG_EVENT,
};
use crate::{registry, AppState};
use modlab_core::game_adapter::{
    GameAdapter, LaunchContext, LaunchOutcome, LogChunk, PreparedLaunch,
};
use modlab_core::session::SessionReport;
use modlab_game_minecraft::MinecraftAdapter;
use serde::Serialize;
use tauri::{Emitter, Manager, State};

/// Forwards the game's output to the window as `game://log`, and surfaces the
/// known Sodium/LWJGL hint as soon as its stacktrace hits the log. (Fatal
/// Startup, a MessageBox, can leave the JVM alive until the human closes it —
/// the hint cannot wait for the process to exit.)
fn log_forwarder(app: &tauri::AppHandle) -> impl FnMut(&LogChunk) {
    let app = app.clone();
    let mut sodium_hint_sent = false;
    move |chunk: &LogChunk| {
        let _ = app.emit(
            GAME_LOG_EVENT,
            GameLogChunkDto {
                stream: chunk.stream,
                text: chunk.text.clone(),
            },
        );
        if !sodium_hint_sent {
            if let Some(hint) =
                modlab_game_minecraft::launch::explain_minecraft_exit(&chunk.text, "")
            {
                sodium_hint_sent = true;
                let _ = app.emit(GAME_LAUNCH_HINT_EVENT, GameLaunchHintDto { message: hint });
            }
        }
    }
}

/// Jouer Minecraft: the adapter prepares, starts and follows the JVM, this
/// thread owns the session (Arrêter / `game://ended`). Streams stdout/stderr
/// as `game://log`. Auth = MSA online when a valid session exists in the
/// encrypted store; otherwise offline pseudo (`player_name`).
/// Returns an optional French notice once the process has started.
#[tauri::command]
pub(crate) async fn launch_minecraft(
    app: tauri::AppHandle,
    loadout_id: i64,
    player_name: Option<String>,
) -> Result<Option<String>, String> {
    let (started_tx, started_rx) = std::sync::mpsc::channel::<Result<Option<String>, String>>();
    let failed_tx = started_tx.clone();
    std::thread::Builder::new()
        .name("modlab-mc-session".into())
        .spawn(move || {
            let on_started = |notice| {
                let _ = started_tx.send(Ok(notice));
            };
            if let Err(why) =
                run_minecraft_session(&app, loadout_id, player_name.as_deref(), false, on_started)
            {
                // Only read when the game never started (the first answer wins).
                let _ = failed_tx.send(Err(why));
            }
        })
        .map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || started_rx.recv())
        .await
        .map_err(|e| e.to_string())?
        .map_err(|_| "La session Minecraft s'est arrêtée avant d'avoir démarré.".to_string())?
}

/// « Tester le lancement »: the same launch with the adapter's test option
/// (1×1 window, menu markers, automatic stop). Resolves when the test
/// finishes (not when the process merely starts).
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct MinecraftSmokeResultDto {
    /// `ok` | `fail` | `timeout` | `stopped`
    pub status: String,
    /// French one-liner for toast / notice.
    pub message: String,
    /// Log needle that matched, when status is `ok`.
    pub matched_marker: Option<String>,
}

impl MinecraftSmokeResultDto {
    /// What the adapter's test report says (`details.smoke`).
    fn from_report(report: &SessionReport) -> Self {
        let smoke = &report.details["smoke"];
        let text = |key: &str| smoke[key].as_str().map(str::to_string);
        Self {
            status: text("status").unwrap_or_else(|| "fail".to_string()),
            message: text("message").unwrap_or_default(),
            matched_marker: text("matchedMarker"),
        }
    }
}

#[tauri::command]
pub(crate) async fn test_launch_minecraft(
    app: tauri::AppHandle,
    loadout_id: i64,
    player_name: Option<String>,
) -> Result<MinecraftSmokeResultDto, String> {
    let (done_tx, done_rx) = std::sync::mpsc::channel::<Result<MinecraftSmokeResultDto, String>>();
    std::thread::Builder::new()
        .name("modlab-mc-smoke".into())
        .spawn(move || {
            let result =
                run_minecraft_session(&app, loadout_id, player_name.as_deref(), true, |_| {})
                    .map(|report| MinecraftSmokeResultDto::from_report(&report));
            let _ = done_tx.send(result);
        })
        .map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || done_rx.recv())
        .await
        .map_err(|e| e.to_string())?
        .map_err(|_| "Le test de lancement s'est arrêté avant d'avoir démarré.".to_string())?
}

/// « X » (reason), « Y » (reason): what a sync could not do, for a message.
fn failed_files(report: &modlab_core::branch_sync::BranchSync) -> String {
    report
        .failed
        .iter()
        .map(|f| format!("« {} » ({})", f.name, f.reason))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Branch change: make the instance folder show the branch now chosen
/// (`branch_sync`). Returns a French message to display, or `None` when all
/// went well. Never an error for a file that resists: the branch is changed
/// anyway and the next launch tries again (and stops, if it still fails).
/// While a game runs on that instance nothing is touched (its jars are held
/// open): the change is applied at the next launch.
#[tauri::command]
pub(crate) fn sync_branch_files(
    state: State<AppState>,
    loadout_id: i64,
) -> Result<Option<String>, String> {
    run_sync_branch_files(&state, loadout_id)
}

pub(crate) fn run_sync_branch_files(
    state: &AppState,
    loadout_id: i64,
) -> Result<Option<String>, String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    if state.session.is_on_loadout_instance(&core, loadout_id)? {
        return Ok(Some(
            "Une partie est en cours : les fichiers de cette branche seront mis en ordre \
             au prochain lancement."
                .to_string(),
        ));
    }
    let report = modlab_core::branch_sync::sync_branch_files(
        &core,
        registry(),
        &state.data_root,
        loadout_id,
    )
    .map_err(|e| e.to_string())?;
    if report.is_clean() {
        return Ok(None);
    }
    Ok(Some(format!(
        "Les fichiers de cette branche ne sont pas tous en ordre : {}. \
         Ils seront remis en ordre au prochain lancement, une fois libérés.",
        failed_files(&report)
    )))
}

/// The adapter's prepared launch for a Minecraft branch. The database lock is
/// held only for this (branch checks and file sync); the long part (version,
/// assets, natives) happens in `start_launch`, lock free. The Microsoft
/// account stays here: it is handed to the adapter in the options.
pub(crate) fn prepare_minecraft(
    state: &AppState,
    loadout_id: i64,
    player_name: Option<&str>,
    test: bool,
) -> Result<Box<dyn PreparedLaunch>, String> {
    // MSA online when a fresh (or refreshed) session exists; otherwise offline.
    let online = crate::commands::msa::session_for_launch(&state.data_root)
        .as_ref()
        .map(modlab_game_minecraft::msa::online_auth_from_session);
    let options = modlab_game_minecraft::play::launch_options(player_name, online.as_ref(), test);
    let core = state.core.lock().map_err(|e| e.to_string())?;
    MinecraftAdapter.prepare_launch(&LaunchContext {
        core: &core,
        data_root: &state.data_root,
        loadout_id,
        options,
    })
}

/// Whole life of one Minecraft session on its own thread: take the session,
/// prepare, start, follow, finish. `on_started` gets the French notice once
/// the JVM exists. An `Err` means the game never started (the session was
/// freed by the guard).
fn run_minecraft_session(
    app: &tauri::AppHandle,
    loadout_id: i64,
    player_name: Option<&str>,
    test: bool,
    on_started: impl FnOnce(Option<String>),
) -> Result<SessionReport, String> {
    let state = app.state::<AppState>();
    let session = begin_session(&state, loadout_id)?;
    let prepared = prepare_minecraft(&state, loadout_id, player_name, test)?;
    let mut running = MinecraftAdapter.start_launch(prepared)?;
    for pid in running.pids() {
        session.track_pid(pid);
    }
    session.set_running();
    on_started(running.notice());

    let mut on_log = log_forwarder(app);
    let outcome = MinecraftAdapter
        .follow_launch(running.as_mut(), state.session.stop_flag(), &mut on_log)
        .unwrap_or_else(|error| LaunchOutcome {
            stopped: false,
            exit_code: None,
            error: Some(error),
        });
    let report = MinecraftAdapter.finish_launch(running, outcome, loadout_id);
    finish_session(app, &state, session, &report);
    Ok(report)
}

#[cfg(test)]
#[path = "launch_minecraft_tests.rs"]
mod launch_minecraft_tests;
