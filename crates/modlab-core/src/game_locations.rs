//! The four locations the game page shows: install folder, installed mods,
//! downloads, and the config folder.
//!
//! Read-only. Updating a path stays on its own command
//! (`game_paths::set_game_path`, `instance_root::set_instance_path`,
//! `download_dirs::set_downloads_dir`). Nothing here creates a folder.
//! Nothing names a game: what differs per game comes from the adapter.

use serde::Serialize;
use std::path::{Path, PathBuf};

use crate::adapter_registry::AdapterRegistry;
use crate::download_dirs;
use crate::game_adapter::{
    fuse_path, ConfigLocation, FusedPath, GameAdapter, InstanceRootPolicy, LocationQuery,
    ModsLocation, PathKind, PathSlot, INSTANCE_ROOT_SLOT,
};
use crate::game_paths::require_adapter;
use crate::instance_root::{instance_dirs, instances_parent};
use crate::{loadout, Core, Result};

/// How the path was obtained. The UI badges from this, not from whether
/// `detected` is filled: a ModLab-owned folder is `default` even though the
/// path is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PathOrigin {
    Detected,
    Override,
    Default,
    Missing,
}

/// Which existing command changes this path. `null` when ModLab does not
/// offer an update (the folder is derived and installs do not read an override).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "via", rename_all = "camelCase")]
pub enum PathUpdate {
    /// `set_game_path_override` / `clear_game_path_override` with this slot id.
    #[serde(rename = "gamePathOverride", rename_all = "camelCase")]
    GamePath { slot_id: String },
    /// `set_downloads_dir_override` / `clear_downloads_dir_override`.
    /// The value those commands take is `edit_path` (the shared root), not
    /// `effective` (the per-game subfolder).
    #[serde(rename = "downloadsDirOverride")]
    DownloadsDir,
    /// `set_instance_path_override` / `clear_instance_path_override`.
    /// One instance, not the whole game.
    #[serde(rename = "instancePathOverride", rename_all = "camelCase")]
    InstancePath { instance_id: i64, slot_id: String },
}

/// One of the four locations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedPathDto {
    pub id: String,
    pub label: String,
    pub kind: PathKind,
    /// Path before a human override. For a ModLab-owned folder this is the
    /// built-in location, whether or not the directory exists yet.
    pub detected: Option<String>,
    pub override_path: Option<String>,
    /// The path to show and to open. Null only when ModLab cannot name one.
    pub effective: Option<String>,
    /// `effective` is an existing directory.
    pub exists: bool,
    pub origin: PathOrigin,
    /// Value a path editor should load. Null when `update` is null.
    /// For downloads this is the shared root, while `effective` is
    /// `<edit_path>/<game id>`.
    pub edit_path: Option<String>,
    pub update: Option<PathUpdate>,
}

/// One `.ini` in the config folder. `path` is null when the folder itself
/// is unknown. `slot_id` is set only for the file `set_game_path_override`
/// already accepts (`prefs_ini`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IniFileDto {
    pub name: String,
    pub path: Option<String>,
    pub present: bool,
    pub slot_id: Option<String>,
}

/// `game_paths` payload. `game_dir.effective` is the install folder,
/// `mods_dir` is where this game's installs land, `downloads_dir` is this
/// game's downloads subfolder, `config_dir` is the folder that holds `.ini`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GamePathsDto {
    pub game_id: String,
    /// Install folder. Slot `root`. Update with `set_game_path_override`.
    pub game_dir: ManagedPathDto,
    /// Skyrim: `<data root>/mods`, where an extracted archive is placed.
    /// An MO2 import keeps each mod's own `sourcePath`; this folder is not
    /// a copy of those. Minecraft: `<instance root>/mods` (`install_jar`).
    /// A stored `mods_dir` override is ignored — install reads the instance
    /// root, not that override.
    pub mods_dir: ManagedPathDto,
    /// `<downloads root>/<game id>`. `edit_path` is the shared downloads
    /// root the Réglages command stores.
    pub downloads_dir: ManagedPathDto,
    /// Skyrim: the folder of `Skyrim.ini` / `SkyrimPrefs.ini` /
    /// `SkyrimCustom.ini` (My Games, or the parent of a `prefs_ini`
    /// override). Minecraft: `<instance root>/config`.
    pub config_dir: ManagedPathDto,
    pub ini_files: Vec<IniFileDto>,
    /// Launcher or game install kept for information when installs go to a
    /// per-instance folder. `None` when `game_dir` is already that install.
    pub reference_dir: Option<ManagedPathDto>,
    /// The folder that holds all of this game's instances
    /// (`<data root>/instances/<game folder>`), for a game that gives each
    /// instance its own folder; `None` for a shared install. Read-only.
    pub instances_dir: Option<ManagedPathDto>,
}

