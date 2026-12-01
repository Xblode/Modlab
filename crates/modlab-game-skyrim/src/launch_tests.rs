//! The Skyrim launch behind the adapter contract: the plan every client
//! shares, the SKSE step and its guard, the report, and the stop. Nothing
//! here starts the game or loads the real `usvfs_x64.dll`; fake game folders
//! and fake mod folders only.

use super::*;
use crate::usvfs;
use modlab_core::loadout::ImportEntry;
use std::fs;

fn write(root: &Path, rel: &str, bytes: &[u8]) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

struct World {
    core: Core,
    loadout_id: i64,
    game: tempfile::TempDir,
    data_root: tempfile::TempDir,
    _mods: tempfile::TempDir,
}

/// A fake game folder, a data root, and a branch with the fake SKSE mod and a
/// plain plugin mod (all in temporary folders).
fn world() -> World {
    let mods = tempfile::tempdir().unwrap();
    write(mods.path(), "skse/skse64_loader.exe", b"fake loader");
    write(mods.path(), "skse/skse64_1_7_104.dll", b"fake runtime");
    write(mods.path(), "skse/Data/Scripts/Actor.pex", b"fake pex");
    write(mods.path(), "lib/SKSE/Plugins/x.dll", b"fake plugin");
    let game = tempfile::tempdir().unwrap();
    write(game.path(), "SkyrimSE.exe", b"fake exe");
    fs::create_dir_all(game.path().join("Data")).unwrap();
    let data_root = tempfile::tempdir().unwrap();

    let core = Core::open_in_memory().unwrap();
    let id = loadout::create(&core, "skyrimse", "Test").unwrap().id;
    loadout::import_mods(
        &core,
        id,
        &[
            ImportEntry {
                name: "SKSE64".into(),
                source_path: mods.path().join("skse"),
                enabled: true,
                version: None,
            },
            ImportEntry {
                name: "Address Library for SKSE Plugins".into(),
                source_path: mods.path().join("lib"),
                enabled: true,
                version: None,
            },
        ],
    )
    .unwrap();
    core.set_game_path_override("skyrimse", "root", &game.path().display().to_string())
        .unwrap();
    World {
        core,
        loadout_id: id,
        game,
        data_root,
        _mods: mods,
    }
}

fn ctx<'a>(w: &'a World, options: serde_json::Value) -> LaunchContext<'a> {
    LaunchContext {
        core: &w.core,
        data_root: w.data_root.path(),
        loadout_id: w.loadout_id,
        options,
    }
}

#[test]
fn the_plan_reads_the_branch_the_way_every_client_gets_it() {
    let w = world();
    let dll = w.data_root.path().join("usvfs_x64.dll");

    // The app reads the dll from Réglages → Jeux, the CLI gets it as an
    // argument: one plan either way.
    w.core
        .set_game_path_override("skyrimse", "usvfs_dll", &dll.display().to_string())
        .unwrap();
    let from_settings = LaunchPlan::build(&ctx(&w, serde_json::Value::Null)).unwrap();
    let from_argument = LaunchPlan::build(&ctx(
        &w,
        serde_json::json!({ "usvfs_dll": dll.display().to_string() }),
    ))
    .unwrap();
    assert_eq!(format!("{from_settings:?}"), format!("{from_argument:?}"));

    let plan = from_settings;
    assert_eq!(plan.install_root, w.game.path());
    assert_eq!(plan.usvfs_dll, dll);
    // The engine mod is layered by its `Data\` part only; the other mod as is.
    let layered: Vec<_> = plan
        .vfs_rows
        .iter()
        .map(|r| r.source_path.clone())
        .collect();
    assert_eq!(layered.len(), 2);
    assert!(layered[0].ends_with("Data"), "{:?}", layered[0]);
    assert!(layered[1].ends_with("lib"));
    assert_eq!(plan.expected_plugins, ["x.dll"]);
    // ModLab's own files live in the data root, never in the game folder.
    assert!(plan.instance_plugins_txt.starts_with(w.data_root.path()));
    assert!(plan.engine_store.starts_with(w.data_root.path()));
    assert_eq!(
        plan.instance_name,
        instance_name_for(w.loadout_id),
        "one deterministic name per branch"
    );
}

#[test]
fn the_engine_step_puts_skse_in_place_under_a_guard_that_can_undo_it() {
    let w = world();
    let dll = w.data_root.path().join("usvfs_x64.dll");
    let plan = LaunchPlan::build(&ctx(
        &w,
        serde_json::json!({ "usvfs_dll": dll.display().to_string() }),
    ))
    .unwrap();

    let guard = prepare_engine(&w.core, &plan).unwrap();
    assert!(w.game.path().join("skse64_loader.exe").is_file());
    assert!(w.game.path().join("skse64_1_7_104.dll").is_file());
    assert!(
        !w.game.path().join("Data/Scripts").exists(),
        "root files only"
    );

    // Abandoned (a later step failed): the game folder is as it was.
    drop(guard);
    assert!(!w.game.path().join("skse64_loader.exe").exists());
    assert!(!w.game.path().join("skse64_1_7_104.dll").exists());
    assert!(!plan.engine_store.join("retired").exists());

    // Committed (the game started): the files stay between two games.
    let mut guard = prepare_engine(&w.core, &plan).unwrap();
    guard.commit();
    drop(guard);
    assert!(w.game.path().join("skse64_loader.exe").is_file());
}

