//! « Retélécharger », on a scratch data root and an in-memory database. A
//! made-up game that extracts its archives stands in for Skyrim.

use super::*;
use crate::adapter_registry::AdapterRegistry;
use crate::archives::Archive;
use crate::download::{self, attach_to_loadout, capture_unmerged_with_origin, DownloadOrigin};
use crate::game_adapter::{
    ConfigLocation, GameAdapter, GameCapabilities, GameInstall, LocationQuery, ModsLocation,
    PathSlot,
};
use crate::loadout::{LoadoutEntryRow, STATUS_INSTALLED};
use crate::{free_space, install, mod_lifecycle};
use std::fs;
use std::io::Write as _;

struct Extracting;

impl GameAdapter for Extracting {
    fn id(&self) -> &'static str {
        "extracting"
    }
    fn capabilities(&self) -> GameCapabilities {
        GameCapabilities {
            short_name: "G",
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
    fn archive_unneeded_once_installed(&self) -> bool {
        true
    }
}

static EXTRACTING: Extracting = Extracting;

struct Env {
    core: Core,
    data: tempfile::TempDir,
    registry: AdapterRegistry,
}

fn env() -> Env {
    Env {
        core: Core::open_in_memory().unwrap(),
        data: tempfile::tempdir().unwrap(),
        registry: AdapterRegistry::new(vec![&EXTRACTING]),
    }
}

/// A real, whole zip. Byte-for-byte reproducible: the entry timestamp is
/// pinned, otherwise two calls on either side of a 2 s DOS-time tick differ.
fn zip_bytes(seed: u8) -> Vec<u8> {
    let mut buffer = std::io::Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buffer);
        let options =
            zip::write::SimpleFileOptions::default().last_modified_time(zip::DateTime::default());
        writer.start_file("a.txt", options).unwrap();
        writer.write_all(&[seed; 4000]).unwrap();
        writer.finish().unwrap();
    }
    buffer.into_inner()
}

impl Env {
    fn root(&self) -> &Path {
        self.data.path()
    }

    fn instance(&self, name: &str) -> i64 {
        loadout::create(&self.core, "extracting", name).unwrap().id
    }

    /// An archived line on a whole zip `downloads/<file_name>`, with a hash.
    fn archived(&self, loadout_id: i64, file_name: &str) -> (i64, PathBuf) {
        let path = self.root().join("downloads").join(file_name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, zip_bytes(7)).unwrap();
        let mod_id = self.line_on(loadout_id, file_name, &path);
        self.core
            .db
            .execute(
                "UPDATE archive SET hash = ?1, size_bytes = ?2 WHERE id = ?3",
                (
                    format!("hash-of-{file_name}"),
                    fs::metadata(&path).unwrap().len(),
                    self.archive(mod_id).id,
                ),
            )
            .unwrap();
        (mod_id, path)
    }

    fn line_on(&self, loadout_id: i64, file_name: &str, path: &Path) -> i64 {
        let id = capture_unmerged_with_origin(
            &self.core,
            &format!("https://example.test/{file_name}"),
            file_name,
            path,
            None,
            None,
        )
        .unwrap()
        .id();
        attach_to_loadout(&self.core, id, loadout_id, None).unwrap()
    }

    fn install(&self, mod_id: i64) -> PathBuf {
        let dir = install::mod_dir(self.root(), mod_id);
        fs::create_dir_all(dir.join("meshes")).unwrap();
        fs::write(dir.join("meshes").join("a.nif"), b"mesh").unwrap();
        download::mark_installed(&self.core, mod_id, &dir).unwrap();
        dir
    }

    fn archive(&self, mod_id: i64) -> Archive {
        archives::for_mod(&self.core, mod_id).unwrap().unwrap()
    }

    fn row(&self, loadout_id: i64, mod_id: i64) -> Option<LoadoutEntryRow> {
        loadout::entries(&self.core, loadout_id)
            .unwrap()
            .into_iter()
            .find(|row| row.mod_id == mod_id)
    }

