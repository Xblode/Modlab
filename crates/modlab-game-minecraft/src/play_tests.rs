//! The Minecraft side of the launch contract, without a JVM: refusals at
//! preparation, the options, and (on Windows) a harmless `cmd` process stands
//! in for the JVM to pin the report, the test option and the stop by PID.

use super::*;
use modlab_core::Core;
use std::sync::atomic::AtomicBool;

fn refused(core: &Core, data: &std::path::Path, id: i64) -> String {
    let ctx = LaunchContext {
        core,
        data_root: data,
        loadout_id: id,
        options: launch_options(Some("Player"), None, false),
    };
    match MinecraftAdapter.prepare_launch(&ctx) {
        Ok(_) => panic!("must be refused"),
        Err(why) => why,
    }
}

#[test]
fn preparing_refuses_what_is_not_launchable_in_french() {
    let data = tempfile::tempdir().unwrap();
    let core = Core::open_in_memory().unwrap();
    let skyrim = loadout::create(&core, "skyrim", "Test").unwrap().id;
    let minecraft = loadout::create_instance(&core, "minecraft", "Pack")
        .unwrap()
        .id;

    assert_eq!(
        refused(&core, data.path(), 9999),
        "branche 9999 introuvable"
    );
    assert_eq!(
        refused(&core, data.path(), skyrim),
        "Cette branche n’est pas une instance Minecraft."
    );
    assert_eq!(
        refused(&core, data.path(), minecraft),
        "Choisissez une version Minecraft."
    );
}

#[test]
fn the_options_carry_the_account_and_the_test_flag_and_nothing_else() {
    let auth = OnlineAuth {
        player_name: "Steve".to_string(),
        uuid: "u-1".to_string(),
        access_token: "t-1".to_string(),
    };
    let options = launch_options(Some("Alex"), Some(&auth), true);
    assert_eq!(read_online_auth(&options), Some(auth));
    assert_eq!(options["test"], true);
    assert_eq!(options["player_name"], "Alex");

    let offline = launch_options(None, None, false);
    assert_eq!(read_online_auth(&offline), None);
    assert_eq!(offline["test"], false);
    // An incomplete account is no account: never half-online.
    assert_eq!(
        read_online_auth(&json!({ "online_auth": { "player_name": "x" } })),
        None
    );
}

#[test]
fn a_game_that_was_never_followed_reports_what_went_wrong() {
    // `finish_launch` of something that is not Minecraft's own running game.
    struct Alien;
    impl RunningGame for Alien {
        fn pids(&self) -> Vec<u32> {
            Vec::new()
        }
        fn into_any(self: Box<Self>) -> Box<dyn std::any::Any> {
            self
        }
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
    }
    let outcome = LaunchOutcome {
        stopped: false,
        exit_code: None,
        error: None,
    };
    let report = MinecraftAdapter.finish_launch(Box::new(Alien), outcome, 4);
    assert_eq!(report.loadout_id, 4);
    assert_eq!(report.error.as_deref(), Some("Partie Minecraft attendue."));
}

#[cfg(windows)]
mod with_a_stand_in_process {
    use super::*;

    fn running(script: &str, test: bool, notice: Option<&str>) -> Box<dyn RunningGame> {
        let dir = std::env::temp_dir();
        let cmd = LaunchCommand {
            java: PathBuf::from("cmd"),
            args: vec!["/C".to_string(), script.to_string()],
            game_dir: dir.clone(),
            client_jar: dir.join("client.jar"),
            main_class: "Main".to_string(),
            notice: notice.map(str::to_string),
        };
        let child = launch::spawn_launch(&cmd).expect("cmd starts");
        Box::new(RunningMinecraft {
            child,
            cmd,
            test,
            followed: None,
        })
    }

    fn play(script: &str, test: bool, stop: &AtomicBool) -> (SessionReport, Vec<String>) {
        let mut game = running(script, test, Some("Session Microsoft : Steve (en ligne)."));
        let mut seen = Vec::new();
        let outcome = MinecraftAdapter
            .follow_launch(game.as_mut(), stop, &mut |c: &LogChunk| {
                seen.push(format!("{}:{}", c.stream, c.text.trim()));
            })
            .unwrap();
        (MinecraftAdapter.finish_launch(game, outcome, 7), seen)
    }

