//! « Déplacer l'instance » on temporary folders and a real database file,
//! never on real data. A second disk is stood in for by `TransferOps`: its
//! `rename` refuses (`CrossesDevices`) the way a rename between two disks does.

use super::*;
use crate::game_adapter::{
    ConfigLocation, GameAdapter, GameCapabilities, GameInstall, LocationQuery, ModsLocation,
    PathSlot,
};
use crate::instance_root::ensure_instance_root;
use crate::trash::{RecycleError, Refusal};
use crate::{archives, files, store};
use std::cell::{Cell, RefCell};
use std::io;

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
            _ => None,
        }
    }
}

struct Shared;

impl GameAdapter for Shared {
    fn id(&self) -> &'static str {
        "shared"
    }
    fn capabilities(&self) -> GameCapabilities {
        PerInstance.capabilities()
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
}

fn registry() -> AdapterRegistry {
    AdapterRegistry::new(vec![&PerInstance, &Shared])
}

struct Fx {
    tmp: tempfile::TempDir,
    data: PathBuf,
    core: Core,
    instance_id: i64,
    root: PathBuf,
    download: PathBuf,
    dest: PathBuf,
}

impl Fx {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let core = crate::open_at(&data).unwrap();
        let made = loadout::create_instance(&core, "perinstance", "Pack").unwrap();
        let root = ensure_instance_root(
            &core,
            &data,
            made.instance_id,
            PerInstance.instance_root_policy(),
        )
        .unwrap()
        .unwrap();
        fs::create_dir_all(data.join("downloads")).unwrap();
        let download = data.join("downloads").join("a.jar");
        fs::write(&download, b"jar bytes").unwrap();
        // One jar hard-linked to its download, like a Minecraft placement.
        fs::hard_link(&download, root.join("mods").join("a.jar")).unwrap();
        fs::write(root.join("config").join("x.txt"), b"config").unwrap();
        fs::create_dir_all(root.join("saves").join("world")).unwrap();
        fs::write(root.join("saves").join("world").join("level.dat"), b"level").unwrap();
        fs::create_dir_all(root.join("empty-dir")).unwrap();

        let jar = root
            .join("mods")
            .join("a.jar")
            .to_string_lossy()
            .into_owned();
        core.db
            .execute(
                "INSERT INTO mod_ (name, source_path, archive_path) VALUES ('a', ?1, ?2)",
                (&jar, download.to_string_lossy().as_ref()),
            )
            .unwrap();
        core.set_instance_path_override(
            made.instance_id,
            "mods_dir",
            &root.join("mods").to_string_lossy(),
        )
        .unwrap();
        // The register of a placed mod, as Minecraft writes it.
        fs::create_dir_all(data.join("placed")).unwrap();
        fs::write(
            data.join("placed").join("mod-1.txt"),
            format!("{jar}\n{}", root.join("config").join("x.txt").display()),
        )
        .unwrap();
        core.log_event("earlier", &format!(r#"{{"path":{jar:?}}}"#))
            .unwrap();
        // The base was repaired at start-up (the move refuses a base that was not).
        core.log_event(crate::path_repair::MARKER, "{}").unwrap();
        let dest = tmp.path().join("elsewhere").join("pack");
        Self {
            tmp,
            data,
            core,
            instance_id: made.instance_id,
            root,
            download,
            dest,
        }
    }

    fn dest_str(&self) -> String {
        self.dest.to_string_lossy().into_owned()
    }

    fn plan(&self, ops: &TransferOps<'_>) -> MovePlan {
        plan_instance_move(
            &self.core,
            &registry(),
            &self.data,
            self.instance_id,
            &self.dest_str(),
            ops,
        )
        .unwrap()
    }

    fn run(&self, ops: &TransferOps<'_>) -> Result<MoveOutcome> {
        move_instance(
            &self.core,
            &registry(),
            &self.data,
            self.instance_id,
            &self.dest_str(),
            ops,
            None,
        )
    }

    /// Everything the move may change, as text, plus the journal.
    fn state(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (table, column) in [
            ("mod_", "source_path"),
            ("mod_", "archive_path"),
            ("instance", "root_path"),
            ("instance_path_override", "path"),
            ("archive", "path"),
            ("archive", "path_key"),
        ] {
            let mut stmt = self
                .core
                .db
                .prepare(&format!("SELECT {column} FROM {table} ORDER BY rowid"))
                .unwrap();
            let rows = stmt
                .query_map([], |row| row.get::<_, Option<String>>(0))
                .unwrap()
                .map(|row| format!("{table}.{column}={:?}", row.unwrap()))
                .collect::<Vec<_>>();
            out.extend(rows);
        }
        out.push(format!("events={}", self.core.event_count().unwrap()));
        out.push(format!(
            "register={}",
            fs::read_to_string(self.data.join("placed").join("mod-1.txt")).unwrap()
        ));
        out
    }

    fn files_under(dir: &Path) -> Vec<String> {
        fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                if path.is_dir() {
                    out.push(format!("{rel}/"));
                    walk(base, &path, out);
                } else {
                    out.push(format!("{rel}={}", fs::read_to_string(&path).unwrap()));
                }
            }
        }
        let mut out = Vec::new();
        walk(dir, dir, &mut out);
        out.sort();
        out
    }
}

