use super::*;
use crate::loadout;
use rusqlite::Connection;

/// The schema of a database written before the archive list existed: every
/// table and column of the previous version, none of the new ones.
pub(super) const OLD_SCHEMA: &str = "
    CREATE TABLE event (
        id          INTEGER PRIMARY KEY AUTOINCREMENT,
        occurred_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
        kind        TEXT NOT NULL,
        payload     TEXT NOT NULL
    );
    CREATE TABLE instance (
        id         INTEGER PRIMARY KEY AUTOINCREMENT,
        game_id    TEXT NOT NULL,
        name       TEXT NOT NULL,
        deleted_at TEXT,
        root_path  TEXT
    );
    CREATE TABLE instance_path_override (
        instance_id INTEGER NOT NULL,
        slot_id     TEXT NOT NULL,
        path        TEXT NOT NULL,
        PRIMARY KEY (instance_id, slot_id)
    );
    CREATE TABLE loadout (
        id                INTEGER PRIMARY KEY AUTOINCREMENT,
        game_id           TEXT NOT NULL,
        name              TEXT NOT NULL,
        channel           TEXT NOT NULL DEFAULT 'stable',
        deleted_at        TEXT,
        mc_loader         TEXT,
        mc_game_version   TEXT,
        mc_loader_version TEXT,
        instance_id       INTEGER
    );
    CREATE TABLE mod_ (
        id                INTEGER PRIMARY KEY AUTOINCREMENT,
        name              TEXT NOT NULL,
        source_path       TEXT NOT NULL,
        version           TEXT,
        status            TEXT NOT NULL DEFAULT 'installed',
        archive_path      TEXT,
        category          TEXT,
        deleted_at        TEXT,
        source_host       TEXT,
        page_url          TEXT,
        file_url          TEXT,
        game_versions     TEXT,
        dependencies      TEXT,
        loaders           TEXT,
        field_sources     TEXT,
        nexus_mod_id      TEXT,
        category_raw      TEXT,
        category_nexus_id TEXT,
        author            TEXT,
        website           TEXT,
        size_bytes        INTEGER,
        installed_at      TEXT,
        downloaded_at     TEXT
    );
    CREATE TABLE loadout_entry (
        loadout_id INTEGER NOT NULL REFERENCES loadout(id),
        mod_id     INTEGER NOT NULL REFERENCES mod_(id),
        enabled    INTEGER NOT NULL,
        position   INTEGER NOT NULL,
        PRIMARY KEY (loadout_id, mod_id)
    );
    CREATE TABLE game_path_override (
        game_id TEXT NOT NULL,
        slot_id TEXT NOT NULL,
        path    TEXT NOT NULL,
        PRIMARY KEY (game_id, slot_id)
    );
    CREATE TABLE download (
        id          INTEGER PRIMARY KEY AUTOINCREMENT,
        url         TEXT NOT NULL,
        file_name   TEXT NOT NULL,
        path        TEXT NOT NULL,
        size_bytes  INTEGER,
        captured_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
        loadout_id  INTEGER REFERENCES loadout(id),
        mod_id      INTEGER REFERENCES mod_(id),
        source_host TEXT,
        page_url    TEXT,
        phase       TEXT NOT NULL DEFAULT 'archived'
    );";

/// A downloads folder with a few real files, and an old database whose mods
/// and downloads point at them. Everything lives in a temporary folder.
struct OldWorld {
    dir: tempfile::TempDir,
    db_path: PathBuf,
    downloads: PathBuf,
}

impl OldWorld {
    fn path(&self, name: &str) -> String {
        self.downloads.join(name).display().to_string()
    }

    /// Every file under `downloads/` with its bytes, to prove the disk is
    /// left alone.
    fn disk(&self) -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<(String, Vec<u8>)> = fs::read_dir(&self.downloads)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    fs::read(entry.path()).unwrap(),
                )
            })
            .collect();
        files.sort();
        files
    }

    fn backup_path(&self) -> PathBuf {
        self.dir.path().join("modlab.db.before-archives.bak")
    }

    fn tmp_backup_path(&self) -> PathBuf {
        self.dir.path().join("modlab.db.before-archives.bak.tmp")
    }
}