    #[test]
    fn a_clean_exit_has_no_error_and_the_output_was_streamed() {
        let (report, seen) = play("echo hello", false, &AtomicBool::new(false));
        assert_eq!(report.kind, "minecraft");
        assert_eq!(report.loadout_id, 7);
        assert!(report.error.is_none(), "{:?}", report.error);
        assert_eq!(
            report.notes,
            vec!["Session Microsoft : Steve (en ligne).".to_string()]
        );
        assert_eq!(report.details["loaderLaunched"], true);
        assert!(seen.iter().any(|l| l == "stdout:hello"), "{seen:?}");
    }

    #[test]
    fn a_failed_exit_says_its_code_and_keeps_the_log_tail() {
        let (report, _) = play("echo boom 1>&2 & exit 3", false, &AtomicBool::new(false));
        assert_eq!(
            report.error.as_deref(),
            Some("Minecraft s’est arrêté (code 3).")
        );
        assert!(
            report.notes.iter().any(|n| n == "boom"),
            "{:?}",
            report.notes
        );
    }

    #[test]
    fn a_known_mod_mismatch_is_explained_first() {
        let (report, _) = play(
            "echo [Sodium] LWJGL version is not compatible 1>&2 & exit 1",
            false,
            &AtomicBool::new(false),
        );
        let hint =
            launch::explain_minecraft_exit("[Sodium] LWJGL version is not compatible", "").unwrap();
        assert_eq!(report.notes.first(), Some(&hint));
        assert!(report.error.unwrap().ends_with(&hint));
    }

    #[test]
    fn the_test_option_succeeds_on_a_menu_marker_and_stops_the_process() {
        let (report, _) = play(
            "echo Sound engine started & ping -n 30 127.0.0.1 >nul",
            true,
            &AtomicBool::new(false),
        );
        assert_eq!(report.kind, "minecraft-smoke");
        assert!(report.error.is_none(), "{:?}", report.error);
        assert_eq!(report.details["smoke"]["status"], "ok");
        assert_eq!(
            report.details["smoke"]["matchedMarker"],
            "sound engine started"
        );
        assert!(report
            .notes
            .iter()
            .any(|n| n.starts_with("Test de lancement")));
    }

    #[test]
    fn the_test_option_fails_when_the_game_exits_before_the_menu() {
        let (report, _) = play("echo nothing useful", true, &AtomicBool::new(false));
        assert_eq!(report.details["smoke"]["status"], "fail");
        assert_eq!(
            report.error.as_deref(),
            report.details["smoke"]["message"].as_str()
        );
    }

    #[test]
    fn a_stop_ends_a_test_without_an_error() {
        let stop = AtomicBool::new(true);
        let (report, _) = play("ping -n 30 127.0.0.1 >nul", true, &stop);
        assert_eq!(report.details["smoke"]["status"], "stopped");
        assert!(report.error.is_none());
    }

    #[test]
    fn a_stop_ends_a_played_game_with_the_stop_message() {
        let stop = AtomicBool::new(true);
        let (report, _) = play("ping -n 30 127.0.0.1 >nul", false, &stop);
        assert_eq!(
            report.error.as_deref(),
            Some("session arrêtée depuis ModLab")
        );
    }

    #[test]
    fn stopping_by_pid_closes_the_tracked_process_only() {
        let mut game = running("ping -n 60 127.0.0.1 >nul", false, None);
        let pids = game.pids();
        assert_eq!(pids.len(), 1);
        assert!(MinecraftAdapter.stop_launch(&pids).is_empty());
        let r = game
            .as_any_mut()
            .downcast_mut::<RunningMinecraft>()
            .unwrap();
        let status = r.child.wait().unwrap();
        assert!(!status.success());
        // A process already gone is not a problem.
        assert!(MinecraftAdapter.stop_launch(&pids).is_empty());
    }
}
