//! Game session, host side: what every game shares once the Core owns the
//! life of the session (`modlab_core::session`). Taking the single access,
//! ending a session (report + event), « Arrêter », the state a reloaded
//! window asks for, the stale-session check, and the refusal to close the
//! window while a game runs. Nothing here is specific to one game.

use crate::AppState;
use modlab_core::session::{SessionGuard, SessionReport, SessionState, LAUNCH_CANCELLED};
use serde::{Deserialize, Serialize};
use tauri::{Emitter, State};

/// Name of the event the window listens to for the end of a session.
pub(crate) const GAME_ENDED_EVENT: &str = "game://ended";
/// Live stdout/stderr chunks while a Minecraft JVM session is running.
pub(crate) const GAME_LOG_EVENT: &str = "game://log";
/// French hint while the game is still up (e.g. Sodium Fatal Startup
/// MessageBox). The window shows it as a toast and a notice.
pub(crate) const GAME_LAUNCH_HINT_EVENT: &str = "game://launch-hint";

/// What the window is told when the human tries to close ModLab during a game.
pub(crate) const CLOSE_REFUSED: &str = "Une partie est en cours : ferme d'abord le jeu.";

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GameLogChunkDto {
    /// `"stdout"` or `"stderr"`.
    pub(crate) stream: &'static str,
    pub(crate) text: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GameLaunchHintDto {
    /// French sentence for toast / notice under Jouer.
    pub(crate) message: String,
}

#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct RejectedPluginDto {
    pub name: String,
    pub reason: String,
}

/// The facts the window reads on top of a generic `SessionReport`: what
/// SKSE's journals said, for Skyrim. They travel in `SessionReport::details`
/// (opaque to the Core); a game that has none leaves them at their defaults.
#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct SessionDetails {
    pub log_found: bool,
    /// `skse64.log` was written during this session.
    pub log_fresh: bool,
    pub skse_initialized: bool,
    pub skse_version: Option<String>,
    pub init_complete: bool,
    pub loaded: Vec<String>,
    pub rejected: Vec<RejectedPluginDto>,
    /// Plugins the loadout provides that SKSE never even looked at.
    pub not_seen: Vec<String>,
    pub loader_launched: bool,
}

/// The short balance sheet of one finished game session, in the shape the
/// window reads (flat, camelCase). Built from the Core's generic report.
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SessionReportDto {
    /// `"skyrim"`, `"minecraft"` or `"minecraft-smoke"`.
    pub session_kind: String,
    pub loadout_id: i64,
    /// Unix time in milliseconds.
    pub ended_at: u64,
    /// A problem while following the session (the game never registered with
    /// the virtual filesystem, teardown not confirmed...), if any.
    pub error: Option<String>,
    pub log_found: bool,
    pub log_fresh: bool,
    pub skse_initialized: bool,
    pub skse_version: Option<String>,
    pub init_complete: bool,
    pub loaded: Vec<String>,
    pub rejected: Vec<RejectedPluginDto>,
    pub not_seen: Vec<String>,
    pub loader_launched: bool,
    pub loader_notes: Vec<String>,
}

impl From<&SessionReport> for SessionReportDto {
    fn from(r: &SessionReport) -> Self {
        let d: SessionDetails = serde_json::from_value(r.details.clone()).unwrap_or_default();
        Self {
            session_kind: r.kind.clone(),
            loadout_id: r.loadout_id,
            ended_at: r.ended_at,
            error: r.error.clone(),
            log_found: d.log_found,
            log_fresh: d.log_fresh,
            skse_initialized: d.skse_initialized,
            skse_version: d.skse_version,
            init_complete: d.init_complete,
            loaded: d.loaded,
            rejected: d.rejected,
            not_seen: d.not_seen,
            loader_launched: d.loader_launched,
            loader_notes: r.notes.clone(),
        }
    }
}