/// Two instances. Mods: 1 and 2 share `shared.zip` (the second spells the
/// path with the other slash and another case), 3 points at a file that is
/// gone, 4 is soft-deleted on `X.zip`, 5 sits on `X (2).zip`, 6 is a folder
/// import with no archive, 7 is a transfer cut on `part.zip`. Downloads: one
/// on `shared.zip`, one on `X.zip`, one on a file no mod uses.
fn old_world() -> OldWorld {
    let dir = tempfile::tempdir().unwrap();
    let downloads = dir.path().join("downloads");
    fs::create_dir_all(&downloads).unwrap();
    fs::write(downloads.join("shared.zip"), b"shared").unwrap();
    fs::write(downloads.join("X.zip"), b"xxxxx").unwrap();
    fs::write(downloads.join("X (2).zip"), b"xxxxx").unwrap();
    fs::write(downloads.join("part.zip"), b"par").unwrap();
    fs::write(downloads.join("orphan.zip"), b"orphan").unwrap();
    let db_path = dir.path().join("modlab.db");
    let world = OldWorld {
        dir,
        db_path,
        downloads,
    };

    let old = Connection::open(&world.db_path).unwrap();
    old.execute_batch(OLD_SCHEMA).unwrap();
    old.execute_batch(
        "INSERT INTO instance (id, game_id, name) VALUES (1, 'skyrimse', 'A');
         INSERT INTO instance (id, game_id, name) VALUES (2, 'skyrimse', 'B');
         INSERT INTO loadout (id, game_id, name, instance_id) VALUES (1, 'skyrimse', 'A', 1);
         INSERT INTO loadout (id, game_id, name, instance_id) VALUES (2, 'skyrimse', 'B', 2);",
    )
    .unwrap();
    let shared = world.path("shared.zip");
    let shared_other_spelling = shared.replace('\\', "/").to_ascii_uppercase();
    type ModRow = (
        i64,
        &'static str,
        Option<String>,
        &'static str,
        bool,
        Option<i64>,
    );
    let rows: [ModRow; 7] = [
        (1, "ModA", Some(shared), "archived", false, Some(6)),
        (
            2,
            "ModB",
            Some(shared_other_spelling),
            "archived",
            false,
            None,
        ),
        (
            3,
            "ModC",
            Some(world.path("Gone.zip")),
            "archived",
            false,
            Some(99),
        ),
        (4, "ModD", Some(world.path("X.zip")), "archived", true, None),
        (
            5,
            "ModE",
            Some(world.path("X (2).zip")),
            "installed",
            false,
            None,
        ),
        (6, "ModF", None, "installed", false, None),
        (
            7,
            "ModG",
            Some(world.path("part.zip")),
            "downloading",
            false,
            None,
        ),
    ];
    for (id, name, archive, status, deleted, size) in rows {
        old.execute(
            "INSERT INTO mod_ (id, name, source_path, status, archive_path, size_bytes, deleted_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, CASE WHEN ?7 THEN '2026-01-01' END)",
            (
                id,
                name,
                archive.as_deref().unwrap_or("F:/mods/ModF"),
                status,
                &archive,
                size,
                deleted,
            ),
        )
        .unwrap();
    }
    // Branch membership: A holds 1, 3, 4 (deleted), 5, 6, 7; B holds 2.
    for (loadout_id, mod_id) in [(1, 1), (1, 3), (1, 4), (1, 5), (1, 6), (1, 7), (2, 2)] {
        old.execute(
            "INSERT INTO loadout_entry (loadout_id, mod_id, enabled, position) \
             VALUES (?1, ?2, 0, ?2)",
            (loadout_id, mod_id),
        )
        .unwrap();
    }
    for (url, name, path, size) in [
        ("u1", "shared.zip", world.path("shared.zip"), Some(6)),
        ("u2", "X.zip", world.path("X.zip"), Some(5)),
        ("u3", "orphan.zip", world.path("orphan.zip"), Some(6)),
    ] {
        old.execute(
            "INSERT INTO download (url, file_name, path, size_bytes) VALUES (?1, ?2, ?3, ?4)",
            (url, name, path, size),
        )
        .unwrap();
    }
    drop(old);
    world
}

type ArchiveSummary = (String, String, Option<i64>, String);

fn archive_rows(core: &Core) -> Vec<ArchiveSummary> {
    let mut stmt = core
        .db
        .prepare("SELECT file_name, state, size_bytes, path_key FROM archive ORDER BY id")
        .unwrap();
    stmt.query_map([], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    })
    .unwrap()
    .collect::<rusqlite::Result<Vec<_>>>()
    .unwrap()
}

fn mod_archive(core: &Core, mod_id: i64) -> Option<String> {
    for_mod(core, mod_id).unwrap().map(|a| a.file_name)
}