/// The jar and its download are one file: a write through one shows in the other.
fn linked(a: &Path, b: &Path) -> bool {
    use std::io::Write;
    let before = fs::read(a).unwrap();
    let mut file = fs::OpenOptions::new().append(true).open(a).unwrap();
    file.write_all(b"+probe").unwrap();
    drop(file);
    let shows = fs::read(b).unwrap().ends_with(b"+probe");
    fs::write(a, before).unwrap();
    shows
}

/// Real behaviour, except that a rename of a whole folder from `from_prefix`
/// into `to_prefix` crosses disks (the staging folder next to it does not).
fn other_disk<'a>(from: &'a Path, to: &'a Path) -> TransferOps<'a> {
    let mut ops = TransferOps::system();
    ops.rename = Box::new(move |a, b| {
        if a == from && b == to {
            Err(io::Error::from(io::ErrorKind::CrossesDevices))
        } else {
            fs::rename(a, b)
        }
    });
    ops.same_volume = Box::new(|_, _| false);
    ops.link_count = Box::new(|path| {
        // Windows has no stable link count: the one linked jar is named.
        Some(if path.file_name().is_some_and(|n| n == "a.jar") {
            2
        } else {
            1
        })
    });
    ops
}

fn same_disk() -> TransferOps<'static> {
    let mut ops = TransferOps::system();
    ops.same_volume = Box::new(|_, _| true);
    ops.link_count = Box::new(|path| {
        Some(if path.file_name().is_some_and(|n| n == "a.jar") {
            2
        } else {
            1
        })
    });
    ops
}

fn in_trash(data: &Path, needle: &str) -> bool {
    fs::read_dir(data.join("trash"))
        .map(|read| {
            read.flatten()
                .any(|entry| entry.file_name().to_string_lossy().contains(needle))
        })
        .unwrap_or(false)
}

// ---------------------------------------------------------------- dry run

#[test]
fn the_dry_run_reports_and_changes_nothing() {
    let fx = Fx::new();
    let tree_before = Fx::files_under(&fx.root);
    let state_before = fx.state();
    let ops = other_disk(&fx.root, &fx.dest);
    let mut with_room = ops;
    with_room.free_bytes = Box::new(|_| Some(1_000_000));

    let plan = fx.plan(&with_room);

    assert_eq!(plan.refusal, None);
    assert_eq!(plan.files, 3);
    assert_eq!(plan.bytes, 9 + 6 + 5);
    assert!(plan.dirs >= 4, "mods, config, saves, world, empty-dir");
    assert!(!plan.same_volume);
    assert_eq!(plan.free_bytes, Some(1_000_000));
    assert_eq!(plan.needed_bytes, 20);
    assert_eq!(plan.unlinked_files, 1, "the linked jar becomes a copy");
    assert_eq!(plan.unlinked_bytes, 9);
    assert!(plan.rows >= 3, "root_path, source_path, override, ...");
    assert_eq!(plan.register_lines, 2);

    assert_eq!(Fx::files_under(&fx.root), tree_before);
    assert_eq!(fx.state(), state_before);
    assert!(!fx.dest.exists() && !fx.dest.parent().unwrap().exists());
    assert!(!fx.data.join("trash").exists());
}

