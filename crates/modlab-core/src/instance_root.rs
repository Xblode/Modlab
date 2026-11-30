//! A folder owned by one instance, when the game's adapter asks for one.
//!
//! The Core does not know which game that is. The caller passes an
//! [`InstanceRootPolicy`]. The path is stored on the instance row the first
//! time it is assigned and is never rebuilt from the name, so a rename does
//! not move the folder. Empty directories are a journaled mutation. Nothing
//! already on disk is moved here.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::adapter_registry::AdapterRegistry;
use crate::game_adapter::{
    fuse_path, FusedPath, GameAdapter, InstanceRootPolicy, INSTANCE_ROOT_SLOT,
};
use crate::loadout;
use crate::transaction::Transaction;
use crate::{Core, CoreError, Result};

/// Stable folder name for an instance title.
///
/// Lower case, accents folded, Windows-forbidden characters removed.
/// Whitespace becomes a single hyphen. An empty result becomes `instance`.
#[must_use]
pub fn instance_slug(name: &str) -> String {
    let mut out = String::new();
    let mut hyphen = false;
    for ch in name.chars().flat_map(|ch| ch.to_lowercase()) {
        let ch = fold_char(ch);
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            hyphen = false;
        } else if ch.is_whitespace() || ch == '-' || ch == '_' {
            if !out.is_empty() && !hyphen {
                out.push('-');
                hyphen = true;
            }
        } else if is_forbidden(ch) || ch.is_control() || ch == '.' {
            // Dropped. A dot would nest the folder; the caller adds the
            // leading dot that hides the directory.
        } else if ch.is_alphanumeric() {
            out.push(ch);
            hyphen = false;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "instance".to_string()
    } else {
        out
    }
}

fn fold_char(ch: char) -> char {
    match ch {
        'é' | 'è' | 'ê' | 'ë' => 'e',
        'à' | 'â' | 'ä' | 'á' => 'a',
        'ù' | 'û' | 'ü' | 'ú' => 'u',
        'ô' | 'ö' | 'ó' => 'o',
        'î' | 'ï' | 'í' => 'i',
        'ç' => 'c',
        'ñ' => 'n',
        other => other,
    }
}

fn is_forbidden(ch: char) -> bool {
    matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
}

/// The folder that holds every instance of a game that gives each one its own
/// folder: `<data root>/instances/<dir_name>`. Read-only, creates nothing.
#[must_use]
pub fn instances_parent(data_root: &Path, dir_name: &str) -> PathBuf {
    instances_base(data_root).join(dir_name)
}

/// The folder that holds every instance folder ModLab makes by itself.
#[must_use]
pub fn instances_base(data_root: &Path) -> PathBuf {
    data_root.join("instances")
}

/// The folder already stored for this instance. Does not assign one.
pub fn stored_instance_root(core: &Core, instance_id: i64) -> Result<Option<PathBuf>> {
    Ok(core
        .instance_by_id(instance_id)?
        .and_then(|row| row.root_path)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from))
}

/// The instance's root as stored (`detected`), as forced by a human
/// (`override_path`), and the one to use (`effective`). Unlike
/// [`effective_instance_root`] a database error is reported.
pub fn instance_root_paths(core: &Core, instance_id: i64) -> Result<FusedPath> {
    let stored = stored_instance_root(core, instance_id)?;
    let override_path = core
        .instance_path_override(instance_id, INSTANCE_ROOT_SLOT)?
        .map(PathBuf::from);
    Ok(fuse_path(stored, override_path))
}

/// The folder an instance really uses: the human's override when there is
/// one, else the stored folder. `None` when the instance has neither.
/// A database error falls through to `None`, like `game_paths::resolve_slot`:
/// a read that fails must not turn a view into an error.
#[must_use]
pub fn effective_instance_root(core: &Core, instance_id: i64) -> Option<PathBuf> {
    instance_root_paths(core, instance_id).ok()?.effective
}

/// The folders of one instance: its root and the sub-folders the adapter
/// names (`GameAdapter::instance_subdir`), each with its own override.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceDirs {
    pub root: FusedPath,
    slots: Vec<(String, FusedPath)>,
}

impl InstanceDirs {
    /// The sub-folder asked for in [`instance_dirs`], `None` when it was not.
    #[must_use]
    pub fn slot(&self, slot_id: &str) -> Option<&FusedPath> {
        self.slots
            .iter()
            .find(|(id, _)| id == slot_id)
            .map(|(_, path)| path)
    }
}

