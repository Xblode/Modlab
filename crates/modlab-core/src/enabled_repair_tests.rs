//! The one-time flag repair, with two made-up games: `live` (installed files
//! are live: `x.on` is active, `x.off` is switched off) and `plain` (the
//! default contract: the flag is all there is).

use super::*;
use crate::download::{self, attach_to_loadout, capture_unmerged_with_origin};
use crate::game_adapter::{
    ConfigLocation, GameAdapter, GameCapabilities, GameInstall, LocationQuery, ModsLocation,
    PathSlot,
};
use std::fs;
use std::path::PathBuf;

/// `live` answers like Minecraft; `plain` keeps the default contract except
/// that it claims every file is live, to prove the flag is not touched.
struct Fake {
    id: &'static str,
    live_game: bool,
}

impl GameAdapter for Fake {
    fn id(&self) -> &'static str {
        self.id
    }
    fn capabilities(&self) -> GameCapabilities {
        GameCapabilities {
            short_name: "F",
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
    fn mods_location(&self, _q: &LocationQuery<'_>) -> ModsLocation {
        unreachable!()
    }
    fn config_location(&self, _q: &LocationQuery<'_>) -> ConfigLocation {
        unreachable!()
    }
    fn enabled_once_installed(&self) -> bool {
        self.live_game
    }
    fn live_on_disk(&self, _d: &Path, _m: i64, source: &Path) -> Option<bool> {
        let name = source.to_string_lossy();
        if !self.live_game {
            return Some(true);
        }
        if name.ends_with(".on") {
            source.is_file().then_some(true)
        } else {
            name.ends_with(".off").then_some(false)
        }
    }
}

static LIVE: Fake = Fake {
    id: "live",
    live_game: true,
};
static PLAIN: Fake = Fake {
    id: "plain",
    live_game: false,
};

fn registry() -> AdapterRegistry {
    AdapterRegistry::new(vec![&LIVE, &PLAIN])
}

/// An installed line (flag off, as every line is born) whose file is `file_name`.
fn installed(core: &Core, root: &Path, lo: i64, file_name: &str) -> i64 {
    let archive = root.join("downloads").join(format!("{file_name}.zip"));
    fs::create_dir_all(archive.parent().unwrap()).unwrap();
    fs::write(&archive, b"a").unwrap();
    let id = capture_unmerged_with_origin(
        core,
        &format!("https://example.test/{file_name}"),
        &format!("{file_name}.zip"),
        &archive,
        None,
        None,
    )
    .unwrap()
    .id();
    let mod_id = attach_to_loadout(core, id, lo, None).unwrap();
    let file: PathBuf = root.join("mods").join(file_name);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, b"x").unwrap();
    download::mark_installed(core, mod_id, &file).unwrap();
    mod_id
}

fn flag(core: &Core, lo: i64, mod_id: i64) -> bool {
    loadout::entries(core, lo)
        .unwrap()
        .into_iter()
        .find(|r| r.mod_id == mod_id)
        .unwrap()
        .enabled
}

#[test]
fn a_live_file_gets_its_flag_back_a_switched_off_one_and_another_game_do_not() {
    let core = Core::open_in_memory().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let lo = loadout::create(&core, "live", "Main").unwrap().id;
    let live = installed(&core, dir.path(), lo, "a.on");
    let off = installed(&core, dir.path(), lo, "b.off");
    let side = loadout::create_branch(&core, lo, "Side").unwrap().id;
    let other = loadout::create(&core, "plain", "Sky").unwrap().id;
    let plain = installed(&core, dir.path(), other, "c.on");

    let report = repair_enabled_flags(&core, &registry(), dir.path()).unwrap();

    assert_eq!(report.repaired, 2, "the line in each of the two branches");
    assert!(flag(&core, lo, live) && flag(&core, side, live));
    assert!(!flag(&core, lo, off), "a jar off on disk stays off");
    assert!(
        !flag(&core, other, plain),
        "a game without the notion is unchanged"
    );
}

#[test]
fn it_runs_once_and_a_later_start_changes_nothing() {
    let core = Core::open_in_memory().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let lo = loadout::create(&core, "live", "Main").unwrap().id;
    let first = installed(&core, dir.path(), lo, "a.on");
    assert_eq!(
        repair_enabled_flags(&core, &registry(), dir.path())
            .unwrap()
            .repaired,
        1
    );

    // Switched off on purpose afterwards, then a second start.
    loadout::set_enabled(&core, lo, first, false).unwrap();
    let second = repair_enabled_flags(&core, &registry(), dir.path()).unwrap();

    assert!(second.already_done);
    assert_eq!(second.repaired, 0);
    assert!(!flag(&core, lo, first));
}

#[test]
fn a_safety_copy_of_the_database_is_taken_before_the_first_write() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("modlab.db");
    let core = Core::open(&db).unwrap();
    let lo = loadout::create(&core, "live", "Main").unwrap().id;
    let mod_id = installed(&core, dir.path(), lo, "a.on");

    repair_enabled_flags(&core, &registry(), dir.path()).unwrap();

    let backup = dir.path().join("modlab.db.before-enabled-repair.bak");
    assert!(backup.is_file());
    let copy = rusqlite::Connection::open(&backup).unwrap();
    let was: bool = copy
        .query_row(
            "SELECT enabled FROM loadout_entry WHERE mod_id = ?1",
            [mod_id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!was, "the copy holds the state before the repair");
    assert!(flag(&core, lo, mod_id));
}
