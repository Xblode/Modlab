//! Minecraft launch pieces reachable without a live `tauri::AppHandle`.
//! (`run_minecraft_session` needs one; it is made of the pieces pinned here,
//! in `session_tests.rs` and in the adapter's `play_tests.rs`.) No test starts
//! a process.

use super::*;
use modlab_core::game_adapter::GameAdapter;
use modlab_core::{loadout, Core};
use modlab_game_minecraft::MinecraftAdapter;
use modlab_game_skyrim::SkyrimAdapter;

fn state(data: &std::path::Path) -> AppState {
    AppState::for_tests(Core::open_in_memory().unwrap(), data.to_path_buf())
}

#[test]
fn preparing_a_minecraft_launch_refuses_what_is_not_launchable() {
    let data = tempfile::tempdir().unwrap();
    let state = state(data.path());
    let (skyrim, minecraft) = {
        let core = state.core.lock().unwrap();
        (
            loadout::create(&core, SkyrimAdapter.id(), "Test")
                .unwrap()
                .id,
            loadout::create_instance(&core, MinecraftAdapter.id(), "Pack")
                .unwrap()
                .id,
        )
    };
    let refused = |id: i64| match prepare_minecraft(&state, id, Some("Player"), false) {
        Ok(_) => panic!("must be refused"),
        Err(why) => why,
    };

    assert_eq!(refused(9999), "branche 9999 introuvable");
    assert_eq!(
        refused(skyrim),
        "Cette branche n’est pas une instance Minecraft."
    );
    assert_eq!(refused(minecraft), "Choisissez une version Minecraft.");
    // Preparing never takes the session: the thread owns it.
    assert!(!state.session.is_active());
}

#[test]
fn the_test_launch_answer_is_read_from_the_adapters_report() {
    let mut report = SessionReport::new("minecraft-smoke", 3, None, Vec::new());
    report.details = serde_json::json!({
        "loaderLaunched": true,
        "smoke": {
            "status": "ok",
            "message": "Test OK — menu Minecraft atteint (sound engine started).",
            "matchedMarker": "sound engine started",
        },
    });
    let dto = MinecraftSmokeResultDto::from_report(&report);
    assert_eq!(dto.status, "ok");
    assert!(dto.message.starts_with("Test OK"));
    assert_eq!(dto.matched_marker.as_deref(), Some("sound engine started"));

    // A report with no test answer is a failure, never a success.
    let bare = MinecraftSmokeResultDto::from_report(&SessionReport::new("x", 1, None, vec![]));
    assert_eq!(bare.status, "fail");
}

#[test]
fn the_window_reads_the_adapters_minecraft_report() {
    let mut report = SessionReport::new(
        "minecraft",
        3,
        Some("Minecraft s’est arrêté (code 1).".to_string()),
        vec!["une note".to_string()],
    );
    report.details = serde_json::json!({ "loaderLaunched": true });
    let dto = super::super::session::SessionReportDto::from(&report);
    assert_eq!(dto.session_kind, "minecraft");
    assert_eq!(dto.loadout_id, 3);
    assert!(dto.error.as_deref().unwrap().contains("(code 1)"));
    assert_eq!(dto.loader_notes, vec!["une note".to_string()]);
    assert!(dto.loader_launched, "set even when the launch failed");
    assert!(!dto.log_found && !dto.skse_initialized);
}
