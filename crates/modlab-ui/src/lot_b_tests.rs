//! Behaviour of the path code that lot B moves out of the Tauri host.
//!
//! Written against the code as it was before the move. A few expectations
//! changed on purpose when the safe write order landed; they are marked
//! `CHANGED IN LOT B`.

use modlab_core::{loadout, Core};
use std::fs;

use crate::paths::install_target_for_loadout;
use modlab_core::game_locations::{self, GamePathsDto, PathOrigin};
use std::path::Path;

fn game_paths_for(
    core: &Core,
    data_root: &Path,
    game_id: &str,
    loadout_id: Option<i64>,
) -> Result<GamePathsDto, String> {
    game_locations::game_paths(core, crate::registry(), data_root, game_id, loadout_id)
        .map_err(|e| e.to_string())
}

fn mc_instance(core: &Core, name: &str) -> modlab_core::loadout::Loadout {
    loadout::create_instance(core, "minecraft", name).unwrap()
}

#[test]
fn install_target_is_none_for_a_shared_install_and_assigns_a_folder_once() {
    let core = Core::open_in_memory().unwrap();
    let data = tempfile::tempdir().unwrap();
    let skyrim = loadout::create(&core, "skyrimse", "Test").unwrap();
    assert!(install_target_for_loadout(&core, data.path(), skyrim.id)
        .unwrap()
        .is_none());

    let mc = mc_instance(&core, "Pack");
    let first = install_target_for_loadout(&core, data.path(), mc.id)
        .unwrap()
        .unwrap();
    let again = install_target_for_loadout(&core, data.path(), mc.id)
        .unwrap()
        .unwrap();
    assert_eq!(first.instance_root, again.instance_root);
    assert!(first
        .instance_root
        .starts_with(data.path().join("instances").join("minecraft")));
    assert_eq!(first.mods_dir, first.instance_root.join("mods"));
    assert_eq!(
        first.resource_packs,
        first.instance_root.join("resourcepacks")
    );
    assert_eq!(first.shader_packs, first.instance_root.join("shaderpacks"));
    assert!(install_target_for_loadout(&core, data.path(), 9999).is_err());
}

#[test]
fn install_target_honours_root_and_mods_overrides_but_not_pack_folders() {
    let core = Core::open_in_memory().unwrap();
    let data = tempfile::tempdir().unwrap();
    let mc = mc_instance(&core, "Pack");
    let custom_root = data.path().join("elsewhere");
    let custom_mods = data.path().join("my-mods");
    core.set_instance_path_override(
        mc.instance_id,
        "instance_root",
        &custom_root.display().to_string(),
    )
    .unwrap();
    core.set_instance_path_override(
        mc.instance_id,
        "mods_dir",
        &custom_mods.display().to_string(),
    )
    .unwrap();

    let target = install_target_for_loadout(&core, data.path(), mc.id)
        .unwrap()
        .unwrap();

    assert_eq!(target.instance_root, custom_root);
    assert_eq!(target.mods_dir, custom_mods);
    assert_eq!(target.resource_packs, custom_root.join("resourcepacks"));
    assert_eq!(target.shader_packs, custom_root.join("shaderpacks"));
}

#[test]
fn game_paths_reports_a_missing_folder_then_an_override_without_creating_anything() {
    let core = Core::open_in_memory().unwrap();
    let data = tempfile::tempdir().unwrap();
    let mc = mc_instance(&core, "Pack");

    let dto = game_paths_for(&core, data.path(), "minecraft", Some(mc.id)).unwrap();
    assert_eq!(dto.game_dir.origin, PathOrigin::Missing);
    assert!(dto.game_dir.effective.is_none());
    assert!(
        !data.path().join("instances").exists(),
        "a read creates nothing"
    );

    let custom = data.path().join("custom");
    core.set_instance_path_override(
        mc.instance_id,
        "instance_root",
        &custom.display().to_string(),
    )
    .unwrap();
    let dto = game_paths_for(&core, data.path(), "minecraft", Some(mc.id)).unwrap();
    assert_eq!(dto.game_dir.origin, PathOrigin::Override);
    assert_eq!(
        dto.game_dir.effective.as_deref(),
        Some(custom.display().to_string().as_str())
    );
    assert_eq!(
        dto.mods_dir.effective.as_deref(),
        Some(custom.join("mods").display().to_string().as_str())
    );
}

#[test]
fn game_paths_falls_back_to_the_first_instance_of_the_game() {
    let core = Core::open_in_memory().unwrap();
    let data = tempfile::tempdir().unwrap();
    let a = mc_instance(&core, "Alpha");
    let b = mc_instance(&core, "Beta");
    let root_a = install_target_for_loadout(&core, data.path(), a.id)
        .unwrap()
        .unwrap()
        .instance_root;
    let root_b = install_target_for_loadout(&core, data.path(), b.id)
        .unwrap()
        .unwrap()
        .instance_root;
    let shown = |loadout_id| {
        game_paths_for(&core, data.path(), "minecraft", loadout_id)
            .unwrap()
            .game_dir
            .effective
            .unwrap()
    };
    assert_eq!(shown(Some(b.id)), root_b.display().to_string());
    assert_eq!(shown(Some(9999)), root_a.display().to_string());
    assert_eq!(shown(None), root_a.display().to_string());
}

#[test]
fn an_override_leaves_no_ghost_folders_in_the_stored_folder() {
    let core = Core::open_in_memory().unwrap();
    let data = tempfile::tempdir().unwrap();
    let mc = mc_instance(&core, "Pack");
    let stored = install_target_for_loadout(&core, data.path(), mc.id)
        .unwrap()
        .unwrap()
        .instance_root;
    let custom = data.path().join("custom");
    core.set_instance_path_override(
        mc.instance_id,
        "instance_root",
        &custom.display().to_string(),
    )
    .unwrap();
    fs::remove_dir_all(stored.join("mods")).unwrap();

    let target = install_target_for_loadout(&core, data.path(), mc.id)
        .unwrap()
        .unwrap();

    assert_eq!(target.instance_root, custom);
    assert!(
        !stored.join("mods").exists(),
        "no ghost folder in the stored root"
    );
}

#[test]
fn startup_backfill_only_assigns_per_instance_games_and_reports_each_failure() {
    let core = Core::open_in_memory().unwrap();
    let data = tempfile::tempdir().unwrap();
    let skyrim = loadout::create(&core, "skyrimse", "Test").unwrap();
    let mc = mc_instance(&core, "Pack");

    crate::backfill_instance_roots(&core, data.path());

    assert!(
        modlab_core::instance_root::stored_instance_root(&core, mc.instance_id)
            .unwrap()
            .is_some()
    );
    assert!(
        modlab_core::instance_root::stored_instance_root(&core, skyrim.instance_id)
            .unwrap()
            .is_none()
    );

    // A data root whose `instances` entry is a file: nothing can be created.
    let core = Core::open_in_memory().unwrap();
    let broken = tempfile::tempdir().unwrap();
    fs::write(broken.path().join("instances"), b"file").unwrap();
    let mc = mc_instance(&core, "Pack");
    let second = mc_instance(&core, "Other");
    let failures =
        modlab_core::instance_root::backfill(&core, crate::registry(), broken.path()).unwrap();
    assert_eq!(failures.len(), 2, "each instance is tried and reported");
    for instance in [mc.instance_id, second.instance_id] {
        assert!(
            modlab_core::instance_root::stored_instance_root(&core, instance)
                .unwrap()
                .is_none()
        );
    }
}