struct Ctx<'a> {
    core: &'a Core,
    data_root: &'a Path,
    adapter: &'a dyn GameAdapter,
    slots: Vec<PathSlot>,
    overrides: Vec<(String, String)>,
}

impl Ctx<'_> {
    /// The slot's detection merged with its stored override. A stored
    /// override counts even for a slot the adapter does not declare.
    fn fused(&self, id: &str) -> FusedPath {
        let detected = self
            .slots
            .iter()
            .find(|slot| slot.id == id)
            .and_then(|slot| slot.detected.clone());
        let forced = self
            .overrides
            .iter()
            .find(|(slot, _)| slot == id)
            .map(|(_, path)| PathBuf::from(path));
        fuse_path(detected, forced)
    }

    fn label(&self, id: &str, fallback: &str) -> String {
        self.slots
            .iter()
            .find(|slot| slot.id == id)
            .map(|slot| slot.label.to_string())
            .unwrap_or_else(|| fallback.to_string())
    }
}

fn unset() -> FusedPath {
    FusedPath {
        detected: None,
        override_path: None,
        effective: None,
    }
}

/// Read the four locations for `game_id`. Unknown game is an error.
/// `loadout_id` picks the instance of a per-instance game; without a match
/// the game's first instance is shown.
pub fn game_paths(
    core: &Core,
    registry: &AdapterRegistry,
    data_root: &Path,
    game_id: &str,
    loadout_id: Option<i64>,
) -> Result<GamePathsDto> {
    let adapter = require_adapter(registry, game_id)?;
    let overrides = core.game_path_overrides(adapter.id())?;
    let ctx = Ctx {
        core,
        data_root,
        adapter,
        slots: adapter.path_slots(),
        overrides,
    };
    let instance_id = instance_id_for(core, adapter.id(), loadout_id)?;
    let policy = adapter.instance_root_policy();
    let instances_dir = match policy {
        InstanceRootPolicy::PerInstanceRoot { dir_name, .. } => Some(managed_dir(
            &instances_parent(data_root, dir_name),
            "instances_dir",
            "Dossier des instances",
        )),
        _ => None,
    };
    if let (Some(instance_id), InstanceRootPolicy::PerInstanceRoot { .. }) = (instance_id, policy) {
        let mut paths = per_instance_paths(&ctx, instance_id)?;
        paths.instances_dir = instances_dir;
        return Ok(paths);
    }
    let root = effective_root(&ctx);
    let query = LocationQuery {
        install_root: root.as_deref(),
        data_root,
        instance_root: None,
    };
    let (config_dir, ini_files) = match adapter.config_location(&query) {
        ConfigLocation::PrefsParent { detected } => prefs_config(&ctx, detected),
        ConfigLocation::InInstall(path) => in_install_config(path.as_deref()),
    };
    let mods_label = ctx.label("mods_dir", "Mods installés");
    let mods_dir = match adapter.mods_location(&query) {
        ModsLocation::Managed(path) => managed_dir(&path, "mods_dir", &mods_label),
        ModsLocation::InInstall(Some(path)) => install_dir(&path, "mods_dir", &mods_label),
        ModsLocation::InInstall(None) => missing("mods_dir", "Mods installés"),
    };
    Ok(GamePathsDto {
        game_id: adapter.id().to_string(),
        game_dir: game_dir(&ctx),
        mods_dir,
        downloads_dir: downloads_path(&ctx)?,
        config_dir,
        ini_files,
        reference_dir: None,
        instances_dir,
    })
}