#[test]
fn on_one_disk_the_dry_run_needs_no_room_and_unlinks_nothing() {
    let fx = Fx::new();
    let mut ops = same_disk();
    ops.free_bytes = Box::new(|_| Some(0));
    let plan = fx.plan(&ops);
    assert_eq!(plan.refusal, None, "a rename takes no room");
    assert!(plan.same_volume);
    assert_eq!(plan.needed_bytes, 0);
    assert_eq!(plan.unlinked_files, 0);
}

// ------------------------------------------------------------ same disk

#[test]
fn on_one_disk_it_is_a_rename_and_the_links_survive() {
    let fx = Fx::new();
    let old = fx.root.clone();
    let linked_jar_before = fs::metadata(&fx.download).unwrap().len();
    let events_before = fx.core.event_count().unwrap();

    let out = fx.run(&same_disk()).unwrap();

    assert_eq!(out.how, Transfer::Renamed);
    assert!(!out.kept_old);
    assert!(!old.exists(), "renamed, not copied");
    assert!(fx.dest.join("config").join("x.txt").is_file());
    assert!(fx.dest.join("empty-dir").is_dir());
    assert!(
        linked(&fx.download, &fx.dest.join("mods").join("a.jar")),
        "the hard link survives a rename"
    );
    assert_eq!(fs::metadata(&fx.download).unwrap().len(), linked_jar_before);
    assert!(pending_old_folders(&fx.core, fx.instance_id)
        .unwrap()
        .is_empty());
    assert_eq!(fx.core.event_count().unwrap(), events_before + 1);
}

