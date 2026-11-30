//! `sync_branch_files` on a scratch data root and an in-memory database. A
//! made-up game stands in for the adapters: its files are `x.on` / `x.off`,
//! and a file whose name holds "locked" refuses to be renamed, like a jar a
//! running game holds open. The real adapters are tested in their own crates.

use super::*;
use crate::adapter_registry::AdapterRegistry;
use crate::download::{self, attach_to_loadout, capture_unmerged_with_origin};
use crate::game_adapter::{
    ConfigLocation, EnabledChange, GameAdapter, GameCapabilities, GameInstall, LocationQuery,
    ModsLocation, PathSlot,
};
use std::fs;
use std::path::PathBuf;

struct Switcher;

impl GameAdapter for Switcher {
    fn id(&self) -> &'static str {
        "switcher"
    }
    fn capabilities(&self) -> GameCapabilities {
        GameCapabilities {
            short_name: "S",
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
        unreachable!("not used")
    }
    fn config_location(&self, _query: &LocationQuery<'_>) -> ConfigLocation {
        unreachable!("not used")
    }
    fn set_enabled_files(
        &self,
        _data_root: &Path,
        _mod_id: i64,
        source: &Path,
        enabled: bool,
    ) -> std::result::Result<Option<EnabledChange>, String> {
        let name = source.to_string_lossy().to_string();
        let (from, to) = match (enabled, name.strip_suffix(".on"), name.strip_suffix(".off")) {
            (false, Some(stem), _) => (name.clone(), format!("{stem}.off")),
            (true, _, Some(stem)) => (name.clone(), format!("{stem}.on")),
            _ => return Ok(None),
        };
        if name.contains("locked") {
            return Err("le fichier est utilisé par un autre processus".to_string());
        }
        fs::rename(&from, &to).map_err(|e| e.to_string())?;
        Ok(Some(EnabledChange {
            source: PathBuf::from(&to),
            renames: vec![(PathBuf::from(from), PathBuf::from(to))],
        }))
    }
}

static SWITCHER: Switcher = Switcher;

struct Env {
    core: Core,
    data: tempfile::TempDir,
    registry: AdapterRegistry,
}

fn env() -> Env {
    Env {
        core: Core::open_in_memory().unwrap(),
        data: tempfile::tempdir().unwrap(),
        registry: AdapterRegistry::new(vec![&SWITCHER]),
    }
}

impl Env {
    fn mods_dir(&self) -> PathBuf {
        self.data.path().join("instances").join("mods")
    }

    /// An installed mod in `loadout_id`, its live file `<name>.on`, flag as given.
    fn installed(&self, loadout_id: i64, name: &str, enabled: bool) -> (i64, PathBuf) {
        let archive = self
            .data
            .path()
            .join("downloads")
            .join(format!("{name}.zip"));
        fs::create_dir_all(archive.parent().unwrap()).unwrap();
        fs::write(&archive, b"archive").unwrap();
        let download = capture_unmerged_with_origin(
            &self.core,
            &format!("https://example.test/{name}"),
            &format!("{name}.zip"),
            &archive,
            None,
            None,
        )
        .unwrap()
        .id();
        let mod_id = attach_to_loadout(&self.core, download, loadout_id, None).unwrap();
        let file = self.mods_dir().join(format!("{name}.on"));
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"placed").unwrap();
        download::mark_installed(&self.core, mod_id, &file).unwrap();
        loadout::set_enabled(&self.core, loadout_id, mod_id, enabled).unwrap();
        (mod_id, file)
    }

    fn sync(&self, loadout_id: i64) -> BranchSync {
        sync_branch_files(&self.core, &self.registry, self.data.path(), loadout_id).unwrap()
    }

    fn row(&self, loadout_id: i64, mod_id: i64) -> Option<LoadoutEntryRow> {
        loadout::entries(&self.core, loadout_id)
            .unwrap()
            .into_iter()
            .find(|row| row.mod_id == mod_id)
    }

    fn source_of(&self, mod_id: i64) -> PathBuf {
        // Any branch of the instance lists it; read through the first that does.
        loadout::list(&self.core)
            .unwrap()
            .iter()
            .find_map(|branch| self.row(branch.id, mod_id))
            .unwrap()
            .source_path
    }
}

fn on(env: &Env, name: &str) -> PathBuf {
    env.mods_dir().join(format!("{name}.on"))
}

fn off(env: &Env, name: &str) -> PathBuf {
    env.mods_dir().join(format!("{name}.off"))
}