fn instance_id_for(core: &Core, game_id: &str, loadout_id: Option<i64>) -> Result<Option<i64>> {
    let branches = loadout::list(core)?;
    if let Some(loadout_id) = loadout_id {
        if let Some(branch) = branches
            .iter()
            .find(|branch| branch.id == loadout_id && branch.game_id == game_id)
        {
            return Ok(Some(branch.instance_id));
        }
    }
    Ok(branches
        .iter()
        .find(|branch| branch.game_id == game_id)
        .map(|branch| branch.instance_id))
}

fn per_instance_paths(ctx: &Ctx<'_>, instance_id: i64) -> Result<GamePathsDto> {
    let dirs = instance_dirs(
        ctx.core,
        ctx.adapter,
        instance_id,
        &["mods_dir", "config_dir"],
    )?;
    let slot = |id: &str| dirs.slot(id).cloned().unwrap_or_else(unset);
    let (mods, config) = (slot("mods_dir"), slot("config_dir"));
    let config_files = config
        .effective
        .as_deref()
        .map(loose_ini_files)
        .unwrap_or_default();
    Ok(GamePathsDto {
        game_id: ctx.adapter.id().to_string(),
        game_dir: owned_path(
            "game_dir",
            "Dossier de l'instance",
            &dirs.root,
            instance_update(instance_id, INSTANCE_ROOT_SLOT),
        ),
        mods_dir: owned_path(
            "mods_dir",
            &ctx.label("mods_dir", "Dossier mods/"),
            &mods,
            instance_update(instance_id, "mods_dir"),
        ),
        downloads_dir: downloads_path(ctx)?,
        config_dir: owned_path(
            "config_dir",
            "Dossier config/",
            &config,
            instance_update(instance_id, "config_dir"),
        ),
        ini_files: config_files,
        reference_dir: Some(game_dir(ctx)),
        instances_dir: None,
    })
}

fn instance_update(instance_id: i64, slot_id: &str) -> PathUpdate {
    PathUpdate::InstancePath {
        instance_id,
        slot_id: slot_id.to_string(),
    }
}

fn owned_path(id: &str, label: &str, fused: &FusedPath, update: PathUpdate) -> ManagedPathDto {
    let origin = if fused.override_path.is_some() {
        PathOrigin::Override
    } else if fused.detected.is_some() {
        PathOrigin::Default
    } else {
        PathOrigin::Missing
    };
    let effective = fused.effective.as_deref().map(show);
    location(
        id,
        label.to_string(),
        fused.detected.as_deref().map(show),
        fused.override_path.as_deref().map(show),
        effective.clone(),
        origin,
        effective,
        Some(update),
    )
}

fn game_dir(ctx: &Ctx<'_>) -> ManagedPathDto {
    let fused = ctx.fused("root");
    let origin = if fused.override_path.is_some() {
        PathOrigin::Override
    } else if fused.detected.is_some() {
        PathOrigin::Detected
    } else {
        PathOrigin::Missing
    };
    let effective = fused.effective.as_deref().map(show);
    location(
        "game_dir",
        ctx.label("root", "Dossier du jeu"),
        fused.detected.as_deref().map(show),
        fused.override_path.as_deref().map(show),
        effective.clone(),
        origin,
        effective,
        Some(PathUpdate::GamePath {
            slot_id: "root".to_string(),
        }),
    )
}

/// A folder ModLab owns. Origin stays `default` whether or not it exists yet.
fn managed_dir(path: &Path, id: &str, label: &str) -> ManagedPathDto {
    let shown = show_abs(path);
    location(
        id,
        label.to_string(),
        Some(shown.clone()),
        None,
        Some(shown),
        PathOrigin::Default,
        None,
        None,
    )
}

/// A folder derived from the install. `detected` when it exists, `default`
/// when the path can be named but the directory is not there yet.
fn install_dir(path: &Path, id: &str, label: &str) -> ManagedPathDto {
    let origin = if path.is_dir() {
        PathOrigin::Detected
    } else {
        PathOrigin::Default
    };
    let shown = show_abs(path);
    location(
        id,
        label.to_string(),
        Some(shown.clone()),
        None,
        Some(shown),
        origin,
        None,
        None,
    )
}

