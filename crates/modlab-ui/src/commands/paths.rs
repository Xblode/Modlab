#[allow(unused_imports)]
use crate::*;
#[allow(unused_imports)]
use modlab_ai::{diagnose, llm_phrase, rules_answer, LoadoutFacts, ModFact};
#[allow(unused_imports)]
use modlab_core::dir_listing::{self, DirEntryDto};
#[allow(unused_imports)]
use modlab_core::game_adapter::{fuse_path, GameAdapter, PathKind, SlotPath};
#[allow(unused_imports)]
use modlab_core::game_paths::{self, GamePathSlotDto};
#[allow(unused_imports)]
use modlab_core::{conflicts, download, loadout, transaction, Core};
#[allow(unused_imports)]
use modlab_game_minecraft::MinecraftAdapter;
#[allow(unused_imports)]
use modlab_game_skyrim::fomod;
#[allow(unused_imports)]
use modlab_game_skyrim::installer::ArchiveShape;
#[allow(unused_imports)]
use modlab_game_skyrim::plugins;
#[allow(unused_imports)]
use modlab_game_skyrim::vanilla_scan::{self, VanillaScanDto};
#[allow(unused_imports)]
use modlab_game_skyrim::SkyrimAdapter;
#[allow(unused_imports)]
use serde::Serialize;
#[allow(unused_imports)]
use std::path::{Component, Path, PathBuf};
#[allow(unused_imports)]
use std::sync::atomic::{AtomicBool, Ordering};
#[allow(unused_imports)]
use std::sync::Mutex;
#[allow(unused_imports)]
#[cfg(windows)]
use std::time::{Duration, SystemTime};
#[allow(unused_imports)]
use tauri::{Emitter, Manager, State};

/// The path slots this game's adapter declares, each with whatever the Core
/// has on file as a human override. Read-only (Lecture tier, §7.2): nothing
/// is written here, so it needs no confirmation.
#[tauri::command]
pub(crate) fn game_path_slots(
    state: State<AppState>,
    game_id: String,
) -> Result<Vec<GamePathSlotDto>, String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    game_paths::game_path_slots(&core, registry(), &game_id).map_err(|e| e.to_string())
}

/// Point one of a game's path slots at a folder/file the human chose by
/// hand — Mutation réversible tier (§7.2): it only ever changes what ModLab
/// *reads from* next time, nothing on disk moves, and clearing it (see
/// below) undoes it instantly. Returns the merged slot list so the panel can
/// refresh from the Core's own answer rather than guessing what changed.
#[tauri::command]
pub(crate) fn set_game_path_override(
    state: State<AppState>,
    game_id: String,
    slot_id: String,
    path: String,
) -> Result<Vec<GamePathSlotDto>, String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    apply_game_path_override(&core, &state.data_root, &game_id, &slot_id, &path)
}

/// Order: clean the text, refuse an unknown game, check the path the
/// WebView sent (host rule), then let the Core store and journal it.
fn apply_game_path_override(
    core: &Core,
    data_root: &Path,
    game_id: &str,
    slot_id: &str,
    path: &str,
) -> Result<Vec<GamePathSlotDto>, String> {
    let path = game_paths::clean_path(path).map_err(|e| e.to_string())?;
    game_paths::require_adapter(registry(), game_id).map_err(|e| e.to_string())?;
    crate::ipc_paths::validate_game_path_override(
        core,
        data_root,
        game_id,
        slot_id,
        Path::new(path),
    )?;
    game_paths::set_game_path(core, registry(), game_id, slot_id, path)
        .map_err(|e| e.to_string())?;
    game_paths::game_path_slots(core, registry(), game_id).map_err(|e| e.to_string())
}

/// Point one slot of one instance at a folder chosen by hand. Does not move
/// files that are already installed. For the instance folder itself, the
/// game's empty layout directories are created in the chosen folder.
#[tauri::command]
pub(crate) fn set_instance_path_override(
    state: State<AppState>,
    instance_id: i64,
    slot_id: String,
    path: String,
) -> Result<(), String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    apply_instance_path_override(&core, &state.data_root, instance_id, &slot_id, &path)
}