#[test]
fn the_database_the_overrides_and_the_registers_follow_the_new_folder() {
    let fx = Fx::new();
    let old = fx.root.clone();
    let new_jar = fx.dest.join("mods").join("a.jar");

    let out = fx.run(&same_disk()).unwrap();

    let source: String = fx
        .core
        .db
        .query_row("SELECT source_path FROM mod_", [], |r| r.get(0))
        .unwrap();
    assert_eq!(Path::new(&source), new_jar);
    let archive_path: String = fx
        .core
        .db
        .query_row("SELECT archive_path FROM mod_", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        Path::new(&archive_path),
        fx.download,
        "outside the folder: untouched"
    );
    let stored: String = fx
        .core
        .db
        .query_row("SELECT root_path FROM instance", [], |r| r.get(0))
        .unwrap();
    assert_eq!(Path::new(&stored), fx.dest);
    let slot: String = fx
        .core
        .db
        .query_row(
            "SELECT path FROM instance_path_override WHERE slot_id = 'mods_dir'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(Path::new(&slot), fx.dest.join("mods"));
    assert_eq!(
        crate::instance_root::effective_instance_root(&fx.core, fx.instance_id),
        Some(fx.dest.clone())
    );
    assert!(out.rows >= 3);
    assert_eq!(out.register_lines, 2);

    let register = fs::read_to_string(fx.data.join("placed").join("mod-1.txt")).unwrap();
    assert!(register
        .lines()
        .all(|line| Path::new(line).starts_with(&fx.dest)));
    let saved = fx.data.join("placed").join("mod-1.txt.before-move-1.bak");
    assert!(
        fs::read_to_string(saved)
            .unwrap()
            .contains(&*old.to_string_lossy()),
        "the register was copied before it was written"
    );
    let db_copy = out.db_backup.expect("a database file gets a safety copy");
    assert!(db_copy.is_file());
    assert!(db_copy
        .file_name()
        .unwrap()
        .to_string_lossy()
        .ends_with(".before-move-1.bak"));

    // The journal: one new event, the old ones as they were.
    let (from, to, mode): (String, String, String) = {
        let payload: String = fx
            .core
            .db
            .query_row("SELECT payload FROM event WHERE kind = ?1", [MOVED], |r| {
                r.get(0)
            })
            .unwrap();
        let json: serde_json::Value = serde_json::from_str(&payload).unwrap();
        (
            json["from"].as_str().unwrap().to_string(),
            json["to"].as_str().unwrap().to_string(),
            json["mode"].as_str().unwrap().to_string(),
        )
    };
    assert_eq!(Path::new(&from), old);
    assert_eq!(Path::new(&to), fx.dest);
    assert_eq!(mode, "rename");
    let earlier: String = fx
        .core
        .db
        .query_row(
            "SELECT payload FROM event WHERE kind = 'earlier'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(earlier.contains("mods"), "history is never rewritten");
    assert!(earlier.contains(&old.to_string_lossy().replace('\\', "\\\\")));
}

#[test]
fn an_empty_destination_folder_is_accepted() {
    let fx = Fx::new();
    fs::create_dir_all(&fx.dest).unwrap();
    fx.run(&same_disk()).unwrap();
    assert!(fx.dest.join("config").join("x.txt").is_file());
}

// ------------------------------------------------------------ other disk

#[test]
fn on_another_disk_it_is_a_checked_copy_and_the_old_folder_stays() {
    let fx = Fx::new();
    let old = fx.root.clone();
    let old_tree = Fx::files_under(&old);
    let ops = other_disk(&old, &fx.dest);

    let out = fx.run(&ops).unwrap();

    assert_eq!(out.how, Transfer::Copied);
    assert!(out.kept_old);
    assert_eq!(
        Fx::files_under(&old),
        old_tree,
        "the old folder is untouched"
    );
    assert_eq!(Fx::files_under(&fx.dest), old_tree, "the copy is complete");
    assert!(
        !linked(&fx.download, &fx.dest.join("mods").join("a.jar")),
        "the copied jar is a file of its own"
    );
    assert!(
        linked(&fx.download, &old.join("mods").join("a.jar")),
        "the old jar keeps its link"
    );
    assert_eq!(
        crate::instance_root::effective_instance_root(&fx.core, fx.instance_id),
        Some(fx.dest.clone())
    );
    assert_eq!(
        pending_old_folders(&fx.core, fx.instance_id).unwrap(),
        vec![old.clone()]
    );
    assert!(
        fs::read_dir(fx.dest.parent().unwrap())
            .unwrap()
            .flatten()
            .all(|e| !e.file_name().to_string_lossy().contains("modlab-moving")),
        "no staging folder left"
    );
}

#[test]
fn progress_reaches_the_total() {
    let fx = Fx::new();
    let old = fx.root.clone();
    let ops = other_disk(&old, &fx.dest);
    let last = Cell::new((0, 0));
    let report = |done: u64, total: u64| last.set((done, total));
    move_instance(
        &fx.core,
        &registry(),
        &fx.data,
        fx.instance_id,
        &fx.dest_str(),
        &ops,
        Some(&report),
    )
    .unwrap();
    let (done, total) = last.get();
    assert!(total > 0);
    assert_eq!(done, total);
}

// -------------------------------------------------------------- failures

fn assert_untouched(fx: &Fx, tree: &[String], state: &[String]) {
    assert_eq!(Fx::files_under(&fx.root), tree, "the old folder is intact");
    assert_eq!(
        fx.state(),
        state,
        "the database and the registers are intact"
    );
    assert!(!fx.dest.exists(), "nothing stays at the destination");
    assert!(
        crate::instance_root::effective_instance_root(&fx.core, fx.instance_id)
            == Some(fx.root.clone())
    );
}

#[test]
fn a_failed_copy_leaves_everything_and_keeps_the_partial_in_the_trash() {
    let fx = Fx::new();
    let (tree, state) = (Fx::files_under(&fx.root), fx.state());
    let old = fx.root.clone();
    let mut ops = other_disk(&old, &fx.dest);
    let calls = Cell::new(0);
    ops.copy_file = Box::new(move |from, to, on| {
        calls.set(calls.get() + 1);
        if calls.get() == 2 {
            Err(io::Error::other("disk full"))
        } else {
            files::copy_file_with_progress(from, to, on)
        }
    });

    let err = fx.run(&ops).unwrap_err().to_string();

    assert!(err.contains("disk full"), "{err}");
    assert!(err.contains("corbeille"), "{err}");
    assert_untouched(&fx, &tree, &state);
    assert!(
        in_trash(&fx.data, "modlab-moving"),
        "the partial copy is kept, not deleted"
    );
}

#[test]
fn a_failed_verification_leaves_everything_and_keeps_the_copy_in_the_trash() {
    let fx = Fx::new();
    let (tree, state) = (Fx::files_under(&fx.root), fx.state());
    let old = fx.root.clone();
    let mut ops = other_disk(&old, &fx.dest);
    ops.hash_file = Box::new(|path| {
        // The copy of one file reads differently.
        if path.to_string_lossy().contains("modlab-moving") && path.ends_with("x.txt") {
            Ok("different".into())
        } else {
            store::hash_file(path)
        }
    });

    let err = fx.run(&ops).unwrap_err().to_string();

    assert!(err.contains("vérification"), "{err}");
    assert_untouched(&fx, &tree, &state);
    assert!(in_trash(&fx.data, "modlab-moving"));
}

#[test]
fn a_copy_that_changes_size_fails_the_verification() {
    let fx = Fx::new();
    let (tree, state) = (Fx::files_under(&fx.root), fx.state());
    let old = fx.root.clone();
    let mut ops = other_disk(&old, &fx.dest);
    ops.copy_file = Box::new(|from, to, on| {
        let n = files::copy_file_with_progress(from, to, on)?;
        if to.ends_with("level.dat") {
            fs::write(to, b"longer than before")?;
        }
        Ok(n)
    });
    let err = fx.run(&ops).unwrap_err().to_string();
    assert!(err.contains("taille"), "{err}");
    assert_untouched(&fx, &tree, &state);
}

#[test]
fn a_failed_database_step_after_a_copy_leaves_the_old_folder_and_the_base() {
    let fx = Fx::new();
    let (tree, state) = (Fx::files_under(&fx.root), fx.state());
    let old = fx.root.clone();
    let mut ops = other_disk(&old, &fx.dest);
    ops.before_commit = Box::new(|| Err(say("base en panne")));

    let err = fx.run(&ops).unwrap_err().to_string();

    assert!(err.contains("base en panne"), "{err}");
    assert_untouched(&fx, &tree, &state);
    assert!(
        fx.data.join("trash").is_dir(),
        "the copy went to the trash, it was not deleted"
    );
}

#[test]
fn a_failed_database_step_after_a_rename_puts_the_folder_back() {
    let fx = Fx::new();
    let (tree, state) = (Fx::files_under(&fx.root), fx.state());
    let mut ops = same_disk();
    ops.before_commit = Box::new(|| Err(say("base en panne")));

    let err = fx.run(&ops).unwrap_err().to_string();

    assert!(err.contains("base en panne"), "{err}");
    assert_untouched(&fx, &tree, &state);
    assert!(
        linked(&fx.download, &fx.root.join("mods").join("a.jar")),
        "the link is still there"
    );
}

#[test]
fn a_rename_refused_by_the_system_changes_nothing() {
    let fx = Fx::new();
    let (tree, state) = (Fx::files_under(&fx.root), fx.state());
    let mut ops = same_disk();
    ops.rename = Box::new(|_, _| Err(io::Error::from(io::ErrorKind::PermissionDenied)));
    let err = fx.run(&ops).unwrap_err().to_string();
    assert!(err.contains("renommé"), "{err}");
    assert_untouched(&fx, &tree, &state);
}

// -------------------------------------------------------------- refusals

fn refusal(fx: &Fx, ops: &TransferOps<'_>) -> String {
    fx.plan(ops).refusal.expect("the move must be refused")
}

#[test]
fn a_destination_inside_the_old_folder_is_refused() {
    let mut fx = Fx::new();
    fx.dest = fx.root.join("mods").join("inside");
    let why = refusal(&fx, &same_disk());
    assert!(why.contains("ancien dossier"), "{why}");
    assert!(fx.run(&same_disk()).is_err());
    assert!(fx.root.join("config").is_dir());
}

#[test]
fn the_old_folder_itself_and_a_folder_that_holds_it_are_refused() {
    let mut fx = Fx::new();
    fx.dest = fx.root.clone();
    assert!(refusal(&fx, &same_disk()).contains("ancien dossier"));
    fx.dest = fx.root.parent().unwrap().to_path_buf();
    assert!(refusal(&fx, &same_disk()).contains("contient l'ancien dossier"));
}

#[test]
fn a_destination_that_is_not_empty_is_refused() {
    let fx = Fx::new();
    fs::create_dir_all(&fx.dest).unwrap();
    fs::write(fx.dest.join("mine.txt"), b"mine").unwrap();
    let why = refusal(&fx, &same_disk());
    assert!(why.contains("pas vide"), "{why}");
    assert!(fx.run(&same_disk()).is_err());
    assert_eq!(fs::read(fx.dest.join("mine.txt")).unwrap(), b"mine");
}

#[test]
fn a_relative_destination_is_refused() {
    let mut fx = Fx::new();
    fx.dest = PathBuf::from("relative/pack");
    assert!(refusal(&fx, &same_disk()).contains("complet"));
}

#[test]
fn not_enough_room_on_the_other_disk_is_refused_before_any_copy() {
    let fx = Fx::new();
    let old = fx.root.clone();
    let mut ops = other_disk(&old, &fx.dest);
    ops.free_bytes = Box::new(|_| Some(10));
    let why = refusal(&fx, &ops);
    assert!(why.contains("pas assez de place"), "{why}");
    assert!(fx.run(&ops).is_err());
    assert!(!fx.dest.parent().unwrap().exists(), "nothing was created");
}

#[test]
fn an_archive_that_would_appear_twice_refuses_the_move() {
    let fx = Fx::new();
    let inside = fx.root.join("mods").join("a.jar");
    let moved = fx.dest.join("mods").join("a.jar");
    for (path, key) in [
        (
            inside.to_string_lossy().into_owned(),
            archives::path_key(&inside),
        ),
        (
            fx.tmp
                .path()
                .join("elsewhere-copy")
                .to_string_lossy()
                .into_owned(),
            archives::path_key(&moved),
        ),
    ] {
        fx.core
            .db
            .execute(
                "INSERT INTO archive (path, path_key, file_name, state) VALUES (?1, ?2, 'a.jar', 'ready')",
                (path, key),
            )
            .unwrap();
    }
    let (tree, state) = (Fx::files_under(&fx.root), fx.state());
    let why = refusal(&fx, &same_disk());
    assert!(why.contains("en double"), "{why}");
    assert!(fx.run(&same_disk()).is_err());
    assert_untouched(&fx, &tree, &state);
}

#[test]
fn a_game_without_an_instance_folder_has_nothing_to_move() {
    let core = Core::open_in_memory().unwrap();
    let made = loadout::create_instance(&core, "shared", "Skyrim").unwrap();
    let data = tempfile::tempdir().unwrap();
    let err = plan_instance_move(
        &core,
        &registry(),
        data.path(),
        made.instance_id,
        "/x",
        &TransferOps::system(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("pas de dossier"), "{err}");
}

#[test]
fn a_symbolic_link_in_the_folder_is_refused() {
    let fx = Fx::new();
    let target = fx.tmp.path().join("target");
    fs::create_dir_all(&target).unwrap();
    #[cfg(windows)]
    let made = std::os::windows::fs::symlink_dir(&target, fx.root.join("link"));
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(&target, fx.root.join("link"));
    if made.is_err() {
        return; // Windows without the privilege to make links: nothing to test.
    }
    let err = plan_instance_move(
        &fx.core,
        &registry(),
        &fx.data,
        fx.instance_id,
        &fx.dest_str(),
        &same_disk(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("lien symbolique"), "{err}");
}

// ------------------------------------------------------------ the old folder

#[derive(Default)]
struct FakeBin {
    bin: PathBuf,
    refuse: Option<String>,
    sent: RefCell<Vec<PathBuf>>,
}

impl Recycler for FakeBin {
    fn refusal_in_advance(&self, _path: &Path, _bytes: u64, _batch: u64) -> Option<Refusal> {
        self.refuse.clone().map(Refusal::Unrecyclable)
    }
    fn recycle(&self, path: &Path) -> std::result::Result<(), RecycleError> {
        fs::create_dir_all(&self.bin).map_err(|e| RecycleError::Failed(e.to_string()))?;
        fs::rename(path, self.bin.join("old")).map_err(|e| RecycleError::Failed(e.to_string()))?;
        self.sent.borrow_mut().push(path.to_path_buf());
        Ok(())
    }
}

#[test]
fn the_old_folder_goes_to_the_windows_bin_only_when_released() {
    let fx = Fx::new();
    let old = fx.root.clone();
    fx.run(&other_disk(&old, &fx.dest)).unwrap();
    let bin = FakeBin {
        bin: fx.tmp.path().join("bin"),
        ..FakeBin::default()
    };
    assert!(old.is_dir(), "nothing releases it by itself");
    assert!(bin.sent.borrow().is_empty());

    let report = release_old_folders(&fx.core, &fx.data, fx.instance_id, &bin).unwrap();

    assert_eq!(report.len(), 1);
    assert_eq!(report[0].path, old);
    assert_eq!(report[0].stayed, None);
    assert!(!old.exists());
    assert!(fx
        .tmp
        .path()
        .join("bin")
        .join("old")
        .join("config")
        .is_dir());
    assert!(
        fx.dest.join("config").is_dir(),
        "the new folder is untouched"
    );
    assert!(pending_old_folders(&fx.core, fx.instance_id)
        .unwrap()
        .is_empty());
    let released: i64 = fx
        .core
        .db
        .query_row(
            "SELECT COUNT(*) FROM event WHERE kind = ?1",
            [OLD_RELEASED],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(released, 1);
    assert!(
        release_old_folders(&fx.core, &fx.data, fx.instance_id, &bin)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_bin_that_refuses_leaves_the_old_folder_where_it_is() {
    let fx = Fx::new();
    let old = fx.root.clone();
    fx.run(&other_disk(&old, &fx.dest)).unwrap();
    let bin = FakeBin {
        bin: fx.tmp.path().join("bin"),
        refuse: Some("trop gros pour la corbeille".into()),
        ..FakeBin::default()
    };
    let report = release_old_folders(&fx.core, &fx.data, fx.instance_id, &bin).unwrap();
    assert_eq!(
        report[0].stayed.as_deref(),
        Some("trop gros pour la corbeille")
    );
    assert!(old.join("config").join("x.txt").is_file());
    assert_eq!(
        pending_old_folders(&fx.core, fx.instance_id).unwrap(),
        vec![old]
    );
}

#[test]
fn the_folder_the_instance_uses_is_never_released() {
    let fx = Fx::new();
    // A journal that (wrongly) names the live folder as an old one.
    let payload = serde_json::json!({
        "instanceId": fx.instance_id,
        "from": fx.root.to_string_lossy(),
        "keptOld": true,
    });
    fx.core.log_event(MOVED, &payload.to_string()).unwrap();
    let bin = FakeBin {
        bin: fx.tmp.path().join("bin"),
        ..FakeBin::default()
    };
    let report = release_old_folders(&fx.core, &fx.data, fx.instance_id, &bin).unwrap();
    assert!(report[0].stayed.is_some());
    assert!(fx.root.join("config").is_dir());
    assert!(bin.sent.borrow().is_empty());
}

// ------------------------------------------------ incomplete paths (guard)

#[test]
fn a_base_with_a_relative_path_or_not_repaired_refuses_the_move() {
    let fx = Fx::new();
    fx.core
        .db
        .execute("UPDATE mod_ SET archive_path = 'downloads/a.jar'", [])
        .unwrap();
    let (tree, state) = (Fx::files_under(&fx.root), fx.state());
    let why = refusal(&fx, &same_disk());
    assert!(
        why.contains("pas encore complets : relance ModLab"),
        "{why}"
    );
    assert!(fx.run(&same_disk()).is_err());
    assert_untouched(&fx, &tree, &state);

    fx.core
        .db
        .execute(
            "UPDATE mod_ SET archive_path = ?1",
            [fx.download.to_string_lossy()],
        )
        .unwrap();
    fx.core
        .db
        .execute(
            "DELETE FROM event WHERE kind = ?1",
            [crate::path_repair::MARKER],
        )
        .unwrap();
    let why = refusal(&fx, &same_disk());
    assert!(why.contains("pas encore complets"), "{why}");
}

#[test]
fn a_relative_register_line_refuses_the_move() {
    let fx = Fx::new();
    fs::write(fx.data.join("placed").join("mod-2.txt"), "mods/b.jar").unwrap();
    let why = refusal(&fx, &same_disk());
    assert!(why.contains("pas encore complets"), "{why}");
}

// ------------------------------------------------ registers after the commit

#[test]
fn a_failure_before_the_commit_leaves_the_registers_untouched() {
    let fx = Fx::new();
    let register = fx.data.join("placed").join("mod-1.txt");
    let before = fs::read_to_string(&register).unwrap();
    let mut ops = same_disk();
    ops.before_commit = Box::new(|| Err(CoreError::Message("boom".into())));
    assert!(fx.run(&ops).is_err());
    assert_eq!(fs::read_to_string(&register).unwrap(), before);
    assert!(!fx
        .data
        .join("placed")
        .join("mod-1.txt.before-move-1.bak")
        .exists());
}

/// Put mod 1 in a loadout of the instance so its register is recognised.
fn attach_mod_one(fx: &Fx) {
    let loadout_id: i64 = fx
        .core
        .db
        .query_row(
            "SELECT id FROM loadout WHERE instance_id = ?1",
            [fx.instance_id],
            |r| r.get(0),
        )
        .unwrap();
    fx.core
        .db
        .execute(
            "INSERT INTO loadout_entry (loadout_id, mod_id, enabled, position) VALUES (?1, 1, 1, 0)",
            [loadout_id],
        )
        .unwrap();
}

#[test]
fn a_register_left_old_by_a_stop_between_the_commit_and_its_write_is_repaired_at_start() {
    let fx = Fx::new();
    attach_mod_one(&fx);
    let register = fx.data.join("placed").join("mod-1.txt");
    let old_text = fs::read_to_string(&register).unwrap();
    fx.run(&same_disk()).unwrap();
    // The app stopped before the registers were written: put the old text back.
    fs::write(&register, &old_text).unwrap();
    // A register of a mod that is not in this instance, naming the same folder.
    let stranger = fx.data.join("placed").join("mod-77.txt");
    fs::write(&stranger, &old_text).unwrap();

    let fixed = repair_registers_after_moves(&fx.core, &fx.data).unwrap();

    assert_eq!(fixed, 2);
    assert!(fs::read_to_string(&register)
        .unwrap()
        .lines()
        .all(|line| Path::new(line).starts_with(&fx.dest)));
    assert_eq!(
        fs::read_to_string(&stranger).unwrap(),
        old_text,
        "another mod's register is not touched"
    );
    assert!(register
        .with_file_name("mod-1.txt.before-register-repair.bak")
        .is_file());
    assert_eq!(repair_registers_after_moves(&fx.core, &fx.data).unwrap(), 0);
}

#[test]
fn a_move_that_did_not_end_in_the_folder_the_base_uses_repairs_nothing() {
    let fx = Fx::new();
    attach_mod_one(&fx);
    fx.run(&same_disk()).unwrap();
    let register = fx.data.join("placed").join("mod-1.txt");
    let old_text = fx.root.join("mods").join("a.jar").display().to_string();
    fs::write(&register, &old_text).unwrap();
    // The base now says the instance lives elsewhere than the journal's `to`.
    fx.core
        .db
        .execute(
            "UPDATE instance SET root_path = ?1",
            [fx.tmp.path().join("other").to_string_lossy()],
        )
        .unwrap();
    assert_eq!(repair_registers_after_moves(&fx.core, &fx.data).unwrap(), 0);
    assert_eq!(fs::read_to_string(&register).unwrap(), old_text);
}

// ------------------------------------------------ the bin and what is sent

#[test]
fn a_folder_whose_size_cannot_be_measured_is_kept_and_never_sent() {
    struct Panics;
    impl Recycler for Panics {
        fn refusal_in_advance(&self, _: &Path, _: u64, _: u64) -> Option<Refusal> {
            panic!("the size guard must not be asked with a made-up size");
        }
        fn recycle(&self, _: &Path) -> std::result::Result<(), RecycleError> {
            panic!("nothing may be recycled");
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    // A plain file cannot be walked as a folder: its size is unknown.
    let odd = tmp.path().join("odd");
    fs::write(&odd, b"x").unwrap();
    let released = release_folder(&odd, &Panics, &|_| Ok(())).unwrap();
    let why = released.stayed.expect("kept");
    assert!(why.contains("mesurée"), "{why}");
    assert!(odd.is_file());
}

#[test]
fn only_a_folder_made_by_modlab_goes_to_the_bin_by_itself() {
    let fx = Fx::new();
    // The instance lived in a folder the person chose, outside `instances/`.
    let chosen = fx.tmp.path().join("my-minecraft");
    fs::create_dir_all(chosen.join("mods")).unwrap();
    fs::write(chosen.join("mods").join("keep.jar"), b"x").unwrap();
    let payload = serde_json::json!({
        "instanceId": fx.instance_id,
        "from": chosen.to_string_lossy(),
        "keptOld": true,
    });
    fx.core.log_event(MOVED, &payload.to_string()).unwrap();
    let bin = FakeBin {
        bin: fx.tmp.path().join("bin"),
        ..FakeBin::default()
    };
    let report = release_old_folders(&fx.core, &fx.data, fx.instance_id, &bin).unwrap();
    assert_eq!(report.len(), 1);
    let why = report[0].stayed.as_deref().expect("kept");
    assert!(why.contains("pas été créé par ModLab"), "{why}");
    assert!(chosen.join("mods").join("keep.jar").is_file());
    assert!(bin.sent.borrow().is_empty());
}
