//! The host side of the game session: taking the access, the busy rules
//! between a game and the exclusive runs, the stale check, the report shape
//! the window reads, the refusal to close. No test starts a process or calls
//! `taskkill` (`stop_game_session` needs a `tauri::State`; its pieces are the
//! Core session and adapter's `stop_launch`, never called here).

use super::*;
use modlab_core::game_adapter::GameAdapter;
use modlab_core::session::SessionState;
use modlab_core::{loadout, Core};
use modlab_game_skyrim::SkyrimAdapter;

fn state(data: &std::path::Path) -> AppState {
    AppState::for_tests(Core::open_in_memory().unwrap(), data.to_path_buf())
}

fn skyrim_branch(state: &AppState) -> i64 {
    let core = state.core.lock().unwrap();
    loadout::create(&core, SkyrimAdapter.id(), "Test")
        .unwrap()
        .id
}

#[test]
fn the_shared_factory_builds_a_free_quiet_state() {
    let data = tempfile::tempdir().unwrap();
    let state = state(data.path());
    assert_eq!(state.session.state(), SessionState::Free);
    assert_eq!(state.data_root, data.path());
    assert!(state.refuse_if_exclusive_run().is_ok());
    assert!(state.claim_mod(1).is_ok());
}

#[test]
fn begin_session_gives_a_single_access_and_the_guard_frees_it() {
    let data = tempfile::tempdir().unwrap();
    let state = state(data.path());
    let id = skyrim_branch(&state);

    let first = begin_session(&state, id).unwrap();
    assert!(state.session.is_active());
    assert_eq!(state.session.info().unwrap().game_id, SkyrimAdapter.id());
    assert_eq!(
        begin_session(&state, id).err().expect("refused"),
        "Une partie est déjà en cours."
    );
    // The refused attempt did not free the running session.
    assert!(state.session.is_active());
    drop(first);
    assert!(!state.session.is_active());
    assert_eq!(
        begin_session(&state, 9999).err().expect("unknown"),
        "branche 9999 introuvable"
    );
    assert!(!state.session.is_active());
}

#[test]
fn a_launch_is_refused_while_an_exclusive_run_holds_its_claim() {
    let data = tempfile::tempdir().unwrap();
    let state = state(data.path());
    let id = skyrim_branch(&state);

    let mv = state.claim_move_run().unwrap();
    assert_eq!(
        begin_session(&state, id).err().expect("refused"),
        "Un déplacement est en cours : réessaie quand il est fini."
    );
    // The access taken before asking was given back.
    assert!(!state.session.is_active());
    drop(mv);

    let trash = state.claim_trash_run().unwrap();
    assert!(begin_session(&state, id)
        .err()
        .unwrap()
        .contains("corbeille"));
    drop(trash);
    let free = state.claim_free_space_run().unwrap();
    assert!(begin_session(&state, id).err().unwrap().contains("espace"));
    drop(free);

    drop(begin_session(&state, id).unwrap());
}

#[test]
fn every_exclusive_run_is_refused_while_a_game_runs() {
    let data = tempfile::tempdir().unwrap();
    let state = state(data.path());
    let id = skyrim_branch(&state);
    let session = begin_session(&state, id).unwrap();

    assert_eq!(
        state.claim_trash_run().err().unwrap(),
        "Une partie est en cours : vide la corbeille quand elle est finie."
    );
    assert_eq!(
        state.claim_free_space_run().err().unwrap(),
        "Une partie est en cours : libère de l'espace quand elle est finie."
    );
    assert_eq!(
        crate::commands::instance_move::refuse_while_busy(&state, false).unwrap_err(),
        "Une partie est en cours : réessaie quand elle est finie."
    );
    // A mod operation is not an exclusive run: Installer stays possible.
    assert!(state.claim_mod(1).is_ok());

    drop(session);
    assert!(state.claim_trash_run().is_ok());
    assert!(state.claim_free_space_run().is_ok());
    assert!(crate::commands::instance_move::refuse_while_busy(&state, false).is_ok());
}

#[test]
fn a_dead_tracked_pid_raises_the_stop_flag_for_any_game() {
    let data = tempfile::tempdir().unwrap();
    let state = state(data.path());
    let id = skyrim_branch(&state);

    // No session: nothing to reconcile.
    reconcile_stale_session(&state);
    assert!(!state.session.stop_requested());

    let session = begin_session(&state, id).unwrap();
    // No pid tracked (Skyrim today): never judged stale.
    reconcile_stale_session(&state);
    assert!(!state.session.stop_requested());

    // A live pid (this very test process) is not stale.
    session.track_pid(std::process::id());
    reconcile_stale_session(&state);
    assert!(!state.session.stop_requested());

    // Not a PID any process can have: the only live one is the test's, so
    // add a dead one and drop the live one by starting over.
    drop(session);
    let session = begin_session(&state, id).unwrap();
    session.track_pid(0xFFFF_FFF0);
    reconcile_stale_session(&state);
    assert!(state.session.stop_requested());
    // It only nudges: the session is still held, the pid still remembered.
    assert!(state.session.is_active());
    assert_eq!(state.session.tracked_pids(), vec![0xFFFF_FFF0]);
}

