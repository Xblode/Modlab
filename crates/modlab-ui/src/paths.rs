//! Host side of the game locations. What the four locations are, and how
//! an instance's folders are worked out, lives in the Core
//! (`game_locations`, `instance_root`); this file is the Tauri command and
//! the install target the other commands ask for.

use modlab_core::game_locations::{self, GamePathsDto};
use modlab_core::{instance_root, loadout, Core};
use std::path::{Path, PathBuf};

use crate::registry;

/// Lecture tier (§7.2). Nothing is written; clearing an override is a
/// separate command.
#[tauri::command]
pub fn game_paths(
    state: tauri::State<super::AppState>,
    game_id: String,
    loadout_id: Option<i64>,
) -> Result<GamePathsDto, String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    game_locations::game_paths(&core, registry(), &state.data_root, &game_id, loadout_id)
        .map_err(|e| e.to_string())
}

/// Where an install for this branch should write, after the per-instance
/// folder exists and a human override has been applied. `None` when the
/// game keeps a shared install.
pub(crate) struct InstallTarget {
    pub instance_root: PathBuf,
    pub mods_dir: PathBuf,
    pub resource_packs: PathBuf,
    pub shader_packs: PathBuf,
}

pub(crate) fn install_target_for_loadout(
    core: &Core,
    data_root: &Path,
    loadout_id: i64,
) -> Result<Option<InstallTarget>, String> {
    let branch = loadout::list(core)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|branch| branch.id == loadout_id)
        .ok_or_else(|| format!("branche {loadout_id} introuvable"))?;
    let adapter = crate::adapter_by_id(&branch.game_id)
        .ok_or_else(|| format!("jeu inconnu : {}", branch.game_id))?;
    let Some(dirs) = instance_root::ensure_instance_dirs(
        core,
        data_root,
        adapter,
        branch.instance_id,
        &["mods_dir", "resourcepacks", "shaderpacks"],
    )
    .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let missing = || "dossier d'instance absent".to_string();
    let dir = |slot: &str| {
        dirs.slot(slot)
            .and_then(|fused| fused.effective.clone())
            .ok_or_else(missing)
    };
    Ok(Some(InstallTarget {
        instance_root: dirs.root.effective.clone().ok_or_else(missing)?,
        mods_dir: dir("mods_dir")?,
        resource_packs: dir("resourcepacks")?,
        shader_packs: dir("shaderpacks")?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::downloads;
    use modlab_core::game_locations::{PathOrigin, PathUpdate};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn game_paths_for(
        core: &Core,
        data_root: &Path,
        game_id: &str,
        loadout_id: Option<i64>,
    ) -> Result<GamePathsDto, String> {
        game_locations::game_paths(core, registry(), data_root, game_id, loadout_id)
            .map_err(|e| e.to_string())
    }

    fn scratch(tag: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "modlab-game-paths-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn unknown_game_is_an_error() {
        let core = Core::open_in_memory().unwrap();
        let data = scratch("unknown");
        let err = game_paths_for(&core, &data, "nope", None).unwrap_err();
        assert!(err.contains("nope"), "{err}");
        let _ = fs::remove_dir_all(data);
    }

    #[test]
    fn skyrim_paths_follow_overrides_and_list_ini_files() {
        let core = Core::open_in_memory().unwrap();
        let data_root = scratch("skyrim-data");
        let game = scratch("skyrim-game");
        let downloads_root = scratch("skyrim-dl");
        let configs = scratch("skyrim-ini");
        fs::write(configs.join("Skyrim.ini"), b"[General]\n").unwrap();
        fs::write(configs.join("SkyrimPrefs.ini"), b"[Display]\n").unwrap();
        fs::write(configs.join("Extra.ini"), b"x").unwrap();
        fs::write(configs.join("notes.txt"), b"no").unwrap();
        fs::create_dir(configs.join("skip.ini")).unwrap();
        let prefs = configs.join("SkyrimPrefs.ini");

        core.set_game_path_override("skyrimse", "root", &game.display().to_string())
            .unwrap();
        core.set_game_path_override(
            downloads::SETTINGS_SCOPE,
            downloads::DOWNLOADS_DIR_SLOT,
            &downloads_root.display().to_string(),
        )
        .unwrap();
        core.set_game_path_override("skyrimse", "prefs_ini", &prefs.display().to_string())
            .unwrap();

        let dto = game_paths_for(&core, &data_root, "skyrimse", None).unwrap();

        assert_eq!(dto.game_dir.origin, PathOrigin::Override);
        assert_eq!(Path::new(dto.game_dir.effective.as_deref().unwrap()), game);
        assert!(dto.game_dir.exists);
        assert_eq!(dto.game_dir.edit_path, dto.game_dir.effective);
        assert_eq!(
            dto.game_dir.update,
            Some(PathUpdate::GamePath {
                slot_id: "root".into()
            })
        );

        assert_eq!(dto.mods_dir.id, "mods_dir");
        assert_eq!(dto.mods_dir.origin, PathOrigin::Default);
        assert!(dto.mods_dir.update.is_none());
        assert!(!dto.mods_dir.exists);
        assert_eq!(
            PathBuf::from(dto.mods_dir.effective.as_deref().unwrap()),
            data_root.join("mods")
        );

        assert_eq!(dto.downloads_dir.origin, PathOrigin::Override);
        assert_eq!(dto.downloads_dir.update, Some(PathUpdate::DownloadsDir));
        let downloads = PathBuf::from(dto.downloads_dir.effective.as_deref().unwrap());
        assert_eq!(downloads, downloads_root.join("skyrimse"));
        assert_eq!(
            PathBuf::from(dto.downloads_dir.edit_path.as_deref().unwrap()),
            downloads_root
        );
        assert!(!dto.downloads_dir.exists);

        assert_eq!(dto.config_dir.origin, PathOrigin::Override);
        assert!(dto.config_dir.update.is_none());
        assert_eq!(
            Path::new(dto.config_dir.effective.as_deref().unwrap()),
            configs
        );
        let names: Vec<_> = dto
            .ini_files
            .iter()
            .map(|file| file.name.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "Skyrim.ini",
                "SkyrimPrefs.ini",
                "SkyrimCustom.ini",
                "Extra.ini"
            ]
        );
        let file = |name: &str| dto.ini_files.iter().find(|row| row.name == name).unwrap();
        assert!(file("Skyrim.ini").present);
        assert!(file("SkyrimPrefs.ini").present);
        assert_eq!(
            file("SkyrimPrefs.ini").slot_id.as_deref(),
            Some("prefs_ini")
        );
        assert!(!file("SkyrimCustom.ini").present);
        assert!(file("Extra.ini").present);
        assert!(file("Extra.ini").slot_id.is_none());

        let json = serde_json::to_value(&dto).unwrap();
        assert_eq!(json["gameDir"]["kind"], "dir");
        assert_eq!(json["gameDir"]["origin"], "override");
        assert_eq!(json["gameDir"]["update"]["via"], "gamePathOverride");
        assert_eq!(json["gameDir"]["update"]["slotId"], "root");
        assert_eq!(
            json["downloadsDir"]["update"]["via"],
            "downloadsDirOverride"
        );
        assert!(json["modsDir"]["update"].is_null());
        assert!(json["referenceDir"].is_null());
        assert_eq!(json["iniFiles"][1]["slotId"], "prefs_ini");

        for dir in [data_root, game, downloads_root, configs] {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn minecraft_paths_follow_the_instance_folder_not_the_launcher() {
        let core = Core::open_in_memory().unwrap();
        let data_root = scratch("mc-data");
        let created = loadout::create_instance(&core, "minecraft", "decube").unwrap();
        let target = install_target_for_loadout(&core, &data_root, created.id)
            .unwrap()
            .expect("minecraft owns a folder");
        fs::write(target.instance_root.join("config").join("fabric.ini"), b"x").unwrap();
        let launcher = scratch("mc-launcher");
        let decoy_mods = scratch("mc-decoy");
        core.set_game_path_override("minecraft", "root", &launcher.display().to_string())
            .unwrap();
        core.set_game_path_override("minecraft", "mods_dir", &decoy_mods.display().to_string())
            .unwrap();

        let dto = game_paths_for(&core, &data_root, "minecraft", Some(created.id)).unwrap();

        assert_eq!(dto.game_dir.label, "Dossier de l'instance");
        assert_eq!(
            Path::new(dto.game_dir.effective.as_deref().unwrap()),
            target.instance_root
        );
        assert_eq!(dto.game_dir.origin, PathOrigin::Default);
        assert!(matches!(
            dto.game_dir.update,
            Some(PathUpdate::InstancePath { .. })
        ));
        assert_eq!(
            PathBuf::from(dto.mods_dir.effective.clone().unwrap()),
            target.instance_root.join("mods")
        );
        assert_eq!(dto.mods_dir.origin, PathOrigin::Default);
        assert!(dto.mods_dir.update.is_some());
        assert_eq!(
            PathBuf::from(dto.config_dir.effective.clone().unwrap()),
            target.instance_root.join("config")
        );
        assert_eq!(dto.ini_files.len(), 1);
        assert_eq!(dto.ini_files[0].name, "fabric.ini");
        let reference = dto.reference_dir.expect("the launcher stays visible");
        assert_eq!(Path::new(reference.effective.as_deref().unwrap()), launcher);
        assert_ne!(
            Path::new(dto.game_dir.effective.as_deref().unwrap()),
            launcher
        );

        let custom = scratch("mc-custom-mods");
        core.set_instance_path_override(
            created.instance_id,
            "mods_dir",
            &custom.display().to_string(),
        )
        .unwrap();
        let overridden = game_paths_for(&core, &data_root, "minecraft", Some(created.id)).unwrap();
        assert_eq!(
            Path::new(overridden.mods_dir.effective.as_deref().unwrap()),
            custom
        );
        assert_eq!(overridden.mods_dir.origin, PathOrigin::Override);

        for dir in [data_root, launcher, decoy_mods, custom] {
            let _ = fs::remove_dir_all(dir);
        }
    }
}