#[cfg(windows)]
#[test]
fn a_launch_that_fails_after_the_skse_copy_leaves_the_game_folder_as_it_was() {
    // The dll does not exist: `Vfs::create` fails after SKSE was copied, and
    // the adapter must hand the folder back, through the very contract the
    // app and the CLI call.
    let w = world();
    let dll = w.data_root.path().join("usvfs_x64.dll");
    let err = SkyrimAdapter
        .prepare_launch(&ctx(
            &w,
            serde_json::json!({ "usvfs_dll": dll.display().to_string() }),
        ))
        .err()
        .expect("no dll: refused");
    assert!(!err.is_empty());
    assert!(!w.game.path().join("skse64_loader.exe").exists());
    assert!(!w.game.path().join("skse64_1_7_104.dll").exists());
    assert!(engine::pending_names(&engine_store_dir(w.data_root.path())).is_empty());
}

#[test]
fn the_report_carries_what_skse_said_in_the_keys_the_window_reads() {
    let skse_says = skse::SessionReport {
        log_found: true,
        log_fresh: true,
        skse_initialized: true,
        skse_version: Some("2.2.6".into()),
        init_complete: true,
        loaded: vec!["x.dll".into()],
        rejected: vec![skse::RejectedPlugin {
            name: "bad.dll".into(),
            reason: "wrong version".into(),
        }],
        not_seen: vec!["y.dll".into()],
        loader_launched: true,
        loader_notes: vec!["a note".into()],
        ..skse::SessionReport::default()
    };
    let report = session_report(7, skse_says, None, vec!["step".into()]);
    assert_eq!(report.kind, "skyrim");
    assert_eq!(report.loadout_id, 7);
    assert_eq!(report.notes, ["a note"]);
    assert_eq!(report.journal, ["step"]);
    assert_eq!(report.details["skseVersion"], "2.2.6");
    assert_eq!(report.details["loaded"][0], "x.dll");
    assert_eq!(report.details["rejected"][0]["name"], "bad.dll");
    assert_eq!(report.details["notSeen"][0], "y.dll");
    assert_eq!(report.details["loaderLaunched"], true);
}

#[cfg(windows)]
fn sleeper() -> std::process::Child {
    use std::process::{Command, Stdio};
    Command::new("ping")
        .args(["-n", "60", "127.0.0.1"])
        .stdout(Stdio::null())
        .spawn()
        .expect("ping exists on Windows")
}

#[cfg(windows)]
#[test]
fn stopping_reaches_only_the_processes_it_is_given() {
    let mut tracked = sleeper();
    let mut bystander = sleeper();
    // What the follow does when USVFS reports the game.
    usvfs::remember_process(tracked.id());

    let problems = launch_stop(&[tracked.id()]);

    assert!(problems.is_empty(), "{problems:?}");
    assert!(tracked.wait().is_ok(), "the given process is closed");
    assert!(
        bystander.try_wait().unwrap().is_none(),
        "a process nobody gave is still running"
    );
    // Zero and ModLab's own id are not targets and not problems.
    assert!(launch_stop(&[0, std::process::id()]).is_empty());
    let _ = bystander.kill();
    let _ = bystander.wait();
}

#[cfg(windows)]
#[test]
fn a_recycled_pid_is_neither_alive_nor_closed() {
    let mut stranger = sleeper();
    let pid = stranger.id();
    // ModLab saw another process (created at another time) under this number.
    usvfs::remember_process_as(pid, 1);
    assert!(!usvfs::process_pid_alive(pid), "not the process ModLab saw");
    assert!(!usvfs::process_pid_is_remembered(pid));

    assert!(
        launch_stop(&[pid]).is_empty(),
        "nothing to close, no problem"
    );
    assert!(
        stranger.try_wait().unwrap().is_none(),
        "the stranger was not killed"
    );

    // Same number, same process: alive, and closable.
    usvfs::forget_processes();
    usvfs::remember_process(pid);
    assert!(usvfs::process_pid_alive(pid));
    assert!(launch_stop(&[pid]).is_empty());
    assert!(stranger.wait().is_ok());
    // Gone: no longer alive, even though the number was remembered.
    assert!(!usvfs::process_pid_alive(pid));
    usvfs::forget_processes();
}

#[cfg(windows)]
#[test]
fn a_pid_whose_identity_was_never_recorded_is_left_open_with_a_reason() {
    usvfs::forget_processes();
    let mut unknown = sleeper();
    let problems = launch_stop(&[unknown.id()]);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(unknown.try_wait().unwrap().is_none());
    let _ = unknown.kill();
    let _ = unknown.wait();
}

#[cfg(windows)]
fn launch_stop(pids: &[u32]) -> Vec<String> {
    SkyrimAdapter.stop_launch(pids)
}
