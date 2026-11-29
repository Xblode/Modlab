//! AP2: the content hash at the end of a download, duplicates sent to the
//! trash, the `hashing` state. Fixtures and temporary databases only.

use super::*;
use crate::adapter_registry::AdapterRegistry;
use crate::{download, files, loadout, mod_table};
use std::fs;
use std::time::Duration;

/// A temporary world: an in-memory database, a downloads folder, a data root.
pub(super) struct World {
    pub(super) core: Core,
    pub(super) downloads: tempfile::TempDir,
    pub(super) data: tempfile::TempDir,
}

/// One download that has just finished.
pub(super) struct Landed {
    pub(super) mod_id: i64,
    pub(super) download_id: i64,
    pub(super) to_verify: Option<i64>,
}

pub(super) fn world() -> World {
    World {
        core: Core::open_in_memory().unwrap(),
        downloads: tempfile::tempdir().unwrap(),
        data: tempfile::tempdir().unwrap(),
    }
}

impl World {
    pub(super) fn path(&self, name: &str) -> PathBuf {
        self.downloads.path().join(name)
    }

    /// The browser wrote `bytes` as `name` and the transfer finished.
    pub(super) fn land(&self, loadout_id: i64, url: &str, name: &str, bytes: &[u8]) -> Landed {
        let path = self.path(name);
        let started = download::begin(&self.core, url, name, &path, loadout_id).unwrap();
        fs::write(&path, bytes).unwrap();
        let finished = download::complete(
            &self.core,
            started.download_id,
            i64::try_from(bytes.len()).ok(),
            None,
            None,
        )
        .unwrap();
        Landed {
            mod_id: started.mod_id,
            download_id: started.download_id,
            to_verify: finished.archive_to_verify,
        }
    }

    pub(super) fn verify(&self, landed: &Landed) -> Verdict {
        verify(&self.core, self.data.path(), landed.to_verify.unwrap())
            .unwrap()
            .unwrap()
    }

    pub(super) fn trash(&self) -> PathBuf {
        files::trash_dir(self.data.path())
    }

    /// The trash gives each file a `<pid>-<millis>-<n>-` prefix; these are
    /// the original names, sorted.
    pub(super) fn trashed_names(&self) -> Vec<String> {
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

    /// Where the trash put the file that was called `name`.
    pub(super) fn in_trash(&self, name: &str) -> PathBuf {
        let found: Vec<PathBuf> = fs::read_dir(self.trash())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .is_some_and(|n| n.to_string_lossy().ends_with(&format!("-{name}")))
            })
            .collect();
        assert_eq!(found.len(), 1, "{name} in the trash: {found:?}");
        found.into_iter().next().unwrap()
    }

    pub(super) fn archive_count(&self) -> i64 {
        self.core
            .db
            .query_row("SELECT COUNT(*) FROM archive", [], |row| row.get(0))
            .unwrap()
    }

    pub(super) fn ledger(&self, download_id: i64) -> download::Download {
        download::list(&self.core)
            .unwrap()
            .into_iter()
            .find(|row| row.id == download_id)
            .unwrap()
    }
}

pub(super) fn archive_of(core: &Core, mod_id: i64) -> Archive {
    for_mod(core, mod_id).unwrap().unwrap()
}

pub(super) fn event_kinds(core: &Core, kind: &str) -> Vec<String> {
    core.select_events(&[kind], 50)
        .unwrap()
        .into_iter()
        .map(|event| event.3)
        .collect()
}

#[test]
fn the_first_file_of_a_content_is_ready_with_its_hash_and_nothing_moves() {
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();

    let one = w.land(lo.id, "https://example.test/a", "lux.7z", b"seven-bytes");
    let waiting = archive_of(&w.core, one.mod_id);
    assert_eq!(waiting.state, ArchiveState::Hashing);
    assert_eq!(waiting.hash, None);
    assert_eq!(one.to_verify, Some(waiting.id));

    assert_eq!(w.verify(&one), Verdict::Registered);

    let after = archive_of(&w.core, one.mod_id);
    assert_eq!(after.state, ArchiveState::Ready);
    assert_eq!(after.size_bytes, Some(11));
    assert_eq!(
        after.hash.as_deref(),
        Some(blake3::hash(b"seven-bytes").to_hex().as_str())
    );
    assert!(w.path("lux.7z").is_file());
    assert!(w.trashed_names().is_empty());
}

