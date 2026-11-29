//! AP3: the background pass over archives that were already there. Fixtures
//! and temporary databases only: nothing here opens a real database or reads
//! a real downloads folder.

use super::reconcile::PAUSE_POLL;
use super::verify_tests::event_kinds;
use super::*;
use super::{file_stamp, judged_stamp};
use crate::adapter_registry::AdapterRegistry;
use crate::{download, install_flow, loadout, mod_table, store};
use rusqlite::Connection;
use std::cell::Cell;
use std::io::{Cursor, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

/// A temporary world: a database, a downloads folder, a data root (the trash
/// lives there).
struct W {
    core: Mutex<Core>,
    downloads: tempfile::TempDir,
    data: tempfile::TempDir,
}

fn w() -> W {
    W {
        core: Mutex::new(Core::open_in_memory().unwrap()),
        downloads: tempfile::tempdir().unwrap(),
        data: tempfile::tempdir().unwrap(),
    }
}

/// A whole zip, deterministic from `seed` (a fixed date too: the same bytes in
/// two worlds), stored (not compressed) so that two seeds of the same length
/// give two files of the same size.
fn zip_bytes(seed: u32, len: usize) -> Vec<u8> {
    let mut state = seed;
    let body: Vec<u8> = (0..len)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        .collect();
    let mut out = Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut out);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .last_modified_time(zip::DateTime::default());
        writer.start_file("a.bin", options).unwrap();
        writer.write_all(&body).unwrap();
        writer.finish().unwrap();
    }
    out.into_inner()
}

/// A whole 7z, from a folder holding one noisy file.
fn sevenz_bytes(work: &Path, seed: u32) -> Vec<u8> {
    let src = work.join(format!("src{seed}"));
    fs::create_dir_all(&src).unwrap();
    let mut state = seed;
    let body: Vec<u8> = (0..60_000)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        .collect();
    fs::write(src.join("a.bin"), body).unwrap();
    let out = work.join(format!("seed{seed}.7z"));
    sevenz_rust::compress_to_path(&src, &out).unwrap();
    fs::read(&out).unwrap()
}

impl W {
    fn c(&self) -> MutexGuard<'_, Core> {
        self.core.lock().unwrap()
    }

    fn path(&self, name: &str) -> PathBuf {
        self.downloads.path().join(name)
    }

    /// A mod recorded before the content hash existed: the file is on disk,
    /// the archive row is `ready` and has no hash. Returns `(mod, download)`.
    fn legacy(&self, loadout_id: i64, name: &str, bytes: &[u8]) -> (i64, i64) {
        let path = self.path(name);
        fs::write(&path, bytes).unwrap();
        let core = self.c();
        let dl = download::capture(
            &core,
            &format!("https://example.test/{name}"),
            name,
            &path,
            None,
        )
        .unwrap()
        .id();
        let mod_id = download::attach_to_loadout(&core, dl, loadout_id, None).unwrap();
        (mod_id, dl)
    }

    fn pass(&self) -> Report {
        let stop = AtomicBool::new(false);
        run_pass(&self.core, self.data.path(), &Control::new(&stop)).unwrap()
    }

    fn archive_named(&self, name: &str) -> Archive {
        find_by_path(&self.c(), &self.path(name)).unwrap().unwrap()
    }

    fn archive_count(&self) -> i64 {
        self.c()
            .db
            .query_row("SELECT COUNT(*) FROM archive", [], |row| row.get(0))
            .unwrap()
    }

    fn reconciled_events(&self) -> usize {
        event_kinds(&self.c(), "transaction.committed")
            .iter()
            .filter(|payload| payload.contains("archives.reconciled"))
            .count()
    }

    fn trash(&self) -> PathBuf {
        crate::files::trash_dir(self.data.path())
    }

    /// The original names of what is in the trash, sorted.
    fn trashed_names(&self) -> Vec<String> {
        let mut names: Vec<String> = match fs::read_dir(self.trash()) {
            Ok(entries) => entries
                .map(|e| {
                    let name = e.unwrap().file_name().to_string_lossy().into_owned();
                    name.splitn(4, '-').nth(3).unwrap_or(&name).to_string()
                })
                .collect(),
            Err(_) => Vec::new(),
        };
        names.sort();
        names
    }

    fn in_trash(&self, name: &str) -> PathBuf {
        let found: Vec<PathBuf> = fs::read_dir(self.trash())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().ends_with(&format!("-{name}")))
            })
            .collect();
        assert_eq!(found.len(), 1, "{name} in the trash: {found:?}");
        found.into_iter().next().unwrap()
    }

    fn mod_deleted(&self, mod_id: i64) -> bool {
        let deleted: Option<String> = self
            .c()
            .db
            .query_row(
                "SELECT deleted_at FROM mod_ WHERE id = ?1",
                [mod_id],
                |row| row.get(0),
            )
            .unwrap();
        deleted.is_some()
    }

    fn mod_status(&self, mod_id: i64) -> String {
        self.c()
            .db
            .query_row("SELECT status FROM mod_ WHERE id = ?1", [mod_id], |row| {
                row.get(0)
            })
            .unwrap()
    }

    fn problem_of(&self, loadout_id: i64, mod_id: i64) -> Option<String> {
        let table =
            mod_table::mod_table(&self.c(), &AdapterRegistry::new(Vec::new()), loadout_id).unwrap();
        table
            .into_iter()
            .find(|row| row.mod_id == mod_id)
            .unwrap()
            .archive_problem
    }
}

// --- a database from before the archive list ------------------------------

/// Build a database written before the archive list existed (the old schema),
/// whose mods and downloads point at real zips, then open it the way the app
/// does (migration, backfill). Returns the opened world and the ids.
struct Old {
    w: W,
    first: (i64, i64),
    second: (i64, i64),
    other_instance: (i64, i64),
    loadout_a: i64,
    loadout_b: i64,
}