fn ledger_archive(core: &Core, download_id: i64) -> Option<i64> {
    core.db
        .query_row(
            "SELECT archive_id FROM download WHERE id = ?1",
            [download_id],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn a_brand_new_database_has_the_table_and_no_safety_copy() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("modlab.db");
    let core = Core::open(&db_path).unwrap();
    assert!(archive_rows(&core).is_empty());
    assert_eq!(core.event_count().unwrap(), 0, "nothing to journal");
    drop(core);
    let backup = dir.path().join("modlab.db.before-archives.bak");
    assert!(!backup.exists());
    Core::open(&db_path).unwrap();
    assert!(!backup.exists());
}

#[test]
fn an_old_database_gets_one_archive_per_distinct_path_and_loses_nothing() {
    let world = old_world();
    let disk_before = world.disk();

    let core = Core::open(&world.db_path).unwrap();

    // Five distinct files: shared (two spellings = one), Gone, X, X (2), part.
    let rows = archive_rows(&core);
    let names: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(
        names,
        ["shared.zip", "Gone.zip", "X.zip", "X (2).zip", "part.zip"]
    );
    let states: Vec<&str> = rows.iter().map(|r| r.1.as_str()).collect();
    assert_eq!(states, ["ready", "missing", "ready", "ready", "incomplete"]);
    // Size: read from the disk when the file is there, else the recorded one.
    let sizes: Vec<Option<i64>> = rows.iter().map(|r| r.2).collect();
    assert_eq!(sizes, [Some(6), Some(99), Some(5), Some(5), Some(3)]);
    // Two doubles of the same bytes stay two rows: nothing is merged.
    assert_ne!(rows[2].3, rows[3].3);

    // Every mod with a path points at its row, soft-deleted ones included.
    assert_eq!(mod_archive(&core, 1).as_deref(), Some("shared.zip"));
    assert_eq!(mod_archive(&core, 2).as_deref(), Some("shared.zip"));
    assert_eq!(
        for_mod(&core, 1).unwrap().unwrap().id,
        for_mod(&core, 2).unwrap().unwrap().id
    );
    assert_eq!(mod_archive(&core, 3).as_deref(), Some("Gone.zip"));
    assert_eq!(mod_archive(&core, 4).as_deref(), Some("X.zip"));
    assert_eq!(mod_archive(&core, 5).as_deref(), Some("X (2).zip"));
    assert_eq!(
        mod_archive(&core, 6),
        None,
        "a folder import has no archive"
    );
    assert_eq!(mod_archive(&core, 7).as_deref(), Some("part.zip"));

    // The ledger rows that match are attached; one nobody uses is not.
    assert_eq!(
        ledger_archive(&core, 1),
        Some(for_mod(&core, 1).unwrap().unwrap().id)
    );
    assert_eq!(
        ledger_archive(&core, 2),
        Some(for_mod(&core, 4).unwrap().unwrap().id)
    );
    assert_eq!(ledger_archive(&core, 3), None);

    // `archive_path` is still written, and no row was lost.
    let mirrored: i64 = core
        .db
        .query_row(
            "SELECT COUNT(*) FROM mod_ WHERE archive_path IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(mirrored, 6);
    let mods: i64 = core
        .db
        .query_row("SELECT COUNT(*) FROM mod_", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mods, 7);

    // Not one byte of the downloads folder moved.
    assert_eq!(world.disk(), disk_before);

    // The journal says what happened, once.
    let events: Vec<_> = core
        .select_events(&["transaction.committed"], 10)
        .unwrap()
        .into_iter()
        .filter(|e| !e.3.contains("base_branch_renamed"))
        .collect();
    assert_eq!(events.len(), 1);
    assert!(events[0].3.contains("archives.migrated"));
    assert!(events[0].3.contains("5 archives"));
}

#[test]
fn instances_using_counts_live_mods_only() {
    let world = old_world();
    let core = Core::open(&world.db_path).unwrap();
    let shared = for_mod(&core, 1).unwrap().unwrap().id;
    let x = for_mod(&core, 4).unwrap().unwrap().id;
    let gone = for_mod(&core, 3).unwrap().unwrap().id;

    assert_eq!(instances_using(&core, shared).unwrap(), [1, 2]);
    assert_eq!(instances_using(&core, gone).unwrap(), [1]);
    // The only mod on X.zip is soft-deleted: nobody uses it.
    assert_eq!(instances_using(&core, x).unwrap(), Vec::<i64>::new());
    assert_eq!(instances_using(&core, 9999).unwrap(), Vec::<i64>::new());

    // Soft-deleting the second instance's mod frees that instance.
    crate::download::remove(&core, 2).unwrap();
    assert_eq!(instances_using(&core, shared).unwrap(), [1]);
    // The row still points at its archive.
    assert_eq!(mod_archive(&core, 2).as_deref(), Some("shared.zip"));
}

#[test]
fn the_safety_copy_is_taken_once_before_the_first_migration() {
    let world = old_world();
    assert!(!world.backup_path().exists());

    drop(Core::open(&world.db_path).unwrap());

    let backup = world.backup_path();
    assert!(backup.is_file(), "the copy sits next to the database");
    assert!(!world.tmp_backup_path().exists());
    // The copy is the state before: no archive table, same rows.
    let copy = Connection::open(&backup).unwrap();
    let has_table: i64 = copy
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'archive'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(has_table, 0);
    let mods: i64 = copy
        .query_row("SELECT COUNT(*) FROM mod_", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mods, 7);
    drop(copy);
    let first_copy = fs::read(&backup).unwrap();
    assert!(!first_copy.is_empty());

    // Later opens leave that copy exactly as it is.
    drop(Core::open(&world.db_path).unwrap());
    drop(Core::open(&world.db_path).unwrap());
    assert_eq!(fs::read(&backup).unwrap(), first_copy);
}

#[test]
fn running_the_migration_again_changes_nothing() {
    let world = old_world();
    let first = {
        let core = Core::open(&world.db_path).unwrap();
        (
            archive_rows(&core),
            core.event_count().unwrap(),
            (1..=7).map(|id| mod_archive(&core, id)).collect::<Vec<_>>(),
        )
    };
    let core = Core::open(&world.db_path).unwrap();
    assert_eq!(archive_rows(&core), first.0);
    assert_eq!(
        core.event_count().unwrap(),
        first.1,
        "no second journal entry"
    );
    assert_eq!(
        (1..=7).map(|id| mod_archive(&core, id)).collect::<Vec<_>>(),
        first.2
    );
    assert_eq!(backfill(&core).unwrap(), Backfill::default());
}

#[test]
fn when_the_safety_copy_fails_nothing_is_migrated() {
    let world = old_world();
    let before = fs::read(&world.db_path).unwrap();
    // A directory where the temporary copy must go: it cannot be written.
    fs::create_dir(world.tmp_backup_path()).unwrap();

    let err = Core::open(&world.db_path)
        .err()
        .expect("the open must fail");
    let message = err.to_string();
    assert!(
        message.contains("Impossible de sauvegarder la base"),
        "{message}"
    );
    assert!(message.contains("rien n'a été modifié"), "{message}");

    assert_eq!(
        fs::read(&world.db_path).unwrap(),
        before,
        "database untouched"
    );
    assert!(!world.backup_path().exists());
}

#[test]
fn register_finds_a_row_by_path_and_follows_the_disk() {
    let core = Core::open_in_memory().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("Lux.7z");

    // Not on disk yet: missing, with the size given.
    let id = register(&core, &file, "Lux.7z", Some(11)).unwrap();
    let row = get(&core, id).unwrap().unwrap();
    assert_eq!(row.state, ArchiveState::Missing);
    assert_eq!(row.size_bytes, Some(11));
    assert_eq!(row.hash, None);
    assert_eq!(row.file_name, "Lux.7z");

    // The file lands; the same path, spelled differently, is the same row.
    fs::write(&file, b"seven-bytes").unwrap();
    let other_spelling = PathBuf::from(
        file.display()
            .to_string()
            .replace('\\', "/")
            .to_ascii_lowercase(),
    );
    assert_eq!(
        register(&core, &other_spelling, "lux.7z", None).unwrap(),
        id
    );
    let row = get(&core, id).unwrap().unwrap();
    assert_eq!(row.state, ArchiveState::Ready);
    assert_eq!(row.size_bytes, Some(11));
    assert_eq!(find_by_path(&core, &file).unwrap().unwrap().id, id);

    // A second file is a second row.
    let second = dir.path().join("Lux (2).7z");
    assert_ne!(register(&core, &second, "Lux (2).7z", None).unwrap(), id);
}

#[test]
fn a_transfer_in_flight_is_incomplete_until_it_is_registered_whole() {
    let core = Core::open_in_memory().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("big.zip");
    fs::write(&file, b"half").unwrap();

    let id = register_incomplete(&core, &file, "big.zip").unwrap();
    assert_eq!(
        get(&core, id).unwrap().unwrap().state,
        ArchiveState::Incomplete
    );
    assert_eq!(register_incomplete(&core, &file, "big.zip").unwrap(), id);

    fs::write(&file, b"half-and-half").unwrap();
    assert_eq!(register(&core, &file, "big.zip", None).unwrap(), id);
    let row = get(&core, id).unwrap().unwrap();
    assert_eq!(row.state, ArchiveState::Ready);
    assert_eq!(row.size_bytes, Some(13));

    // A finished row is not demoted by a late "in flight" call.
    register_incomplete(&core, &file, "big.zip").unwrap();
    assert_eq!(get(&core, id).unwrap().unwrap().state, ArchiveState::Ready);
}

#[test]
fn attaching_to_something_that_does_not_exist_is_an_error() {
    let core = Core::open_in_memory().unwrap();
    let id = register(&core, Path::new("a.zip"), "a.zip", None).unwrap();
    assert!(attach_mod(&core, 42, id).is_err());
    assert!(attach_download(&core, 42, id).is_err());
    assert!(attach_mod(&core, 1, 9999).is_err());
}

#[test]
fn a_finished_download_creates_and_attaches_its_archive() {
    let core = Core::open_in_memory().unwrap();
    let lo = loadout::create(&core, "skyrimse", "Main").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lux.7z");

    let started =
        crate::download::begin(&core, "https://example.test/x", "lux.7z", &path, lo.id).unwrap();
    // Under way: both rows already point at one incomplete archive.
    let during = for_mod(&core, started.mod_id).unwrap().unwrap();
    assert_eq!(during.state, ArchiveState::Incomplete);
    assert_eq!(ledger_archive(&core, started.download_id), Some(during.id));

    fs::write(&path, b"seven-bytes").unwrap();
    let finished =
        crate::download::complete(&core, started.download_id, Some(11), None, None).unwrap();

    // AP2: the row is not `ready` yet, it waits for its content hash.
    let waiting = for_mod(&core, finished.mod_id).unwrap().unwrap();
    assert_eq!(waiting.id, during.id, "same row");
    assert_eq!(waiting.state, ArchiveState::Hashing);
    assert_eq!(finished.archive_to_verify, Some(waiting.id));
    assert_eq!(
        verify(&core, dir.path(), waiting.id).unwrap(),
        Some(Verdict::Registered)
    );

    let after = for_mod(&core, finished.mod_id).unwrap().unwrap();
    assert_eq!(after.id, during.id, "same row, now ready");
    assert_eq!(after.state, ArchiveState::Ready);
    assert_eq!(after.size_bytes, Some(11));
    assert_eq!(instances_using(&core, after.id).unwrap().len(), 1);
    assert_eq!(archive_rows(&core).len(), 1);
}

#[test]
fn a_capture_filed_later_shares_one_archive_with_its_mod() {
    let core = Core::open_in_memory().unwrap();
    let lo = loadout::create(&core, "skyrimse", "Main").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lux.7z");
    fs::write(&path, b"seven-bytes").unwrap();

    let id = crate::download::capture(&core, "https://example.test/x", "lux.7z", &path, Some(11))
        .unwrap()
        .id();
    let mod_id = crate::download::attach_to_loadout(&core, id, lo.id, None).unwrap();

    let archive = for_mod(&core, mod_id).unwrap().unwrap();
    assert_eq!(archive.state, ArchiveState::Ready);
    assert_eq!(archive_rows(&core).len(), 1, "one file, one row");
    assert_eq!(ledger_archive(&core, id), Some(archive.id));
}

/// AP1 froze the name-and-size dedup here (a capture on file and a transfer
/// of the same name and size shared one row). AP2 merges on content only: the
/// second transfer is a copy once both hashes are known, and then it leaves
/// no stray row.
#[test]
fn a_duplicate_transfer_reuses_the_first_archive_and_leaves_no_stray_row() {
    let core = Core::open_in_memory().unwrap();
    let lo = loadout::create(&core, "skyrimse", "Main").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let first = dir.path().join("lux.7z");
    fs::write(&first, b"seven-bytes").unwrap();
    let lo2 = loadout::create(&core, "skyrimse", "Other").unwrap();
    let one = crate::download::begin(&core, "u", "lux.7z", &first, lo.id).unwrap();
    let one_done = crate::download::complete(&core, one.download_id, Some(11), None, None).unwrap();
    verify(&core, data.path(), one_done.archive_to_verify.unwrap()).unwrap();
    let second = dir.path().join("lux (2).7z");
    fs::write(&second, b"seven-bytes").unwrap();
    let started = crate::download::begin(&core, "u", "lux (2).7z", &second, lo2.id).unwrap();

    let finished =
        crate::download::complete(&core, started.download_id, Some(11), None, None).unwrap();
    assert_eq!(finished.download_id, started.download_id);
    assert_eq!(
        archive_rows(&core).len(),
        2,
        "still two rows until the hash is known"
    );
    verify(&core, data.path(), finished.archive_to_verify.unwrap()).unwrap();

    let archive = for_mod(&core, started.mod_id).unwrap().unwrap();
    assert_eq!(archive.path, first);
    assert_eq!(archive.state, ArchiveState::Ready);
    assert_eq!(ledger_archive(&core, started.download_id), Some(archive.id));
    assert_eq!(ledger_archive(&core, one.download_id), Some(archive.id));
    let rows = archive_rows(&core);
    assert_eq!(
        rows.len(),
        1,
        "the duplicate's own row was dropped: {rows:?}"
    );
    // The duplicate file is in the trash, not deleted.
    assert!(!second.exists());
    let trashed: Vec<String> = fs::read_dir(crate::files::trash_dir(data.path()))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(trashed.len(), 1);
    assert!(trashed[0].ends_with("-lux (2).7z"), "{trashed:?}");
}

#[test]
fn retargeting_a_transfer_moves_its_archive_row() {
    let core = Core::open_in_memory().unwrap();
    let lo = loadout::create(&core, "skyrimse", "Main").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let planned = dir.path().join("lux.7z");
    let written = dir.path().join("lux (1).7z");
    let started = crate::download::begin(&core, "u", "lux.7z", &planned, lo.id).unwrap();

    crate::download::retarget_path(&core, started.download_id, &written).unwrap();

    let archive = for_mod(&core, started.mod_id).unwrap().unwrap();
    assert_eq!(archive.path, written);
    assert_eq!(archive.state, ArchiveState::Incomplete);
    assert_eq!(ledger_archive(&core, started.download_id), Some(archive.id));
}

#[test]
fn discarding_only_drops_unused_unfinished_rows() {
    let core = Core::open_in_memory().unwrap();
    let lo = loadout::create(&core, "skyrimse", "Main").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.zip");
    fs::write(&file, b"a").unwrap();
    let ready = register(&core, &file, "a.zip", None).unwrap();
    assert!(!discard_if_unused(&core, ready).unwrap(), "ready is kept");

    let b = dir.path().join("b.zip");
    let mod_id = core
        .insert_archived_mod("B", &b.display().to_string(), None, None)
        .unwrap();
    core.insert_loadout_entry(lo.id, mod_id, false, 0).unwrap();
    let in_use = for_mod(&core, mod_id).unwrap().unwrap();
    assert_eq!(in_use.state, ArchiveState::Missing);
    assert!(
        !discard_if_unused(&core, in_use.id).unwrap(),
        "in use is kept"
    );

    let stray = register(&core, &dir.path().join("c.zip"), "c.zip", None).unwrap();
    assert!(discard_if_unused(&core, stray).unwrap());
    assert!(get(&core, stray).unwrap().is_none());
}

fn event_payloads(core: &Core, kind: &str) -> Vec<String> {
    core.select_events(&[kind], 50)
        .unwrap()
        .into_iter()
        .map(|event| event.3)
        .collect()
}

#[test]
fn one_file_written_three_ways_is_one_archive() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("modlab.db");
    let old = Connection::open(&db_path).unwrap();
    old.execute_batch(OLD_SCHEMA).unwrap();
    for (id, path) in [
        (1, r"C:\Dl\Mod.zip"),
        (2, "c:/dl/MOD.zip"),
        (3, r"\\?\C:\Dl\Mod.zip"),
        (4, r"C:\Dl\Mod2.zip"),
    ] {
        old.execute(
            "INSERT INTO mod_ (id, name, source_path, archive_path) VALUES (?1, 'm', ?2, ?2)",
            (id, path),
        )
        .unwrap();
    }
    drop(old);

    let core = Core::open(&db_path).unwrap();

    let rows = archive_rows(&core);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].0, "Mod.zip", "the first spelling is the one kept");
    let first = for_mod(&core, 1).unwrap().unwrap();
    for id in [2, 3] {
        assert_eq!(for_mod(&core, id).unwrap().unwrap().id, first.id);
    }
    assert_ne!(for_mod(&core, 4).unwrap().unwrap().id, first.id);
    assert_eq!(first.path, PathBuf::from(r"C:\Dl\Mod.zip"));
}