/// Read-only: the root and each of `slot_ids` for one instance. A slot is
/// `<effective root>/<adapter sub-folder>` unless a human forced another
/// folder. Creates nothing and assigns nothing.
pub fn instance_dirs(
    core: &Core,
    adapter: &dyn GameAdapter,
    instance_id: i64,
    slot_ids: &[&str],
) -> Result<InstanceDirs> {
    let root = instance_root_paths(core, instance_id)?;
    let overrides = core.instance_path_overrides(instance_id)?;
    let slots = slot_ids
        .iter()
        .map(|slot_id| {
            let derived = match (&root.effective, adapter.instance_subdir(slot_id)) {
                (Some(root), Some(name)) => Some(root.join(name)),
                _ => None,
            };
            let forced = overrides
                .iter()
                .find(|(id, _)| id == slot_id)
                .map(|(_, path)| PathBuf::from(path));
            ((*slot_id).to_string(), fuse_path(derived, forced))
        })
        .collect();
    Ok(InstanceDirs { root, slots })
}

/// Like [`instance_dirs`], after making sure the instance owns a folder:
/// one is assigned and its layout created when none is stored yet.
/// `Ok(None)` for a shared-install game. While a human forced another root
/// nothing is created in the stored one, so an override leaves no empty
/// folders behind.
pub fn ensure_instance_dirs(
    core: &Core,
    data_root: &Path,
    adapter: &dyn GameAdapter,
    instance_id: i64,
    slot_ids: &[&str],
) -> Result<Option<InstanceDirs>> {
    let policy = adapter.instance_root_policy();
    if matches!(policy, InstanceRootPolicy::SharedInstall) {
        return Ok(None);
    }
    if core
        .instance_path_override(instance_id, INSTANCE_ROOT_SLOT)?
        .is_none()
    {
        ensure_instance_root(core, data_root, instance_id, policy)?;
    }
    instance_dirs(core, adapter, instance_id, slot_ids).map(Some)
}

/// Where an install for this branch should write, after the per-instance
/// folder exists and a human override has been applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallTarget {
    pub instance_root: PathBuf,
    pub mods_dir: PathBuf,
    pub resource_packs: PathBuf,
    pub shader_packs: PathBuf,
}

/// The install target of a branch, creating the instance folder when it has
/// none yet. `None` when the game keeps a shared install.
pub fn install_target(
    core: &Core,
    registry: &AdapterRegistry,
    data_root: &Path,
    loadout_id: i64,
) -> Result<Option<InstallTarget>> {
    let branch = loadout::list(core)?
        .into_iter()
        .find(|branch| branch.id == loadout_id)
        .ok_or_else(|| CoreError::Message(format!("branche {loadout_id} introuvable")))?;
    let adapter = registry
        .get(&branch.game_id)
        .ok_or_else(|| CoreError::Message(format!("jeu inconnu : {}", branch.game_id)))?;
    let Some(dirs) = ensure_instance_dirs(
        core,
        data_root,
        adapter,
        branch.instance_id,
        &["mods_dir", "resourcepacks", "shaderpacks"],
    )?
    else {
        return Ok(None);
    };
    let missing = || CoreError::Message("dossier d'instance absent".to_string());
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

/// One instance the start-up backfill could not give a folder to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackfillFailure {
    pub instance_id: i64,
    pub message: String,
}

/// Instances created before their folder was stored get one now. Jars
/// already in a global install are not moved; shared-install games are left
/// alone. One instance failing does not stop the others: each failure is
/// returned.
pub fn backfill(
    core: &Core,
    registry: &AdapterRegistry,
    data_root: &Path,
) -> Result<Vec<BackfillFailure>> {
    let mut seen = HashSet::new();
    let mut failures = Vec::new();
    for branch in loadout::list(core)? {
        if !seen.insert(branch.instance_id) {
            continue;
        }
        let Some(adapter) = registry.get(&branch.game_id) else {
            continue;
        };
        if let Err(err) = ensure_instance_dirs(core, data_root, adapter, branch.instance_id, &[]) {
            failures.push(BackfillFailure {
                instance_id: branch.instance_id,
                message: err.to_string(),
            });
        }
    }
    Ok(failures)
}