#[test]
fn the_window_report_has_the_same_shape_for_every_game() {
    let skyrim = report_with_details(
        "skyrim",
        5,
        Some("oops".into()),
        vec!["note".into()],
        &SessionDetails {
            log_found: true,
            skse_initialized: true,
            skse_version: Some("2.2.6".into()),
            loaded: vec!["a.dll".into()],
            rejected: vec![RejectedPluginDto {
                name: "b.dll".into(),
                reason: "old".into(),
            }],
            ..SessionDetails::default()
        },
    );
    let dto = SessionReportDto::from(&skyrim);
    assert_eq!(dto.session_kind, "skyrim");
    assert_eq!(dto.loadout_id, 5);
    assert_eq!(dto.error.as_deref(), Some("oops"));
    assert_eq!(dto.loader_notes, vec!["note".to_string()]);
    assert!(dto.log_found && dto.skse_initialized && !dto.log_fresh);
    assert_eq!(dto.skse_version.as_deref(), Some("2.2.6"));
    assert_eq!(dto.loaded, vec!["a.dll".to_string()]);
    assert_eq!(dto.rejected[0].reason, "old");

    // The camelCase names the window reads.
    let json = serde_json::to_value(&dto).unwrap();
    for key in [
        "sessionKind",
        "loadoutId",
        "endedAt",
        "logFound",
        "logFresh",
        "skseInitialized",
        "initComplete",
        "notSeen",
        "loaderLaunched",
        "loaderNotes",
    ] {
        assert!(json.get(key).is_some(), "missing {key}");
    }

    // A report with no details at all still reads (defaults).
    let bare = SessionReport::new("other", 1, None, Vec::new());
    let dto = SessionReportDto::from(&bare);
    assert!(!dto.loader_launched && dto.loaded.is_empty());
}

#[test]
fn the_last_report_is_kept_for_a_reloaded_window() {
    let data = tempfile::tempdir().unwrap();
    let state = state(data.path());
    let id = skyrim_branch(&state);
    let session = begin_session(&state, id).unwrap();
    let report = SessionReport::new("skyrim", id, None, vec!["n".into()]);
    // What `finish_session` does, minus the window event (no `AppHandle`).
    state.session.set_last_report(report.clone());
    drop(session);
    assert!(!state.session.is_active());
    assert_eq!(state.session.last_report(), Some(report));
}

#[test]
fn closing_the_window_is_refused_during_a_game_only() {
    let data = tempfile::tempdir().unwrap();
    let state = state(data.path());
    let id = skyrim_branch(&state);
    assert_eq!(close_refusal(&state), None);

    let session = begin_session(&state, id).unwrap();
    assert_eq!(
        close_refusal(&state),
        Some("Une partie est en cours : ferme d'abord le jeu.")
    );
    session.set_running();
    assert!(close_refusal(&state).is_some());
    state.session.request_stop();
    assert!(close_refusal(&state).is_some(), "still held while stopping");
    drop(session);
    assert_eq!(close_refusal(&state), None);
}

#[test]
fn the_skyrim_adapters_report_reads_back_into_what_the_window_shows() {
    let skse = modlab_game_skyrim::skse::SessionReport {
        log_found: true,
        loaded: vec!["x.dll".into()],
        rejected: vec![modlab_game_skyrim::skse::RejectedPlugin {
            name: "bad.dll".into(),
            reason: "why".into(),
        }],
        loader_launched: true,
        loader_notes: vec!["note".into()],
        ..Default::default()
    };
    let report = modlab_game_skyrim::launch::session_report(3, skse, None, Vec::new());
    let dto = SessionReportDto::from(&report);
    assert_eq!(dto.session_kind, "skyrim");
    assert!(dto.log_found && dto.loader_launched);
    assert_eq!(dto.loaded, ["x.dll"]);
    assert_eq!(dto.rejected[0].name, "bad.dll");
    assert_eq!(dto.loader_notes, ["note"]);
}

#[test]
fn stopping_while_the_game_is_being_prepared_says_the_launch_is_cancelled() {
    use modlab_core::session::SessionState;
    // Nothing was closed: the launch is cancelled, not « the game is closing ».
    assert_eq!(
        stop_message(SessionState::Preparing, &[]),
        "Lancement annulé."
    );
    assert_eq!(
        stop_message(SessionState::Running, &[]),
        "Fermeture du jeu demandée…"
    );
    assert_eq!(
        stop_message(SessionState::Running, &["x".into()]),
        "Fermeture demandée, mais : x"
    );

    // And the start is skipped once the stop flag is up.
    let data = tempfile::tempdir().unwrap();
    let state = state(data.path());
    let id = skyrim_branch(&state);
    let _session = begin_session(&state, id).unwrap();
    state.session.request_stop();
    let started = std::cell::Cell::new(false);
    let answer = state.session.start_unless_stopped((), |()| {
        started.set(true);
        Ok(())
    });
    assert_eq!(answer, Err("Lancement annulé.".to_string()));
    assert!(!started.get());
}

#[test]
fn a_game_started_from_another_process_is_refused() {
    let data = tempfile::tempdir().unwrap();
    let state = state(data.path());
    let id = skyrim_branch(&state);
    let _session = begin_session(&state, id).unwrap();
    // The command line, another process, on the same data root.
    let other = modlab_core::session::Session::new();
    let core = state.core.lock().unwrap();
    assert!(other
        .begin_for_loadout_locked(&core, data.path(), id)
        .is_err());
}
