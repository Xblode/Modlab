//! « Déplacer les données » on temporary folders and a real database file,
//! never on real data and never on the real `%LOCALAPPDATA%` (the settings
//! file is a path the test hands in). A second disk is stood in for by
//! `TransferOps`: its `rename` refuses (`CrossesDevices`) the way a rename
//! between two disks does.

use super::*;
use crate::trash::{RecycleError, Refusal};
use crate::{archives, files, store};
use std::io;

const SETTING_FIELD_FILE: &str = "settings.json";

struct Fx {
    tmp: tempfile::TempDir,
    /// The old data root.
    data: PathBuf,
    core: Option<Core>,
    settings: PathBuf,
    dest: PathBuf,
    outside: PathBuf,
}

impl Fx {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let core = data_root::open_at(&data).unwrap();
        let download = data.join("downloads").join("a.jar");
        fs::create_dir_all(download.parent().unwrap()).unwrap();
        fs::write(&download, b"jar bytes").unwrap();
        let inst = data.join("instances").join("pack");
        fs::create_dir_all(inst.join("mods")).unwrap();
        fs::create_dir_all(inst.join("saves").join("world")).unwrap();
        // One jar hard-linked to its download, like a Minecraft placement.
        fs::hard_link(&download, inst.join("mods").join("a.jar")).unwrap();
        fs::write(inst.join("saves").join("world").join("level.dat"), b"level").unwrap();
        fs::create_dir_all(inst.join("empty-dir")).unwrap();
        // A download that is also linked to a file OUTSIDE the root.
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("b.jar"), b"outside jar").unwrap();
        fs::hard_link(outside.join("b.jar"), data.join("downloads").join("b.jar")).unwrap();
        // The internal trash, and the registry of the trashes of other disks.
        fs::create_dir_all(data.join("trash")).unwrap();
        fs::write(data.join("trash").join("old.bin"), b"0123456789").unwrap();
        fs::write(data.join("trash-volumes.json"), r#"["X:\\ModLab-trash"]"#).unwrap();

        let jar = inst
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
        // A path outside the root stays as it is.
        core.db
            .execute(
                "INSERT INTO game_path_override (game_id, slot_id, path) VALUES ('g', 's', ?1)",
                [r"C:\Games\Skyrim"],
            )
            .unwrap();
        let archive_path = data.join("downloads").join("x.zip");
        core.db
            .execute(
                "INSERT INTO archive (path, path_key, file_name, state) VALUES (?1, ?2, 'x.zip', 'ready')",
                (
                    archive_path.to_string_lossy().as_ref(),
                    archives::path_key(&archive_path),
                ),
            )
            .unwrap();
        fs::create_dir_all(data.join("placed")).unwrap();
        fs::write(
            data.join("placed").join("mod-1.txt"),
            format!("{jar}\n{}", r"C:\Games\Skyrim\x.esp"),
        )
        .unwrap();
        core.log_event("earlier", &format!(r#"{{"path":{jar:?}}}"#))
            .unwrap();
        // The base was repaired at start-up (the move refuses a base that was not).
        core.log_event(crate::path_repair::MARKER, "{}").unwrap();

        let settings = tmp
            .path()
            .join("local")
            .join("ModLab")
            .join(SETTING_FIELD_FILE);
        data_root::write_setting(&settings, &data).unwrap();
        let dest = tmp.path().join("elsewhere").join("ModLab");
        Self {
            tmp,
            data,
            core: Some(core),
            settings,
            dest,
            outside,
        }
    }

    fn core(&self) -> &Core {
        self.core.as_ref().unwrap()
    }

    fn download(&self) -> PathBuf {
        self.data.join("downloads").join("a.jar")
    }

    fn jar(&self) -> PathBuf {
        self.data
            .join("instances")
            .join("pack")
            .join("mods")
            .join("a.jar")
    }

    fn dest_str(&self) -> String {
        self.dest.to_string_lossy().into_owned()
    }

    fn plan(&self, ops: &TransferOps<'_>) -> DataMovePlan {
        plan_data_move(self.core(), &self.data, &self.dest_str(), ops).unwrap()
    }

    /// Run the three steps in a row; the Core is closed on the way.
    fn run(&mut self, ops: &TransferOps<'_>) -> Result<DataMoveOutcome> {
        let core = self.core.take().unwrap();
        move_data_root(
            core,
            &self.data,
            &self.dest_str(),
            &self.settings,
            ops,
            None,
        )
    }

    fn close(&mut self) {
        self.core = None;
    }

    fn setting(&self) -> Option<PathBuf> {
        data_root::read_setting(&self.settings)
    }

    fn setting_text(&self) -> String {
        fs::read_to_string(&self.settings).unwrap()
    }
}

/// Everything a move may change in a database, as text, plus the register.
fn state_of(root: &Path) -> Vec<String> {
    let core = data_root::open_at(root).unwrap();
    let mut out = Vec::new();
    for (table, column) in [
        ("mod_", "source_path"),
        ("mod_", "archive_path"),
        ("archive", "path"),
        ("archive", "path_key"),
        ("game_path_override", "path"),
    ] {
        let mut stmt = core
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
    out.push(format!("events={}", core.event_count().unwrap()));
    out.push(format!(
        "register={}",
        fs::read_to_string(root.join("placed").join("mod-1.txt")).unwrap()
    ));
    out
}

/// Files and folders under `dir` with their content. What a failed move adds
/// beside the data (a safety copy of the database, a partial copy in the
/// trash) is left out: it is checked on its own.
fn files_under(dir: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            // What a failed move leaves beside the data is checked on its own:
            // anything in the trash but the fixture's own item is left out.
            if rel.contains("modlab-moving")
                || rel.contains("before-data-move")
                || (rel.starts_with("trash/") && rel != "trash/old.bin")
            {
                continue;
            }
            if path.is_dir() {
                out.push(format!("{rel}/"));
                walk(base, &path, out);
            } else if rel.starts_with("db/") {
                out.push(format!("{rel}=<database>"));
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

/// `files_under(new)` with the new root written as the old one, to compare the
/// content of a moved root with the one it came from (the registers differ by
/// exactly that).
fn files_under_as(new: &Path, old: &Path) -> Vec<String> {
    let (new, old) = (new.to_string_lossy(), old.to_string_lossy());
    files_under(Path::new(&*new))
        .into_iter()
        .map(|line| line.replace(&*new, &old))
        .collect()
}

fn db_file(root: &Path) -> PathBuf {
    root.join("db").join("modlab.db")
}

/// The two names are one file: a write through one shows in the other.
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

/// Windows has no stable link count nor file index in `std`: the two jars
/// that are hard links are named. `a.jar` has two names inside the root,
/// `b.jar` has one inside and one outside.
fn with_links(ops: &mut TransferOps<'_>) {
    ops.link_count = Box::new(|path| {
        Some(
            if path
                .file_name()
                .is_some_and(|n| n == "a.jar" || n == "b.jar")
            {
                2
            } else {
                1
            },
        )
    });
    ops.file_identity = Box::new(|path| {
        if path.file_name().is_some_and(|n| n == "a.jar") {
            Some((0, 1))
        } else if path.file_name().is_some_and(|n| n == "b.jar") {
            // The name inside the root is alone in it: its twin is outside.
            Some((0, 2))
        } else {
            None
        }
    });
}

fn other_disk(from: &Path, to: &Path) -> TransferOps<'static> {
    let (from, to) = (from.to_path_buf(), to.to_path_buf());
    let mut ops = TransferOps::system();
    ops.rename = Box::new(move |a, b| {
        if a == from && b == to {
            Err(io::Error::from(io::ErrorKind::CrossesDevices))
        } else {
            fs::rename(a, b)
        }
    });
    ops.same_volume = Box::new(|_, _| false);
    with_links(&mut ops);
    ops
}

fn same_disk() -> TransferOps<'static> {
    let mut ops = TransferOps::system();
    ops.same_volume = Box::new(|_, _| true);
    with_links(&mut ops);
    ops
}

fn in_old_trash(data: &Path, needle: &str) -> bool {
    fs::read_dir(data.join("trash"))
        .map(|read| {
            read.flatten()
                .any(|entry| entry.file_name().to_string_lossy().contains(needle))
        })
        .unwrap_or(false)
}

/// Old root, its database, its setting and the destination after a failure.
struct Before {
    tree: Vec<String>,
    state: Vec<String>,
    setting: String,
}

impl Before {
    fn of(fx: &mut Fx) -> Self {
        // Closing and opening again makes the database file the one a restart
        // would read.
        fx.close();
        let tree = files_under(&fx.data);
        let state = state_of(&fx.data);
        let setting = fx.setting_text();
        fx.core = Some(data_root::open_at(&fx.data).unwrap());
        Self {
            tree,
            state,
            setting,
        }
    }

    fn assert_intact(&self, fx: &Fx) {
        assert_eq!(files_under(&fx.data), self.tree, "the old root is intact");
        assert_eq!(
            state_of(&fx.data),
            self.state,
            "its database and registers are intact and usable"
        );
        assert_eq!(fx.setting_text(), self.setting, "the setting is unchanged");
        assert_eq!(fx.setting(), Some(fx.data.clone()));
        assert!(!fx.dest.exists(), "nothing stays at the destination");
        assert!(
            linked(&fx.download(), &fx.jar()),
            "the old links are still there"
        );
    }
}

// ---------------------------------------------------------------- dry run

#[test]
fn the_dry_run_reports_and_changes_nothing() {
    let mut fx = Fx::new();
    let before = Before::of(&mut fx);
    let db_bytes = fs::read(db_file(&fx.data)).unwrap();
    let mut ops = other_disk(&fx.data, &fx.dest);
    ops.free_bytes = Box::new(|_| Some(1 << 40));

    let plan = fx.plan(&ops);

    assert_eq!(plan.refusal, None);
    assert!(!plan.same_volume);
    // a.jar (9), b.jar (11), a.jar again (9), level.dat (5), x.txt none, old.bin (10),
    // trash-volumes.json, the register, the database... counted by the walk.
    assert!(plan.files >= 8, "{plan:?}");
    assert!(plan.dirs >= 6, "{plan:?}");
    assert_eq!(plan.trash_bytes, 10, "the internal trash is counted apart");
    assert_eq!(plan.relinked_files, 1, "the jar placed from its download");
    assert_eq!(plan.relinked_bytes, 9);
    assert_eq!(plan.needed_bytes, plan.bytes - 9, "the link takes no room");
    assert_eq!(plan.unlinked_files, 1, "b.jar has a twin outside the root");
    assert_eq!(plan.unlinked_bytes, 11);
    assert_eq!(plan.free_bytes, Some(1 << 40));
    assert!(plan.rows >= 4 && plan.register_lines == 1, "{plan:?}");

    before.assert_intact(&fx);
    assert_eq!(
        fs::read(db_file(&fx.data)).unwrap(),
        db_bytes,
        "the database file was not touched"
    );
    assert!(!fx.dest.parent().unwrap().exists(), "nothing was created");
}

#[test]
fn on_one_disk_the_dry_run_needs_no_room_and_unlinks_nothing() {
    let fx = Fx::new();
    let plan = fx.plan(&same_disk());
    assert!(plan.same_volume);
    assert_eq!(plan.needed_bytes, 0);
    assert_eq!((plan.unlinked_files, plan.relinked_files), (0, 0));
}

// ----------------------------------------------------------------- rename

#[test]
fn on_one_disk_it_is_a_rename_and_the_database_and_the_setting_follow() {
    let mut fx = Fx::new();
    let old = fx.data.clone();
    let old_tree = files_under(&old);
    let before_state = Before::of(&mut fx).state;
    let planned = fx.plan(&same_disk()).rows;

    let out = fx.run(&same_disk()).unwrap();

    assert_eq!(out.how, Transfer::Renamed);
    assert!(!out.kept_old);
    assert!(!old.exists(), "the old name is gone: it was renamed");
    assert_eq!(files_under_as(&fx.dest, &old), old_tree);
    assert!(
        linked(
            &fx.dest.join("downloads").join("a.jar"),
            &fx.dest
                .join("instances")
                .join("pack")
                .join("mods")
                .join("a.jar")
        ),
        "a rename keeps the hard links"
    );
    assert_eq!(fx.setting(), Some(fx.dest.clone()));
    let after = state_of(&fx.dest);
    assert!(
        after
            .iter()
            .filter(|line| line.starts_with("mod_.") || line.starts_with("archive.path="))
            .all(|line| line.contains("elsewhere")),
        "{after:?}"
    );
    assert!(
        after.iter().any(|line| line.contains(r"C:\\Games\\Skyrim")),
        "a path outside the root is not touched: {after:?}"
    );
    assert_eq!(
        out.rows, planned,
        "what the dry run said is what was written"
    );
    assert!(out.rows >= 3);
    assert_eq!(out.register_lines, 1);
    assert!(
        before_state.iter().any(|line| line.contains("data")),
        "{before_state:?}"
    );
}

// ------------------------------------------------------------------- copy

#[test]
fn on_another_disk_it_is_a_checked_copy_the_links_come_back_and_the_old_root_stays() {
    let mut fx = Fx::new();
    let old = fx.data.clone();
    let before = Before::of(&mut fx);
    let copies = std::cell::RefCell::new(Vec::<String>::new());
    let mut ops = other_disk(&old, &fx.dest);
    let log = &copies;
    ops.copy_file = Box::new(move |from, to, on| {
        log.borrow_mut()
            .push(from.file_name().unwrap().to_string_lossy().into_owned());
        files::copy_file_with_progress(from, to, on)
    });
    // The origin database must not change from here on.
    fx.close();
    let db_bytes = fs::read(db_file(&old)).unwrap();
    let core = data_root::open_at(&old).unwrap();
    let out = move_data_root(core, &old, &fx.dest_str(), &fx.settings, &ops, None).unwrap();

    assert_eq!(out.how, Transfer::Copied);
    assert!(out.kept_old);
    assert_eq!(
        fs::read(db_file(&old)).unwrap(),
        db_bytes,
        "the database of the old root was not written"
    );
    assert_eq!(files_under(&old), before.tree, "the old root is untouched");
    assert_eq!(state_of(&old), before.state, "and so is its database");
    assert_eq!(
        files_under_as(&fx.dest, &old),
        before.tree,
        "the copy is complete"
    );
    // Hard links: one copy of a.jar, two names.
    assert_eq!(
        copies.borrow().iter().filter(|n| *n == "a.jar").count(),
        1,
        "{:?}",
        copies.borrow()
    );
    assert!(linked(
        &fx.dest.join("downloads").join("a.jar"),
        &fx.dest
            .join("instances")
            .join("pack")
            .join("mods")
            .join("a.jar")
    ));
    assert!(
        !linked(
            &fx.dest.join("downloads").join("b.jar"),
            &fx.outside.join("b.jar")
        ),
        "a link to the outside becomes a file of its own"
    );
    assert!(
        linked(&old.join("downloads").join("a.jar"), &fx.jar()),
        "the old root keeps its links"
    );
    // The copied database and register speak of the new root only.
    let after = state_of(&fx.dest);
    assert!(
        !after.iter().any(|line| line
            .to_lowercase()
            .contains(&old.to_string_lossy().to_lowercase().replace('\\', "\\\\"))),
        "{after:?}"
    );
    let key_line = after
        .iter()
        .find(|l| l.starts_with("archive.path_key="))
        .unwrap();
    assert_eq!(
        key_line,
        &format!(
            "archive.path_key={:?}",
            Some(archives::path_key(&fx.dest.join("downloads").join("x.zip")))
        )
    );
    // The registry of the trashes of other disks is copied as it is.
    assert_eq!(
        fs::read(fx.dest.join("trash-volumes.json")).unwrap(),
        fs::read(old.join("trash-volumes.json")).unwrap()
    );
    assert_eq!(fx.setting(), Some(fx.dest.clone()));
    // The safety copy and the journal entry are in the new place.
    assert!(out.db_backup.unwrap().starts_with(&fx.dest));
    let core = data_root::open_at(&fx.dest).unwrap();
    assert_eq!(pending_old_data_roots(&core).unwrap(), vec![old.clone()]);
    assert!(
        fs::read_dir(fx.dest.parent().unwrap())
            .unwrap()
            .flatten()
            .all(|e| !e.file_name().to_string_lossy().contains("modlab-moving")),
        "no staging folder left"
    );
}

#[test]
fn a_link_the_new_disk_refuses_is_copied_instead() {
    let mut fx = Fx::new();
    let old = fx.data.clone();
    let mut ops = other_disk(&old, &fx.dest);
    ops.hard_link = Box::new(|_, _| Err(io::Error::other("no links here")));
    fx.run(&ops).unwrap();
    let jar = fx
        .dest
        .join("instances")
        .join("pack")
        .join("mods")
        .join("a.jar");
    assert_eq!(fs::read(&jar).unwrap(), b"jar bytes");
    assert!(!linked(&fx.dest.join("downloads").join("a.jar"), &jar));
}

#[test]
fn the_setting_is_written_last() {
    let mut fx = Fx::new();
    let old = fx.data.clone();
    let seen: std::cell::RefCell<Option<Option<PathBuf>>> = std::cell::RefCell::new(None);
    let settings = fx.settings.clone();
    let mut ops = other_disk(&old, &fx.dest);
    ops.before_commit = Box::new(|| {
        // Inside the database transaction: the rows are written, the setting is not.
        Ok(())
    });
    let probe = &seen;
    let settings_for_hook = settings.clone();
    ops.before_commit = Box::new(move || {
        *probe.borrow_mut() = Some(data_root::read_setting(&settings_for_hook));
        Ok(())
    });
    fx.run(&ops).unwrap();
    assert_eq!(seen.borrow().clone().unwrap(), Some(old));
    assert_eq!(data_root::read_setting(&settings), Some(fx.dest.clone()));
}

#[test]
fn progress_goes_from_copy_to_check_to_database_and_reaches_the_total() {
    let fx = Fx::new();
    let old = fx.data.clone();
    let ops = other_disk(&old, &fx.dest);
    let plan = fx.plan(&ops);
    let seen: std::cell::RefCell<Vec<(DataPhase, u64, u64)>> = std::cell::RefCell::new(Vec::new());
    let report =
        |phase: DataPhase, done: u64, total: u64| seen.borrow_mut().push((phase, done, total));
    let mut fx = fx;
    fx.close();
    let how = transfer_data_root(&plan, &ops, Some(&report)).unwrap();
    commit_data_move(&plan, how, &fx.settings, &ops, Some(&report)).unwrap();
    let seen = seen.borrow();
    let phases: Vec<DataPhase> = seen.iter().map(|(p, _, _)| *p).collect();
    assert!(phases.contains(&DataPhase::Copy), "{seen:?}");
    assert!(phases.contains(&DataPhase::Verify), "{seen:?}");
    assert_eq!(phases.last(), Some(&DataPhase::Database));
    let copy_end = phases.iter().rposition(|p| *p == DataPhase::Copy).unwrap();
    let verify_start = phases.iter().position(|p| *p == DataPhase::Verify).unwrap();
    assert!(copy_end < verify_start, "the copy comes before the check");
    let (_, done, total) = seen
        .iter()
        .rfind(|(p, _, _)| *p == DataPhase::Verify)
        .copied()
        .unwrap();
    assert!(total > 0 && done == total);
    assert_eq!(*seen.last().unwrap(), (DataPhase::Database, 1, 1));
}

// --------------------------------------------------------------- failures

fn fails(fx: &mut Fx, ops: &TransferOps<'_>) -> (Before, String) {
    let before = Before::of(fx);
    let err = fx.run(ops).unwrap_err().to_string();
    // The caller opens the old root again: it must work.
    fx.core = Some(data_root::open_at(&fx.data).unwrap());
    (before, err)
}

#[test]
fn a_failed_copy_leaves_everything_and_keeps_the_partial_in_the_trash() {
    let mut fx = Fx::new();
    let old = fx.data.clone();
    let mut ops = other_disk(&old, &fx.dest);
    let calls = std::cell::Cell::new(0);
    ops.copy_file = Box::new(move |from, to, on| {
        calls.set(calls.get() + 1);
        if calls.get() == 3 {
            Err(io::Error::other("disk full"))
        } else {
            files::copy_file_with_progress(from, to, on)
        }
    });
    let (before, err) = fails(&mut fx, &ops);
    assert!(
        err.contains("disk full") && err.contains("corbeille"),
        "{err}"
    );
    before.assert_intact(&fx);
    assert!(
        in_old_trash(&fx.data, "modlab-moving"),
        "the partial copy is kept, not deleted"
    );
}

#[test]
fn a_failed_verification_leaves_everything_and_keeps_the_copy_in_the_trash() {
    let mut fx = Fx::new();
    let old = fx.data.clone();
    let mut ops = other_disk(&old, &fx.dest);
    ops.hash_file = Box::new(|path| {
        if path.to_string_lossy().contains("modlab-moving") && path.ends_with("level.dat") {
            Ok("different".into())
        } else {
            store::hash_file(path)
        }
    });
    let (before, err) = fails(&mut fx, &ops);
    assert!(err.contains("vérification"), "{err}");
    before.assert_intact(&fx);
    assert!(in_old_trash(&fx.data, "modlab-moving"));
}

#[test]
fn a_copy_that_changes_size_fails_the_verification() {
    let mut fx = Fx::new();
    let old = fx.data.clone();
    let mut ops = other_disk(&old, &fx.dest);
    ops.copy_file = Box::new(|from, to, on| {
        let n = files::copy_file_with_progress(from, to, on)?;
        if to.ends_with("level.dat") {
            fs::write(to, b"longer than before")?;
        }
        Ok(n)
    });
    let (before, err) = fails(&mut fx, &ops);
    assert!(err.contains("taille"), "{err}");
    before.assert_intact(&fx);
}

#[test]
fn a_final_rename_that_fails_leaves_everything() {
    let mut fx = Fx::new();
    let old = fx.data.clone();
    let dest = fx.dest.clone();
    let mut ops = other_disk(&old, &fx.dest);
    ops.rename = Box::new(move |a, b| {
        if a == old.as_path() && b == dest.as_path() {
            Err(io::Error::from(io::ErrorKind::CrossesDevices))
        } else if b == dest.as_path() {
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        } else {
            fs::rename(a, b)
        }
    });
    let (before, err) = fails(&mut fx, &ops);
    assert!(err.contains("mise en place"), "{err}");
    before.assert_intact(&fx);
    assert!(in_old_trash(&fx.data, "modlab-moving"));
}

#[test]
fn a_failed_database_step_after_a_copy_leaves_the_old_root_and_the_setting() {
    let mut fx = Fx::new();
    let old = fx.data.clone();
    let mut ops = other_disk(&old, &fx.dest);
    ops.before_commit = Box::new(|| Err(say("base en panne")));
    let (before, err) = fails(&mut fx, &ops);
    assert!(err.contains("base en panne"), "{err}");
    before.assert_intact(&fx);
    assert!(
        in_old_trash(&fx.data, &fx.dest.file_name().unwrap().to_string_lossy()),
        "the copy went to the trash, it was not deleted"
    );
}

#[test]
fn a_failed_database_step_after_a_rename_puts_the_root_back() {
    let mut fx = Fx::new();
    let mut ops = same_disk();
    ops.before_commit = Box::new(|| Err(say("base en panne")));
    let (before, err) = fails(&mut fx, &ops);
    assert!(err.contains("base en panne"), "{err}");
    before.assert_intact(&fx);
}

#[test]
fn a_setting_that_cannot_be_written_undoes_a_copy() {
    let mut fx = Fx::new();
    let old = fx.data.clone();
    // The "file" is a folder: the final rename of the setting fails.
    let real = fx.settings.clone();
    let before_text = fx.setting_text();
    fs::rename(&real, fx.tmp.path().join("settings.saved")).unwrap();
    fs::create_dir_all(&real).unwrap();
    fx.settings = real.clone();
    let ops = other_disk(&old, &fx.dest);
    fx.close();
    let tree = files_under(&old);
    let state = state_of(&old);
    let core = data_root::open_at(&old).unwrap();
    let err = move_data_root(core, &old, &fx.dest_str(), &real, &ops, None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("annulé"), "{err}");
    assert_eq!(files_under(&old), tree);
    assert_eq!(state_of(&old), state);
    assert!(!fx.dest.exists());
    assert!(real.is_dir(), "the setting was not replaced");
    assert_eq!(
        fs::read_to_string(fx.tmp.path().join("settings.saved")).unwrap(),
        before_text
    );
}

#[test]
fn a_setting_that_cannot_be_written_after_a_rename_restores_the_database_too() {
    let mut fx = Fx::new();
    let before = Before::of(&mut fx);
    let real = fx.settings.clone();
    fs::rename(&real, fx.tmp.path().join("settings.saved")).unwrap();
    fs::create_dir_all(&real).unwrap();
    fx.close();
    let core = data_root::open_at(&fx.data).unwrap();
    let err = move_data_root(core, &fx.data, &fx.dest_str(), &real, &same_disk(), None)
        .unwrap_err()
        .to_string();
    assert!(err.contains("annulé"), "{err}");
    // The root is back where it was, with the paths it had.
    assert_eq!(files_under(&fx.data), before.tree);
    assert_eq!(state_of(&fx.data), before.state);
    assert!(!fx.dest.exists());
}

#[test]
fn a_rename_refused_by_the_system_changes_nothing() {
    let mut fx = Fx::new();
    let mut ops = same_disk();
    ops.rename = Box::new(|_, _| Err(io::Error::from(io::ErrorKind::PermissionDenied)));
    let (before, err) = fails(&mut fx, &ops);
    assert!(err.contains("renommé"), "{err}");
    before.assert_intact(&fx);
}

// --------------------------------------------------------------- refusals

fn refusal(fx: &Fx, ops: &TransferOps<'_>) -> String {
    fx.plan(ops).refusal.expect("a refusal")
}

#[test]
fn a_destination_inside_the_old_root_or_holding_it_is_refused() {
    let mut fx = Fx::new();
    fx.dest = fx.data.join("sub").join("ModLab");
    assert!(refusal(&fx, &same_disk()).contains("dedans"));
    fx.dest = fx.data.clone();
    assert!(refusal(&fx, &same_disk()).contains("dedans"));
    fx.dest = fx.tmp.path().to_path_buf();
    assert!(refusal(&fx, &same_disk()).contains("contient"));
    let before = Before::of(&mut fx);
    assert!(fx.run(&same_disk()).is_err());
    fx.core = Some(data_root::open_at(&fx.data).unwrap());
    fx.dest = fx.tmp.path().join("elsewhere").join("ModLab");
    before.assert_intact(&fx);
}

#[test]
fn a_destination_that_is_not_empty_is_refused_and_an_empty_one_is_accepted() {
    let mut fx = Fx::new();
    fs::create_dir_all(&fx.dest).unwrap();
    fs::write(fx.dest.join("mine.txt"), b"mine").unwrap();
    assert!(refusal(&fx, &same_disk()).contains("pas vide"));
    fs::remove_file(fx.dest.join("mine.txt")).unwrap();
    assert_eq!(fx.plan(&same_disk()).refusal, None);
    assert!(fx.run(&same_disk()).is_ok(), "an empty folder is replaced");
}

#[test]
fn a_relative_destination_is_refused() {
    let mut fx = Fx::new();
    fx.dest = PathBuf::from("relative/ModLab");
    assert!(refusal(&fx, &same_disk()).contains("complet"));
}

#[test]
fn not_enough_room_on_the_other_disk_is_refused_before_any_copy() {
    let mut fx = Fx::new();
    let old = fx.data.clone();
    let mut ops = other_disk(&old, &fx.dest);
    ops.free_bytes = Box::new(|_| Some(10));
    assert!(refusal(&fx, &ops).contains("pas assez de place"));
    let before = Before::of(&mut fx);
    assert!(fx.run(&ops).is_err());
    fx.core = Some(data_root::open_at(&fx.data).unwrap());
    before.assert_intact(&fx);
    assert!(!fx.dest.parent().unwrap().exists(), "nothing was created");
}

#[test]
fn an_archive_that_would_appear_twice_refuses_the_move() {
    let mut fx = Fx::new();
    let moved = fx.dest.join("downloads").join("x.zip");
    fx.core()
        .db
        .execute(
            "INSERT INTO archive (path, path_key, file_name, state) VALUES (?1, ?2, 'x.zip', 'ready')",
            (
                fx.tmp.path().join("elsewhere-copy").to_string_lossy(),
                archives::path_key(&moved),
            ),
        )
        .unwrap();
    let why = refusal(&fx, &same_disk());
    assert!(why.contains("en double"), "{why}");
    let before = Before::of(&mut fx);
    assert!(fx.run(&same_disk()).is_err());
    fx.core = Some(data_root::open_at(&fx.data).unwrap());
    before.assert_intact(&fx);
}

#[test]
fn a_symbolic_link_in_the_root_is_refused() {
    let fx = Fx::new();
    let target = fx.tmp.path().join("target");
    fs::create_dir_all(&target).unwrap();
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(&target, fx.data.join("link")).is_ok();
    #[cfg(windows)]
    let made = std::os::windows::fs::symlink_dir(&target, fx.data.join("link")).is_ok();
    if !made {
        return; // This machine does not let a test make a link.
    }
    let err = plan_data_move(fx.core(), &fx.data, &fx.dest_str(), &same_disk()).unwrap_err();
    assert!(err.to_string().contains("lien symbolique"), "{err}");
}

// ----------------------------------------------------------- the old root

#[derive(Default)]
struct FakeBin {
    bin: PathBuf,
    refuse: Option<String>,
    sent: std::cell::RefCell<Vec<PathBuf>>,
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

fn copied(fx: &mut Fx) -> PathBuf {
    let old = fx.data.clone();
    fx.run(&other_disk(&old, &fx.dest)).unwrap();
    old
}

#[test]
fn the_old_root_goes_to_the_windows_bin_only_when_released() {
    let mut fx = Fx::new();
    let old = copied(&mut fx);
    let core = data_root::open_at(&fx.dest).unwrap();
    let bin = FakeBin {
        bin: fx.tmp.path().join("bin"),
        ..FakeBin::default()
    };
    assert!(old.is_dir(), "nothing releases it by itself");

    let report = release_old_data_root(&core, &fx.dest, &bin).unwrap();

    assert_eq!(report.len(), 1);
    assert_eq!(report[0].path, old);
    assert_eq!(report[0].stayed, None);
    assert!(!old.exists());
    assert!(fx
        .tmp
        .path()
        .join("bin")
        .join("old")
        .join("downloads")
        .is_dir());
    assert!(
        fx.dest.join("downloads").is_dir(),
        "the new root is untouched"
    );
    assert!(pending_old_data_roots(&core).unwrap().is_empty());
    assert!(release_old_data_root(&core, &fx.dest, &bin)
        .unwrap()
        .is_empty());
}

#[test]
fn a_bin_that_refuses_leaves_the_old_root_where_it_is() {
    let mut fx = Fx::new();
    let old = copied(&mut fx);
    let core = data_root::open_at(&fx.dest).unwrap();
    let bin = FakeBin {
        bin: fx.tmp.path().join("bin"),
        refuse: Some("trop gros pour la corbeille".into()),
        ..FakeBin::default()
    };
    let report = release_old_data_root(&core, &fx.dest, &bin).unwrap();
    assert_eq!(
        report[0].stayed.as_deref(),
        Some("trop gros pour la corbeille")
    );
    assert!(old.join("downloads").is_dir());
    // Settled once: it is kept, and not tried again at the next start.
    assert!(pending_old_data_roots(&core).unwrap().is_empty());
    let kept: i64 = core
        .db
        .query_row(
            "SELECT COUNT(*) FROM event WHERE kind = ?1",
            [OLD_KEPT],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(kept, 1);
    assert!(release_old_data_root(&core, &fx.dest, &bin)
        .unwrap()
        .is_empty());
    assert!(old.join("downloads").is_dir());
}

#[test]
fn an_old_root_with_a_database_newer_than_the_copy_is_kept_and_reported() {
    let mut fx = Fx::new();
    let old = copied(&mut fx);
    // Someone used the old root after the move.
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
    fs::File::options()
        .write(true)
        .open(db_file(&old))
        .unwrap()
        .set_modified(later)
        .unwrap();
    let core = data_root::open_at(&fx.dest).unwrap();
    let bin = FakeBin {
        bin: fx.tmp.path().join("bin"),
        ..FakeBin::default()
    };
    let report = release_old_data_root(&core, &fx.dest, &bin).unwrap();
    assert_eq!(report.len(), 1);
    assert!(
        report[0]
            .stayed
            .as_deref()
            .unwrap()
            .contains("plus récente"),
        "{report:?}"
    );
    assert!(bin.sent.borrow().is_empty());
    assert!(db_file(&old).is_file());
    assert!(pending_old_data_roots(&core).unwrap().is_empty());
}

#[test]
fn the_bin_is_asked_exactly_once_for_the_old_root() {
    let mut fx = Fx::new();
    let old = copied(&mut fx);
    let core = data_root::open_at(&fx.dest).unwrap();
    let bin = FakeBin {
        bin: fx.tmp.path().join("bin"),
        ..FakeBin::default()
    };
    release_old_data_root(&core, &fx.dest, &bin).unwrap();
    release_old_data_root(&core, &fx.dest, &bin).unwrap();
    assert_eq!(bin.sent.borrow().as_slice(), &[old]);
}

#[test]
fn the_root_in_use_and_what_holds_it_are_never_released() {
    let fx = Fx::new();
    // A journal that (wrongly) names the live root, and its parent, as old ones.
    for from in [
        fx.data.clone(),
        fx.tmp.path().to_path_buf(),
        fx.data.join("downloads"),
    ] {
        let payload = serde_json::json!({ "from": from.to_string_lossy(), "keptOld": true });
        fx.core().log_event(MOVED, &payload.to_string()).unwrap();
    }
    let bin = FakeBin {
        bin: fx.tmp.path().join("bin"),
        ..FakeBin::default()
    };
    let report = release_old_data_root(fx.core(), &fx.data, &bin).unwrap();
    assert_eq!(report.len(), 3);
    assert!(report.iter().all(|r| r.stayed.is_some()), "{report:?}");
    assert!(fx.data.join("downloads").is_dir());
    assert!(bin.sent.borrow().is_empty());
}

// ------------------------------------------------ incomplete paths (guard)

const INCOMPLETE: &str = "pas encore complets : relance ModLab une fois";

#[test]
fn a_base_that_was_not_repaired_refuses_the_move() {
    let fx = Fx::new();
    assert!(fx.plan(&same_disk()).refusal.is_none());
    fx.core()
        .db
        .execute(
            "DELETE FROM event WHERE kind = ?1",
            [crate::path_repair::MARKER],
        )
        .unwrap();
    let why = refusal(&fx, &same_disk());
    assert!(why.contains(INCOMPLETE), "{why}");
}

#[test]
fn a_relative_path_in_the_base_or_in_a_register_refuses_the_move() {
    let mut fx = Fx::new();
    fx.core()
        .db
        .execute("UPDATE mod_ SET archive_path = 'downloads/a.jar'", [])
        .unwrap();
    let why = refusal(&fx, &same_disk());
    assert!(why.contains(INCOMPLETE), "{why}");
    // Put right: the move is allowed again.
    fx.core()
        .db
        .execute(
            "UPDATE mod_ SET archive_path = ?1",
            [fx.data.join("downloads").join("a.jar").to_string_lossy()],
        )
        .unwrap();
    assert!(fx.plan(&same_disk()).refusal.is_none());
    // A register line that is relative.
    fs::create_dir_all(fx.data.join("placed")).unwrap();
    fs::write(fx.data.join("placed").join("mod-9.txt"), "mods/a.jar\n").unwrap();
    let why = refusal(&fx, &same_disk());
    assert!(why.contains(INCOMPLETE), "{why}");
    assert!(fx.run(&same_disk()).is_err(), "and nothing moves");
    fx.core = Some(data_root::open_at(&fx.data).unwrap());
    assert!(fx.data.is_dir() && !fx.dest.exists());
}