fn game_of_instance(core: &Core, instance_id: i64) -> Result<String> {
    loadout::list(core)?
        .into_iter()
        .find(|branch| branch.instance_id == instance_id)
        .map(|branch| branch.game_id)
        .ok_or_else(|| CoreError::Message(format!("instance {instance_id} introuvable")))
}

/// Point one slot of one instance at a folder a human chose. Nothing
/// already installed is moved. The path was already checked by the host
/// (`ipc_paths`).
///
/// Order: create what is missing, store the override, journal it. When a
/// step fails, the folders created here go to the trash and the previous
/// override is put back: nothing stays half done. For the instance root of
/// a per-instance game the game's empty layout is created in the new folder.
pub fn set_instance_path(
    core: &Core,
    registry: &AdapterRegistry,
    data_root: &Path,
    instance_id: i64,
    slot_id: &str,
    path: &str,
) -> Result<()> {
    let path = crate::game_paths::clean_path(path)?;
    let game_id = game_of_instance(core, instance_id)?;
    let layout = match registry
        .get(&game_id)
        .map(GameAdapter::instance_root_policy)
    {
        Some(InstanceRootPolicy::PerInstanceRoot { subdirs, .. })
            if slot_id == INSTANCE_ROOT_SLOT =>
        {
            Some(subdirs)
        }
        _ => None,
    };
    let created = match layout {
        Some(subdirs) => create_layout_tracked(data_root, Path::new(path), subdirs)?,
        None => Vec::new(),
    };
    let stored = store_override(core, instance_id, slot_id, path);
    if stored.is_err() {
        trash_created(data_root, &created);
    }
    stored
}

/// Write the override and its journal entry; put the previous value back
/// when either fails.
fn store_override(core: &Core, instance_id: i64, slot_id: &str, path: &str) -> Result<()> {
    let previous = core.instance_path_override(instance_id, slot_id)?;
    let written = core
        .set_instance_path_override(instance_id, slot_id, path)
        .and_then(|()| {
            let mut tx = Transaction::new(core, "instance.path");
            tx.step(format!(
                "chemin « {slot_id} » de l'instance {instance_id} : {path}"
            ));
            tx.commit().map(|_| ())
        });
    if written.is_err() {
        let _ = match previous {
            Some(old) => core.set_instance_path_override(instance_id, slot_id, &old),
            None => core.clear_instance_path_override(instance_id, slot_id),
        };
    }
    written
}

/// Drop a human override for one instance slot. The stored folder stays.
pub fn clear_instance_path(core: &Core, instance_id: i64, slot_id: &str) -> Result<()> {
    game_of_instance(core, instance_id)?;
    core.clear_instance_path_override(instance_id, slot_id)?;
    let mut tx = Transaction::new(core, "instance.path");
    tx.step(format!(
        "chemin « {slot_id} » de l'instance {instance_id} rétabli"
    ));
    tx.commit()?;
    Ok(())
}

/// Create `root` and `subdirs`, returning the topmost folder that did not
/// exist for each (what a rollback must remove). A failure leaves nothing
/// of what this call made.
fn create_layout_tracked(data_root: &Path, root: &Path, subdirs: &[&str]) -> Result<Vec<PathBuf>> {
    let mut created: Vec<PathBuf> = root
        .ancestors()
        .take_while(|dir| !dir.as_os_str().is_empty() && !dir.exists())
        .last()
        .map(Path::to_path_buf)
        .into_iter()
        .collect();
    let mut make = |dir: &Path| -> Result<()> {
        let existed = dir.exists();
        fs::create_dir_all(dir)?;
        if !existed && !created.iter().any(|top| dir.starts_with(top)) {
            created.push(dir.to_path_buf());
        }
        Ok(())
    };
    let mut result = make(root);
    for name in subdirs {
        if result.is_err() {
            break;
        }
        if name.is_empty() || name.contains(['/', '\\']) {
            continue;
        }
        result = make(&root.join(name));
    }
    match result {
        Ok(()) => Ok(created),
        Err(err) => {
            trash_created(data_root, &created);
            Err(err)
        }
    }
}

/// Move the folders a failed write created into the trash. Best effort:
/// the original error is the one worth reporting.
fn trash_created(data_root: &Path, created: &[PathBuf]) {
    for dir in created.iter().rev() {
        if dir.exists() {
            let _ = crate::files::move_to_trash(data_root, dir);
        }
    }
}