#[test]
fn an_identical_x_2_zip_is_merged_the_copy_goes_to_the_trash_and_each_mod_keeps_its_link() {
    let w = world();
    // Two instances: each keeps its own line (the same instance is another test).
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let lo2 = loadout::create(&w.core, "skyrimse", "Other").unwrap();
    let one = w.land(lo.id, "https://example.test/first", "X.zip", b"same-bytes");
    assert_eq!(w.verify(&one), Verdict::Registered);

    let two = w.land(
        lo2.id,
        "https://example.test/second",
        "X (2).zip",
        b"same-bytes",
    );
    assert_eq!(archive_of(&w.core, two.mod_id).state, ArchiveState::Hashing);
    let verdict = w.verify(&two);

    let kept = archive_of(&w.core, one.mod_id);
    match &verdict {
        Verdict::Merged {
            kept_id,
            kept_path,
            discarded_path,
            trashed_to,
            retired,
        } => {
            assert!(retired.is_empty(), "another instance: no line is retired");
            assert_eq!(*kept_id, kept.id);
            assert_eq!(kept_path, &w.path("X.zip"));
            assert_eq!(discarded_path, &w.path("X (2).zip"));
            assert_eq!(trashed_to, &w.in_trash("X (2).zip"));
        }
        other => panic!("expected a merge, got {other:?}"),
    }

    // On disk: one file kept, the copy in the trash with its bytes.
    assert_eq!(fs::read(w.path("X.zip")).unwrap(), b"same-bytes");
    assert!(!w.path("X (2).zip").exists());
    assert_eq!(w.trashed_names(), vec!["X (2).zip".to_string()]);
    assert_eq!(fs::read(w.in_trash("X (2).zip")).unwrap(), b"same-bytes");

    // One archive. Two mod rows, two ledger rows, each its own url and name.
    assert_eq!(w.archive_count(), 1);
    assert_eq!(archive_of(&w.core, two.mod_id).id, kept.id);
    let first_row = w.ledger(one.download_id);
    let second_row = w.ledger(two.download_id);
    assert_eq!(first_row.mod_id, Some(one.mod_id));
    assert_eq!(second_row.mod_id, Some(two.mod_id));
    assert_eq!(first_row.url, "https://example.test/first");
    assert_eq!(second_row.url, "https://example.test/second");
    assert_eq!(second_row.file_name, "X (2).zip");
    assert_eq!(second_row.path, w.path("X.zip"), "the mirror follows");
    let n: i64 = w
        .core
        .db
        .query_row(
            "SELECT COUNT(*) FROM download WHERE archive_id = ?1",
            [kept.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(n, 2, "two ledger rows share the archive");
    let mut rows = loadout::entries(&w.core, lo.id).unwrap();
    rows.extend(loadout::entries(&w.core, lo2.id).unwrap());
    assert_eq!(rows.len(), 2);
    for row in &rows {
        assert_eq!(row.status, loadout::STATUS_ARCHIVED);
        assert_eq!(row.archive_path.as_deref(), Some(w.path("X.zip").as_path()));
        assert_eq!(row.source_path, w.path("X.zip"));
    }
}

#[test]
fn the_same_name_with_other_content_stays_a_second_archive() {
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let one = w.land(lo.id, "https://example.test/v1", "X.zip", b"version-one");
    let two = w.land(
        lo.id,
        "https://example.test/v2",
        "X (2).zip",
        b"version-two",
    );
    assert_eq!(w.verify(&one), Verdict::Registered);
    assert_eq!(w.verify(&two), Verdict::Registered);

    let a = archive_of(&w.core, one.mod_id);
    let b = archive_of(&w.core, two.mod_id);
    assert_ne!(a.id, b.id);
    assert_ne!(a.hash, b.hash);
    assert_eq!(a.state, ArchiveState::Ready);
    assert_eq!(b.state, ArchiveState::Ready);
    assert!(w.path("X.zip").is_file() && w.path("X (2).zip").is_file());
    assert!(w.trashed_names().is_empty());
    assert_eq!(w.archive_count(), 2);
}

#[test]
fn same_size_and_name_with_other_bytes_is_never_merged() {
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let one = w.land(lo.id, "u1", "X.zip", b"aaaaaaaaaa");
    let two = w.land(lo.id, "u2", "X (2).zip", b"bbbbbbbbbb");
    assert_eq!(w.verify(&one), Verdict::Registered);
    assert_eq!(w.verify(&two), Verdict::Registered);

    assert_eq!(w.archive_count(), 2);
    assert_eq!(fs::read(w.path("X.zip")).unwrap(), b"aaaaaaaaaa");
    assert_eq!(fs::read(w.path("X (2).zip")).unwrap(), b"bbbbbbbbbb");
    assert!(w.trashed_names().is_empty());
}

#[test]
fn when_the_known_archive_lost_its_file_the_new_one_takes_its_place() {
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let lo2 = loadout::create(&w.core, "skyrimse", "Other").unwrap();
    let one = w.land(lo.id, "https://example.test/first", "X.zip", b"same-bytes");
    assert_eq!(w.verify(&one), Verdict::Registered);
    let old = archive_of(&w.core, one.mod_id);
    // The file goes away behind ModLab's back; the row still says `ready`.
    fs::remove_file(w.path("X.zip")).unwrap();

    let two = w.land(
        lo2.id,
        "https://example.test/second",
        "X (2).zip",
        b"same-bytes",
    );
    let verdict = w.verify(&two);

    assert_eq!(
        verdict,
        Verdict::Replaced {
            archive_id: old.id,
            previous_path: w.path("X.zip"),
            retired: Vec::new(),
        }
    );
    // Nothing went to the trash; the file is where it landed.
    assert!(w.trashed_names().is_empty());
    assert_eq!(fs::read(w.path("X (2).zip")).unwrap(), b"same-bytes");
    // The old archive row is the survivor: same id, same hash, new path.
    assert_eq!(w.archive_count(), 1);
    let now = get(&w.core, old.id).unwrap().unwrap();
    assert_eq!(now.hash, old.hash);
    assert_eq!(now.path, w.path("X (2).zip"));
    assert_eq!(now.file_name, "X (2).zip");
    assert_eq!(now.state, ArchiveState::Ready);
    assert_eq!(now.first_seen_at, old.first_seen_at);
    // Everyone follows, the first mod included.
    for landed in [&one, &two] {
        assert_eq!(archive_of(&w.core, landed.mod_id).id, old.id);
        assert_eq!(w.ledger(landed.download_id).path, w.path("X (2).zip"));
    }
    let mut rows = loadout::entries(&w.core, lo.id).unwrap();
    rows.extend(loadout::entries(&w.core, lo2.id).unwrap());
    assert_eq!(rows.len(), 2);
    assert!(rows
        .iter()
        .all(|row| row.archive_path.as_deref() == Some(w.path("X (2).zip").as_path())));
    assert!(rows
        .iter()
        .all(|row| row.source_path == w.path("X (2).zip")));
}

#[test]
fn a_re_download_on_the_same_path_gets_a_fresh_hash_not_the_stale_one() {
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let one = w.land(lo.id, "u1", "X.zip", b"old-content");
    assert_eq!(w.verify(&one), Verdict::Registered);
    let old_hash = archive_of(&w.core, one.mod_id).hash;
    fs::remove_file(w.path("X.zip")).unwrap();

    // A newer file with the same name lands where the old one was.
    let two = w.land(lo.id, "u2", "X.zip", b"newer-content!");
    let waiting = archive_of(&w.core, two.mod_id);
    assert_eq!(waiting.state, ArchiveState::Hashing);
    assert_eq!(waiting.hash, None, "the old hash is not trusted");
    assert_eq!(w.verify(&two), Verdict::Registered);

    let now = archive_of(&w.core, two.mod_id);
    assert_ne!(now.hash, old_hash);
    assert_eq!(now.size_bytes, Some(14));
    assert_eq!(
        now.hash.as_deref(),
        Some(blake3::hash(b"newer-content!").to_hex().as_str())
    );
}

#[test]
fn a_missing_row_that_finds_a_file_again_loses_its_hash() {
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let one = w.land(lo.id, "u1", "X.zip", b"old-content");
    assert_eq!(w.verify(&one), Verdict::Registered);
    let id = archive_of(&w.core, one.mod_id).id;
    w.core
        .db
        .execute("UPDATE archive SET state = 'missing' WHERE id = ?1", [id])
        .unwrap();
    fs::write(w.path("X.zip"), b"something else").unwrap();

    register(&w.core, &w.path("X.zip"), "X.zip", None).unwrap();

    let now = get(&w.core, id).unwrap().unwrap();
    assert_eq!(now.state, ArchiveState::Ready);
    assert_eq!(now.hash, None);
}

#[test]
fn two_instances_share_one_archive_and_both_are_listed_as_using_it() {
    let w = world();
    let one_instance = loadout::create(&w.core, "skyrimse", "Skyrim A").unwrap();
    let other_instance = loadout::create(&w.core, "skyrimse", "Skyrim B").unwrap();
    assert_ne!(one_instance.instance_id, other_instance.instance_id);

    let first = w.land(
        one_instance.id,
        "https://example.test/x",
        "X.zip",
        b"shared!",
    );
    assert_eq!(w.verify(&first), Verdict::Registered);
    let second = w.land(
        other_instance.id,
        "https://example.test/x",
        "X (2).zip",
        b"shared!",
    );
    assert!(matches!(w.verify(&second), Verdict::Merged { .. }));

    let archive = archive_of(&w.core, first.mod_id);
    assert_eq!(archive_of(&w.core, second.mod_id).id, archive.id);
    assert_eq!(w.archive_count(), 1);
    assert_eq!(
        instances_using(&w.core, archive.id).unwrap(),
        vec![one_instance.instance_id, other_instance.instance_id]
    );
    // One mod row per instance.
    assert_eq!(loadout::entries(&w.core, one_instance.id).unwrap().len(), 1);
    assert_eq!(
        loadout::entries(&w.core, other_instance.id).unwrap().len(),
        1
    );
    assert!(w.path("X.zip").is_file());
    assert!(!w.path("X (2).zip").exists());
    assert_eq!(w.trashed_names(), vec!["X (2).zip".to_string()]);
}

#[test]
fn a_mod_is_not_installable_while_its_archive_is_being_verified() {
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let one = w.land(lo.id, "u", "X.zip", b"bytes");

    let err = download::archived_mod(&w.core, one.mod_id).unwrap_err();
    assert!(err.to_string().contains("vérification"), "{err}");
    assert!(verifying_mods(&w.core).unwrap().contains(&one.mod_id));
    let table = mod_table::mod_table(&w.core, &AdapterRegistry::new(Vec::new()), lo.id).unwrap();
    assert!(table[0].verifying, "the table says so");
    assert_eq!(table[0].status, "archived");

    assert_eq!(w.verify(&one), Verdict::Registered);

    let pending = download::archived_mod(&w.core, one.mod_id).unwrap();
    assert_eq!(pending.archive_path, w.path("X.zip"));
    assert!(verifying_mods(&w.core).unwrap().is_empty());
    let table = mod_table::mod_table(&w.core, &AdapterRegistry::new(Vec::new()), lo.id).unwrap();
    assert!(!table[0].verifying);
}

#[test]
fn a_failed_hash_frees_the_row_without_a_hash_and_says_why() {
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let one = w.land(lo.id, "u", "X.zip", b"bytes");
    let job = plan_verification(&w.core, one.to_verify.unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(job.size, Some(5));

    let verdict = finish_verification(
        &w.core,
        w.data.path(),
        &job,
        Err("lecture impossible".to_string()),
    );

    assert_eq!(
        verdict,
        Verdict::Unverified {
            reason: "lecture impossible".to_string()
        }
    );
    let now = archive_of(&w.core, one.mod_id);
    assert_eq!(now.state, ArchiveState::Ready, "the row is not stuck");
    assert_eq!(now.hash, None);
    assert_eq!(now.size_bytes, Some(5));
    assert!(download::archived_mod(&w.core, one.mod_id).is_ok());
    let journal = event_kinds(&w.core, "archives.verification_skipped");
    assert_eq!(journal.len(), 1);
    assert!(journal[0].contains("lecture impossible"));
    assert!(w.path("X.zip").is_file());
}

#[test]
fn a_file_that_vanishes_while_hashing_ends_missing_not_stuck() {
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let one = w.land(lo.id, "u", "X.zip", b"bytes");
    let job = plan_verification(&w.core, one.to_verify.unwrap())
        .unwrap()
        .unwrap();
    fs::remove_file(w.path("X.zip")).unwrap();

    let hashed = verify::compute_hash_after(&job, Duration::ZERO);
    assert!(hashed.is_err(), "no file, two tries, then an error");
    let verdict = finish_verification(&w.core, w.data.path(), &job, hashed);

    assert!(matches!(verdict, Verdict::Unverified { .. }));
    assert_eq!(archive_of(&w.core, one.mod_id).state, ArchiveState::Missing);
}

#[cfg(windows)]
#[test]
fn a_file_locked_by_another_program_is_retried_once_then_released_without_a_hash() {
    use std::os::windows::fs::OpenOptionsExt;
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let one = w.land(lo.id, "u", "X.zip", b"bytes");
    let job = plan_verification(&w.core, one.to_verify.unwrap())
        .unwrap()
        .unwrap();

    // Locked for good: both tries fail and the row is freed without a hash.
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(w.path("X.zip"))
        .unwrap();
    let hashed = verify::compute_hash_after(&job, Duration::from_millis(10));
    assert!(hashed.is_err());
    let verdict = finish_verification(&w.core, w.data.path(), &job, hashed);
    assert!(matches!(verdict, Verdict::Unverified { .. }), "{verdict:?}");
    let now = archive_of(&w.core, one.mod_id);
    assert_eq!(now.state, ArchiveState::Ready);
    assert_eq!(now.hash, None);
    drop(lock);

    // Locked only for a moment: the one retry succeeds.
    let two = w.land(lo.id, "u2", "Y.zip", b"other bytes");
    let job = plan_verification(&w.core, two.to_verify.unwrap())
        .unwrap()
        .unwrap();
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(w.path("Y.zip"))
        .unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        drop(lock);
    });
    let hashed = verify::compute_hash_after(&job, Duration::from_millis(600));
    release.join().unwrap();
    assert_eq!(
        hashed.unwrap(),
        blake3::hash(b"other bytes").to_hex().to_string()
    );
}

#[test]
fn a_hash_with_another_size_refuses_the_merge_and_keeps_both_files() {
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let one = w.land(lo.id, "u1", "X.zip", b"same-bytes");
    assert_eq!(w.verify(&one), Verdict::Registered);
    // Impossible in practice: the stored size disagrees with the content.
    let known = archive_of(&w.core, one.mod_id);
    w.core
        .db
        .execute(
            "UPDATE archive SET size_bytes = 999 WHERE id = ?1",
            [known.id],
        )
        .unwrap();
    let two = w.land(lo.id, "u2", "X (2).zip", b"same-bytes");

    let verdict = w.verify(&two);

    match verdict {
        Verdict::Unverified { reason } => assert!(reason.contains("fusion refusée"), "{reason}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(w.path("X.zip").is_file() && w.path("X (2).zip").is_file());
    assert!(w.trashed_names().is_empty());
    assert_eq!(w.archive_count(), 2);
    let own = archive_of(&w.core, two.mod_id);
    assert_eq!(own.state, ArchiveState::Ready);
    assert_eq!(own.hash, None);
    assert_ne!(own.id, known.id);
    assert_eq!(
        event_kinds(&w.core, "archives.verification_skipped").len(),
        1
    );
}

#[test]
fn when_the_trash_refuses_the_copy_stays_where_it_is_and_nothing_is_relinked() {
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let one = w.land(lo.id, "u1", "X.zip", b"same-bytes");
    assert_eq!(w.verify(&one), Verdict::Registered);
    let two = w.land(lo.id, "u2", "X (2).zip", b"same-bytes");
    // The data root is a file: the trash folder cannot be created.
    let blocked = w.downloads.path().join("not-a-folder");
    fs::write(&blocked, b"x").unwrap();
    let job = plan_verification(&w.core, two.to_verify.unwrap())
        .unwrap()
        .unwrap();
    let hashed = compute_hash(&job);

    let verdict = finish_verification(&w.core, &blocked, &job, hashed);

    match verdict {
        Verdict::Unverified { reason } => assert!(reason.contains("corbeille"), "{reason}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert_eq!(fs::read(w.path("X (2).zip")).unwrap(), b"same-bytes");
    assert_eq!(fs::read(w.path("X.zip")).unwrap(), b"same-bytes");
    assert_eq!(w.archive_count(), 2);
    let own = archive_of(&w.core, two.mod_id);
    assert_eq!(own.path, w.path("X (2).zip"));
    assert_eq!(own.state, ArchiveState::Ready);
}

#[test]
fn when_the_database_refuses_after_the_trash_the_file_is_put_back() {
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let one = w.land(lo.id, "u1", "X.zip", b"same-bytes");
    assert_eq!(w.verify(&one), Verdict::Registered);
    let two = w.land(lo.id, "u2", "X (2).zip", b"same-bytes");
    // From now on, re-pointing a ledger row fails.
    w.core
        .db
        .execute_batch(
            "CREATE TRIGGER no_relink BEFORE UPDATE OF archive_id ON download \
             BEGIN SELECT RAISE(ABORT, 'boom'); END;",
        )
        .unwrap();

    let verdict = w.verify(&two);

    assert!(matches!(verdict, Verdict::Unverified { .. }), "{verdict:?}");
    // Nothing lost: the copy is back where it was, the trash is empty.
    assert_eq!(fs::read(w.path("X (2).zip")).unwrap(), b"same-bytes");
    assert!(w.trashed_names().is_empty());
    let own = archive_of(&w.core, two.mod_id);
    assert_eq!(own.path, w.path("X (2).zip"));
    assert_eq!(own.state, ArchiveState::Ready);
    assert_eq!(w.archive_count(), 2, "the transaction rolled back");
    let rows = loadout::entries(&w.core, lo.id).unwrap();
    assert!(rows
        .iter()
        .any(|row| row.archive_path.as_deref() == Some(w.path("X (2).zip").as_path())));
}

#[test]
fn a_result_for_a_row_that_is_no_longer_waiting_changes_nothing() {
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let one = w.land(lo.id, "u1", "X.zip", b"bytes");
    let job = plan_verification(&w.core, one.to_verify.unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(w.verify(&one), Verdict::Registered);
    let before = archive_of(&w.core, one.mod_id);

    // A late duplicate of the result.
    let verdict = finish_verification(&w.core, w.data.path(), &job, Ok("0".repeat(64)));

    assert_eq!(verdict, Verdict::Stale);
    assert_eq!(archive_of(&w.core, one.mod_id), before);
    assert!(plan_verification(&w.core, before.id).unwrap().is_none());
}

#[test]
fn a_row_left_hashing_by_a_crash_is_freed_at_the_next_start() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("modlab.db");
    let present = dir.path().join("present.zip");
    fs::write(&present, b"abc").unwrap();
    {
        let core = Core::open(&db_path).unwrap();
        let a = register(&core, &present, "present.zip", None).unwrap();
        let b = register(&core, &dir.path().join("gone.zip"), "gone.zip", Some(9)).unwrap();
        core.db
            .execute("UPDATE archive SET state = 'hashing'", [])
            .unwrap();
        assert_eq!(get(&core, a).unwrap().unwrap().state, ArchiveState::Hashing);
        assert_eq!(get(&core, b).unwrap().unwrap().state, ArchiveState::Hashing);
    }

    let core = Core::open(&db_path).unwrap();

    let rows = archive_rows_by_name(&core);
    assert_eq!(
        rows[0],
        ("gone.zip".to_string(), "missing".to_string(), None)
    );
    assert_eq!(
        rows[1],
        ("present.zip".to_string(), "ready".to_string(), None),
        "ready without a hash, left to a later step"
    );
    assert_eq!(
        event_kinds(&core, "archives.verification_interrupted").len(),
        1
    );
    // Opening again finds nothing to free and journals nothing more.
    drop(core);
    let core = Core::open(&db_path).unwrap();
    assert_eq!(
        event_kinds(&core, "archives.verification_interrupted").len(),
        1
    );
}

fn archive_rows_by_name(core: &Core) -> Vec<(String, String, Option<String>)> {
    let mut stmt = core
        .db
        .prepare("SELECT file_name, state, hash FROM archive ORDER BY file_name")
        .unwrap();
    stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

#[test]
fn nothing_is_ever_deleted_a_merged_copy_is_found_in_the_trash_with_its_bytes() {
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let body: Vec<u8> = (0..3_000_000_u32).map(|i| (i % 251) as u8).collect();
    let one = w.land(lo.id, "u1", "Big.7z", &body);
    assert_eq!(w.verify(&one), Verdict::Registered);
    let two = w.land(lo.id, "u2", "Big (2).7z", &body);

    let verdict = w.verify(&two);

    let Verdict::Merged { trashed_to, .. } = verdict else {
        panic!("expected a merge");
    };
    assert_eq!(fs::read(&trashed_to).unwrap(), body);
    assert_eq!(fs::read(w.path("Big.7z")).unwrap(), body);
}

#[test]
fn trashing_a_redundant_copy_needs_the_same_content_and_the_kept_file() {
    let w = world();
    let kept = w.path("kept.zip");
    let copy = w.path("copy.zip");
    let same_size = w.path("same-size.zip");
    let other_size = w.path("other-size.zip");
    fs::write(&kept, b"abcdef").unwrap();
    fs::write(&copy, b"abcdef").unwrap();
    fs::write(&same_size, b"abcdeX").unwrap();
    fs::write(&other_size, b"abc").unwrap();
    let root = w.data.path();

    // Same size, other bytes: nothing moves.
    assert_eq!(
        trash_duplicate_file(root, &same_size, &kept).unwrap(),
        TrashOutcome::Different
    );
    assert_eq!(
        trash_duplicate_file(root, &other_size, &kept).unwrap(),
        TrashOutcome::Different
    );
    assert!(same_size.is_file() && other_size.is_file());

    // The kept file itself is never trashed, whatever the spelling.
    let respelled = PathBuf::from(kept.display().to_string().to_ascii_uppercase());
    assert!(matches!(
        trash_duplicate_file(root, &respelled, &kept).unwrap(),
        TrashOutcome::Kept(_)
    ));
    // The kept file must exist.
    assert!(matches!(
        trash_duplicate_file(root, &copy, &w.path("gone.zip")).unwrap(),
        TrashOutcome::Kept(_)
    ));
    assert!(kept.is_file() && copy.is_file());
    assert!(w.trashed_names().is_empty());

    // Identical content: the copy goes to the trash, the kept file stays.
    let outcome = trash_duplicate_file(root, &copy, &kept).unwrap();
    assert_eq!(outcome, TrashOutcome::Trashed(w.in_trash("copy.zip")));
    assert!(!copy.exists());
    assert_eq!(fs::read(w.in_trash("copy.zip")).unwrap(), b"abcdef");
    assert!(kept.is_file());
}

#[test]
fn a_row_that_names_the_discarded_file_without_a_link_follows_the_merge() {
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let one = w.land(lo.id, "u1", "X.zip", b"same-bytes");
    assert_eq!(w.verify(&one), Verdict::Registered);
    let lo2 = loadout::create(&w.core, "skyrimse", "Other").unwrap();
    let two = w.land(lo2.id, "u2", "X (2).zip", b"same-bytes");
    // A mod whose link to the archive failed earlier: it has the path, no id.
    let orphan = w
        .core
        .insert_archived_mod(
            "orphan",
            &w.path("X (2).zip").display().to_string(),
            None,
            None,
        )
        .unwrap();
    w.core
        .insert_loadout_entry(lo2.id, orphan, false, 5)
        .unwrap();
    w.core
        .db
        .execute("UPDATE mod_ SET archive_id = NULL WHERE id = ?1", [orphan])
        .unwrap();

    assert!(matches!(w.verify(&two), Verdict::Merged { .. }));

    let kept = archive_of(&w.core, one.mod_id);
    assert_eq!(archive_of(&w.core, orphan).id, kept.id);
    let rows = loadout::entries(&w.core, lo2.id).unwrap();
    let row = rows.iter().find(|row| row.mod_id == orphan).unwrap();
    assert_eq!(row.archive_path.as_deref(), Some(w.path("X.zip").as_path()));
    assert_eq!(w.archive_count(), 1);
}

#[test]
fn a_second_line_for_the_same_mod_in_one_instance_is_retired_and_the_first_is_untouched() {
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let one = w.land(lo.id, "https://example.test/first", "X.zip", b"same-bytes");
    assert_eq!(w.verify(&one), Verdict::Registered);
    let before = loadout::entries(&w.core, lo.id).unwrap();
    let two = w.land(
        lo.id,
        "https://example.test/second",
        "X (2).zip",
        b"same-bytes",
    );
    assert_eq!(loadout::entries(&w.core, lo.id).unwrap().len(), 2);

    let verdict = w.verify(&two);

    let Verdict::Merged { retired, .. } = verdict else {
        panic!("expected a merge, got {verdict:?}");
    };
    assert_eq!(retired.len(), 1);
    assert_eq!(retired[0].mod_id, two.mod_id);
    assert_eq!(retired[0].kept_mod_id, one.mod_id);
    assert_eq!(retired[0].loadout_id, Some(lo.id));
    // One line left, the first, exactly as it was (state, enabled, position).
    let after = loadout::entries(&w.core, lo.id).unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].mod_id, one.mod_id);
    assert_eq!(after[0].status, before[0].status);
    assert_eq!(after[0].enabled, before[0].enabled);
    assert_eq!(after[0].position, before[0].position);
    assert_eq!(after[0].archive_path, before[0].archive_path);
    // The second line is hidden, not erased: recoverable. Its ledger row is gone.
    let deleted: Option<String> = w
        .core
        .db
        .query_row(
            "SELECT deleted_at FROM mod_ WHERE id = ?1",
            [two.mod_id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(deleted.is_some());
    assert!(download::list(&w.core)
        .unwrap()
        .iter()
        .all(|row| row.id != two.download_id));
    assert_eq!(download::list(&w.core).unwrap().len(), 1);
    // The file is kept, the copy is in the trash, one archive, journaled.
    assert!(w.path("X.zip").is_file());
    assert_eq!(w.trashed_names(), vec!["X (2).zip".to_string()]);
    assert_eq!(w.archive_count(), 1);
    let journal = event_kinds(&w.core, "transaction.committed");
    assert!(
        journal
            .iter()
            .any(|p| p.contains("archives.duplicate_line_retired")
                && p.contains("déjà dans cette instance")),
        "{journal:?}"
    );
}

#[test]
fn another_branch_of_the_same_instance_counts_as_the_same_instance() {
    let w = world();
    let main = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let one = w.land(main.id, "u1", "X.zip", b"same-bytes");
    assert_eq!(w.verify(&one), Verdict::Registered);
    let branch = loadout::create_branch(&w.core, main.id, "Essai").unwrap();
    assert_eq!(branch.instance_id, main.instance_id);
    let two = w.land(branch.id, "u2", "X (2).zip", b"same-bytes");

    let Verdict::Merged { retired, .. } = w.verify(&two) else {
        panic!("expected a merge");
    };

    assert_eq!(retired.len(), 1);
    assert_eq!(retired[0].mod_id, two.mod_id);
    assert!(loadout::entries(&w.core, branch.id)
        .unwrap()
        .iter()
        .all(|row| row.mod_id != two.mod_id));
    assert!(loadout::entries(&w.core, main.id)
        .unwrap()
        .iter()
        .any(|row| row.mod_id == one.mod_id));
}

#[test]
fn a_line_that_was_removed_earlier_does_not_make_the_new_one_a_duplicate() {
    let w = world();
    let lo = loadout::create(&w.core, "skyrimse", "Main").unwrap();
    let one = w.land(lo.id, "u1", "X.zip", b"same-bytes");
    assert_eq!(w.verify(&one), Verdict::Registered);
    download::remove(&w.core, one.mod_id).unwrap();
    let two = w.land(lo.id, "u2", "X (2).zip", b"same-bytes");

    let Verdict::Merged { retired, .. } = w.verify(&two) else {
        panic!("expected a merge");
    };

    assert!(retired.is_empty(), "only a live line counts");
    let rows = loadout::entries(&w.core, lo.id).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].mod_id, two.mod_id);
    assert_eq!(
        rows[0].archive_path.as_deref(),
        Some(w.path("X.zip").as_path())
    );
}