#[test]
fn a_failure_in_the_middle_of_the_fill_rolls_back_and_the_next_start_finishes() {
    let world = old_world();
    let disk_before = world.disk();
    // Updating mod 5 fails: the fill gets that far, then must undo everything.
    let raw = Connection::open(&world.db_path).unwrap();
    raw.execute_batch(
        "CREATE TRIGGER boom BEFORE UPDATE ON mod_ WHEN NEW.id = 5 \
         BEGIN SELECT RAISE(ABORT, 'boom'); END;",
    )
    .unwrap();

    let message = Core::open(&world.db_path)
        .err()
        .expect("the open must fail")
        .to_string();
    assert!(message.contains("n'a pas pu être remplie"), "{message}");
    assert!(message.contains("rien n'a été modifié"), "{message}");

    // Half-way state is not left behind: the table is empty, no mod is
    // attached, no mod is lost, and the safety copy is there.
    let count = |sql: &str| -> i64 { raw.query_row(sql, [], |row| row.get(0)).unwrap() };
    assert_eq!(count("SELECT COUNT(*) FROM archive"), 0);
    assert_eq!(
        count("SELECT COUNT(*) FROM mod_ WHERE archive_id IS NOT NULL"),
        0
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM download WHERE archive_id IS NOT NULL"),
        0
    );
    assert_eq!(count("SELECT COUNT(*) FROM mod_"), 7);
    assert!(world.backup_path().is_file());
    let copy = fs::read(world.backup_path()).unwrap();

    // The cause goes away; the next start completes the job.
    raw.execute_batch("DROP TRIGGER boom").unwrap();
    drop(raw);
    let core = Core::open(&world.db_path).unwrap();
    let names: Vec<String> = archive_rows(&core).into_iter().map(|r| r.0).collect();
    assert_eq!(
        names,
        ["shared.zip", "Gone.zip", "X.zip", "X (2).zip", "part.zip"]
    );
    assert_eq!(mod_archive(&core, 5).as_deref(), Some("X (2).zip"));
    assert_eq!(mod_archive(&core, 2).as_deref(), Some("shared.zip"));
    assert_eq!(mod_archive(&core, 6), None);
    assert_eq!(backfill(&core).unwrap(), Backfill::default());
    assert_eq!(
        fs::read(world.backup_path()).unwrap(),
        copy,
        "the copy is not retaken"
    );
    assert_eq!(world.disk(), disk_before);
}