/// A generic report carrying the window's detail fields (tests build their
/// reports with it; the adapters build their own).
#[cfg(test)]
pub(crate) fn report_with_details(
    kind: &str,
    loadout_id: i64,
    error: Option<String>,
    notes: Vec<String>,
    details: &SessionDetails,
) -> SessionReport {
    let mut report = SessionReport::new(kind, loadout_id, error, notes);
    report.details = serde_json::to_value(details).unwrap_or(serde_json::Value::Null);
    report
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GameSessionDto {
    /// A game session is running (launch in progress included).
    pub running: bool,
    pub last_report: Option<SessionReportDto>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StopGameSessionDto {
    /// The stop request was accepted (process kill attempted).
    pub accepted: bool,
    /// No session was marked running in the Core.
    pub already_stopped: bool,
    /// French hint for the toast, if any.
    pub message: Option<String>,
}

/// Take the single access for `loadout_id`, whatever its game, and check that
/// no exclusive run (move, trash emptying, freed space) is going. The session
/// is claimed FIRST and the runs checked after, so a run and a launch that
/// start together cannot both go. Dropping the returned guard (every error,
/// panic or normal end) frees the session.
pub(crate) fn begin_session(state: &AppState, loadout_id: i64) -> Result<SessionGuard<'_>, String> {
    let guard = {
        let core = state.core.lock().map_err(|e| e.to_string())?;
        state
            .session
            .begin_for_loadout_locked(&core, &state.data_root, loadout_id)?
    };
    state.refuse_if_exclusive_run()?;
    Ok(guard)
}

/// End a session the same way for every game: keep the report for a reloaded
/// window, free the session (the guard), THEN tell the window, so that a
/// window reacting to the event already sees « not running ».
pub(crate) fn finish_session(
    app: &tauri::AppHandle,
    state: &AppState,
    guard: SessionGuard<'_>,
    report: &SessionReport,
) -> SessionReportDto {
    state.session.set_last_report(report.clone());
    drop(guard);
    let dto = SessionReportDto::from(report);
    let _ = app.emit(GAME_ENDED_EVENT, &dto);
    dto
}

/// If every process ModLab tracks for the session is gone but the session is
/// still held, nudge the session thread (stop flag). Works for any game; a
/// game that tracks no PID (Skyrim today) is never judged stale.
pub(crate) fn reconcile_stale_session(state: &AppState) {
    state
        .session
        .reconcile_stale(&modlab_game_skyrim::usvfs::process_pid_alive);
}

/// Ask the running game to exit: the adapter of the game being played closes
/// the processes the session follows, and only those (never anything found by
/// name). The session thread still emits `game://ended` once teardown ends.
#[tauri::command]
pub(crate) fn stop_game_session(state: State<AppState>) -> Result<StopGameSessionDto, String> {
    let Some(info) = state.session.info() else {
        return Ok(StopGameSessionDto {
            accepted: false,
            already_stopped: true,
            message: None,
        });
    };
    state.session.request_stop();
    let problems = match crate::registry().get(&info.game_id) {
        Some(adapter) => adapter.stop_launch(&state.session.tracked_pids()),
        None => vec![format!("Jeu inconnu : {}.", info.game_id)],
    };
    let message = Some(stop_message(info.state, &problems));
    Ok(StopGameSessionDto {
        accepted: true,
        already_stopped: false,
        message,
    })
}

/// What « Arrêter » answers. Before the game exists (`Preparing`) nothing was
/// closed: the launch is cancelled and the game never starts.
pub(crate) fn stop_message(before: SessionState, problems: &[String]) -> String {
    if before == SessionState::Preparing && problems.is_empty() {
        return LAUNCH_CANCELLED.to_string();
    }
    if problems.is_empty() {
        "Fermeture du jeu demandée…".to_string()
    } else {
        format!("Fermeture demandée, mais : {}", problems.join(" "))
    }
}

/// After the follow of a game ended, hold the session while a process it
/// tracks is still alive (the follow failed, or « Arrêter » did not reach it):
/// freeing it would let a second game start and let USVFS be torn down under a
/// running one. The window is told once; « Arrêter » keeps working meanwhile
/// (it closes the tracked processes) and so does closing the game by hand.
pub(crate) fn hold_while_game_runs(app: &tauri::AppHandle, state: &AppState) {
    state.session.wait_until_tracked_gone(
        &modlab_game_skyrim::usvfs::process_pid_alive,
        std::time::Duration::from_secs(1),
        &mut |_| {
            let _ = app.emit(
                GAME_LAUNCH_HINT_EVENT,
                GameLaunchHintDto {
                    message: STILL_RUNNING.to_string(),
                },
            );
        },
    );
}

/// Said when ModLab lost track of the game but it still runs.
pub(crate) const STILL_RUNNING: &str =
    "Le jeu tourne encore : ferme-le (ou utilise Arrêter) ; ModLab terminera la partie ensuite.";

/// What a freshly (re)loaded window needs to know: is a game running, and
/// what did the last session's journals say. Read-only.
#[tauri::command]
pub(crate) fn game_session_state(state: State<AppState>) -> Result<GameSessionDto, String> {
    reconcile_stale_session(&state);
    Ok(GameSessionDto {
        running: state.session.is_active(),
        last_report: state.session.last_report().as_ref().map(Into::into),
    })
}

/// `Some(message)` when the window must not close right now.
pub(crate) fn close_refusal(state: &AppState) -> Option<&'static str> {
    state.session.is_active().then_some(CLOSE_REFUSED)
}

/// Window event hook: refuse to close ModLab during a game (the game's files
/// and the virtual file view live in this process), and say why through the
/// hint event the window already shows as a toast.
pub(crate) fn refuse_close_during_session(window: &tauri::Window, event: &tauri::WindowEvent) {
    use tauri::Manager;
    let tauri::WindowEvent::CloseRequested { api, .. } = event else {
        return;
    };
    let Some(state) = window.try_state::<AppState>() else {
        return;
    };
    if let Some(message) = close_refusal(&state) {
        api.prevent_close();
        let _ = window.emit(
            GAME_LAUNCH_HINT_EVENT,
            GameLaunchHintDto {
                message: message.to_string(),
            },
        );
    }
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod session_tests;