fn in_install_config(path: Option<&Path>) -> (ManagedPathDto, Vec<IniFileDto>) {
    let Some(path) = path else {
        return (missing("config_dir", "Configs (.ini)"), Vec::new());
    };
    let dir = install_dir(path, "config_dir", "Configs (.ini)");
    let files = dir
        .effective
        .as_deref()
        .map(|path| loose_ini_files(Path::new(path)))
        .unwrap_or_default();
    (dir, files)
}

fn prefs_config(ctx: &Ctx<'_>, detected_dir: Option<PathBuf>) -> (ManagedPathDto, Vec<IniFileDto>) {
    let prefs_fused = ctx
        .adapter
        .prefs_file_slot()
        .map(|slot| ctx.fused(slot))
        .unwrap_or_else(unset);
    let (prefs_detected, prefs_override) = (prefs_fused.detected, prefs_fused.override_path);
    let override_dir = prefs_override.as_deref().and_then(parent_dir);
    let fused = fuse_path(detected_dir, override_dir);
    let origin = if fused.override_path.is_some() {
        PathOrigin::Override
    } else if fused.detected.is_some() {
        PathOrigin::Detected
    } else {
        PathOrigin::Missing
    };
    let dir = location(
        "config_dir",
        "Configs (.ini)".to_string(),
        fused.detected.as_deref().map(show),
        fused.override_path.as_deref().map(show),
        fused.effective.as_deref().map(show),
        origin,
        None,
        None,
    );
    let prefs = prefs_override.or(prefs_detected);
    let files = named_ini_files(
        ctx.adapter.known_config_files(),
        ctx.adapter.prefs_file_slot(),
        ctx.adapter.prefs_file_name(),
        fused.effective.as_deref(),
        prefs.as_deref(),
    );
    (dir, files)
}

fn downloads_path(ctx: &Ctx<'_>) -> Result<ManagedPathDto> {
    let game_id = ctx.adapter.id();
    let default_root = download_dirs::default_downloads_root(ctx.data_root);
    let override_root = ctx.core.game_path_override(
        download_dirs::SETTINGS_SCOPE,
        download_dirs::DOWNLOADS_DIR_SLOT,
    )?;
    let fused = fuse_path(Some(default_root.clone()), override_root.map(PathBuf::from));
    let detected = download_dirs::downloads_dir(&default_root, Some(game_id));
    let override_game = fused
        .override_path
        .as_ref()
        .map(|root| download_dirs::downloads_dir(root, Some(game_id)));
    let effective_root = fused.effective.as_deref().unwrap_or(&default_root);
    let effective = download_dirs::downloads_dir(effective_root, Some(game_id));
    let edit_path = effective.parent().map(show);
    let origin = if fused.override_path.is_some() {
        PathOrigin::Override
    } else {
        PathOrigin::Default
    };
    Ok(location(
        "downloads_dir",
        "Téléchargements".to_string(),
        Some(show(&detected)),
        override_game.as_ref().map(|path| show(path)),
        Some(show(&effective)),
        origin,
        edit_path,
        Some(PathUpdate::DownloadsDir),
    ))
}

fn effective_root(ctx: &Ctx<'_>) -> Option<PathBuf> {
    ctx.fused("root").effective
}

fn named_ini_files(
    names: &[&str],
    prefs_slot: Option<&str>,
    prefs_file_name: Option<&str>,
    config_dir: Option<&Path>,
    prefs: Option<&Path>,
) -> Vec<IniFileDto> {
    let on_disk = config_dir.map(ini_names_in).unwrap_or_default();
    let mut out = Vec::new();
    for name in names {
        let path = config_dir.map(|dir| dir.join(name));
        out.push(IniFileDto {
            slot_id: prefs_slot_for(prefs_slot, prefs_file_name, prefs, path.as_deref(), name),
            name: name.to_string(),
            present: path.as_ref().is_some_and(|file| file.is_file()),
            path: path.as_ref().map(|file| show(file)),
        });
    }
    if let Some(dir) = config_dir {
        for name in on_disk {
            if names
                .iter()
                .any(|canonical| canonical.eq_ignore_ascii_case(&name))
            {
                continue;
            }
            let path = dir.join(&name);
            out.push(IniFileDto {
                slot_id: prefs_slot_for(prefs_slot, prefs_file_name, prefs, Some(&path), ""),
                name,
                present: path.is_file(),
                path: Some(show(&path)),
            });
        }
    }
    let slotted = out.iter().any(|file| file.slot_id.as_deref() == prefs_slot);
    if !slotted {
        if let Some(prefs) = prefs {
            let name = prefs
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|n| !n.is_empty())
                .or_else(|| prefs_file_name.map(str::to_string))
                .unwrap_or_default();
            out.push(IniFileDto {
                name,
                path: Some(show(prefs)),
                present: prefs.is_file(),
                slot_id: prefs_slot.map(str::to_string),
            });
        }
    }
    out
}