#[test]
fn a_safety_copy_already_there_is_kept_and_said_so() {
    let world = old_world();
    fs::write(world.backup_path(), b"an older copy").unwrap();

    let core = Core::open(&world.db_path).unwrap();

    assert_eq!(
        fs::read(world.backup_path()).unwrap(),
        b"an older copy",
        "never overwritten"
    );
    assert!(!world.tmp_backup_path().exists());
    assert_eq!(archive_rows(&core).len(), 5, "the migration still ran");
    let journal: Vec<_> = event_payloads(&core, "transaction.committed")
        .into_iter()
        .filter(|p| !p.contains("base_branch_renamed"))
        .collect();
    assert_eq!(journal.len(), 1);
    assert!(journal[0].contains("copie de sauvegarde déjà présente, conservée"));
    assert!(journal[0].contains("modlab.db.before-archives.bak"));
    assert!(
        journal[0].contains("du 20"),
        "it says from when: {}",
        journal[0]
    );
}

#[test]
fn a_failed_link_never_fails_the_transfer_and_the_next_fill_repairs_it() {
    let core = Core::open_in_memory().unwrap();
    let lo = loadout::create(&core, "skyrimse", "Main").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lux.7z");
    let started = crate::download::begin(&core, "u", "lux.7z", &path, lo.id).unwrap();
    fs::write(&path, b"seven-bytes").unwrap();
    // From now on pointing a row at an archive fails.
    core.db
        .execute_batch(
            "CREATE TRIGGER no_mod BEFORE UPDATE OF archive_id ON mod_ \
             BEGIN SELECT RAISE(ABORT, 'boom'); END; \
             CREATE TRIGGER no_download BEFORE UPDATE OF archive_id ON download \
             BEGIN SELECT RAISE(ABORT, 'boom'); END;",
        )
        .unwrap();

    let finished =
        crate::download::complete(&core, started.download_id, Some(11), None, None).unwrap();

    // Exactly what it returned before archives existed.
    assert_eq!(finished.download_id, started.download_id);
    assert_eq!(finished.mod_id, started.mod_id);
    assert_eq!(finished.archive_path, path);
    assert_eq!(finished.archive_to_verify, None);
    assert_eq!(
        crate::download::phase(&core, started.download_id)
            .unwrap()
            .as_deref(),
        Some(crate::download::PHASE_ARCHIVED)
    );
    let entries = loadout::entries(&core, lo.id).unwrap();
    assert_eq!(entries[0].status, loadout::STATUS_ARCHIVED);
    assert_eq!(entries[0].size_bytes, Some(11));
    let failures = event_payloads(&core, "archives.attach_failed");
    assert!(!failures.is_empty(), "the failure is journaled");
    assert!(failures[0].contains("boom"));
}