/// A mod the branch lists enabled stays on; a mod it lists disabled goes off;
/// a mod only another branch lists goes off. Nothing else moves, no flag
/// changes.
#[test]
fn the_folder_follows_the_branch_and_nothing_else_moves() {
    let env = env();
    let main = loadout::create(&env.core, "switcher", "Main").unwrap().id;
    let (kept, _) = env.installed(main, "kept", true);
    let (muted, _) = env.installed(main, "muted", false);
    let (elsewhere, _) = env.installed(main, "elsewhere", true);
    let side = loadout::create_branch(&env.core, main, "Side").unwrap().id;
    // `elsewhere` leaves Main's list; Side still lists it.
    env.core.delete_loadout_entry(main, elsewhere).unwrap();
    let stray = env.mods_dir().join("hand-made.txt");
    fs::write(&stray, b"not a mod of ModLab").unwrap();
    let flags_before = (
        env.row(main, kept).unwrap().enabled,
        env.row(main, muted).unwrap().enabled,
        env.row(side, elsewhere).unwrap().enabled,
    );

    let report = env.sync(main);

    assert!(report.is_clean(), "{report:?}");
    assert_eq!(report.changed, 2);
    assert!(on(&env, "kept").is_file(), "listed enabled: on");
    assert!(off(&env, "muted").is_file() && !on(&env, "muted").exists());
    assert!(off(&env, "elsewhere").is_file() && !on(&env, "elsewhere").exists());
    assert_eq!(env.source_of(muted), off(&env, "muted"));
    assert_eq!(env.source_of(elsewhere), off(&env, "elsewhere"));
    assert_eq!(fs::read(&stray).unwrap(), b"not a mod of ModLab");
    assert_eq!(
        flags_before,
        (
            env.row(main, kept).unwrap().enabled,
            env.row(main, muted).unwrap().enabled,
            env.row(side, elsewhere).unwrap().enabled,
        ),
        "the flags are never written"
    );
    assert!(
        fs::read_dir(env.data.path().join("downloads"))
            .unwrap()
            .count()
            == 3,
        "the archives stay where they are"
    );

    // Running it again changes nothing.
    assert_eq!(env.sync(main), BranchSync::default());
}

/// Going to the other branch switches the same files the other way: the mod
/// that branch lists comes back on, the one it does not list goes off.
#[test]
fn switching_branch_switches_the_files_back() {
    let env = env();
    let main = loadout::create(&env.core, "switcher", "Main").unwrap().id;
    let (shared, _) = env.installed(main, "shared", true);
    let (only_side, _) = env.installed(main, "only-side", true);
    let side = loadout::create_branch(&env.core, main, "Side").unwrap().id;
    env.core.delete_loadout_entry(main, only_side).unwrap();

    env.sync(main);
    assert!(on(&env, "shared").is_file() && off(&env, "only-side").is_file());

    let report = env.sync(side);

    assert!(report.is_clean(), "{report:?}");
    assert_eq!(report.changed, 1);
    assert!(on(&env, "shared").is_file());
    assert!(on(&env, "only-side").is_file() && !off(&env, "only-side").exists());
    assert_eq!(env.source_of(only_side), on(&env, "only-side"));
    assert_eq!(env.source_of(shared), on(&env, "shared"));
}

/// A file that cannot be changed is reported by name and does not stop the
/// other mods; its row and file stay as they were.
#[test]
fn a_locked_file_is_reported_and_the_others_are_still_done() {
    let env = env();
    let main = loadout::create(&env.core, "switcher", "Main").unwrap().id;
    let (locked, _) = env.installed(main, "locked-mod", false);
    let (free, _) = env.installed(main, "free", false);

    let report = env.sync(main);

    assert!(!report.is_clean());
    assert_eq!(report.changed, 1);
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].mod_id, locked);
    assert_eq!(report.failed[0].name, env.row(main, locked).unwrap().name);
    assert!(report.failed[0].reason.contains("utilisé"));
    assert!(on(&env, "locked-mod").is_file());
    assert_eq!(env.source_of(locked), on(&env, "locked-mod"));
    assert!(off(&env, "free").is_file());
    assert_eq!(env.source_of(free), off(&env, "free"));
}

/// An archived line has no installed file: its `source_path` is the archive,
/// which is never renamed. A mod of another instance is not this instance's.
#[test]
fn archived_lines_and_other_instances_are_left_alone() {
    let env = env();
    let main = loadout::create(&env.core, "switcher", "Main").unwrap().id;
    let other = loadout::create(&env.core, "switcher", "Other").unwrap().id;
    let (foreign, _) = env.installed(other, "foreign", true);
    let archive = env.data.path().join("downloads").join("waiting.on");
    fs::create_dir_all(archive.parent().unwrap()).unwrap();
    fs::write(&archive, b"archive").unwrap();
    let download = capture_unmerged_with_origin(
        &env.core,
        "https://example.test/waiting",
        "waiting.on",
        &archive,
        None,
        None,
    )
    .unwrap()
    .id();
    attach_to_loadout(&env.core, download, main, None).unwrap();

    let report = env.sync(main);

    assert_eq!(report, BranchSync::default());
    assert!(archive.is_file(), "the archive keeps its name");
    assert!(on(&env, "foreign").is_file());
    assert_eq!(env.source_of(foreign), on(&env, "foreign"));
}

#[test]
fn an_unknown_branch_is_refused() {
    let env = env();
    let err = sync_branch_files(&env.core, &env.registry, env.data.path(), 999).unwrap_err();
    assert!(err.to_string().contains("introuvable"));
}