fn loose_ini_files(dir: &Path) -> Vec<IniFileDto> {
    if !dir.is_dir() {
        return Vec::new();
    }
    ini_names_in(dir)
        .into_iter()
        .map(|name| {
            let path = dir.join(&name);
            IniFileDto {
                name,
                present: path.is_file(),
                path: Some(show(&path)),
                slot_id: None,
            }
        })
        .collect()
}

fn prefs_slot_for(
    slot: Option<&str>,
    canonical_prefs: Option<&str>,
    prefs: Option<&Path>,
    row: Option<&Path>,
    canonical_name: &str,
) -> Option<String> {
    match (prefs, row) {
        (Some(prefs), Some(row)) if same_path(prefs, row) => slot.map(str::to_string),
        (None, _)
            if canonical_prefs.is_some_and(|name| canonical_name.eq_ignore_ascii_case(name)) =>
        {
            slot.map(str::to_string)
        }
        _ => None,
    }
}

fn ini_names_in(dir: &Path) -> Vec<String> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for entry in read.flatten() {
        let Ok(ty) = entry.file_type() else {
            continue;
        };
        if ty.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.to_ascii_lowercase().ends_with(".ini") {
            names.push(name);
        }
    }
    names.sort_by_key(|name| name.to_ascii_lowercase());
    names
}