#[test]
fn a_capture_still_works_when_its_archive_cannot_be_written_and_the_fill_catches_up() {
    let core = Core::open_in_memory().unwrap();
    let lo = loadout::create(&core, "skyrimse", "Main").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lux.7z");
    fs::write(&path, b"seven-bytes").unwrap();
    core.db
        .execute_batch(
            "CREATE TRIGGER no_archive BEFORE INSERT ON archive \
             BEGIN SELECT RAISE(ABORT, 'boom'); END;",
        )
        .unwrap();

    let id = crate::download::capture(&core, "u", "lux.7z", &path, Some(11))
        .unwrap()
        .id();
    let mod_id = crate::download::attach_to_loadout(&core, id, lo.id, None).unwrap();
    let started =
        crate::download::begin(&core, "u2", "other.7z", &dir.path().join("other.7z"), lo.id)
            .unwrap();

    assert_eq!(loadout::entries(&core, lo.id).unwrap().len(), 2);
    assert!(for_mod(&core, mod_id).unwrap().is_none());
    assert_eq!(ledger_archive(&core, id), None);
    assert!(for_mod(&core, started.mod_id).unwrap().is_none());
    assert!(event_payloads(&core, "archives.attach_failed").len() >= 2);

    // The next fill attaches what the failures left behind.
    core.db.execute_batch("DROP TRIGGER no_archive").unwrap();
    let report = backfill(&core).unwrap();
    assert_eq!(report.created, 2);
    let archive = for_mod(&core, mod_id).unwrap().unwrap();
    assert_eq!(archive.state, ArchiveState::Ready);
    assert_eq!(ledger_archive(&core, id), Some(archive.id));
    assert!(for_mod(&core, started.mod_id).unwrap().is_some());
}