/// The stored folder for `instance_id`, assigning one when the policy asks
/// for a per-instance root and none is stored yet.
///
/// `Ok(None)` for [`InstanceRootPolicy::SharedInstall`]. Existing files are
/// not moved. A name collision, or a directory that is already there, gets
/// the next free `-<n>` suffix starting at 2.
pub fn ensure_instance_root(
    core: &Core,
    data_root: &Path,
    instance_id: i64,
    policy: InstanceRootPolicy,
) -> Result<Option<PathBuf>> {
    let InstanceRootPolicy::PerInstanceRoot { dir_name, subdirs } = policy else {
        return Ok(None);
    };
    // The folder is stored as a full path, whatever the root was given as.
    let data_root = &crate::data_root::absolute(data_root)?;
    let Some(row) = core.instance_by_id(instance_id)? else {
        return Err(CoreError::Message(format!(
            "instance {instance_id} introuvable"
        )));
    };
    if let Some(existing) = row.root_path {
        let path = PathBuf::from(existing);
        create_layout(&path, subdirs)?;
        return Ok(Some(path));
    }

    let parent = instances_parent(data_root, dir_name);
    let taken = core.stored_instance_roots()?;
    let path = allocate_folder(&parent, &instance_slug(&row.name), &taken);
    create_layout(&path, subdirs)?;
    if let Err(err) = core.set_instance_root_path(instance_id, &path.display().to_string()) {
        let _ = crate::files::move_to_trash(data_root, &path);
        return Err(err);
    }
    let mut tx = Transaction::new(core, "instance.root");
    tx.step(format!(
        "dossier de l'instance {instance_id} : {}",
        path.display()
    ));
    tx.commit()?;
    Ok(Some(path))
}

/// Where a new instance gets its own folder: the data root and the game's
/// policy. `None` at the call site means the game keeps a shared install (or
/// the caller has no data root and leaves the folder to [`backfill`]).
#[derive(Debug, Clone, Copy)]
pub struct InstanceFolder<'a> {
    pub data_root: &'a Path,
    pub policy: InstanceRootPolicy,
}

/// The one way to create an instance, all or nothing.
///
/// Order: check the name (valid, free for this game), create the instance
/// folder when the game has one, then write the instance row, its folder, its
/// base branch, whatever `fill` adds (an import) and the journal entry in ONE
/// SQL transaction. When anything fails the transaction is rolled back (no
/// row, no mod, no journal entry) and the folder this call created goes to
/// the internal trash. Nothing already on disk is touched.
///
/// `fill` runs inside the transaction with the new base branch.
pub fn create_instance<T>(
    core: &Core,
    folder: Option<InstanceFolder<'_>>,
    game_id: &str,
    name: &str,
    fill: impl FnOnce(&Core, &loadout::Loadout) -> Result<T>,
) -> Result<(loadout::Loadout, T)> {
    let name = loadout::validate_instance_name(core, game_id, name)?;
    let layout = match folder {
        Some(InstanceFolder {
            data_root,
            policy: InstanceRootPolicy::PerInstanceRoot { dir_name, subdirs },
        }) => {
            let parent = instances_parent(data_root, dir_name);
            let taken = core.stored_instance_roots()?;
            let path = allocate_folder(&parent, &instance_slug(&name), &taken);
            let created = create_layout_tracked(data_root, &path, subdirs)?;
            Some((data_root, path, created))
        }
        _ => None,
    };
    let written = core.atomically(|| {
        let instance_id = core.insert_instance(game_id, &name)?;
        if let Some((_, path, _)) = &layout {
            core.set_instance_root_path(instance_id, &path.display().to_string())?;
        }
        let id = core.insert_loadout(game_id, loadout::BASE_BRANCH_NAME, instance_id)?;
        let created = loadout::loadout_from(id, loadout::BASE_BRANCH_NAME, instance_id, &name);
        let extra = fill(core, &created)?;
        let mut tx = Transaction::new(core, "loadout.create");
        tx.step(format!(
            "created instance '{name}' with branch '{}' (id {id}) for game '{game_id}'",
            loadout::BASE_BRANCH_NAME
        ));
        if let Some((_, path, _)) = &layout {
            tx.step(format!(
                "dossier de l'instance {instance_id} : {}",
                path.display()
            ));
        }
        tx.commit()?;
        Ok((created, extra))
    });
    if written.is_err() {
        if let Some((data_root, _, created)) = &layout {
            trash_created(data_root, created);
        }
    }
    written
}