    fn live_lines(&self, loadout_id: i64) -> Vec<i64> {
        loadout::entries(&self.core, loadout_id)
            .unwrap()
            .into_iter()
            .map(|row| row.mod_id)
            .collect()
    }

    /// Install, free the archive, uninstall: the state of a line the person
    /// can no longer install, whose archive sits in the trash.
    fn freed_and_uninstalled(&self, loadout_id: i64, mod_id: i64) {
        self.install(mod_id);
        let id = self.archive(mod_id).id;
        let report = free_space::free(&self.core, self.root(), &self.registry, &[id]).unwrap();
        assert_eq!(report.freed.len(), 1, "{report:?}");
        mod_lifecycle::uninstall(&self.core, &self.registry, self.root(), loadout_id, mod_id)
            .unwrap();
    }

    fn prepare(&self, loadout_id: i64, mod_id: i64) -> Result<Redownload> {
        prepare(&self.core, self.root(), loadout_id, mod_id)
    }

    fn set_facts(&self, mod_id: i64, host: &str, page: &str, file_id: Option<&str>) {
        self.core
            .db
            .execute(
                "UPDATE mod_ SET source_host = ?1, page_url = ?2, source_file_id = ?3 WHERE id = ?4",
                (host, page, file_id, mod_id),
            )
            .unwrap();
    }

    fn mark_archive(&self, state: &str) {
        self.core
            .db
            .execute("UPDATE archive SET state = ?1", [state])
            .unwrap();
    }