#[test]
fn a_database_in_wal_mode_is_copied_whole() {
    let world = old_world();
    let raw = Connection::open(&world.db_path).unwrap();
    let mode: String = raw
        .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    // Fresh rows that may still sit in the write-ahead log, not the main file.
    raw.execute(
        "INSERT INTO mod_ (id, name, source_path) VALUES (8, 'late', 'F:/mods/late')",
        [],
    )
    .unwrap();

    let core = Core::open(&world.db_path).unwrap();
    assert_eq!(archive_rows(&core).len(), 5);
    drop(core);
    drop(raw);

    let copy = Connection::open(world.backup_path()).unwrap();
    let mods: i64 = copy
        .query_row("SELECT COUNT(*) FROM mod_", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mods, 8, "the copy has the rows the log held");
}

#[test]
fn a_locked_database_fails_the_open_and_changes_nothing() {
    let world = old_world();
    let before = fs::read(&world.db_path).unwrap();
    let lock = Connection::open(&world.db_path).unwrap();
    lock.execute_batch("BEGIN EXCLUSIVE").unwrap();

    // SQLite waits its default 5 s for the lock, then gives up.
    let error = Core::open(&world.db_path)
        .err()
        .expect("a locked database cannot be opened");
    assert!(error.to_string().contains("locked"), "{error}");
    assert!(!world.backup_path().exists());
    assert!(!world.tmp_backup_path().exists());

    lock.execute_batch("ROLLBACK").unwrap();
    drop(lock);
    assert_eq!(fs::read(&world.db_path).unwrap(), before);
    // Once the lock is gone the migration goes through.
    assert_eq!(archive_rows(&Core::open(&world.db_path).unwrap()).len(), 5);
}