fn create_layout(root: &Path, subdirs: &[&str]) -> Result<()> {
    fs::create_dir_all(root)?;
    for name in subdirs {
        if name.is_empty() || name.contains(['/', '\\']) {
            continue;
        }
        fs::create_dir_all(root.join(name))?;
    }
    Ok(())
}

fn allocate_folder(parent: &Path, slug: &str, taken: &[String]) -> PathBuf {
    let taken: HashSet<PathBuf> = taken.iter().map(PathBuf::from).collect();
    for n in 1..10_000 {
        let folder = if n == 1 {
            format!(".{slug}")
        } else {
            format!(".{slug}-{n}")
        };
        let path = parent.join(folder);
        let used = path.exists() || taken.iter().any(|other| same_path(other, &path));
        if !used {
            return path;
        }
    }
    parent.join(format!(".{slug}-overflow"))
}

fn same_path(left: &Path, right: &Path) -> bool {
    left.components().eq(right.components())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::loadout;

    #[test]
    fn slug_folds_accents_and_drops_forbidden_characters() {
        assert_eq!(instance_slug("Décube"), "decube");
        assert_eq!(instance_slug("  Décube  "), "decube");
        assert_eq!(instance_slug("Foo Bar"), "foo-bar");
        assert_eq!(instance_slug("a/b:c*"), "abc");
        assert_eq!(instance_slug("***"), "instance");
    }

    #[test]
    fn the_effective_root_is_the_override_else_the_stored_folder_else_nothing() {
        let core = Core::open_in_memory().unwrap();
        let data = tempfile::tempdir().unwrap();
        let policy = InstanceRootPolicy::PerInstanceRoot {
            dir_name: "minecraft",
            subdirs: &["mods"],
        };
        let created = loadout::create_instance(&core, "minecraft", "Pack").unwrap();
        assert_eq!(effective_instance_root(&core, created.instance_id), None);
        assert_eq!(effective_instance_root(&core, 9999), None);

        let stored = ensure_instance_root(&core, data.path(), created.instance_id, policy)
            .unwrap()
            .unwrap();
        assert_eq!(
            effective_instance_root(&core, created.instance_id),
            Some(stored)
        );

        core.set_instance_path_override(
            created.instance_id,
            crate::game_adapter::INSTANCE_ROOT_SLOT,
            "D:/elsewhere",
        )
        .unwrap();
        assert_eq!(
            effective_instance_root(&core, created.instance_id),
            Some(PathBuf::from("D:/elsewhere"))
        );
    }

    #[test]
    fn a_second_instance_with_the_same_name_gets_a_suffix_and_a_rename_does_not_move_it() {
        let core = Core::open_in_memory().unwrap();
        let data = tempfile::tempdir().unwrap();
        let policy = InstanceRootPolicy::PerInstanceRoot {
            dir_name: "minecraft",
            subdirs: &["mods", "config"],
        };
        let first = loadout::create_instance(&core, "minecraft", "Décube").unwrap();
        let second = loadout::create_instance(&core, "minecraft", "decube").unwrap();

        let root_a = ensure_instance_root(&core, data.path(), first.instance_id, policy)
            .unwrap()
            .unwrap();
        let root_b = ensure_instance_root(&core, data.path(), second.instance_id, policy)
            .unwrap()
            .unwrap();

        assert_eq!(
            root_a,
            data.path()
                .join("instances")
                .join("minecraft")
                .join(".decube")
        );
        assert_eq!(
            root_b,
            data.path()
                .join("instances")
                .join("minecraft")
                .join(".decube-2")
        );
        assert!(root_a.join("mods").is_dir());
        assert!(root_b.join("config").is_dir());

        loadout::rename_instance_of_loadout(&core, first.id, "Autre nom").unwrap();
        let again = ensure_instance_root(&core, data.path(), first.instance_id, policy)
            .unwrap()
            .unwrap();
        assert_eq!(again, root_a, "a rename must not move the stored folder");
    }

    #[test]
    fn shared_install_assigns_nothing() {
        let core = Core::open_in_memory().unwrap();
        let data = tempfile::tempdir().unwrap();
        let created = loadout::create(&core, "skyrimse", "Test").unwrap();
        let assigned = ensure_instance_root(
            &core,
            data.path(),
            created.instance_id,
            InstanceRootPolicy::SharedInstall,
        )
        .unwrap();
        assert!(assigned.is_none());
        assert!(!data.path().join("instances").exists());
    }

    mod lot_b {
        use super::*;
        use crate::game_adapter::{
            ConfigLocation, GameCapabilities, GameInstall, LocationQuery, ModsLocation, PathSlot,
        };

        struct PerInstance;

        impl GameAdapter for PerInstance {
            fn id(&self) -> &'static str {
                "perinstance"
            }
            fn capabilities(&self) -> GameCapabilities {
                GameCapabilities {
                    short_name: "P",
                    sections: Vec::new(),
                    deployment_label: "",
                    script_extender: None,
                    load_order_tool: None,
                    import_source: None,
                }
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
                    dir_name: "perinstance",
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
            AdapterRegistry::new(vec![&PerInstance])
        }

        fn instance(core: &Core, name: &str) -> loadout::Loadout {
            loadout::create_instance(core, "perinstance", name).unwrap()
        }

        #[test]
        fn instance_dirs_reads_without_creating_and_applies_overrides() {
            let core = Core::open_in_memory().unwrap();
            let data = tempfile::tempdir().unwrap();
            let made = instance(&core, "Pack");

            let dirs = instance_dirs(&core, &PerInstance, made.instance_id, &["mods_dir"]).unwrap();
            assert_eq!(dirs.root.effective, None);
            assert_eq!(dirs.slot("mods_dir").unwrap().effective, None);
            assert!(dirs.slot("config_dir").is_none(), "only asked slots");

            let custom = data.path().join("custom");
            core.set_instance_path_override(
                made.instance_id,
                INSTANCE_ROOT_SLOT,
                &custom.display().to_string(),
            )
            .unwrap();
            let forced = data.path().join("my-mods");
            core.set_instance_path_override(
                made.instance_id,
                "mods_dir",
                &forced.display().to_string(),
            )
            .unwrap();
            let dirs = instance_dirs(
                &core,
                &PerInstance,
                made.instance_id,
                &["mods_dir", "config_dir", "unnamed"],
            )
            .unwrap();
            assert_eq!(dirs.root.override_path, Some(custom.clone()));
            assert_eq!(dirs.slot("mods_dir").unwrap().effective, Some(forced));
            assert_eq!(
                dirs.slot("config_dir").unwrap().effective,
                Some(custom.join("config"))
            );
            assert_eq!(dirs.slot("unnamed").unwrap().effective, None);
            assert!(!custom.exists() && !data.path().join("instances").exists());
        }

        #[test]
        fn ensure_dirs_leaves_no_empty_folders_in_the_stored_root_once_overridden() {
            let core = Core::open_in_memory().unwrap();
            let data = tempfile::tempdir().unwrap();
            let made = instance(&core, "Pack");
            let dirs =
                ensure_instance_dirs(&core, data.path(), &PerInstance, made.instance_id, &[])
                    .unwrap()
                    .unwrap();
            let stored = dirs.root.effective.unwrap();
            assert!(stored.join("mods").is_dir());
            fs::remove_dir_all(stored.join("mods")).unwrap();
            core.set_instance_path_override(
                made.instance_id,
                INSTANCE_ROOT_SLOT,
                &data.path().join("elsewhere").display().to_string(),
            )
            .unwrap();

            let dirs =
                ensure_instance_dirs(&core, data.path(), &PerInstance, made.instance_id, &[])
                    .unwrap()
                    .unwrap();

            assert_eq!(dirs.root.effective, Some(data.path().join("elsewhere")));
            assert_eq!(dirs.root.detected, Some(stored.clone()));
            assert!(!stored.join("mods").exists());
        }

        #[test]
        fn backfill_reports_a_failing_instance_and_still_serves_the_others() {
            let core = Core::open_in_memory().unwrap();
            let data = tempfile::tempdir().unwrap();
            let broken = instance(&core, "Broken");
            let fine = instance(&core, "Fine");
            let file = data.path().join("a-file");
            fs::write(&file, b"x").unwrap();
            core.set_instance_root_path(
                broken.instance_id,
                &file.join("inside").display().to_string(),
            )
            .unwrap();

            let failures = backfill(&core, &registry(), data.path()).unwrap();

            assert_eq!(failures.len(), 1);
            assert_eq!(failures[0].instance_id, broken.instance_id);
            assert!(stored_instance_root(&core, fine.instance_id)
                .unwrap()
                .is_some());
        }

        #[test]
        fn setting_a_root_creates_the_layout_stores_it_and_journals_once() {
            let core = Core::open_in_memory().unwrap();
            let data = tempfile::tempdir().unwrap();
            let made = instance(&core, "Pack");
            let target = data.path().join("deep").join("pack");
            let before = core.event_count().unwrap();

            set_instance_path(
                &core,
                &registry(),
                data.path(),
                made.instance_id,
                INSTANCE_ROOT_SLOT,
                &format!("  {}  ", target.display()),
            )
            .unwrap();

            assert!(target.join("mods").is_dir() && target.join("config").is_dir());
            assert_eq!(core.event_count().unwrap(), before + 1);
            assert_eq!(
                effective_instance_root(&core, made.instance_id),
                Some(target)
            );
        }

        #[test]
        fn a_root_that_cannot_be_created_stores_nothing_and_leaves_nothing() {
            let core = Core::open_in_memory().unwrap();
            let data = tempfile::tempdir().unwrap();
            let made = instance(&core, "Pack");
            let file = data.path().join("a-file");
            fs::write(&file, b"x").unwrap();
            let before = core.event_count().unwrap();

            let result = set_instance_path(
                &core,
                &registry(),
                data.path(),
                made.instance_id,
                INSTANCE_ROOT_SLOT,
                &file.join("inside").display().to_string(),
            );

            assert!(result.is_err());
            assert_eq!(
                core.instance_path_override(made.instance_id, INSTANCE_ROOT_SLOT)
                    .unwrap(),
                None
            );
            assert_eq!(core.event_count().unwrap(), before);
            assert!(file.is_file());
        }

        #[test]
        fn a_failure_in_a_sub_folder_trashes_what_was_created_and_keeps_existing_folders() {
            let core = Core::open_in_memory().unwrap();
            let data = tempfile::tempdir().unwrap();
            let made = instance(&core, "Pack");
            let target = data.path().join("fresh");
            fs::create_dir_all(&target).unwrap();
            fs::write(target.join("config"), b"a file where a folder must go").unwrap();

            let result = set_instance_path(
                &core,
                &registry(),
                data.path(),
                made.instance_id,
                INSTANCE_ROOT_SLOT,
                &target.display().to_string(),
            );

            assert!(result.is_err());
            assert!(target.is_dir(), "a folder that already existed stays");
            assert!(
                !target.join("mods").exists(),
                "the new sub-folder is undone"
            );
            assert_eq!(
                core.instance_path_override(made.instance_id, INSTANCE_ROOT_SLOT)
                    .unwrap(),
                None
            );
        }

        #[test]
        fn an_unknown_instance_or_an_empty_path_is_refused_and_clearing_is_journaled() {
            let core = Core::open_in_memory().unwrap();
            let data = tempfile::tempdir().unwrap();
            let made = instance(&core, "Pack");
            let before = core.event_count().unwrap();

            let err = set_instance_path(&core, &registry(), data.path(), 999, "mods_dir", "/x")
                .unwrap_err();
            assert_eq!(err.to_string(), "instance 999 introuvable");
            assert!(clear_instance_path(&core, 999, "mods_dir").is_err());
            let err = set_instance_path(
                &core,
                &registry(),
                data.path(),
                made.instance_id,
                "mods_dir",
                " ",
            )
            .unwrap_err();
            assert_eq!(err.to_string(), "Le chemin ne peut pas être vide.");
            assert_eq!(core.event_count().unwrap(), before);

            set_instance_path(
                &core,
                &registry(),
                data.path(),
                made.instance_id,
                "mods_dir",
                "/x",
            )
            .unwrap();
            clear_instance_path(&core, made.instance_id, "mods_dir").unwrap();
            assert_eq!(core.event_count().unwrap(), before + 2);
        }
    }

    /// With a relative data root the instance folder is still allocated,
    /// created and stored (`instance.root_path`) as a full path (D2).
    #[test]
    fn a_relative_data_root_stores_an_absolute_instance_root() {
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let core = Core::open_in_memory().unwrap();
        let data = PathBuf::from(format!("modlab-d0-rel-inst-{}", std::process::id()));
        let _cleanup = Cleanup(data.clone());
        let policy = InstanceRootPolicy::PerInstanceRoot {
            dir_name: "minecraft",
            subdirs: &["mods"],
        };
        let created = loadout::create_instance(&core, "minecraft", "Pack").unwrap();

        let root = ensure_instance_root(&core, &data, created.instance_id, policy)
            .unwrap()
            .unwrap();

        assert!(root.is_absolute(), "{root:?}");
        assert_eq!(
            root,
            crate::data_root::absolute(&data)
                .unwrap()
                .join("instances")
                .join("minecraft")
                .join(".pack")
        );
        let stored = stored_instance_root(&core, created.instance_id)
            .unwrap()
            .unwrap();
        assert!(stored.is_absolute(), "{stored:?}");
        assert_eq!(stored, root);
        assert!(root.join("mods").is_dir());
    }

    const POLICY: InstanceRootPolicy = InstanceRootPolicy::PerInstanceRoot {
        dir_name: "minecraft",
        subdirs: &["mods"],
    };

    fn count(core: &Core, table: &str) -> i64 {
        core.db
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    #[test]
    fn create_instance_writes_row_folder_branch_and_journal_together() {
        let core = Core::open_in_memory().unwrap();
        let data = tempfile::tempdir().unwrap();
        let folder = InstanceFolder {
            data_root: data.path(),
            policy: POLICY,
        };

        let (created, ()) =
            create_instance(&core, Some(folder), "minecraft", " Pack ", |_, _| Ok(())).unwrap();

        assert_eq!(created.instance_name, "Pack");
        assert_eq!(created.name, loadout::BASE_BRANCH_NAME);
        let root = stored_instance_root(&core, created.instance_id)
            .unwrap()
            .unwrap();
        assert!(root.join("mods").is_dir());
        assert_eq!(count(&core, "loadout"), 1);
        assert_eq!(count(&core, "event"), 1);
        // A name already taken is refused before any folder is made.
        let again = create_instance(&core, Some(folder), "minecraft", "pack", |_, _| Ok(()));
        assert!(again.is_err());
        assert_eq!(count(&core, "instance"), 1);
        assert_eq!(fs::read_dir(root.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn a_failed_folder_creation_leaves_nothing_in_the_database() {
        let core = Core::open_in_memory().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let data_root = scratch.path().join("not-a-folder");
        fs::write(&data_root, b"a file where the data root should be").unwrap();
        let folder = InstanceFolder {
            data_root: &data_root,
            policy: POLICY,
        };

        let result = create_instance(&core, Some(folder), "minecraft", "Pack", |_, _| Ok(()));

        assert!(result.is_err());
        assert!(loadout::list(&core).unwrap().is_empty());
        assert_eq!(count(&core, "instance"), 0);
        assert_eq!(count(&core, "loadout"), 0);
        assert_eq!(count(&core, "event"), 0);
        assert_eq!(
            fs::read(&data_root).unwrap(),
            b"a file where the data root should be"
        );
    }

    #[test]
    fn a_failure_in_the_middle_of_an_import_rolls_back_and_trashes_the_folder() {
        let core = Core::open_in_memory().unwrap();
        let data = tempfile::tempdir().unwrap();
        let folder = InstanceFolder {
            data_root: data.path(),
            policy: POLICY,
        };
        let entries = [
            loadout::ImportEntry {
                name: "A".into(),
                source_path: data.path().join("a.jar"),
                enabled: true,
                version: None,
            },
            loadout::ImportEntry {
                name: "B".into(),
                source_path: data.path().join("b.jar"),
                enabled: false,
                version: None,
            },
        ];

        let result: Result<(loadout::Loadout, ())> =
            create_instance(&core, Some(folder), "minecraft", "Pack", |core, created| {
                loadout::import_mods(core, created.id, &entries)?;
                Err(CoreError::Message("boom after the mods".to_string()))
            });

        assert!(result.is_err());
        for table in ["instance", "loadout", "loadout_entry", "mod_", "event"] {
            assert_eq!(count(&core, table), 0, "{table}");
        }
        let parent = instances_parent(data.path(), "minecraft");
        let left = fs::read_dir(&parent).map_or(0, Iterator::count);
        assert_eq!(left, 0, "the folder it made left {parent:?}");
        // The name is free again.
        assert!(loadout::create_instance(&core, "minecraft", "Pack").is_ok());
    }
}