fn old_world() -> Old {
    let world = w();
    let db_path = world.data.path().join("modlab.db");
    {
        let old = Connection::open(&db_path).unwrap();
        old.execute_batch(super::tests::OLD_SCHEMA).unwrap();
        old.execute_batch(
            "INSERT INTO instance (id, game_id, name) VALUES (1, 'skyrimse', 'A');
             INSERT INTO instance (id, game_id, name) VALUES (2, 'skyrimse', 'B');
             INSERT INTO loadout (id, game_id, name, instance_id) VALUES (1, 'skyrimse', 'A', 1);
             INSERT INTO loadout (id, game_id, name, instance_id) VALUES (2, 'skyrimse', 'B', 2);",
        )
        .unwrap();
        let bytes = zip_bytes(1, 6_000);
        for name in ["X.zip", "X (2).zip", "X (3).zip"] {
            fs::write(world.path(name), &bytes).unwrap();
        }
        // Mods 1 and 2 are two lines of one instance; 3 is the other instance.
        let rows = [
            (1, "X", "X.zip", 1),
            (2, "X (2)", "X (2).zip", 1),
            (3, "X (3)", "X (3).zip", 2),
        ];
        for (id, name, file, loadout) in rows {
            let path = world.path(file).display().to_string();
            old.execute(
                "INSERT INTO mod_ (id, name, source_path, status, archive_path) \
                 VALUES (?1, ?2, ?3, 'archived', ?3)",
                (id, name, &path),
            )
            .unwrap();
            old.execute(
                "INSERT INTO loadout_entry (loadout_id, mod_id, enabled, position) \
                 VALUES (?1, ?2, 0, ?2)",
                (loadout, id),
            )
            .unwrap();
            old.execute(
                "INSERT INTO download (id, url, file_name, path, loadout_id, mod_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?1)",
                (
                    id,
                    format!("https://example.test/{file}"),
                    file,
                    &path,
                    loadout,
                ),
            )
            .unwrap();
        }
    }
    let core = Core::open(&db_path).unwrap();
    let world = W {
        core: Mutex::new(core),
        ..world
    };
    Old {
        w: world,
        first: (1, 1),
        second: (2, 2),
        other_instance: (3, 3),
        loadout_a: 1,
        loadout_b: 2,
    }
}