/// Order: clean the text, check the path the WebView sent (host rule), then
/// the Core creates what is missing, stores and journals, undoing its own
/// folders when a step fails.
fn apply_instance_path_override(
    core: &Core,
    data_root: &Path,
    instance_id: i64,
    slot_id: &str,
    path: &str,
) -> Result<(), String> {
    let path = game_paths::clean_path(path).map_err(|e| e.to_string())?;
    crate::ipc_paths::validate_chosen_folder(Path::new(path))?;
    modlab_core::instance_root::set_instance_path(
        core,
        registry(),
        data_root,
        instance_id,
        slot_id,
        path,
    )
    .map_err(|e| e.to_string())
}

/// Drop a human override for one instance slot. The stored folder stays.
#[tauri::command]
pub(crate) fn clear_instance_path_override(
    state: State<AppState>,
    instance_id: i64,
    slot_id: String,
) -> Result<(), String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    modlab_core::instance_root::clear_instance_path(&core, instance_id, &slot_id)
        .map_err(|e| e.to_string())
}

/// Drop a human override for one slot, falling back to the adapter's own
/// detection again.
#[tauri::command]
pub(crate) fn clear_game_path_override(
    state: State<AppState>,
    game_id: String,
    slot_id: String,
) -> Result<Vec<GamePathSlotDto>, String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    game_paths::clear_game_path(&core, registry(), &game_id, &slot_id)
        .map_err(|e| e.to_string())?;
    game_paths::game_path_slots(&core, registry(), &game_id).map_err(|e| e.to_string())
}

/// The Répertoire tab: one folder of this game's install directory (slot
/// `root`), honouring a human override the same way `game_path_slots` does.
/// `relative_path` is relative to that root; empty lists the root itself.
/// Read-only. An unknown game is an error; no install path is an empty
/// list — the UI already says so from the slot itself. A path that leaves
/// the install folder is an error.
#[tauri::command]
pub(crate) fn game_install_entries(
    state: State<AppState>,
    game_id: String,
    relative_path: Option<String>,
) -> Result<Vec<DirEntryDto>, String> {
    let adapter = game_paths::require_adapter(registry(), &game_id).map_err(|e| e.to_string())?;
    let core = state.core.lock().map_err(|e| e.to_string())?;
    let Some(root) = resolve_slot(&core, adapter, "root") else {
        return Ok(Vec::new());
    };
    let dir = crate::ipc_paths::install_subdir(&root, relative_path.as_deref().unwrap_or(""))?;
    dir_listing::list_dir(&dir).map_err(|e| e.to_string())
}

/// The effective path slots a vanilla check reads. Skyrim SE is the only
/// game with a baseline: an unknown game and any other game are errors.
fn vanilla_slots(core: &Core, game_id: &str) -> Result<Vec<SlotPath>, String> {
    let adapter = game_paths::require_adapter(registry(), game_id).map_err(|e| e.to_string())?;
    if adapter.id() != SkyrimAdapter.id() {
        return Err("Le contrôle vanilla n'est pas disponible pour ce jeu.".into());
    }
    let overrides = core
        .game_path_overrides(adapter.id())
        .map_err(|e| e.to_string())?;
    Ok(game_paths::effective_slot_paths(adapter, &overrides))
}