fn parent_dir(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?;
    if parent.as_os_str().is_empty() {
        None
    } else {
        Some(parent.to_path_buf())
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    let fold = |path: &Path| {
        path.components()
            .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
            .collect::<Vec<_>>()
    };
    fold(a) == fold(b)
}

fn show(path: &Path) -> String {
    path.display().to_string()
}

fn show_abs(path: &Path) -> String {
    show(&download_dirs::absolute_native(path))
}

fn missing(id: &str, label: &str) -> ManagedPathDto {
    location(
        id,
        label.to_string(),
        None,
        None,
        None,
        PathOrigin::Missing,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn location(
    id: &str,
    label: String,
    detected: Option<String>,
    override_path: Option<String>,
    effective: Option<String>,
    origin: PathOrigin,
    edit_path: Option<String>,
    update: Option<PathUpdate>,
) -> ManagedPathDto {
    let exists = effective
        .as_deref()
        .is_some_and(|path| Path::new(path).is_dir());
    ManagedPathDto {
        id: id.to_string(),
        label,
        kind: PathKind::Dir,
        detected,
        override_path,
        effective,
        exists,
        origin,
        edit_path,
        update,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::game_adapter::{GameCapabilities, GameInstall};
    use crate::loadout;
    use std::fs;

    /// Shared install, prefs file kept apart (the shape of a game whose
    /// `.ini` folder follows one slot).
    struct SharedGame;
    /// One folder per instance.
    struct OwnedGame;

    fn capabilities() -> GameCapabilities {
        GameCapabilities {
            short_name: "F",
            sections: Vec::new(),
            deployment_label: "",
            script_extender: None,
            load_order_tool: None,
            import_source: None,
        }
    }

    impl GameAdapter for SharedGame {
        fn id(&self) -> &'static str {
            "shared"
        }
        fn capabilities(&self) -> GameCapabilities {
            capabilities()
        }
        fn detect(&self) -> Option<GameInstall> {
            None
        }
        fn path_slots(&self) -> Vec<PathSlot> {
            vec![
                PathSlot {
                    id: "root",
                    label: "Install",
                    kind: PathKind::Dir,
                    detected: None,
                },
                PathSlot {
                    id: "prefs",
                    label: "Prefs",
                    kind: PathKind::File,
                    detected: None,
                },
            ]
        }
        fn mods_location(&self, query: &LocationQuery<'_>) -> ModsLocation {
            ModsLocation::InInstall(query.install_root.map(|root| root.join("mods")))
        }
        fn config_location(&self, _query: &LocationQuery<'_>) -> ConfigLocation {
            ConfigLocation::PrefsParent { detected: None }
        }
        fn known_config_files(&self) -> &'static [&'static str] {
            &["Game.ini", "GamePrefs.ini"]
        }
        fn prefs_file_slot(&self) -> Option<&'static str> {
            Some("prefs")
        }
        fn prefs_file_name(&self) -> Option<&'static str> {
            Some("GamePrefs.ini")
        }
    }

    impl GameAdapter for OwnedGame {
        fn id(&self) -> &'static str {
            "owned"
        }
        fn capabilities(&self) -> GameCapabilities {
            capabilities()
        }
        fn detect(&self) -> Option<GameInstall> {
            None
        }
        fn path_slots(&self) -> Vec<PathSlot> {
            Vec::new()
        }
        fn mods_location(&self, _query: &LocationQuery<'_>) -> ModsLocation {
            ModsLocation::InInstall(None)
        }
        fn config_location(&self, _query: &LocationQuery<'_>) -> ConfigLocation {
            ConfigLocation::InInstall(None)
        }
        fn instance_root_policy(&self) -> InstanceRootPolicy {
            InstanceRootPolicy::PerInstanceRoot {
                dir_name: "owned",
                subdirs: &["mods", "config"],
            }
        }
        fn instance_subdir(&self, slot_id: &str) -> Option<&'static str> {
            match slot_id {
                "mods_dir" => Some("mods"),
                "config_dir" => Some("config"),
                _ => None,
            }
        }
    }

    fn registry() -> AdapterRegistry {
        AdapterRegistry::new(vec![&SharedGame, &OwnedGame])
    }

    #[test]
    fn an_unknown_game_is_an_error_naming_it() {
        let core = Core::open_in_memory().unwrap();
        let err = game_paths(&core, &registry(), Path::new("/data"), "nope", None).unwrap_err();
        assert_eq!(err.to_string(), "jeu inconnu : nope");
    }

    #[test]
    fn an_install_without_a_config_or_mods_folder_is_missing() {
        let (dir, files) = in_install_config(None);
        assert_eq!(dir.origin, PathOrigin::Missing);
        assert!(dir.effective.is_none());
        assert!(files.is_empty());

        let core = Core::open_in_memory().unwrap();
        let dto = game_paths(&core, &registry(), Path::new("/data"), "shared", None).unwrap();
        assert_eq!(dto.mods_dir.origin, PathOrigin::Missing);
        let json = serde_json::to_value(&dto.mods_dir).unwrap();
        assert_eq!(json["origin"], "missing");
        assert!(json["editPath"].is_null() && json["update"].is_null());
        assert_eq!(dto.game_dir.origin, PathOrigin::Missing);
    }

    #[test]
    fn a_game_dir_override_drives_the_mods_folder_and_the_prefs_override_drives_the_ini_folder() {
        let core = Core::open_in_memory().unwrap();
        let data = tempfile::tempdir().unwrap();
        let install = tempfile::tempdir().unwrap();
        let docs = tempfile::tempdir().unwrap();
        fs::write(docs.path().join("Game.ini"), b"x").unwrap();
        let prefs = docs.path().join("GamePrefs.ini");
        core.set_game_path_override("shared", "root", &install.path().display().to_string())
            .unwrap();
        core.set_game_path_override("shared", "prefs", &prefs.display().to_string())
            .unwrap();

        let dto = game_paths(&core, &registry(), data.path(), "shared", None).unwrap();

        assert_eq!(dto.game_dir.origin, PathOrigin::Override);
        assert_eq!(dto.game_dir.label, "Install");
        assert_eq!(
            dto.mods_dir.effective.as_deref(),
            Some(install.path().join("mods").display().to_string().as_str())
        );
        assert_eq!(dto.mods_dir.origin, PathOrigin::Default, "not on disk yet");
        assert_eq!(dto.config_dir.origin, PathOrigin::Override);
        assert_eq!(
            dto.config_dir.effective.as_deref(),
            Some(docs.path().display().to_string().as_str())
        );
        let names: Vec<_> = dto.ini_files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["Game.ini", "GamePrefs.ini"]);
        assert!(dto.ini_files[0].present && !dto.ini_files[1].present);
        assert_eq!(dto.ini_files[1].slot_id.as_deref(), Some("prefs"));
        assert_eq!(dto.downloads_dir.origin, PathOrigin::Default);
    }

    #[test]
    fn ini_listing_merges_names_ignoring_case_and_adds_a_prefs_file_kept_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("game.INI"), b"x").unwrap();
        fs::write(dir.path().join("Other.ini"), b"x").unwrap();
        fs::write(dir.path().join("notes.txt"), b"x").unwrap();
        fs::create_dir(dir.path().join("skip.ini")).unwrap();
        let prefs = elsewhere.path().join("Custom.ini");
        fs::write(&prefs, b"x").unwrap();

        let files = named_ini_files(
            &["Game.ini", "GamePrefs.ini"],
            Some("prefs"),
            Some("GamePrefs.ini"),
            Some(dir.path()),
            Some(&prefs),
        );

        let names: Vec<_> = files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            ["Game.ini", "GamePrefs.ini", "Other.ini", "Custom.ini"]
        );
        assert!(files[0].present, "the differently cased file counts");
        assert!(!files[1].present);
        let custom = files.last().unwrap();
        assert!(custom.present);
        assert_eq!(custom.slot_id.as_deref(), Some("prefs"));
    }

    #[test]
    fn a_prefs_path_without_a_file_name_falls_back_to_the_adapters_name() {
        let files = named_ini_files(
            &[],
            Some("prefs"),
            Some("GamePrefs.ini"),
            None,
            Some(Path::new("/")),
        );
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "GamePrefs.ini");
    }

    #[test]
    fn an_owned_folder_game_reads_without_creating_and_shows_the_first_instance_by_default() {
        let core = Core::open_in_memory().unwrap();
        let data = tempfile::tempdir().unwrap();
        let first = loadout::create_instance(&core, "owned", "Alpha").unwrap();
        let second = loadout::create_instance(&core, "owned", "Beta").unwrap();
        let custom = data.path().join("custom");
        core.set_instance_path_override(
            second.instance_id,
            INSTANCE_ROOT_SLOT,
            &custom.display().to_string(),
        )
        .unwrap();
        let show = |id| {
            game_paths(&core, &registry(), data.path(), "owned", id)
                .unwrap()
                .game_dir
        };

        assert_eq!(show(Some(first.id)).origin, PathOrigin::Missing);
        assert_eq!(show(Some(9999)).origin, PathOrigin::Missing);
        assert_eq!(show(None).origin, PathOrigin::Missing);
        let beta = show(Some(second.id));
        assert_eq!(beta.origin, PathOrigin::Override);
        assert_eq!(beta.label, "Dossier de l'instance");
        assert_eq!(
            beta.update,
            Some(PathUpdate::InstancePath {
                instance_id: second.instance_id,
                slot_id: INSTANCE_ROOT_SLOT.to_string(),
            })
        );
        assert!(!custom.exists() && !data.path().join("instances").exists());
        let dto = game_paths(&core, &registry(), data.path(), "owned", Some(second.id)).unwrap();
        assert!(dto.reference_dir.is_some());
        assert_eq!(
            dto.mods_dir.effective.as_deref(),
            Some(custom.join("mods").display().to_string().as_str())
        );
        // The folder of all instances is named without any instance, and
        // nothing is created for it.
        let all = dto.instances_dir.expect("a per-instance game names it");
        assert!(all.update.is_none());
        assert!(all
            .effective
            .as_deref()
            .is_some_and(|path| path.contains("instances")));
        assert!(game_paths(&core, &registry(), data.path(), "owned", None)
            .unwrap()
            .instances_dir
            .is_some());
        assert!(!data.path().join("instances").exists());
    }
}