#[test]
fn an_old_base_with_identical_copies_ends_with_one_archive_the_copies_in_the_trash() {
    let old = old_world();
    let w = &old.w;
    // After the migration: three rows, all `ready`, none with a hash.
    assert_eq!(w.archive_count(), 3);
    for name in ["X.zip", "X (2).zip", "X (3).zip"] {
        let row = w.archive_named(name);
        assert_eq!((row.state, row.hash), (ArchiveState::Ready, None));
    }
    let bytes = fs::read(w.path("X.zip")).unwrap();

    let report = w.pass();

    assert_eq!(report.hashed, 3);
    assert_eq!(
        report.merged,
        vec![
            MergedPair {
                kept: "X.zip".into(),
                trashed: "X (2).zip".into()
            },
            MergedPair {
                kept: "X.zip".into(),
                trashed: "X (3).zip".into()
            },
        ]
    );
    // On disk: the oldest stays, the other two are in the trash with their bytes.
    assert!(w.path("X.zip").is_file());
    assert!(!w.path("X (2).zip").exists());
    assert!(!w.path("X (3).zip").exists());
    assert_eq!(
        w.trashed_names(),
        vec!["X (2).zip".to_string(), "X (3).zip".to_string()]
    );
    assert_eq!(fs::read(w.in_trash("X (2).zip")).unwrap(), bytes);
    assert_eq!(fs::read(w.in_trash("X (3).zip")).unwrap(), bytes);

    // One archive, with its hash; every row points at it, mirrors included.
    assert_eq!(w.archive_count(), 1);
    let kept = w.archive_named("X.zip");
    assert_eq!(kept.state, ArchiveState::Ready);
    assert_eq!(
        kept.hash.as_deref(),
        Some(blake3::hash(&bytes).to_hex().as_str())
    );
    let core = w.c();
    let kept_path = w.path("X.zip").display().to_string();
    for (mod_id, download_id) in [old.first, old.second, old.other_instance] {
        assert_eq!(for_mod(&core, mod_id).unwrap().unwrap().id, kept.id);
        let (archive_path, source_path): (String, String) = core
            .db
            .query_row(
                "SELECT archive_path, source_path FROM mod_ WHERE id = ?1",
                [mod_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(archive_path, kept_path);
        assert_eq!(source_path, kept_path);
        // The ledger row of the hidden line is dropped with it (checked below).
        if mod_id == old.second.0 {
            continue;
        }
        let (ledger_archive, ledger_path): (i64, String) = core
            .db
            .query_row(
                "SELECT archive_id, path FROM download WHERE id = ?1",
                [download_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(ledger_archive, kept.id);
        assert_eq!(ledger_path, kept_path);
    }
    // One live line per instance: the second line of A is hidden (and
    // recoverable), the first is untouched, B keeps its own.
    assert_eq!(loadout::entries(&core, old.loadout_a).unwrap().len(), 1);
    assert_eq!(
        loadout::entries(&core, old.loadout_a).unwrap()[0].mod_id,
        old.first.0
    );
    assert_eq!(loadout::entries(&core, old.loadout_b).unwrap().len(), 1);
    drop(core);
    assert!(w.mod_deleted(old.second.0));
    assert!(!w.mod_deleted(old.first.0));
    assert!(!w.mod_deleted(old.other_instance.0));
    assert_eq!(report.retired_lines.len(), 1);
    // The ledger row of the hidden line is gone, the other two stay.
    assert_eq!(download::list(&w.c()).unwrap().len(), 2);
    assert_eq!(w.reconciled_events(), 1);
}

#[test]
fn a_second_pass_does_nothing_and_writes_nothing() {
    let old = old_world();
    let w = &old.w;
    w.pass();
    let events = w.c().event_count().unwrap();
    let disk = fs::read_dir(w.downloads.path()).unwrap().count();

    let again = w.pass();

    assert!(again.is_empty(), "{again:?}");
    assert_eq!(w.c().event_count().unwrap(), events);
    assert_eq!(w.reconciled_events(), 1);
    assert_eq!(fs::read_dir(w.downloads.path()).unwrap().count(), disk);
}

#[test]
fn the_older_row_stays_whatever_its_name_and_first_seen_at_wins_over_the_id() {
    let w = w();
    let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
    let bytes = zip_bytes(2, 3_000);
    // The copy-looking name is recorded first: it is the older archive.
    w.legacy(lo.id, "X (2).zip", &bytes);
    w.legacy(lo.id, "X.zip", &bytes);
    let report = w.pass();
    assert_eq!(
        report.merged,
        vec![MergedPair {
            kept: "X (2).zip".into(),
            trashed: "X.zip".into()
        }]
    );
    assert!(w.path("X (2).zip").is_file());
    assert!(!w.path("X.zip").exists());
    assert_eq!(w.trashed_names(), vec!["X.zip".to_string()]);

    // `first_seen_at` before the id: the row with the smaller id is not the older.
    let w = self::w();
    let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
    w.legacy(lo.id, "first.zip", &bytes);
    w.legacy(lo.id, "second.zip", &bytes);
    w.c()
        .db
        .execute(
            "UPDATE archive SET first_seen_at = '2020-01-01T00:00:00.000Z' WHERE file_name = 'second.zip'",
            [],
        )
        .unwrap();
    let report = w.pass();
    assert_eq!(
        report.merged,
        vec![MergedPair {
            kept: "second.zip".into(),
            trashed: "first.zip".into()
        }]
    );
    assert!(w.path("second.zip").is_file());
    assert_eq!(w.trashed_names(), vec!["first.zip".to_string()]);
}

#[test]
fn an_older_row_hashed_after_a_newer_one_still_stays_and_takes_the_hash() {
    let w = w();
    let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
    let bytes = zip_bytes(3, 3_000);
    let (old_mod, _) = w.legacy(lo.id, "old.zip", &bytes);
    let (new_mod, _) = w.legacy(lo.id, "new.zip", &bytes);
    // The newer archive already has its hash (the older one does not yet).
    let hash = store::hash_file(&w.path("new.zip")).unwrap();
    w.c()
        .db
        .execute(
            "UPDATE archive SET hash = ?1, size_bytes = ?2 WHERE file_name = 'new.zip'",
            (&hash, i64::try_from(bytes.len()).unwrap()),
        )
        .unwrap();

    let report = w.pass();

    assert_eq!(
        report.merged,
        vec![MergedPair {
            kept: "old.zip".into(),
            trashed: "new.zip".into()
        }]
    );
    assert!(w.path("old.zip").is_file());
    assert_eq!(w.trashed_names(), vec!["new.zip".to_string()]);
    assert_eq!(w.archive_count(), 1);
    let kept = w.archive_named("old.zip");
    assert_eq!(kept.hash.as_deref(), Some(hash.as_str()));
    assert_eq!(kept.state, ArchiveState::Ready);
    assert_eq!(kept.size_bytes, Some(i64::try_from(bytes.len()).unwrap()));
    // The older line is untouched, the newer one (same instance) is hidden.
    assert!(!w.mod_deleted(old_mod));
    assert!(w.mod_deleted(new_mod));
    assert_eq!(for_mod(&w.c(), old_mod).unwrap().unwrap().id, kept.id);
}

#[test]
fn an_installed_line_is_never_hidden_as_a_duplicate() {
    let w = w();
    let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
    let bytes = zip_bytes(40, 3_000);
    let (first, _) = w.legacy(lo.id, "X.zip", &bytes);
    let (second, _) = w.legacy(lo.id, "X (2).zip", &bytes);
    // The newer line was installed: its files are in the instance.
    download::mark_installed(&w.c(), second, Path::new("F:/ModLab/mods/second")).unwrap();

    let report = w.pass();

    // The copy of the file is still merged and its row repointed...
    assert_eq!(report.merged.len(), 1);
    assert_eq!(w.archive_count(), 1);
    // (One lock at a time: the test's guards are not reentrant.)
    let first_archive = for_mod(&w.c(), first).unwrap().unwrap().id;
    let second_archive = for_mod(&w.c(), second).unwrap().unwrap().id;
    assert_eq!(first_archive, second_archive);
    // ...but neither line is hidden, and the journal says why.
    assert!(report.retired_lines.is_empty());
    assert!(!w.mod_deleted(first) && !w.mod_deleted(second));
    assert_eq!(loadout::entries(&w.c(), lo.id).unwrap().len(), 2);
    assert_eq!(w.mod_status(second), "installed");
    let journal = event_kinds(&w.c(), "transaction.committed");
    assert!(
        journal
            .iter()
            .any(|p| p.contains("archives.duplicate_line_kept") && p.contains("installée")),
        "{journal:?}"
    );
}

#[test]
fn the_same_name_pattern_with_other_content_stays_two_archives() {
    let w = w();
    let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
    // Same size, same shape of name, other bytes.
    let (a, b) = (zip_bytes(4, 3_000), zip_bytes(5, 3_000));
    assert_eq!(a.len(), b.len());
    assert_ne!(a, b);
    w.legacy(lo.id, "X.zip", &a);
    w.legacy(lo.id, "X (2).zip", &b);

    let report = w.pass();

    assert_eq!(report.hashed, 2);
    assert!(report.merged.is_empty());
    assert!(report.retired_lines.is_empty());
    assert_eq!(w.archive_count(), 2);
    assert!(w.path("X.zip").is_file());
    assert!(w.path("X (2).zip").is_file());
    assert!(w.trashed_names().is_empty());
    assert_ne!(
        w.archive_named("X.zip").hash,
        w.archive_named("X (2).zip").hash
    );
    assert_eq!(loadout::entries(&w.c(), lo.id).unwrap().len(), 2);
}

#[test]
fn a_cut_zip_is_incomplete_and_kept_and_the_install_refuses_it() {
    let w = w();
    let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
    let whole = zip_bytes(6, 20_000);
    let cut = &whole[..whole.len() / 2];
    let (mod_id, _) = w.legacy(lo.id, "cut.zip", cut);

    let report = w.pass();

    assert_eq!(report.cut, vec!["cut.zip".to_string()]);
    assert_eq!(report.hashed, 0);
    let row = w.archive_named("cut.zip");
    assert_eq!(row.state, ArchiveState::Incomplete);
    assert_eq!(row.hash, None);
    // Kept: the file is where it was, with its bytes, and nothing is in the trash.
    assert_eq!(fs::read(w.path("cut.zip")).unwrap(), cut);
    assert!(w.trashed_names().is_empty());
    assert_eq!(w.mod_status(mod_id), "archived");
    assert!(!w.mod_deleted(mod_id));
    // The table says « à retélécharger » and the install says why it refuses.
    assert_eq!(w.problem_of(lo.id, mod_id).as_deref(), Some("incomplete"));
    let err = download::archived_mod(&w.c(), mod_id)
        .unwrap_err()
        .to_string();
    assert!(err.contains("incomplète ou abîmée"), "{err}");
    let err = install_flow::begin_inspection(&w.c(), &AdapterRegistry::new(Vec::new()), mod_id)
        .err()
        .expect("the install flow refuses");
    assert!(err.contains("incomplète ou abîmée"), "{err}");
    assert_eq!(w.reconciled_events(), 1);
}

#[test]
fn a_cut_7z_is_incomplete_and_kept() {
    let w = w();
    let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
    let whole = sevenz_bytes(w.data.path(), 7);
    let (mod_id, _) = w.legacy(lo.id, "cut.7z", &whole[..whole.len() / 2]);
    let (good_id, _) = w.legacy(lo.id, "good.7z", &whole);

    let report = w.pass();

    assert_eq!(report.cut, vec!["cut.7z".to_string()]);
    assert_eq!(w.archive_named("cut.7z").state, ArchiveState::Incomplete);
    assert!(w.path("cut.7z").is_file());
    assert_eq!(w.problem_of(lo.id, mod_id).as_deref(), Some("incomplete"));
    // The whole one is hashed and installable.
    assert_eq!(w.archive_named("good.7z").state, ArchiveState::Ready);
    assert!(w.archive_named("good.7z").hash.is_some());
    assert_eq!(w.problem_of(lo.id, good_id), None);
    assert!(download::archived_mod(&w.c(), good_id).is_ok());
}

#[test]
fn an_archive_shorter_than_the_size_recorded_at_download_is_cut() {
    let w = w();
    let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
    let bytes = zip_bytes(8, 3_000);
    let (_, download_id) = w.legacy(lo.id, "short.zip", &bytes);
    // The ledger remembers a bigger file than the one on disk.
    w.c()
        .set_download_size(download_id, Some(i64::try_from(bytes.len()).unwrap() + 500))
        .unwrap();

    let report = w.pass();

    assert_eq!(report.cut, vec!["short.zip".to_string()]);
    assert_eq!(w.archive_named("short.zip").state, ArchiveState::Incomplete);
}

#[test]
fn a_missing_file_is_marked_missing_and_comes_back_when_the_file_does() {
    let w = w();
    let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
    let bytes = zip_bytes(9, 3_000);
    let (mod_id, _) = w.legacy(lo.id, "gone.zip", &bytes);
    // A row hashed earlier whose file then disappears is found too.
    let (other_id, _) = w.legacy(lo.id, "other.zip", &zip_bytes(10, 3_000));
    assert_eq!(w.pass().hashed, 2);
    fs::remove_file(w.path("gone.zip")).unwrap();
    fs::remove_file(w.path("other.zip")).unwrap();

    let report = w.pass();

    assert_eq!(
        report.missing,
        vec!["gone.zip".to_string(), "other.zip".to_string()]
    );
    assert_eq!(w.archive_named("gone.zip").state, ArchiveState::Missing);
    // The row and its hash are kept; the mod is still there.
    assert!(w.archive_named("gone.zip").hash.is_some());
    assert!(!w.mod_deleted(mod_id) && !w.mod_deleted(other_id));
    assert_eq!(w.problem_of(lo.id, mod_id).as_deref(), Some("missing"));
    let err = download::archived_mod(&w.c(), mod_id)
        .unwrap_err()
        .to_string();
    assert!(err.contains("introuvable"), "{err}");
    // Nothing more to say the next time.
    assert!(w.pass().is_empty());

    // The file is back (the same bytes): the archive is alive again.
    fs::write(w.path("gone.zip"), &bytes).unwrap();
    let report = w.pass();
    assert_eq!(report.revived, vec!["gone.zip".to_string()]);
    assert_eq!(report.hashed, 1);
    let row = w.archive_named("gone.zip");
    assert_eq!(row.state, ArchiveState::Ready);
    assert!(row.hash.is_some());
    assert_eq!(w.problem_of(lo.id, mod_id), None);
    assert!(download::archived_mod(&w.c(), mod_id).is_ok());
}

#[test]
fn a_file_with_the_hash_of_a_missing_archive_brings_it_back() {
    let w = w();
    let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
    let bytes = zip_bytes(11, 3_000);
    let (first, _) = w.legacy(lo.id, "first.zip", &bytes);
    assert_eq!(w.pass().hashed, 1);
    fs::remove_file(w.path("first.zip")).unwrap();
    assert_eq!(w.pass().missing.len(), 1);
    // The same content arrives under another name, as an old unhashed archive.
    let other = loadout::create(&w.c(), "skyrimse", "Other").unwrap();
    let (second, _) = w.legacy(other.id, "again.zip", &bytes);

    let report = w.pass();

    assert_eq!(report.hashed, 1);
    assert_eq!(report.revived, vec!["first.zip".to_string()]);
    assert_eq!(w.archive_count(), 1);
    let row = w.archive_named("again.zip");
    assert_eq!(row.state, ArchiveState::Ready);
    assert!(w.trashed_names().is_empty(), "nothing is trashed");
    assert_eq!(for_mod(&w.c(), first).unwrap().unwrap().id, row.id);
    assert_eq!(for_mod(&w.c(), second).unwrap().unwrap().id, row.id);
    assert_eq!(w.problem_of(lo.id, first), None);
}

// --- mods left « downloading » by an old bug --------------------------------

/// A mod still `downloading` whose file is `bytes` on disk (`None`: no file).
fn stale(w: &W, loadout_id: i64, name: &str, bytes: Option<&[u8]>) -> (i64, i64) {
    let path = w.path(name);
    let started = download::begin(
        &w.c(),
        &format!("https://example.test/{name}"),
        name,
        &path,
        loadout_id,
    )
    .unwrap();
    if let Some(bytes) = bytes {
        fs::write(&path, bytes).unwrap();
    }
    (started.mod_id, started.download_id)
}

#[test]
fn a_stale_download_with_a_whole_file_is_archived_like_a_finished_one() {
    let w = w();
    let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
    let bytes = zip_bytes(12, 5_000);
    let (mod_id, download_id) = stale(&w, lo.id, "ghost.zip", Some(&bytes));
    assert_eq!(w.mod_status(mod_id), "downloading");

    let report = w.pass();

    assert_eq!(report.promoted.len(), 1);
    assert_eq!(report.hashed, 1);
    assert!(report.to_redownload.is_empty());
    assert_eq!(w.mod_status(mod_id), "archived");
    let row = w.archive_named("ghost.zip");
    assert_eq!(row.state, ArchiveState::Ready);
    assert!(row.hash.is_some());
    assert_eq!(for_mod(&w.c(), mod_id).unwrap().unwrap().id, row.id);
    assert_eq!(
        download::phase(&w.c(), download_id).unwrap().as_deref(),
        Some(download::PHASE_ARCHIVED)
    );
    assert_eq!(w.problem_of(lo.id, mod_id), None);
    assert!(download::archived_mod(&w.c(), mod_id).is_ok());
    let journal = event_kinds(&w.c(), "transaction.committed");
    assert!(
        journal
            .iter()
            .any(|p| p.contains("archives.stale_download") && p.contains("archivé")),
        "{journal:?}"
    );
}

#[test]
fn a_stale_download_with_a_cut_or_absent_file_stays_as_a_line_to_download_again() {
    let w = w();
    let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
    let whole = zip_bytes(13, 20_000);
    let cut = &whole[..whole.len() / 3];
    let (cut_mod, cut_dl) = stale(&w, lo.id, "cutghost.zip", Some(cut));
    let (none_mod, none_dl) = stale(&w, lo.id, "noghost.zip", None);
    // A whole file that the ledger says should be bigger is cut too.
    let (big_mod, big_dl) = stale(&w, lo.id, "bigghost.zip", Some(&whole));
    w.c()
        .set_download_size(big_dl, Some(i64::try_from(whole.len()).unwrap() * 2))
        .unwrap();

    let report = w.pass();

    assert_eq!(report.to_redownload.len(), 3);
    assert!(report.promoted.is_empty());
    for (mod_id, dl, file) in [
        (cut_mod, cut_dl, "cutghost.zip"),
        (none_mod, none_dl, "noghost.zip"),
        (big_mod, big_dl, "bigghost.zip"),
    ] {
        // The line is visible and archived, the archive is `incomplete`.
        assert_eq!(w.mod_status(mod_id), "archived", "{file}");
        assert!(!w.mod_deleted(mod_id), "{file}");
        assert_eq!(
            w.archive_named(file).state,
            ArchiveState::Incomplete,
            "{file}"
        );
        assert_eq!(w.problem_of(lo.id, mod_id).as_deref(), Some("incomplete"));
        // Its ledger row is kept (url and page to download again).
        assert!(download::list(&w.c())
            .unwrap()
            .iter()
            .any(|row| row.id == dl && row.mod_id == Some(mod_id)));
        assert!(download::archived_mod(&w.c(), mod_id).is_err());
    }
    // No file was touched or deleted.
    assert_eq!(fs::read(w.path("cutghost.zip")).unwrap(), cut);
    assert_eq!(fs::read(w.path("bigghost.zip")).unwrap(), whole);
    assert!(!w.path("noghost.zip").exists());
    assert!(w.trashed_names().is_empty());
    // Journaled one by one.
    let journal = event_kinds(&w.c(), "transaction.committed");
    assert_eq!(
        journal
            .iter()
            .filter(|p| p.contains("archives.stale_download") && p.contains("à retélécharger"))
            .count(),
        3,
        "{journal:?}"
    );
    // And the second pass leaves them alone.
    let events = w.c().event_count().unwrap();
    assert!(w.pass().is_empty());
    assert_eq!(w.c().event_count().unwrap(), events);
}

#[test]
fn a_transfer_that_is_running_is_never_touched() {
    let w = w();
    let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
    let (mod_id, download_id) = stale(&w, lo.id, "live.zip", Some(&zip_bytes(14, 4_000)));
    let live = |id: i64| id == download_id;
    let stop = AtomicBool::new(false);
    let control = Control::new(&stop).live_transfers(&live);

    let report = run_pass(&w.core, w.data.path(), &control).unwrap();

    assert!(report.is_empty(), "{report:?}");
    assert_eq!(w.mod_status(mod_id), "downloading");
    assert_eq!(w.archive_named("live.zip").state, ArchiveState::Incomplete);
}

// --- stopping, resuming, pausing --------------------------------------------

#[test]
fn a_pass_stopped_halfway_resumes_without_hashing_twice_and_ends_the_same() {
    let make = || {
        let w = w();
        let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
        for seed in 20..24_u32 {
            w.legacy(lo.id, &format!("m{seed}.zip"), &zip_bytes(seed, 4_000));
        }
        w
    };
    let summary = |w: &W| -> Vec<(String, String, Option<String>)> {
        let core = w.c();
        let mut stmt = core
            .db
            .prepare("SELECT file_name, state, hash FROM archive ORDER BY file_name")
            .unwrap();
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    let one_go = make();
    one_go.pass();

    let w = make();
    // The pass is stopped at the second archive (the app closes).
    let stop = AtomicBool::new(false);
    let turns = Cell::new(0);
    let paused = || {
        turns.set(turns.get() + 1);
        if turns.get() >= 3 {
            stop.store(true, Ordering::SeqCst);
        }
        false
    };
    let control = Control::new(&stop).pause_while(&paused);
    let first = run_pass(&w.core, w.data.path(), &control).unwrap();
    assert_eq!(first.hashed, 2);
    assert!(first.interrupted);
    let hashed_after_first: Vec<_> = summary(&w)
        .into_iter()
        .filter(|(_, _, hash)| hash.is_some())
        .collect();
    assert_eq!(hashed_after_first.len(), 2);
    assert_eq!(w.reconciled_events(), 1, "what was done is told");

    // The next start: only what is left is read.
    let second = w.pass();
    assert_eq!(second.hashed, 2);
    assert!(!second.interrupted);
    for done in &hashed_after_first {
        assert!(
            summary(&w).contains(done),
            "{done:?} was hashed again or changed"
        );
    }
    assert_eq!(summary(&w), summary(&one_go));
    assert_eq!(w.reconciled_events(), 2);
    assert!(w.pass().is_empty());
}

#[test]
fn a_stop_requested_before_the_start_changes_nothing() {
    let w = w();
    let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
    w.legacy(lo.id, "a.zip", &zip_bytes(30, 4_000));
    let events = w.c().event_count().unwrap();
    let stop = AtomicBool::new(true);

    let report = run_pass(&w.core, w.data.path(), &Control::new(&stop)).unwrap();

    assert!(report.is_empty());
    assert_eq!(w.c().event_count().unwrap(), events);
    assert_eq!(w.archive_named("a.zip").hash, None);
}

#[test]
fn the_pass_waits_while_a_game_runs_then_goes_on() {
    let w = w();
    let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
    w.legacy(lo.id, "a.zip", &zip_bytes(31, 4_000));
    let stop = AtomicBool::new(false);
    let asked = Cell::new(0);
    // A game is running for the first look, over at the second.
    let paused = || {
        asked.set(asked.get() + 1);
        asked.get() == 1
    };
    let started = std::time::Instant::now();

    let report = run_pass(
        &w.core,
        w.data.path(),
        &Control::new(&stop).pause_while(&paused),
    )
    .unwrap();

    assert!(started.elapsed() >= PAUSE_POLL, "it waited");
    assert!(asked.get() >= 2);
    assert_eq!(report.hashed, 1);
}

#[test]
fn closing_the_app_while_paused_ends_the_wait_at_once() {
    let w = w();
    let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
    w.legacy(lo.id, "a.zip", &zip_bytes(32, 4_000));
    let stop = AtomicBool::new(false);
    let paused = || {
        stop.store(true, Ordering::SeqCst);
        true
    };

    let report = run_pass(
        &w.core,
        w.data.path(),
        &Control::new(&stop).pause_while(&paused),
    )
    .unwrap();

    assert!(report.is_empty());
    assert_eq!(w.archive_named("a.zip").hash, None);
}

#[test]
fn hashing_stops_between_two_chunks_when_asked() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("big.bin");
    fs::write(&file, vec![1_u8; 1_000_000]).unwrap();
    let reads = Cell::new(0);
    let stop = || {
        reads.set(reads.get() + 1);
        reads.get() > 3
    };
    assert_eq!(store::hash_file_until(&file, &stop).unwrap(), None);
    assert!(
        reads.get() <= 5,
        "stopped within a few chunks: {}",
        reads.get()
    );
    assert_eq!(
        store::hash_file_until(&file, &|| false).unwrap(),
        Some(store::hash_file(&file).unwrap())
    );
}

#[test]
fn when_the_trash_refuses_both_files_stay_and_the_pass_says_so() {
    let w = w();
    let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
    let bytes = zip_bytes(33, 4_000);
    w.legacy(lo.id, "a.zip", &bytes);
    w.legacy(lo.id, "b.zip", &bytes);
    // `<data>/trash` is a file: nothing can be moved there.
    fs::write(w.trash(), b"not a folder").unwrap();

    let report = w.pass();

    assert!(report.merged.is_empty());
    assert_eq!(report.problems.len(), 1, "{report:?}");
    assert!(w.path("a.zip").is_file() && w.path("b.zip").is_file());
    assert_eq!(w.archive_count(), 2);
    assert_eq!(w.archive_named("b.zip").hash, None);
    assert_eq!(loadout::entries(&w.c(), lo.id).unwrap().len(), 2);
}

#[test]
fn nothing_is_ever_removed_from_disk_by_the_pass() {
    let old = old_world();
    let w = &old.w;
    let before: u64 = ["X.zip", "X (2).zip", "X (3).zip"]
        .iter()
        .map(|name| fs::metadata(w.path(name)).unwrap().len())
        .sum();
    w.pass();
    // Every byte is still somewhere: one file kept, two in the trash.
    let kept = fs::metadata(w.path("X.zip")).unwrap().len();
    let trashed: u64 = fs::read_dir(w.trash())
        .unwrap()
        .map(|e| e.unwrap().metadata().unwrap().len())
        .sum();
    assert_eq!(kept + trashed, before);
}

// --- the corrections of the independent check --------------------------------

fn kinds_of(w: &W, kind: &str) -> usize {
    event_kinds(&w.c(), kind).len()
}

#[test]
fn the_database_is_copied_once_before_the_first_change_and_not_when_there_is_nothing_to_do() {
    let old = old_world();
    let w = &old.w;
    let backup = w.data.path().join("modlab.db.before-reconcile.bak");
    assert!(!backup.exists());

    let report = w.pass();

    assert_eq!(report.backup.as_deref(), Some(backup.as_path()));
    assert!(backup.is_file(), "the copy is on disk");
    // The copy is the state before the pass: three archives, none hashed.
    let copy = Connection::open(&backup).unwrap();
    let (rows, hashed): (i64, i64) = copy
        .query_row("SELECT COUNT(*), COUNT(hash) FROM archive", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!((rows, hashed), (3, 0));
    // Told in the journal.
    let journal = event_kinds(&w.c(), "transaction.committed");
    assert!(
        journal
            .iter()
            .any(|p| p.contains("archives.reconciled") && p.contains("copie de sécurité")),
        "{journal:?}"
    );
    // A second pass changes nothing and takes no new copy.
    let stamp = fs::metadata(&backup).unwrap().modified().unwrap();
    assert!(w.pass().is_empty());
    assert_eq!(fs::metadata(&backup).unwrap().modified().unwrap(), stamp);

    // Nothing to do on a database that has nothing: no copy at all.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("empty.db");
    let empty = Mutex::new(Core::open(&db).unwrap());
    let stop = AtomicBool::new(false);
    let report = run_pass(&empty, dir.path(), &Control::new(&stop)).unwrap();
    assert!(report.is_empty());
    assert!(!dir.path().join("empty.db.before-reconcile.bak").exists());
}

#[test]
fn when_the_copy_cannot_be_made_the_pass_stops_before_changing_anything() {
    let old = old_world();
    let w = &old.w;
    // A folder where the temporary copy must go: the copy cannot start.
    fs::create_dir(w.data.path().join("modlab.db.before-reconcile.bak.tmp")).unwrap();
    let events = w.c().event_count().unwrap();

    let stop = AtomicBool::new(false);
    let err = run_pass(&w.core, w.data.path(), &Control::new(&stop)).unwrap_err();

    assert!(err.to_string().contains("sauvegarder"), "{err}");
    assert_eq!(kinds_of(w, "archives.reconcile_refused"), 1);
    // Nothing changed: no hash, no trash, three archives, three lines.
    assert_eq!(w.archive_count(), 3);
    for name in ["X.zip", "X (2).zip", "X (3).zip"] {
        assert!(w.path(name).is_file());
        assert_eq!(w.archive_named(name).hash, None);
    }
    assert!(w.trashed_names().is_empty());
    assert_eq!(loadout::entries(&w.c(), old.loadout_a).unwrap().len(), 2);
    // Only the refusal itself was journaled.
    assert_eq!(w.c().event_count().unwrap(), events + 1);
}

/// Two rows for one file: the second path is spelled with a `..`.
fn same_file_two_spellings(w: &W) -> (PathBuf, PathBuf, i64, i64) {
    let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
    let real = w.path("real");
    fs::create_dir_all(&real).unwrap();
    let plain = real.join("X.zip");
    fs::write(&plain, zip_bytes(50, 3_000)).unwrap();
    let dotted = real.join("..").join("real").join("X.zip");
    let core = w.c();
    let mut ids = Vec::new();
    for (url, name, path) in [("u1", "X.zip", &plain), ("u2", "X2.zip", &dotted)] {
        let dl = download::capture(&core, url, name, path, None)
            .unwrap()
            .id();
        ids.push(download::attach_to_loadout(&core, dl, lo.id, None).unwrap());
    }
    (plain, dotted, ids[0], ids[1])
}

#[test]
fn two_rows_for_the_same_physical_file_never_send_it_to_the_trash() {
    let w = w();
    let (plain, _, first, second) = same_file_two_spellings(&w);
    assert_eq!(w.archive_count(), 2);

    let report = w.pass();

    assert!(report.merged.is_empty());
    assert_eq!(report.problems.len(), 1, "{report:?}");
    assert!(report.problems[0].contains("même fichier"), "{report:?}");
    assert!(plain.is_file(), "the file is where it was");
    assert!(w.trashed_names().is_empty());
    assert!(!w.trash().exists(), "the trash was not even created");
    assert_eq!(w.archive_count(), 2);
    assert!(!w.mod_deleted(first) && !w.mod_deleted(second));
    // Told once: the next start does not read it or write about it again.
    let events = w.c().event_count().unwrap();
    assert!(w.pass().is_empty());
    assert_eq!(w.c().event_count().unwrap(), events);
}

#[cfg(windows)]
#[test]
fn a_junction_to_the_same_folder_is_the_same_file_too() {
    let w = w();
    let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
    let real = w.path("real");
    let link = w.path("link");
    fs::create_dir_all(&real).unwrap();
    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link)
        .arg(&real)
        .output();
    if !made.is_ok_and(|out| out.status.success()) {
        eprintln!("no junction here: test skipped");
        return;
    }
    fs::write(real.join("X.zip"), zip_bytes(51, 3_000)).unwrap();
    {
        let core = w.c();
        for (url, name, path) in [
            ("u1", "X.zip", real.join("X.zip")),
            ("u2", "X2.zip", link.join("X.zip")),
        ] {
            let dl = download::capture(&core, url, name, &path, None)
                .unwrap()
                .id();
            download::attach_to_loadout(&core, dl, lo.id, None).unwrap();
        }
    }
    assert_eq!(w.archive_count(), 2);

    let report = w.pass();

    assert!(report.merged.is_empty());
    assert!(real.join("X.zip").is_file());
    assert!(w.trashed_names().is_empty());
    assert_eq!(w.archive_count(), 2);
    // `trash_duplicate_file` agrees.
    let outcome = trash_duplicate_file(w.data.path(), &link.join("X.zip"), &real.join("X.zip"));
    assert!(matches!(outcome, Ok(TrashOutcome::Kept(_))), "{outcome:?}");
    assert!(real.join("X.zip").is_file());
    let _ = std::process::Command::new("cmd")
        .args(["/C", "rmdir"])
        .arg(&link)
        .output();
}

#[test]
fn trash_duplicate_file_refuses_a_second_spelling_of_the_same_file() {
    let w = w();
    let (plain, dotted, _, _) = same_file_two_spellings(&w);
    let outcome = trash_duplicate_file(w.data.path(), &dotted, &plain).unwrap();
    assert!(matches!(outcome, TrashOutcome::Kept(_)), "{outcome:?}");
    assert!(plain.is_file());
    assert!(!w.trash().exists());
}

#[test]
fn a_transfer_on_one_of_the_two_files_blocks_the_merge_and_the_trash() {
    let w = w();
    let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
    let bytes = zip_bytes(52, 3_000);
    w.legacy(lo.id, "a.zip", &bytes);
    w.legacy(lo.id, "b.zip", &bytes);
    // `a.zip` is hashed and known; `b.zip` is hashed while the human downloads
    // the same file again onto the path of `a.zip`.
    let hash = store::hash_file(&w.path("b.zip")).unwrap();
    w.c()
        .db
        .execute(
            "UPDATE archive SET hash = ?1 WHERE file_name = 'a.zip'",
            [&hash],
        )
        .unwrap();
    let job = VerifyJob {
        archive_id: w.archive_named("b.zip").id,
        path: w.path("b.zip"),
        size: u64::try_from(bytes.len()).ok(),
    };
    let again = download::begin(
        &w.c(),
        "https://example.test/a",
        "a.zip",
        &w.path("a.zip"),
        lo.id,
    )
    .unwrap();

    let verdict = super::verify::finish_background(&w.c(), w.data.path(), &job, Ok(hash));

    assert!(matches!(verdict, Verdict::Unverified { .. }), "{verdict:?}");
    assert!(w.path("a.zip").is_file() && w.path("b.zip").is_file());
    assert!(w.trashed_names().is_empty());
    assert_eq!(w.archive_count(), 2);

    // The same through a whole pass, the host knowing the transfer is live: the
    // file being written is not judged at all.
    let live = |id: i64| id == again.download_id;
    let stop = AtomicBool::new(false);
    let control = Control::new(&stop).live_transfers(&live);
    let report = run_pass(&w.core, w.data.path(), &control).unwrap();
    assert!(report.merged.is_empty());
    assert!(w.path("a.zip").is_file() && w.path("b.zip").is_file());
    assert!(w.trashed_names().is_empty());
}

#[test]
fn a_transfer_that_starts_while_a_stale_line_is_read_is_left_alone() {
    let w = w();
    let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
    let (mod_id, download_id) = stale(&w, lo.id, "late.zip", Some(&zip_bytes(53, 4_000)));
    // Not live when the list is made, live by the time the result is applied.
    let asked = Cell::new(0);
    let live = |id: i64| {
        asked.set(asked.get() + 1);
        id == download_id && asked.get() > 1
    };
    let stop = AtomicBool::new(false);
    let control = Control::new(&stop).live_transfers(&live);

    let report = run_pass(&w.core, w.data.path(), &control).unwrap();

    assert!(asked.get() >= 2);
    assert!(report.promoted.is_empty() && report.to_redownload.is_empty());
    assert_eq!(w.mod_status(mod_id), "downloading");
}

#[test]
fn low_priority_wraps_the_reads_only_and_never_the_database_lock() {
    let w = w();
    let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
    w.legacy(lo.id, "a.zip", &zip_bytes(54, 4_000));
    w.legacy(lo.id, "b.zip", &zip_bytes(55, 4_000));
    let (on, off) = (Cell::new(0), Cell::new(0));
    let hook = |enter: bool| {
        // The lock is free at both ends: waiting for it is never low priority.
        assert!(w.core.try_lock().is_ok(), "the lock is not held");
        if enter {
            on.set(on.get() + 1);
        } else {
            off.set(off.get() + 1);
        }
        assert!(on.get() - off.get() <= 1 && off.get() <= on.get());
    };
    let stop = AtomicBool::new(false);
    let report = run_pass(
        &w.core,
        w.data.path(),
        &Control::new(&stop).background_mode(&hook),
    )
    .unwrap();

    assert_eq!(report.hashed, 2);
    assert!(on.get() >= 2);
    assert_eq!(on.get(), off.get(), "every start has its end");
}

#[test]
fn a_file_judged_unreadable_is_not_read_again_until_it_changes() {
    let w = w();
    let lo = loadout::create(&w.c(), "skyrimse", "Main").unwrap();
    let whole = zip_bytes(56, 20_000);
    let (mod_id, _) = w.legacy(lo.id, "cut.zip", &whole[..whole.len() / 2]);
    assert_eq!(w.pass().cut.len(), 1);
    let id = w.archive_named("cut.zip").id;
    // What the pass remembers of the file as it judged it.
    let judged = judged_stamp(&w.c(), id).unwrap();
    assert_eq!(judged, file_stamp(&w.path("cut.zip")));
    assert!(judged.is_some());
    let events = w.c().event_count().unwrap();

    // Starts after starts: nothing read, nothing written.
    for _ in 0..3 {
        assert!(w.pass().is_empty());
    }
    assert_eq!(w.c().event_count().unwrap(), events);
    assert_eq!(w.archive_named("cut.zip").state, ArchiveState::Incomplete);

    // The human puts the whole file there: it is looked at again, and revived.
    fs::write(w.path("cut.zip"), &whole).unwrap();
    let report = w.pass();
    assert_eq!(report.revived, vec!["cut.zip".to_string()]);
    assert_eq!(w.archive_named("cut.zip").state, ArchiveState::Ready);
    assert!(w.archive_named("cut.zip").hash.is_some());
    assert_eq!(w.problem_of(lo.id, mod_id), None);
}

#[test]
fn a_zeroed_start_header_7z_is_judged_cut_not_unsupported() {
    let dir = tempfile::tempdir().unwrap();
    let whole = sevenz_bytes(dir.path(), 60);
    let mut zeroed = whole.clone();
    // 7-Zip writes the start header last: a transfer that stops early leaves it blank.
    for byte in &mut zeroed[8..32] {
        *byte = 0;
    }
    let path = dir.path().join("blank.7z");
    fs::write(&path, &zeroed).unwrap();
    assert!(
        matches!(
            crate::archive::check_integrity(&path),
            crate::archive::Integrity::Damaged(_)
        ),
        "{:?}",
        crate::archive::check_integrity(&path)
    );
}