/// What in this game's `Data/` (and, separately, its INI folder) is not
/// part of a vanilla Skyrim install. Read-only (Lecture tier, §7.2):
/// nothing is deleted or written. Unknown game is an error. No `Data/`
/// path is an empty scan (`scanned: false`), not an error. Only Skyrim SE
/// has a baseline; other adapters are an error.
/// Path lookup takes the database lock; the directory walk does not, and
/// it runs off the UI thread.
#[tauri::command]
pub(crate) async fn game_vanilla_scan(
    app: tauri::AppHandle,
    game_id: String,
) -> Result<VanillaScanDto, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        let slots = {
            let core = state.core.lock().map_err(|e| e.to_string())?;
            vanilla_slots(&core, &game_id)?
        };
        vanilla_scan::scan_from_slots(&slots)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use modlab_game_skyrim::vanilla_scan::{VanillaConfigDto, VanillaExtraDto, VanillaLocation};

    fn run_vanilla_scan(core: &Core, game_id: &str) -> Result<VanillaScanDto, String> {
        vanilla_scan::scan_from_slots(&vanilla_slots(core, game_id)?)
    }
    use std::fs;

    /// This crate has no `tempfile` dependency, and adding one just for a test
    /// would be a `Cargo.toml` change nobody asked for — so the scratch folder
    /// is made by hand and removed by the test that made it.
    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("modlab-ui-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn vanilla_scan_uses_path_overrides_and_keeps_configs_apart() {
        let core = Core::open_in_memory().unwrap();
        let root = scratch("vanilla-game");
        let docs = scratch("vanilla-docs");
        let data = root.join("Data");
        fs::create_dir_all(&data).unwrap();
        fs::write(root.join("Skyrim.ccc"), b"ccFromCcc.esl\r\n").unwrap();
        fs::write(data.join("Skyrim.esm"), b"vanilla").unwrap();
        fs::write(data.join("ccFromCcc.esl"), b"cc").unwrap();
        fs::write(data.join("ccFromCcc.bsa"), b"bsa").unwrap();
        fs::write(data.join("OnlyInFixture.esp"), b"mod").unwrap();
        fs::write(data.join("custom.ini"), b"cfg").unwrap();
        fs::write(docs.join("Skyrim.ini"), b"ini").unwrap();
        fs::write(docs.join("extra.ini"), b"extra").unwrap();

        core.set_game_path_override("skyrimse", "root", &root.display().to_string())
            .unwrap();
        core.set_game_path_override("skyrimse", "data_dir", &data.display().to_string())
            .unwrap();
        core.set_game_path_override(
            "skyrimse",
            "prefs_ini",
            &docs.join("SkyrimPrefs.ini").display().to_string(),
        )
        .unwrap();

        let dto = run_vanilla_scan(&core, "skyrimse").unwrap();
        assert!(dto.scanned);
        assert!(dto.documents_scanned);
        assert_eq!(
            dto.extras,
            vec![VanillaExtraDto {
                path: "OnlyInFixture.esp".into(),
                kind: PathKind::File,
            }]
        );
        assert_eq!(
            dto.configs,
            vec![
                VanillaConfigDto {
                    path: "custom.ini".into(),
                    location: VanillaLocation::Data,
                },
                VanillaConfigDto {
                    path: "extra.ini".into(),
                    location: VanillaLocation::Documents,
                },
            ]
        );
        assert_eq!(fs::read(data.join("OnlyInFixture.esp")).unwrap(), b"mod");

        let wire = serde_json::to_value(&dto).unwrap();
        assert_eq!(wire["scanned"], true);
        assert_eq!(wire["documentsScanned"], true);
        assert_eq!(wire["extras"][0]["kind"], "file");
        assert_eq!(wire["extras"][0]["path"], "OnlyInFixture.esp");
        assert_eq!(wire["configs"][0]["location"], "data");
        assert_eq!(wire["configs"][1]["location"], "documents");
        assert_eq!(wire["unreadable"], serde_json::json!([]));

        let err = run_vanilla_scan(&core, "minecraft").unwrap_err();
        assert!(err.contains("pas disponible"), "{err}");
        let err = run_vanilla_scan(&core, "nope").unwrap_err();
        assert!(err.contains("jeu inconnu"), "{err}");

        core.set_game_path_override(
            "skyrimse",
            "data_dir",
            &root.join("missing").display().to_string(),
        )
        .unwrap();
        let err = run_vanilla_scan(&core, "skyrimse").unwrap_err();
        assert!(err.contains("Pas un dossier"), "{err}");

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&docs);
    }

    #[test]
    fn slots_json_keeps_its_keys_and_the_override_wins() {
        let core = Core::open_in_memory().unwrap();
        let game = scratch("slots-json");
        core.set_game_path_override("skyrimse", "root", &game.display().to_string())
            .unwrap();

        let slots =
            modlab_core::game_paths::game_path_slots(&core, registry(), "skyrimse").unwrap();

        let root = slots.iter().find(|slot| slot.id == "root").unwrap();
        assert_eq!(
            root.effective.as_deref(),
            Some(game.display().to_string().as_str())
        );
        assert_eq!(root.override_path, root.effective);
        let json = serde_json::to_value(root).unwrap();
        let mut keys: Vec<_> = json.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "detected",
                "effective",
                "id",
                "kind",
                "label",
                "overridePath"
            ]
        );
        assert_eq!(json["kind"], "dir");
        assert!(modlab_core::game_paths::game_path_slots(&core, registry(), "nope").is_err());
        let _ = fs::remove_dir_all(game);
    }

    #[test]
    fn an_unknown_game_is_refused_before_anything_is_stored() {
        let core = Core::open_in_memory().unwrap();
        let data = scratch("unknown-game-data");
        let dir = scratch("unknown-game-dir");

        let err =
            apply_game_path_override(&core, &data, "nogame", "root", &dir.display().to_string())
                .err()
                .unwrap();

        assert!(err.contains("jeu inconnu"), "{err}");
        assert!(core.game_path_override("nogame", "root").unwrap().is_none());
        let _ = fs::remove_dir_all(data);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn setting_a_game_path_is_journaled() {
        let core = Core::open_in_memory().unwrap();
        let data = scratch("journal-game-data");
        let dir = scratch("journal-game-dir");
        let before = core.event_count().unwrap();

        apply_game_path_override(&core, &data, "skyrimse", "root", &dir.display().to_string())
            .unwrap();

        assert_eq!(core.event_count().unwrap(), before + 1);
        let _ = fs::remove_dir_all(data);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn an_instance_root_override_creates_the_layout_and_is_journaled() {
        let core = Core::open_in_memory().unwrap();
        let created = loadout::create_instance(&core, "minecraft", "Pack").unwrap();
        let dir = scratch("instance-root-ok");
        let target = dir.join("my-instance");
        let before = core.event_count().unwrap();

        apply_instance_path_override(
            &core,
            &dir,
            created.instance_id,
            "instance_root",
            &target.display().to_string(),
        )
        .unwrap();

        assert!(target.join("mods").is_dir());
        assert!(target.join("config").is_dir());
        assert_eq!(core.event_count().unwrap(), before + 1);
        assert_eq!(
            core.instance_path_override(created.instance_id, "instance_root")
                .unwrap()
                .as_deref(),
            Some(target.display().to_string().as_str())
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failed_folder_creation_stores_nothing() {
        let core = Core::open_in_memory().unwrap();
        let created = loadout::create_instance(&core, "minecraft", "Pack").unwrap();
        let dir = scratch("instance-root-fail");
        let file = dir.join("a-file");
        fs::write(&file, b"x").unwrap();
        let before = core.event_count().unwrap();

        let result = apply_instance_path_override(
            &core,
            &dir,
            created.instance_id,
            "instance_root",
            &file.join("inside").display().to_string(),
        );

        assert!(result.is_err());
        assert!(core
            .instance_path_override(created.instance_id, "instance_root")
            .unwrap()
            .is_none());
        assert_eq!(core.event_count().unwrap(), before);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_windows_system_folder_is_refused_before_anything_is_created() {
        let Some(windir) = std::env::var_os("WINDIR") else {
            return;
        };
        let core = Core::open_in_memory().unwrap();
        let created = loadout::create_instance(&core, "minecraft", "Pack").unwrap();
        let data = scratch("instance-root-system");
        let target = PathBuf::from(windir).join("modlab-refused");

        let err = apply_instance_path_override(
            &core,
            &data,
            created.instance_id,
            "instance_root",
            &target.display().to_string(),
        )
        .unwrap_err();

        assert!(err.contains("système"), "{err}");
        assert!(!target.exists());
        assert!(core
            .instance_path_override(created.instance_id, "instance_root")
            .unwrap()
            .is_none());
        let _ = fs::remove_dir_all(data);
    }
}