    /// What the host does when the person downloads the file again from the
    /// source: the transfer starts (a new line), the file lands, the hash is
    /// checked, the second line is retired. Returns the new line's id.
    fn download_again(&self, loadout_id: i64, path: &Path, file_id: Option<&str>) -> i64 {
        let origin = DownloadOrigin {
            source_host: "nexus".to_string(),
            page_url: Some("https://www.nexusmods.com/skyrimspecialedition/mods/1".to_string()),
            file_id: file_id.map(str::to_string),
        };
        let file_name = path.file_name().unwrap().to_string_lossy().into_owned();
        let started = download::begin_with_origin(
            &self.core,
            "https://cf-files.example.test/cdn/x",
            &file_name,
            path,
            loadout_id,
            &origin,
        )
        .unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, zip_bytes(7)).unwrap();
        let size = i64::try_from(fs::metadata(path).unwrap().len()).unwrap();
        let finished =
            download::complete(&self.core, started.download_id, Some(size), None, None).unwrap();
        let archive_id = finished.archive_to_verify.expect("the file landed");
        let verdict = archives::verify(&self.core, self.root(), archive_id)
            .unwrap()
            .unwrap();
        assert_eq!(verdict, archives::Verdict::Registered, "{verdict:?}");
        archives::retire_second_line(&self.core, archive_id, started.mod_id).unwrap();
        started.mod_id
    }

    fn journal(&self, kind: &str) -> Vec<Vec<String>> {
        crate::transaction::list(&self.core, 50)
            .unwrap()
            .into_iter()
            .filter(|record| record.kind == kind)
            .map(|record| record.steps)
            .collect()
    }

    fn archive_rows(&self) -> i64 {
        self.core
            .db
            .query_row("SELECT COUNT(*) FROM archive", [], |r| r.get(0))
            .unwrap()
    }

    fn file_id_of(&self, mod_id: i64) -> Option<String> {
        self.core
            .db
            .query_row(
                "SELECT source_file_id FROM mod_ WHERE id = ?1",
                [mod_id],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn ledger_file_id_of(&self, mod_id: i64) -> Option<String> {
        self.core
            .db
            .query_row(
                "SELECT source_file_id FROM download WHERE mod_id = ?1",
                [mod_id],
                |r| r.get(0),
            )
            .unwrap()
    }
}

use std::path::{Path, PathBuf};

// ------------------------------------------------ 1. back from the trash

#[test]
fn a_freed_archive_comes_back_from_the_trash_without_any_download() {
    let env = env();
    let lo = env.instance("Main");
    let (mod_id, path) = env.archived(lo, "lux.zip");
    let before = fs::read(&path).unwrap();
    env.freed_and_uninstalled(lo, mod_id);
    let trashed = env.archive(mod_id).trashed_to.unwrap();
    assert!(!path.exists() && trashed.is_file());

    let outcome = env.prepare(lo, mod_id).unwrap();

    assert_eq!(
        outcome,
        Redownload::Restored {
            path: path.clone(),
            from_trash: true
        }
    );
    assert_eq!(fs::read(&path).unwrap(), before, "same bytes, same place");
    assert!(!trashed.exists(), "the trash gave it back");
    let row = env.archive(mod_id);
    assert_eq!(row.state, ArchiveState::Ready);
    assert!(row.trashed_to.is_none());
    assert_eq!(
        row.hash.as_deref(),
        Some("hash-of-lux.zip"),
        "no new hash needed"
    );
    assert!(archives::problem_flags(&env.core).unwrap().is_empty());
    assert_eq!(env.journal("archive.restored").len(), 1);
    // The line can be installed again: the archive check lets it through.
    archives::ensure_file_usable(&env.core, mod_id, "lux", &path).unwrap();
}

#[test]
fn restoring_keeps_every_other_line_of_a_shared_archive_working() {
    let env = env();
    let first = env.instance("Un");
    let second = env.instance("Deux");
    let (one, path) = env.archived(first, "lux.zip");
    let two = env.line_on(second, "lux.zip", &path);
    env.install(two);
    env.freed_and_uninstalled(first, one);
    // `freed_and_uninstalled` installed `one` too (both lines installed, so
    // the shared archive could be freed), then uninstalled it again.
    assert!(archives::archive_gone_mods(&env.core)
        .unwrap()
        .contains(&two));

    env.prepare(first, one).unwrap();

    assert!(path.is_file());
    assert_eq!(env.archive(two).state, ArchiveState::Ready);
    assert!(archives::archive_gone_mods(&env.core).unwrap().is_empty());
    assert_eq!(env.row(second, two).unwrap().status, STATUS_INSTALLED);
}

#[test]
fn a_damaged_file_in_the_trash_is_never_put_back_as_a_ready_archive() {
    let env = env();
    let lo = env.instance("Main");
    let (mod_id, path) = env.archived(lo, "lux.zip");
    env.freed_and_uninstalled(lo, mod_id);
    let trashed = env.archive(mod_id).trashed_to.unwrap();
    // The bytes in the trash are cut short.
    let whole = fs::read(&trashed).unwrap();
    fs::write(&trashed, &whole[..whole.len() / 2]).unwrap();
    // The recorded size no longer matches either; clear it so only the
    // integrity check can object.
    env.core
        .db
        .execute("UPDATE archive SET size_bytes = NULL", [])
        .unwrap();

    let outcome = env.prepare(lo, mod_id).unwrap();

    assert!(matches!(outcome, Redownload::Fetch(_)), "{outcome:?}");
    assert!(trashed.is_file(), "left in the trash");
    assert!(!path.exists());
    assert_eq!(env.archive(mod_id).state, ArchiveState::Trashed);
}

#[test]
fn a_file_in_the_trash_of_another_size_than_recorded_is_not_put_back() {
    let env = env();
    let lo = env.instance("Main");
    let (mod_id, path) = env.archived(lo, "lux.zip");
    env.freed_and_uninstalled(lo, mod_id);
    env.core
        .db
        .execute("UPDATE archive SET size_bytes = size_bytes + 1", [])
        .unwrap();

    assert!(matches!(
        env.prepare(lo, mod_id).unwrap(),
        Redownload::Fetch(_)
    ));
    assert!(!path.exists());
}

#[test]
fn a_recorded_place_outside_the_trash_is_never_moved() {
    let env = env();
    let lo = env.instance("Main");
    let (mod_id, path) = env.archived(lo, "lux.zip");
    env.freed_and_uninstalled(lo, mod_id);
    let elsewhere = env.root().join("precious.zip");
    fs::write(&elsewhere, zip_bytes(1)).unwrap();
    env.core
        .db
        .execute(
            "UPDATE archive SET trashed_to = ?1",
            [elsewhere.display().to_string()],
        )
        .unwrap();

    assert!(matches!(
        env.prepare(lo, mod_id).unwrap(),
        Redownload::Fetch(_)
    ));
    assert!(elsewhere.is_file(), "not a file of the trash: untouched");
    assert!(!path.exists());
}

#[test]
fn another_file_on_the_original_place_refuses_and_moves_nothing() {
    let env = env();
    let lo = env.instance("Main");
    let (mod_id, path) = env.archived(lo, "lux.zip");
    env.freed_and_uninstalled(lo, mod_id);
    let trashed = env.archive(mod_id).trashed_to.unwrap();
    fs::write(&path, b"somebody else's file").unwrap();

    let err = env.prepare(lo, mod_id).unwrap_err();

    assert!(err.to_string().contains("occupe déjà"), "{err}");
    assert!(trashed.is_file(), "still in the trash");
    assert_eq!(fs::read(&path).unwrap(), b"somebody else's file");
    assert_eq!(env.archive(mod_id).state, ArchiveState::Trashed);
}

#[test]
fn a_row_that_cannot_be_written_sends_the_file_back_to_the_trash() {
    let env = env();
    let lo = env.instance("Main");
    let (mod_id, path) = env.archived(lo, "lux.zip");
    env.freed_and_uninstalled(lo, mod_id);
    let trashed = env.archive(mod_id).trashed_to.unwrap();
    env.core
        .db
        .execute_batch(
            "CREATE TRIGGER refuse_ready BEFORE UPDATE OF state ON archive \
             WHEN NEW.state = 'ready' BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .unwrap();

    let err = env.prepare(lo, mod_id).unwrap_err();

    assert!(
        err.to_string().contains("restée dans la corbeille"),
        "{err}"
    );
    assert!(trashed.is_file(), "the file went back to the trash");
    assert!(!path.exists());
    assert_eq!(env.archive(mod_id).state, ArchiveState::Trashed);
}

// ---------------------------------------- 2. the page to open, from the facts

#[test]
fn an_emptied_trash_gives_the_facts_of_the_exact_file() {
    let env = env();
    let lo = env.instance("Main");
    let (mod_id, _) = env.archived(lo, "lux.zip");
    env.set_facts(
        mod_id,
        "nexus",
        "https://www.nexusmods.com/skyrimspecialedition/mods/1",
        Some("777"),
    );
    env.freed_and_uninstalled(lo, mod_id);
    // The trash went to the Windows bin: the file is no longer there.
    let trashed = env.archive(mod_id).trashed_to.unwrap();
    fs::remove_file(&trashed).unwrap();
    let gone: std::collections::HashSet<String> =
        [archives::path_key(&trashed)].into_iter().collect();
    archives::forget_trash_locations(&env.core, &gone).unwrap();

    let outcome = env.prepare(lo, mod_id).unwrap();

    let Redownload::Fetch(source) = outcome else {
        panic!("expected a page to open, got {outcome:?}");
    };
    assert_eq!(source.source_host.as_deref(), Some("nexus"));
    assert_eq!(
        source.page_url.as_deref(),
        Some("https://www.nexusmods.com/skyrimspecialedition/mods/1")
    );
    assert_eq!(source.file_id.as_deref(), Some("777"));
    assert_eq!(source.file_name, "lux.zip");
    assert!(source.set_aside.is_none());
}

#[test]
fn a_line_downloaded_before_the_file_id_was_kept_gives_the_page_only() {
    let env = env();
    let lo = env.instance("Main");
    let (mod_id, path) = env.archived(lo, "lux.zip");
    env.set_facts(
        mod_id,
        "nexus",
        "https://www.nexusmods.com/skyrimspecialedition/mods/1",
        None,
    );
    fs::remove_file(&path).unwrap();
    env.mark_archive("missing");

    let Redownload::Fetch(source) = env.prepare(lo, mod_id).unwrap() else {
        panic!("expected a page to open");
    };

    assert!(source.file_id.is_none());
    assert!(source.page_url.is_some());
}

#[test]
fn a_line_with_no_known_page_still_answers_with_empty_facts() {
    let env = env();
    let lo = env.instance("Main");
    let (mod_id, path) = env.archived(lo, "lux.zip");
    fs::remove_file(&path).unwrap();
    env.mark_archive("missing");

    let Redownload::Fetch(source) = env.prepare(lo, mod_id).unwrap() else {
        panic!("expected a page to open");
    };

    assert!(source.page_url.is_none() && source.file_id.is_none() && source.source_host.is_none());
}

#[test]
fn the_facts_of_another_line_on_the_same_archive_fill_the_gaps() {
    let env = env();
    let first = env.instance("Un");
    let second = env.instance("Deux");
    let (one, path) = env.archived(first, "lux.zip");
    let two = env.line_on(second, "lux.zip", &path);
    env.set_facts(
        two,
        "nexus",
        "https://www.nexusmods.com/skyrimspecialedition/mods/1",
        Some("55"),
    );
    fs::remove_file(&path).unwrap();
    env.mark_archive("missing");

    let Redownload::Fetch(source) = env.prepare(first, one).unwrap() else {
        panic!("expected a page to open");
    };

    assert_eq!(source.file_id.as_deref(), Some("55"));
}

// ------------------------------------- 3. missing, incomplete, nothing to do

#[test]
fn a_missing_archive_whose_file_is_back_is_read_again() {
    let env = env();
    let lo = env.instance("Main");
    let (mod_id, path) = env.archived(lo, "lux.zip");
    env.mark_archive("missing");

    let outcome = env.prepare(lo, mod_id).unwrap();

    assert_eq!(
        outcome,
        Redownload::Restored {
            path,
            from_trash: false
        }
    );
    assert_eq!(env.archive(mod_id).state, ArchiveState::Ready);
    assert!(
        env.archive(mod_id).hash.is_none(),
        "the bytes may differ now"
    );
    assert_eq!(env.journal("archive.found_again").len(), 1);
}

#[test]
fn a_cut_file_is_set_aside_so_the_new_download_takes_its_place() {
    let env = env();
    let lo = env.instance("Main");
    let (mod_id, path) = env.archived(lo, "lux.zip");
    let whole = fs::read(&path).unwrap();
    fs::write(&path, &whole[..whole.len() / 3]).unwrap();
    env.core
        .db
        .execute(
            "UPDATE archive SET state = 'incomplete', size_bytes = NULL",
            [],
        )
        .unwrap();

    let outcome = env.prepare(lo, mod_id).unwrap();

    let Redownload::Fetch(source) = outcome else {
        panic!("expected a page to open, got {outcome:?}");
    };
    let aside = source.set_aside.expect("the cut file was set aside");
    assert!(aside.is_file() && aside.starts_with(files::trash_dir(env.root())));
    assert!(!path.exists(), "the path is free for the new file");
    let row = env.archive(mod_id);
    assert_eq!(row.state, ArchiveState::Trashed);
    assert_eq!(row.trashed_to.as_deref(), Some(aside.as_path()));
    // A second click does not put the cut file back as a ready archive.
    assert!(matches!(
        env.prepare(lo, mod_id).unwrap(),
        Redownload::Fetch(_)
    ));
    assert!(!path.exists());
}

#[test]
fn a_ready_archive_with_its_file_has_nothing_to_get() {
    let env = env();
    let lo = env.instance("Main");
    let (mod_id, path) = env.archived(lo, "lux.zip");

    assert_eq!(env.prepare(lo, mod_id).unwrap(), Redownload::AlreadyThere);
    assert!(path.is_file());
}

#[test]
fn an_installed_line_an_unknown_line_or_a_running_transfer_is_refused() {
    let env = env();
    let lo = env.instance("Main");
    let (installed, _) = env.archived(lo, "a.zip");
    env.install(installed);
    let (busy, _) = env.archived(lo, "b.zip");

    let err = env.prepare(lo, installed).unwrap_err();
    assert!(err.to_string().contains("est installé"), "{err}");
    let err = env.prepare(lo, 9999).unwrap_err();
    assert!(
        err.to_string().contains("n'est plus dans la liste"),
        "{err}"
    );

    // A transfer writes to the archive of `busy`.
    env.core
        .db
        .execute(
            "UPDATE download SET phase = 'progress' WHERE archive_id = ?1",
            [env.archive(busy).id],
        )
        .unwrap();
    let err = env.prepare(lo, busy).unwrap_err();
    assert!(err.to_string().contains("déjà en cours"), "{err}");

    // An archive being hashed.
    env.core
        .db
        .execute("UPDATE download SET phase = 'archived'", [])
        .unwrap();
    env.core
        .db
        .execute(
            "UPDATE archive SET state = 'hashing' WHERE id = ?1",
            [env.archive(busy).id],
        )
        .unwrap();
    let err = env.prepare(lo, busy).unwrap_err();
    assert!(err.to_string().contains("vérification"), "{err}");
}

#[test]
fn a_line_that_is_downloading_is_refused() {
    let env = env();
    let lo = env.instance("Main");
    let path = env.root().join("downloads").join("new.zip");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let started =
        download::begin(&env.core, "https://example.test/x", "new.zip", &path, lo).unwrap();

    let err = env.prepare(lo, started.mod_id).unwrap_err();

    assert!(
        err.to_string().contains("en cours de téléchargement"),
        "{err}"
    );
}

// ----------------------------- 4. the downloaded file finds its line again

#[test]
fn a_freed_archive_downloaded_again_is_the_same_archive_and_the_same_line() {
    let env = env();
    let lo = env.instance("Main");
    let (mod_id, path) = env.archived(lo, "lux.zip");
    env.freed_and_uninstalled(lo, mod_id);
    let trashed = env.archive(mod_id).trashed_to.unwrap();
    fs::remove_file(&trashed).unwrap(); // emptied: only the page is left
    let archive_id = env.archive(mod_id).id;
    // The file of the trash is gone but the row still names it: the click
    // sends the person to the source.
    assert!(matches!(
        env.prepare(lo, mod_id).unwrap(),
        Redownload::Fetch(_)
    ));

    let new_line = env.download_again(lo, &path, Some("424242"));

    // One archive row, ready again, hashed afresh, the file is back.
    assert_eq!(env.archive_rows(), 1, "no second archive");
    let row = archives::get(&env.core, archive_id).unwrap().unwrap();
    assert_eq!(row.state, ArchiveState::Ready);
    assert!(row.hash.is_some() && row.trashed_to.is_none());
    assert!(path.is_file());
    // One line in the instance: the one the person had; the transfer's line
    // is hidden, not duplicated.
    assert_eq!(env.live_lines(lo), vec![mod_id]);
    assert!(env.row(lo, new_line).is_none());
    assert_eq!(env.archive(mod_id).id, archive_id);
    assert!(archives::problem_flags(&env.core).unwrap().is_empty());
    // The kept line learned the id of the exact file just downloaded.
    assert_eq!(env.file_id_of(mod_id).as_deref(), Some("424242"));
    assert_eq!(env.journal("archives.duplicate_line_retired").len(), 1);
}

#[test]
fn a_missing_archive_downloaded_again_finds_its_line_without_a_double() {
    let env = env();
    let lo = env.instance("Main");
    let (mod_id, path) = env.archived(lo, "lux.zip");
    fs::remove_file(&path).unwrap();
    env.mark_archive("missing");
    assert!(matches!(
        env.prepare(lo, mod_id).unwrap(),
        Redownload::Fetch(_)
    ));

    env.download_again(lo, &path, None);

    assert_eq!(env.archive_rows(), 1);
    assert_eq!(env.archive(mod_id).state, ArchiveState::Ready);
    assert_eq!(env.live_lines(lo), vec![mod_id]);
    assert!(archives::problem_flags(&env.core).unwrap().is_empty());
}

#[test]
fn a_cut_archive_downloaded_again_takes_the_same_path_the_same_row_and_no_double() {
    let env = env();
    let lo = env.instance("Main");
    let (mod_id, path) = env.archived(lo, "lux.zip");
    let whole = fs::read(&path).unwrap();
    fs::write(&path, &whole[..whole.len() / 3]).unwrap();
    env.core
        .db
        .execute(
            "UPDATE archive SET state = 'incomplete', size_bytes = NULL",
            [],
        )
        .unwrap();
    let Redownload::Fetch(source) = env.prepare(lo, mod_id).unwrap() else {
        panic!("expected a page to open");
    };
    let aside = source.set_aside.unwrap();

    env.download_again(lo, &path, Some("9"));

    assert_eq!(env.archive_rows(), 1, "the same row, not a ' (2)' copy");
    let row = env.archive(mod_id);
    assert_eq!(row.state, ArchiveState::Ready);
    assert_eq!(row.path, path);
    assert_eq!(fs::read(&path).unwrap(), whole, "the whole file is there");
    assert!(aside.is_file(), "the cut file stays in the trash");
    assert_eq!(env.live_lines(lo), vec![mod_id]);
    assert!(archives::problem_flags(&env.core).unwrap().is_empty());
}

#[test]
fn another_instance_that_shares_the_archive_is_healed_by_the_same_download() {
    let env = env();
    let first = env.instance("Un");
    let second = env.instance("Deux");
    let (one, path) = env.archived(first, "lux.zip");
    let two = env.line_on(second, "lux.zip", &path);
    env.install(one);
    env.install(two);
    // Free the shared archive, then uninstall in BOTH instances.
    let id = env.archive(one).id;
    let report = free_space::free(&env.core, env.root(), &env.registry, &[id]).unwrap();
    assert_eq!(report.freed.len(), 1);
    mod_lifecycle::uninstall(&env.core, &env.registry, env.root(), first, one).unwrap();
    mod_lifecycle::uninstall(&env.core, &env.registry, env.root(), second, two).unwrap();
    assert_eq!(
        archives::problem_flags(&env.core).unwrap().get(&two),
        Some(&ArchiveState::Trashed)
    );
    let trashed = env.archive(one).trashed_to.unwrap();
    fs::remove_file(&trashed).unwrap();

    env.download_again(first, &path, None);

    assert_eq!(env.archive_rows(), 1);
    assert_eq!(env.archive(two).state, ArchiveState::Ready);
    assert!(archives::problem_flags(&env.core).unwrap().is_empty());
    assert_eq!(env.live_lines(first), vec![one]);
    assert_eq!(env.live_lines(second), vec![two]);
}

#[test]
fn a_fresh_download_of_a_new_mod_has_no_second_line_to_retire() {
    let env = env();
    let lo = env.instance("Main");
    let path = env.root().join("downloads").join("brand-new.zip");

    let new_line = env.download_again(lo, &path, None);

    assert_eq!(env.live_lines(lo), vec![new_line]);
    assert!(env.journal("archives.duplicate_line_retired").is_empty());
}

// --------------------------- 5. the file id is kept when the download starts

#[test]
fn the_file_id_is_recorded_on_the_line_and_on_the_ledger_when_the_transfer_starts() {
    let env = env();
    let lo = env.instance("Main");
    let path = env.root().join("downloads").join("lux.zip");
    let origin = DownloadOrigin {
        source_host: "nexus".to_string(),
        page_url: Some("https://www.nexusmods.com/skyrimspecialedition/mods/1".to_string()),
        file_id: Some("123456".to_string()),
    };

    let started = download::begin_with_origin(
        &env.core,
        "https://cf-files.example.test/cdn/x?expires=1",
        "lux.zip",
        &path,
        lo,
        &origin,
    )
    .unwrap();

    // Recorded at the START, before any byte arrived.
    assert_eq!(env.file_id_of(started.mod_id).as_deref(), Some("123456"));
    assert_eq!(
        env.ledger_file_id_of(started.mod_id).as_deref(),
        Some("123456")
    );
}

#[test]
fn a_transfer_started_without_the_id_stores_none_and_blanks_nothing() {
    let env = env();
    let lo = env.instance("Main");
    let path = env.root().join("downloads").join("lux.zip");
    let origin = DownloadOrigin {
        source_host: "nexus".to_string(),
        page_url: Some("https://www.nexusmods.com/skyrimspecialedition/mods/1".to_string()),
        file_id: None,
    };
    let started = download::begin_with_origin(
        &env.core,
        "https://cf-files.example.test/cdn/x",
        "lux.zip",
        &path,
        lo,
        &origin,
    )
    .unwrap();
    assert_eq!(env.file_id_of(started.mod_id), None);
    assert_eq!(env.ledger_file_id_of(started.mod_id), None);

    // An id learned earlier is not blanked by a later write without one.
    env.set_facts(
        started.mod_id,
        "nexus",
        "https://www.nexusmods.com/skyrimspecialedition/mods/1",
        Some("5"),
    );
    env.core
        .set_mod_source_file_id(started.mod_id, None)
        .unwrap();
    assert_eq!(env.file_id_of(started.mod_id).as_deref(), Some("5"));
    env.core
        .set_mod_source_file_id(started.mod_id, Some("  "))
        .unwrap();
    assert_eq!(env.file_id_of(started.mod_id).as_deref(), Some("5"));
}

#[test]
fn the_id_follows_a_capture_filed_into_an_instance_afterwards() {
    let env = env();
    let lo = env.instance("Main");
    let path = env.root().join("downloads").join("lux.zip");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, zip_bytes(1)).unwrap();
    let origin = DownloadOrigin {
        source_host: "nexus".to_string(),
        page_url: Some("https://www.nexusmods.com/skyrimspecialedition/mods/1".to_string()),
        file_id: Some("31".to_string()),
    };
    // No instance was on screen: the capture waits unfiled.
    let outcome = capture_unmerged_with_origin(
        &env.core,
        "https://cf-files.example.test/cdn/x",
        "lux.zip",
        &path,
        None,
        Some(&origin),
    )
    .unwrap();

    let mod_id = attach_to_loadout(&env.core, outcome.id(), lo, None).unwrap();

    assert_eq!(env.file_id_of(mod_id).as_deref(), Some("31"));
}

#[test]
fn the_new_column_is_added_once_and_the_migration_can_run_again() {
    let env = env();
    let has = |table: &str| -> i64 {
        env.core
            .db
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = 'source_file_id'",
                [table],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!((has("mod_"), has("download")), (1, 1));
    // Running the migration again changes nothing and does not fail.
    env.core
        .add_column_if_missing("mod_", "source_file_id", "TEXT")
        .unwrap();
    env.core
        .add_column_if_missing("download", "source_file_id", "TEXT")
        .unwrap();
    assert_eq!((has("mod_"), has("download")), (1, 1));
}
