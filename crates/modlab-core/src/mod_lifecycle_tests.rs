//! Désinstaller and Supprimer, on a scratch data root and an in-memory
//! database. A made-up game stands in for the adapters: it names the files it
//! "placed" (the installed file is the row's own source), like Minecraft does.
//! The real adapters are exercised in their own crates and in the host.

use super::*;
use crate::adapter_registry::AdapterRegistry;
use crate::archives::Archive;
use crate::download::{self, attach_to_loadout, capture_unmerged_with_origin};
use crate::game_adapter::{
    ConfigLocation, GameAdapter, GameCapabilities, GameInstall, LocationQuery, ModsLocation,
    PathSlot,
};
use crate::loadout;
use std::fs;

/// A game that names the installed file of a row: its own `source_path`,
/// when that is a file. Skyrim-like rows (a folder, no list) use a game id
/// nobody registered.
struct Placer;

impl GameAdapter for Placer {
    fn id(&self) -> &'static str {
        "placer"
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
        unreachable!("not used")
    }
    fn config_location(&self, _query: &LocationQuery<'_>) -> ConfigLocation {
        unreachable!("not used")
    }
    fn retract_files(
        &self,
        _data_root: &Path,
        _mod_id: i64,
        source: &Path,
        _instance_root: Option<&Path>,
    ) -> Option<Vec<PathBuf>> {
        source.is_file().then(|| vec![source.to_path_buf()])
    }
    fn set_enabled_files(
        &self,
        _data_root: &Path,
        _mod_id: i64,
        source: &Path,
        enabled: bool,
    ) -> std::result::Result<Option<crate::game_adapter::EnabledChange>, String> {
        // `x.on` ↔ `x.off`; anything else has no file to switch.
        let name = source.to_string_lossy().to_string();
        let (from, to) = match (enabled, name.strip_suffix(".on"), name.strip_suffix(".off")) {
            (false, Some(stem), _) => (name.clone(), format!("{stem}.off")),
            (true, _, Some(stem)) => (name.clone(), format!("{stem}.on")),
            _ => return Ok(None),
        };
        fs::rename(&from, &to).map_err(|e| e.to_string())?;
        Ok(Some(crate::game_adapter::EnabledChange {
            source: PathBuf::from(&to),
            renames: vec![(PathBuf::from(from), PathBuf::from(to))],
        }))
    }
}

static PLACER: Placer = Placer;

struct Env {
    core: Core,
    data: tempfile::TempDir,
    registry: AdapterRegistry,
}

fn env() -> Env {
    Env {
        core: Core::open_in_memory().unwrap(),
        data: tempfile::tempdir().unwrap(),
        registry: AdapterRegistry::new(vec![&PLACER]),
    }
}

impl Env {
    fn root(&self) -> &Path {
        self.data.path()
    }

    /// A new instance (and its base branch) of `game`.
    fn branch(&self, game: &str, name: &str) -> i64 {
        loadout::create(&self.core, game, name).unwrap().id
    }

    /// An archived row on a real archive file `downloads/<file_name>`.
    fn archived(&self, loadout_id: i64, file_name: &str) -> (i64, PathBuf) {
        let path = self.root().join("downloads").join(file_name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, format!("bytes of {file_name}")).unwrap();
        (self.line_on(loadout_id, file_name, &path), path)
    }

    /// One more line on a file that is already there.
    fn line_on(&self, loadout_id: i64, file_name: &str, path: &Path) -> i64 {
        let download = capture_unmerged_with_origin(
            &self.core,
            &format!("https://example.test/{file_name}"),
            file_name,
            path,
            None,
            None,
        )
        .unwrap()
        .id();
        attach_to_loadout(&self.core, download, loadout_id, None).unwrap()
    }

    /// Install as a folder `mods/<id>` (what Skyrim does).
    fn install_folder(&self, mod_id: i64) -> PathBuf {
        let dir = install::mod_dir(self.root(), mod_id);
        fs::create_dir_all(dir.join("meshes")).unwrap();
        fs::write(dir.join("meshes").join("a.nif"), b"mesh").unwrap();
        download::mark_installed(&self.core, mod_id, &dir).unwrap();
        dir
    }

    /// Install as one placed file (what Minecraft does).
    fn install_file(&self, mod_id: i64, name: &str) -> PathBuf {
        let file = self.root().join("instances").join("mods").join(name);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"placed").unwrap();
        download::mark_installed(&self.core, mod_id, &file).unwrap();
        file
    }

    fn row(&self, loadout_id: i64, mod_id: i64) -> Option<LoadoutEntryRow> {
        loadout::entries(&self.core, loadout_id)
            .unwrap()
            .into_iter()
            .find(|row| row.mod_id == mod_id)
    }

    fn archive_of(&self, mod_id: i64) -> Archive {
        archives::for_mod(&self.core, mod_id).unwrap().unwrap()
    }

    fn set_archive_state(&self, mod_id: i64, state: &str) {
        let id = self.archive_of(mod_id).id;
        self.core
            .db
            .execute("UPDATE archive SET state = ?1 WHERE id = ?2", (state, id))
            .unwrap();
    }

    fn uninstall(&self, loadout_id: i64, mod_id: i64) -> Result<()> {
        uninstall(&self.core, &self.registry, self.root(), loadout_id, mod_id)
    }

    fn remove(&self, loadout_id: i64, mod_id: i64) -> Result<Removal> {
        remove(&self.core, &self.registry, self.root(), loadout_id, mod_id)
    }

    /// Whether a file or folder named like `name` sits anywhere in the trash.
    fn trash_holds(&self, name: &str) -> bool {
        fn walk(dir: &Path, name: &str) -> bool {
            fs::read_dir(dir).into_iter().flatten().flatten().any(|e| {
                e.file_name().to_string_lossy().ends_with(name)
                    || (e.path().is_dir() && walk(&e.path(), name))
            })
        }
        walk(&files::trash_dir(self.root()), name)
    }

    fn fail_on(&self, trigger: &str) {
        self.core.db.execute_batch(trigger).unwrap();
    }
}

use std::path::{Path, PathBuf};

// ------------------------------------------------------------ Désinstaller

/// Moved from `download::uninstall`: the row goes back to the archive.
#[test]
fn uninstalling_reverts_to_archived_and_repoints_the_source() {
    let env = env();
    let lo = env.branch("skyrimse", "Main");
    let (mod_id, archive) = env.archived(lo, "lux.7z");
    let dir = env.install_folder(mod_id);

    env.uninstall(lo, mod_id).unwrap();

    let row = env.row(lo, mod_id).unwrap();
    assert_eq!(row.status, loadout::STATUS_ARCHIVED);
    assert_eq!(row.source_path, archive, "the row points at the archive");
    assert!(!dir.exists(), "the folder left mods/<id>");
    assert!(env.trash_holds("a.nif"), "and went to the trash");
    assert!(archive.is_file(), "the archive is untouched");
    assert_eq!(env.archive_of(mod_id).state, ArchiveState::Ready);
}

/// Moved from `download::uninstall`.
#[test]
fn uninstalling_an_archived_mod_is_refused() {
    let env = env();
    let lo = env.branch("skyrimse", "Main");
    let (mod_id, archive) = env.archived(lo, "lux.7z");

    let err = env.uninstall(lo, mod_id).unwrap_err();

    assert!(err.to_string().contains("installé"), "{err}");
    assert!(archive.is_file());
}

/// The test `download::uninstall` never had: no archive on record, no move.
#[test]
fn uninstalling_a_mod_with_no_archive_is_refused_and_moves_nothing() {
    let env = env();
    let lo = env.branch("placer", "Main");
    let file = env.root().join("instances").join("mods").join("manual.jar");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, b"jar").unwrap();
    loadout::import_mods(
        &env.core,
        lo,
        &[loadout::ImportEntry {
            name: "Manual".into(),
            source_path: file.clone(),
            enabled: true,
            version: None,
        }],
    )
    .unwrap();
    let mod_id = loadout::entries(&env.core, lo).unwrap()[0].mod_id;

    let err = env.uninstall(lo, mod_id).unwrap_err();

    assert!(err.to_string().contains("pas d'archive source"), "{err}");
    assert!(file.is_file(), "the installed file did not move");
    assert_eq!(
        env.row(lo, mod_id).unwrap().status,
        loadout::STATUS_INSTALLED
    );
}

#[test]
fn uninstalling_trashes_the_files_the_game_placed_and_keeps_the_archive() {
    let env = env();
    let lo = env.branch("placer", "Main");
    let (mod_id, archive) = env.archived(lo, "sodium.jar");
    let placed = env.install_file(mod_id, "sodium.jar");

    env.uninstall(lo, mod_id).unwrap();

    assert!(!placed.exists(), "the placed jar left the instance");
    assert!(env.trash_holds("sodium.jar"));
    assert!(archive.is_file(), "the archive stays");
    let row = env.row(lo, mod_id).unwrap();
    assert_eq!(row.status, loadout::STATUS_ARCHIVED);
    assert_eq!(row.source_path, archive);
}

#[test]
fn a_failing_database_step_puts_the_uninstalled_files_back() {
    let env = env();
    let lo = env.branch("placer", "Main");
    let (mod_id, _archive) = env.archived(lo, "sodium.jar");
    let placed = env.install_file(mod_id, "sodium.jar");
    env.fail_on(
        "CREATE TRIGGER boom BEFORE UPDATE OF status ON mod_ WHEN NEW.status = 'archived' \
         BEGIN SELECT RAISE(ABORT, 'boom'); END;",
    );

    let err = env.uninstall(lo, mod_id).unwrap_err();

    assert!(err.to_string().contains("boom"), "{err}");
    assert_eq!(fs::read(&placed).unwrap(), b"placed", "the jar is back");
    let row = env.row(lo, mod_id).unwrap();
    assert_eq!(row.status, loadout::STATUS_INSTALLED);
    assert_eq!(row.source_path, placed);
}

#[test]
fn uninstalling_works_when_the_archive_is_missing_or_incomplete() {
    for state in ["missing", "incomplete"] {
        let env = env();
        let lo = env.branch("placer", "Main");
        let (mod_id, archive) = env.archived(lo, "sodium.jar");
        let placed = env.install_file(mod_id, "sodium.jar");
        env.set_archive_state(mod_id, state);
        if state == "missing" {
            fs::remove_file(&archive).unwrap();
        }

        env.uninstall(lo, mod_id).unwrap();

        assert!(!placed.exists(), "{state}: the placed jar is trashed");
        assert_eq!(
            env.row(lo, mod_id).unwrap().status,
            loadout::STATUS_ARCHIVED,
            "{state}"
        );
        // The row is flagged by the archive's state, not by the uninstall.
        assert_eq!(
            archives::problem_flags(&env.core).unwrap().get(&mod_id),
            Some(&env.archive_of(mod_id).state),
            "{state}"
        );
    }
}

#[test]
fn uninstalling_is_refused_while_the_archive_is_being_verified_or_downloading() {
    let env = env();
    let lo = env.branch("placer", "Main");
    let (mod_id, _archive) = env.archived(lo, "sodium.jar");
    let placed = env.install_file(mod_id, "sodium.jar");
    env.set_archive_state(mod_id, "hashing");

    let err = env.uninstall(lo, mod_id).unwrap_err();

    assert!(err.to_string().contains("vérification"), "{err}");
    assert!(placed.is_file(), "nothing moved");
    assert_eq!(
        env.row(lo, mod_id).unwrap().status,
        loadout::STATUS_INSTALLED
    );

    let started = download::begin(
        &env.core,
        "https://example.test/x",
        "x.zip",
        &env.root().join("downloads").join("x.zip"),
        lo,
    )
    .unwrap();
    let err = env.uninstall(lo, started.mod_id).unwrap_err();
    assert!(
        err.to_string().contains("téléchargement")
            || err.to_string().contains("n'est pas installé"),
        "{err}"
    );
}

// --------------------------------------------------------------- Supprimer

/// Replaces the AP0 characterization `removing_a_mod_leaves_its_archive_and_
/// extracted_folder_on_disk`: the folder and the archive now go to the trash.
#[test]
fn removing_an_installed_skyrim_mod_trashes_its_folder_and_its_archive() {
    let env = env();
    let lo = env.branch("skyrimse", "Main");
    let (mod_id, archive) = env.archived(lo, "lux.7z");
    let dir = env.install_folder(mod_id);

    let removal = env.remove(lo, mod_id).unwrap();

    assert!(env.row(lo, mod_id).is_none(), "the line is gone");
    assert!(!dir.exists(), "mods/<id> left the disk");
    assert!(!archive.exists(), "the archive left downloads/");
    assert!(env.trash_holds("a.nif") && env.trash_holds("lux.7z"));
    let ArchiveOutcome::Trashed(to) = removal.archive else {
        panic!("the archive should be in the trash: {removal:?}");
    };
    assert_eq!(fs::read(&to).unwrap(), b"bytes of lux.7z");
    let row = env.archive_of(mod_id);
    assert_eq!(row.state, ArchiveState::Trashed);
    assert_eq!(row.trashed_to.as_deref(), Some(to.as_path()));
    assert_eq!(row.path, archive, "where it came from is remembered");
    // The sheet and the link stay in the library.
    assert!(env.core.select_mod_archive(mod_id).unwrap().is_some());
    assert!(
        download::mod_facts(&env.core, mod_id)
            .unwrap()
            .unwrap()
            .deleted
    );
    assert_eq!(
        download::list(&env.core).unwrap().len(),
        1,
        "the ledger row stays"
    );
    assert_eq!(removal.installed_trashed, 1);
}

#[test]
fn removing_an_archived_mod_trashes_the_archive_alone() {
    let env = env();
    let lo = env.branch("skyrimse", "Main");
    let (mod_id, archive) = env.archived(lo, "lux.7z");

    let removal = env.remove(lo, mod_id).unwrap();

    assert!(matches!(removal.archive, ArchiveOutcome::Trashed(_)));
    assert!(!archive.exists());
    assert!(env.trash_holds("lux.7z"));
    assert_eq!(removal.installed_trashed, 0);
}

#[test]
fn a_shared_archive_stays_until_the_last_instance_removes_its_line() {
    let env = env();
    let first = env.branch("skyrimse", "Un");
    let second = env.branch("skyrimse", "Deux");
    let (one, archive) = env.archived(first, "lux.7z");
    let two = env.line_on(second, "lux.7z", &archive);
    assert_eq!(env.archive_of(one).id, env.archive_of(two).id);
    let dir = env.install_folder(one);

    let removal = env.remove(first, one).unwrap();

    assert_eq!(removal.archive, ArchiveOutcome::Kept);
    assert!(
        archive.is_file(),
        "the other instance still has its archive"
    );
    assert!(!dir.exists(), "the first instance's install did go");
    assert_eq!(env.archive_of(one).state, ArchiveState::Ready);
    let other = env.row(second, two).unwrap();
    assert_eq!(other.status, loadout::STATUS_ARCHIVED);
    assert!(
        archives::problem_flags(&env.core).unwrap().is_empty(),
        "the other line is not flagged"
    );

    let removal = env.remove(second, two).unwrap();

    assert!(matches!(removal.archive, ArchiveOutcome::Trashed(_)));
    assert!(!archive.exists(), "the last removal takes the archive away");
    assert_eq!(env.archive_of(two).state, ArchiveState::Trashed);
}

/// AP3, « double gardée »: two live lines of one instance on one archive.
#[test]
fn a_second_line_of_the_same_instance_keeps_the_archive() {
    let env = env();
    let lo = env.branch("skyrimse", "Main");
    let (one, archive) = env.archived(lo, "lux.7z");
    let two = env.line_on(lo, "lux (1).7z", &archive);
    assert_eq!(env.archive_of(one).id, env.archive_of(two).id);

    let removal = env.remove(lo, one).unwrap();

    assert_eq!(removal.archive, ArchiveOutcome::Kept);
    assert!(archive.is_file());
    assert!(env.row(lo, two).is_some());

    let removal = env.remove(lo, two).unwrap();

    assert!(matches!(removal.archive, ArchiveOutcome::Trashed(_)));
    assert!(!archive.exists());
}

/// The Minecraft bug: an ARCHIVED row's `source_path` is its archive, which
/// must never be taken for an installed file. Here the game would name it.
#[test]
fn removing_an_archived_line_never_treats_the_archive_as_an_installed_file() {
    let env = env();
    let first = env.branch("placer", "Un");
    let second = env.branch("placer", "Deux");
    let (one, archive) = env.archived(first, "sodium.jar");
    let two = env.line_on(second, "sodium.jar", &archive);
    assert_eq!(env.row(first, one).unwrap().source_path, archive);

    let removal = env.remove(first, one).unwrap();

    assert_eq!(removal.archive, ArchiveOutcome::Kept);
    assert_eq!(removal.installed_trashed, 0);
    assert!(archive.is_file(), "the shared archive is intact");
    assert!(env.row(second, two).is_some());
}

#[test]
fn removing_trashes_every_file_the_game_placed_then_the_archive() {
    let env = env();
    let lo = env.branch("placer", "Main");
    let (mod_id, archive) = env.archived(lo, "sodium.jar");
    let placed = env.install_file(mod_id, "sodium.jar");

    let removal = env.remove(lo, mod_id).unwrap();

    assert!(!placed.exists() && !archive.exists());
    assert!(matches!(removal.archive, ArchiveOutcome::Trashed(_)));
    assert!(env.trash_holds("sodium.jar"));
    assert_eq!(removal.installed_trashed, 1);
}

#[test]
fn a_mod_without_an_archive_is_removed_with_its_installed_file() {
    let env = env();
    let lo = env.branch("placer", "Main");
    let file = env.root().join("instances").join("mods").join("manual.jar");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, b"jar").unwrap();
    loadout::import_mods(
        &env.core,
        lo,
        &[loadout::ImportEntry {
            name: "Manual".into(),
            source_path: file.clone(),
            enabled: true,
            version: None,
        }],
    )
    .unwrap();
    let mod_id = loadout::entries(&env.core, lo).unwrap()[0].mod_id;

    let removal = env.remove(lo, mod_id).unwrap();

    assert_eq!(removal.archive, ArchiveOutcome::NoArchive);
    assert!(!file.exists() && env.trash_holds("manual.jar"));
    assert!(env.row(lo, mod_id).is_none());
}

#[test]
fn a_game_that_lists_nothing_leaves_a_foreign_install_alone() {
    // Skyrim-like: an import whose files ModLab never copied. Only the line goes.
    let env = env();
    let lo = env.branch("skyrimse", "Main");
    let foreign = env.root().join("mo2").join("mods").join("Foreign");
    fs::create_dir_all(&foreign).unwrap();
    fs::write(foreign.join("a.esp"), b"plugin").unwrap();
    loadout::import_mods(
        &env.core,
        lo,
        &[loadout::ImportEntry {
            name: "Foreign".into(),
            source_path: foreign.clone(),
            enabled: true,
            version: None,
        }],
    )
    .unwrap();
    let mod_id = loadout::entries(&env.core, lo).unwrap()[0].mod_id;

    env.remove(lo, mod_id).unwrap();

    assert!(foreign.join("a.esp").is_file(), "MO2's folder is not ours");
    assert!(env.row(lo, mod_id).is_none());
}

#[test]
fn removing_works_when_the_archive_is_missing_or_incomplete() {
    for state in ["missing", "incomplete"] {
        let env = env();
        let lo = env.branch("skyrimse", "Main");
        let (mod_id, archive) = env.archived(lo, "lux.7z");
        env.set_archive_state(mod_id, state);
        if state == "missing" {
            fs::remove_file(&archive).unwrap();
        }

        let removal = env.remove(lo, mod_id).unwrap();

        assert!(env.row(lo, mod_id).is_none(), "{state}");
        match state {
            "missing" => {
                assert_eq!(removal.archive, ArchiveOutcome::NotOnDisk);
                assert_eq!(env.archive_of(mod_id).state, ArchiveState::Missing);
            }
            _ => {
                assert!(matches!(removal.archive, ArchiveOutcome::Trashed(_)));
                assert_eq!(env.archive_of(mod_id).state, ArchiveState::Trashed);
            }
        }
    }
}

#[test]
fn removing_is_refused_while_the_archive_is_verified_or_the_line_downloads() {
    let env = env();
    let lo = env.branch("skyrimse", "Main");
    let (mod_id, archive) = env.archived(lo, "lux.7z");
    env.set_archive_state(mod_id, "hashing");

    let err = env.remove(lo, mod_id).unwrap_err();

    assert!(err.to_string().contains("vérification"), "{err}");
    assert!(archive.is_file());
    assert!(env.row(lo, mod_id).is_some());

    let started = download::begin(
        &env.core,
        "https://example.test/x",
        "x.zip",
        &env.root().join("downloads").join("x.zip"),
        lo,
    )
    .unwrap();
    let err = env.remove(lo, started.mod_id).unwrap_err();
    assert!(err.to_string().contains("téléchargement"), "{err}");
    assert!(env.row(lo, started.mod_id).is_some(), "still listed");
}

#[test]
fn removing_is_refused_while_another_transfer_writes_to_the_archive() {
    let env = env();
    let lo = env.branch("skyrimse", "Main");
    let (mod_id, archive) = env.archived(lo, "lux.7z");
    let id = env.archive_of(mod_id).id;
    env.core
        .db
        .execute(
            "UPDATE download SET phase = 'progress' WHERE archive_id = ?1",
            [id],
        )
        .unwrap();

    let err = env.remove(lo, mod_id).unwrap_err();

    assert!(err.to_string().contains("téléchargement"), "{err}");
    assert!(archive.is_file());
}

#[test]
fn a_mod_that_is_not_in_the_instance_is_refused() {
    let env = env();
    let first = env.branch("skyrimse", "Un");
    let second = env.branch("skyrimse", "Deux");
    let (mod_id, archive) = env.archived(first, "lux.7z");

    assert!(env.remove(second, mod_id).is_err());
    assert!(env.uninstall(second, mod_id).is_err());
    assert!(archive.is_file());
    assert!(env.row(first, mod_id).is_some());
}

// -------------------------------------------------- failures, put back as before

fn assert_untouched(env: &Env, lo: i64, mod_id: i64, dir: &Path, archive: &Path) {
    assert_eq!(
        fs::read(dir.join("meshes").join("a.nif")).unwrap(),
        b"mesh",
        "the folder is back"
    );
    assert_eq!(
        fs::read(archive).unwrap(),
        b"bytes of lux.7z",
        "so is the archive"
    );
    let row = env.row(lo, mod_id).expect("the line is listed again");
    assert_eq!(row.status, loadout::STATUS_INSTALLED);
    assert_eq!(row.source_path, dir);
    let archive_row = env.archive_of(mod_id);
    assert_eq!(archive_row.state, ArchiveState::Ready);
    assert_eq!(archive_row.trashed_to, None);
    assert!(
        !download::mod_facts(&env.core, mod_id)
            .unwrap()
            .unwrap()
            .deleted
    );
}

#[test]
fn a_failure_hiding_the_row_puts_the_files_back() {
    let env = env();
    let lo = env.branch("skyrimse", "Main");
    let (mod_id, archive) = env.archived(lo, "lux.7z");
    let dir = env.install_folder(mod_id);
    env.fail_on(
        "CREATE TRIGGER boom BEFORE UPDATE OF deleted_at ON mod_ \
         BEGIN SELECT RAISE(ABORT, 'boom'); END;",
    );

    let err = env.remove(lo, mod_id).unwrap_err();

    assert!(err.to_string().contains("boom"), "{err}");
    assert_untouched(&env, lo, mod_id, &dir, &archive);
}

/// The archive has already moved when the database refuses to record it.
#[test]
fn a_failure_after_the_archive_moved_puts_everything_back() {
    let env = env();
    let lo = env.branch("skyrimse", "Main");
    let (mod_id, archive) = env.archived(lo, "lux.7z");
    let dir = env.install_folder(mod_id);
    env.fail_on(
        "CREATE TRIGGER boom BEFORE UPDATE OF state ON archive WHEN NEW.state = 'trashed' \
         BEGIN SELECT RAISE(ABORT, 'boom'); END;",
    );

    let err = env.remove(lo, mod_id).unwrap_err();

    assert!(err.to_string().contains("boom"), "{err}");
    assert_untouched(&env, lo, mod_id, &dir, &archive);
}

/// The last step, the journal entry, fails after the rows were written.
#[test]
fn a_failure_in_the_journal_after_the_writes_puts_everything_back() {
    let env = env();
    let lo = env.branch("skyrimse", "Main");
    let (mod_id, archive) = env.archived(lo, "lux.7z");
    let dir = env.install_folder(mod_id);
    env.fail_on(
        "CREATE TRIGGER boom BEFORE INSERT ON event WHEN NEW.kind = 'transaction.committed' \
         BEGIN SELECT RAISE(ABORT, 'boom'); END;",
    );

    let err = env.remove(lo, mod_id).unwrap_err();

    assert!(err.to_string().contains("boom"), "{err}");
    assert_untouched(&env, lo, mod_id, &dir, &archive);
}

/// A trash that cannot be written to (here a file stands where the folder
/// should be, like a trash on a volume that refuses): clean failure, nothing
/// moved, nothing lost.
#[test]
fn a_trash_that_refuses_fails_cleanly_and_loses_nothing() {
    let env = env();
    let lo = env.branch("skyrimse", "Main");
    let (mod_id, archive) = env.archived(lo, "lux.7z");
    let dir = env.install_folder(mod_id);
    fs::write(files::trash_dir(env.root()), b"not a folder").unwrap();

    assert!(env.remove(lo, mod_id).is_err());
    assert_untouched(&env, lo, mod_id, &dir, &archive);
    assert!(env.uninstall(lo, mod_id).is_err());
    assert_untouched(&env, lo, mod_id, &dir, &archive);
}

// ------------------------------------------------------------ the archive row

#[test]
fn a_trashed_archive_flags_the_archived_line_that_still_points_at_it() {
    let env = env();
    let first = env.branch("skyrimse", "Un");
    let second = env.branch("skyrimse", "Deux");
    let (_one, archive) = env.archived(first, "lux.7z");
    let (two, _) = (env.line_on(second, "lux.7z", &archive), ());
    let id = env.archive_of(two).id;
    let moved = files::move_to_trash(env.root(), &archive).unwrap();

    archives::trash_archive(&env.core, id, &moved).unwrap();

    let flags = archives::problem_flags(&env.core).unwrap();
    assert_eq!(flags.get(&two), Some(&ArchiveState::Trashed));
    let err = archives::ensure_file_usable(&env.core, two, "Lux", &archive).unwrap_err();
    assert!(err.to_string().contains("corbeille"), "{err}");
    // Only one writer move: a second trashing is refused, undo restores.
    assert!(archives::trash_archive(&env.core, id, &moved).is_err());
    archives::untrash_archive(&env.core, id, ArchiveState::Ready).unwrap();
    let back = env.archive_of(two);
    assert_eq!((back.state, back.trashed_to), (ArchiveState::Ready, None));
}

#[test]
fn downloading_a_trashed_archive_again_makes_the_row_ready_again() {
    let env = env();
    let lo = env.branch("skyrimse", "Main");
    let (mod_id, archive) = env.archived(lo, "lux.7z");
    env.remove(lo, mod_id).unwrap();
    assert_eq!(env.archive_of(mod_id).state, ArchiveState::Trashed);

    fs::write(&archive, b"downloaded again").unwrap();
    let id = archives::register(&env.core, &archive, "lux.7z", None).unwrap();

    let row = archives::get(&env.core, id).unwrap().unwrap();
    assert_eq!(
        row.state,
        ArchiveState::Ready,
        "the file on the path counts"
    );
    assert_eq!(row.trashed_to, None);
    assert_eq!(row.hash, None, "the old hash is not trusted");
    assert!(
        env.trash_holds("lux.7z"),
        "the copy in the trash stays there"
    );
}

#[test]
fn the_archive_table_gains_trashed_to_once_and_old_databases_are_upgraded() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.db");
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        // A database from before C2a: the archive table without `trashed_to`.
        conn.execute_batch(
            "CREATE TABLE archive (
                id INTEGER PRIMARY KEY AUTOINCREMENT, hash TEXT, size_bytes INTEGER,
                path TEXT NOT NULL, path_key TEXT NOT NULL UNIQUE, file_name TEXT NOT NULL,
                state TEXT NOT NULL,
                first_seen_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
                judged_size INTEGER, judged_mtime INTEGER);
             INSERT INTO archive (path, path_key, file_name, state) VALUES ('a', 'a', 'a', 'ready');",
        )
        .unwrap();
    }
    for _ in 0..2 {
        let core = Core::open(&path).unwrap();
        let archive = archives::get(&core, 1).unwrap().unwrap();
        assert_eq!(archive.state, ArchiveState::Ready);
        assert_eq!(archive.trashed_to, None);
    }
}

// ------------------------------------------- branches that share one `mod_` row

/// A fork of `lo`: same mods, same `mod_` rows.
fn fork(env: &Env, lo: i64) -> i64 {
    loadout::create_branch(&env.core, lo, "dev").unwrap().id
}

#[test]
fn removing_in_a_forked_branch_leaves_the_other_branch_files_and_archive_alone() {
    let env = env();
    let main = env.branch("skyrimse", "Main");
    let (mod_id, archive) = env.archived(main, "lux.7z");
    let dir = env.install_folder(mod_id);
    let dev = fork(&env, main);
    assert!(
        env.row(dev, mod_id).is_some(),
        "the fork lists the same mod"
    );

    let removal = env.remove(main, mod_id).unwrap();

    assert!(removal.only_this_branch);
    assert_eq!(removal.installed_trashed, 0);
    assert_eq!(removal.archive, ArchiveOutcome::Kept);
    assert!(env.row(main, mod_id).is_none(), "gone from this branch");
    let other = env.row(dev, mod_id).expect("still in the other branch");
    assert_eq!(other.status, loadout::STATUS_INSTALLED);
    assert_eq!(fs::read(dir.join("meshes").join("a.nif")).unwrap(), b"mesh");
    assert!(archive.is_file(), "the archive did not move");
    assert_eq!(env.archive_of(mod_id).state, ArchiveState::Ready);
    assert!(
        !download::mod_facts(&env.core, mod_id)
            .unwrap()
            .unwrap()
            .deleted
    );
    assert!(
        !files::trash_dir(env.root()).exists(),
        "nothing was trashed"
    );

    // The last branch to remove it does the full removal.
    let removal = env.remove(dev, mod_id).unwrap();

    assert!(!removal.only_this_branch);
    assert_eq!(removal.installed_trashed, 1);
    assert!(matches!(removal.archive, ArchiveOutcome::Trashed(_)));
    assert!(!dir.exists() && !archive.exists());
    assert!(
        download::mod_facts(&env.core, mod_id)
            .unwrap()
            .unwrap()
            .deleted
    );
}

#[test]
fn a_failure_removing_one_branch_entry_puts_it_back() {
    let env = env();
    let main = env.branch("skyrimse", "Main");
    let (mod_id, _archive) = env.archived(main, "lux.7z");
    let _dir = env.install_folder(mod_id);
    let dev = fork(&env, main);
    let before = loadout::entries(&env.core, main).unwrap();
    // The entry delete itself is refused.
    env.fail_on(
        "CREATE TRIGGER boom BEFORE DELETE ON loadout_entry \
         BEGIN SELECT RAISE(ABORT, 'boom'); END;",
    );
    assert!(env
        .remove(main, mod_id)
        .unwrap_err()
        .to_string()
        .contains("boom"));
    assert_eq!(
        loadout::entries(&env.core, main).unwrap().len(),
        before.len()
    );
    env.core.db.execute_batch("DROP TRIGGER boom;").unwrap();

    // The journal fails after the delete: the plan puts the entry back.
    env.fail_on(
        "CREATE TRIGGER boom BEFORE INSERT ON event WHEN NEW.kind = 'transaction.committed' \
         BEGIN SELECT RAISE(ABORT, 'boom'); END;",
    );
    assert!(env
        .remove(main, mod_id)
        .unwrap_err()
        .to_string()
        .contains("boom"));

    let back = loadout::entries(&env.core, main).unwrap();
    assert_eq!(back.len(), before.len(), "the entry is back");
    assert_eq!(back[0].position, before[0].position);
    assert!(env.row(dev, mod_id).is_some());
}

/// The shared row (status, files) belongs to every branch that lists it:
/// Désinstaller is refused before anything moves, and names the other branches.
#[test]
fn uninstalling_a_line_another_branch_lists_is_refused_and_touches_nothing() {
    let env = env();
    let main = env.branch("skyrimse", "Main");
    let (mod_id, archive) = env.archived(main, "lux.7z");
    let dir = env.install_folder(mod_id);
    let dev = fork(&env, main);
    assert_eq!(
        branches_also_listing(&env.core, main, mod_id).unwrap(),
        vec![dev]
    );

    let err = env.uninstall(main, mod_id).unwrap_err().to_string();

    assert_eq!(
        err,
        "Installé aussi dans la branche dev. Désinstalle-le d'abord là-bas, ou supprime-le ici seulement."
    );
    assert_eq!(fs::read(dir.join("meshes").join("a.nif")).unwrap(), b"mesh");
    assert_eq!(
        env.row(main, mod_id).unwrap().status,
        loadout::STATUS_INSTALLED
    );
    assert_eq!(
        env.row(dev, mod_id).unwrap().status,
        loadout::STATUS_INSTALLED
    );
    assert!(archive.is_file());
    assert!(!files::trash_dir(env.root()).exists());

    // A branch of another instance is named with its instance.
    let other = env.branch("skyrimse", "Autre");
    env.core
        .db
        .execute(
            "INSERT INTO loadout_entry (loadout_id, mod_id, enabled, position) VALUES (?1, ?2, 1, 0)",
            (other, mod_id),
        )
        .unwrap();
    let err = env.uninstall(main, mod_id).unwrap_err().to_string();
    assert!(err.contains("dev, main (instance Autre)"), "{err}");

    // Left alone by the others, it can go back to the archive.
    env.remove(other, mod_id).unwrap();
    env.remove(dev, mod_id).unwrap();
    env.uninstall(main, mod_id).unwrap();
    assert_eq!(
        env.row(main, mod_id).unwrap().status,
        loadout::STATUS_ARCHIVED
    );
}

#[test]
fn the_other_branches_listing_a_mod_are_named_for_the_confirmation() {
    let env = env();
    let main = env.branch("skyrimse", "Main");
    let (mod_id, _archive) = env.archived(main, "lux.7z");
    assert!(other_branch_labels(&env.core, main, mod_id)
        .unwrap()
        .is_empty());
    fork(&env, main);
    let other = env.branch("skyrimse", "Autre");
    env.core
        .db
        .execute(
            "INSERT INTO loadout_entry (loadout_id, mod_id, enabled, position) VALUES (?1, ?2, 1, 0)",
            (other, mod_id),
        )
        .unwrap();
    assert_eq!(
        other_branch_labels(&env.core, main, mod_id).unwrap(),
        vec!["dev".to_string(), "main (instance Autre)".to_string()]
    );
}

// ------------------------------------------------ an instance-less branch counts

#[test]
fn a_line_in_a_branch_without_an_instance_keeps_the_archive() {
    let env = env();
    let first = env.branch("skyrimse", "Un");
    let second = env.branch("skyrimse", "Deux");
    let (one, archive) = env.archived(first, "lux.7z");
    let two = env.line_on(second, "lux.7z", &archive);
    // An old row: its branch belongs to no instance.
    env.core
        .db
        .execute(
            "UPDATE loadout SET instance_id = NULL WHERE id = ?1",
            [second],
        )
        .unwrap();
    let id = env.archive_of(one).id;
    assert_eq!(archives::instances_using(&env.core, id).unwrap().len(), 2);

    let removal = env.remove(first, one).unwrap();

    assert_eq!(removal.archive, ArchiveOutcome::Kept);
    assert!(archive.is_file());
    assert!(env.row(second, two).is_some());
    assert_eq!(archives::instances_using(&env.core, id).unwrap().len(), 1);
}

// ------------------------------------------- the archive is never an installed file

#[test]
fn a_game_that_names_the_archive_as_an_installed_file_does_not_move_it_that_way() {
    // An installed line whose `source_path` is its own archive: the game
    // (here `Placer`) lists the source, the Core refuses to treat it as installed.
    let env = env();
    let first = env.branch("placer", "Un");
    let second = env.branch("placer", "Deux");
    let (one, archive) = env.archived(first, "sodium.jar");
    let two = env.line_on(second, "sodium.jar", &archive);
    download::mark_installed(&env.core, one, &archive).unwrap();
    assert_eq!(
        env.row(first, one).unwrap().status,
        loadout::STATUS_INSTALLED
    );

    let removal = env.remove(first, one).unwrap();

    assert_eq!(
        removal.installed_trashed, 0,
        "not taken for an installed file"
    );
    assert_eq!(removal.archive, ArchiveOutcome::Kept);
    assert!(archive.is_file(), "the shared archive is intact");
    assert!(env.row(second, two).is_some());

    // Same for Désinstaller: the archive stays where it is.
    let (three, other_archive) = env.archived(first, "lithium.jar");
    download::mark_installed(&env.core, three, &other_archive).unwrap();
    env.uninstall(first, three).unwrap();
    assert!(other_archive.is_file());
    assert_eq!(
        env.row(first, three).unwrap().status,
        loadout::STATUS_ARCHIVED
    );

    // And anything under the downloads folder is protected whatever its row says.
    let stray = env.root().join("downloads").join("stray.jar");
    fs::write(&stray, b"x").unwrap();
    let (four, _archive) = env.archived(first, "iris.jar");
    download::mark_installed(&env.core, four, &stray).unwrap();
    env.remove(first, four).unwrap();
    assert!(
        stray.is_file(),
        "a file in downloads is not ours to move as installed"
    );
}

// -------------------------------------------- a transfer a crash left half-way

#[test]
fn a_ledger_phase_left_in_flight_by_a_crash_is_settled_at_start_up() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("modlab.db");
    let archive = dir.path().join("downloads").join("lux.7z");
    fs::create_dir_all(archive.parent().unwrap()).unwrap();
    let (lo, mod_id, download_id) = {
        let core = Core::open(&db).unwrap();
        let lo = loadout::create(&core, "skyrimse", "Main").unwrap().id;
        fs::write(&archive, b"whole file").unwrap();
        let started =
            download::begin(&core, "https://example.test/x", "lux.7z", &archive, lo).unwrap();
        // The line was settled (archived) but the ledger phase stayed `progress`.
        core.db
            .execute(
                "UPDATE mod_ SET status = 'archived' WHERE id = ?1",
                [started.mod_id],
            )
            .unwrap();
        core.db
            .execute(
                "UPDATE download SET phase = 'progress' WHERE id = ?1",
                [started.download_id],
            )
            .unwrap();
        (lo, started.mod_id, started.download_id)
    };
    let registry = AdapterRegistry::new(vec![]);

    let core = Core::open(&db).unwrap();

    assert_eq!(
        download::phase(&core, download_id).unwrap().as_deref(),
        Some("archived")
    );
    let events = core
        .select_events(&["downloads.phases_settled"], 5)
        .unwrap();
    assert_eq!(events.len(), 1, "journaled once");
    remove(&core, &registry, dir.path(), lo, mod_id).expect("Supprimer is no longer refused");
    assert!(!archive.exists());

    // A second start finds nothing to settle and journals nothing more.
    drop(core);
    let core = Core::open(&db).unwrap();
    assert_eq!(
        core.select_events(&["downloads.phases_settled"], 5)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn a_stuck_phase_without_a_file_becomes_failed_and_a_live_download_line_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("modlab.db");
    let (ghost, live) = {
        let core = Core::open(&db).unwrap();
        let lo = loadout::create(&core, "skyrimse", "Main").unwrap().id;
        let path = |name: &str| dir.path().join("downloads").join(name);
        let ghost =
            download::begin(&core, "https://example.test/a", "a.7z", &path("a.7z"), lo).unwrap();
        core.db
            .execute(
                "UPDATE mod_ SET status = 'archived' WHERE id = ?1",
                [ghost.mod_id],
            )
            .unwrap();
        let live =
            download::begin(&core, "https://example.test/b", "b.7z", &path("b.7z"), lo).unwrap();
        (ghost.download_id, live.download_id)
    };

    let core = Core::open(&db).unwrap();

    assert_eq!(
        download::phase(&core, ghost).unwrap().as_deref(),
        Some("failed")
    );
    assert_eq!(
        download::phase(&core, live).unwrap().as_deref(),
        Some("queued"),
        "a line still downloading is the background pass's to judge"
    );
}

// -------------------------------------------------------- Activer/Désactiver

fn set_enabled_in(env: &Env, lo: i64, mod_id: i64, enabled: bool) -> Result<bool> {
    set_enabled(&env.core, &env.registry, env.root(), lo, mod_id, enabled)
}

/// C2b: the game's files are renamed, the row follows and the flag flips, in
/// one journaled plan; and back.
#[test]
fn switching_renames_the_files_and_moves_the_row_with_them() {
    let env = env();
    let lo = env.branch("placer", "Main");
    let (mod_id, archive) = env.archived(lo, "iris.jar");
    let on = env.install_file(mod_id, "iris.on");

    assert!(set_enabled_in(&env, lo, mod_id, false).unwrap());

    let off = on.with_file_name("iris.off");
    assert!(off.is_file() && !on.exists());
    let row = env.row(lo, mod_id).unwrap();
    assert_eq!(row.source_path, off);
    assert!(!row.enabled);
    assert!(archive.is_file(), "the archive is never renamed");

    assert!(set_enabled_in(&env, lo, mod_id, true).unwrap());
    assert!(on.is_file() && !off.exists());
    assert_eq!(env.row(lo, mod_id).unwrap().source_path, on);
}

/// C2b: a line that is only archived is refused, and its archive keeps its
/// name even when the game would rename a file with that name.
#[test]
fn switching_an_archived_line_is_refused_and_the_archive_stays() {
    let env = env();
    let lo = env.branch("placer", "Main");
    let (mod_id, archive) = env.archived(lo, "iris.on");

    let err = set_enabled_in(&env, lo, mod_id, false).unwrap_err();

    assert!(err.to_string().contains("installe-le d'abord"), "{err}");
    assert!(archive.is_file());
    assert_eq!(env.row(lo, mod_id).unwrap().source_path, archive);
}

/// C2b: a line already in the state asked for (and whose files agree) is
/// left alone: no write, nothing journaled.
#[test]
fn switching_to_the_state_a_line_is_already_in_does_nothing() {
    let env = env();
    let lo = env.branch("placer", "Main");
    let (mod_id, _) = env.archived(lo, "iris.jar");
    let on = env.install_file(mod_id, "iris.on");
    loadout::set_enabled(&env.core, lo, mod_id, true).unwrap();
    let journal = crate::transaction::list(&env.core, 50).unwrap().len();

    assert!(!set_enabled_in(&env, lo, mod_id, true).unwrap());

    assert!(on.is_file());
    assert_eq!(
        crate::transaction::list(&env.core, 50).unwrap().len(),
        journal
    );
}

/// C2b: a game with no files to switch (Skyrim's case: no hook answer) gets
/// the flag alone; the folder and the row's path are untouched.
#[test]
fn a_game_without_files_to_switch_gets_the_flag_alone() {
    let env = env();
    let lo = env.branch("skyrimse", "Main");
    let (mod_id, _) = env.archived(lo, "lux.7z");
    let dir = env.install_folder(mod_id);
    loadout::set_enabled(&env.core, lo, mod_id, true).unwrap();

    assert!(set_enabled_in(&env, lo, mod_id, false).unwrap());

    let row = env.row(lo, mod_id).unwrap();
    assert!(!row.enabled);
    assert_eq!(row.source_path, dir);
    assert!(dir.join("meshes").join("a.nif").is_file());
}

/// C2b: refused, nothing moved, while the archive is verified or the line
/// still downloads.
#[test]
fn switching_is_refused_while_the_archive_is_verified() {
    let env = env();
    let lo = env.branch("placer", "Main");
    let (mod_id, _) = env.archived(lo, "iris.jar");
    let on = env.install_file(mod_id, "iris.on");
    env.set_archive_state(mod_id, "hashing");

    let err = set_enabled_in(&env, lo, mod_id, false).unwrap_err();

    assert!(err.to_string().contains("vérification"), "{err}");
    assert!(on.is_file());
}

/// C2b: a failing database write puts the renamed file back, and the row and
/// the flag are as before.
#[test]
fn a_failing_write_undoes_the_rename() {
    let env = env();
    let lo = env.branch("placer", "Main");
    let (mod_id, _) = env.archived(lo, "iris.jar");
    let on = env.install_file(mod_id, "iris.on");
    loadout::set_enabled(&env.core, lo, mod_id, true).unwrap();
    env.fail_on(
        "CREATE TRIGGER boom BEFORE UPDATE OF source_path ON mod_ \
         BEGIN SELECT RAISE(ABORT, 'boom'); END;",
    );

    let err = set_enabled_in(&env, lo, mod_id, false).unwrap_err();

    assert!(err.to_string().contains("boom"), "{err}");
    assert!(on.is_file() && !on.with_file_name("iris.off").exists());
    let row = env.row(lo, mod_id).unwrap();
    assert_eq!(row.source_path, on);
    assert!(row.enabled);
}

// ---------------------------------------------- instance on another disk

/// An instance on another disk than the data folder: Désinstaller puts the
/// placed file in the trash of ITS disk (simulated: the rename into the data
/// folder's trash fails the way a cross-disk rename does), nothing is lost,
/// and the trash list and the emptying see it.
#[test]
fn uninstalling_from_an_instance_on_another_disk_uses_that_disks_trash() {
    use crate::trash::{self, RecycleError, Recycler, Refusal};

    struct Bin(PathBuf);
    impl Recycler for Bin {
        fn refusal_in_advance(&self, _: &Path, _: u64, _: u64) -> Option<Refusal> {
            None
        }
        fn recycle(&self, path: &Path) -> std::result::Result<(), RecycleError> {
            fs::create_dir_all(&self.0).unwrap();
            fs::rename(path, self.0.join(path.file_name().unwrap()))
                .map_err(|err| RecycleError::Failed(err.to_string()))
        }
    }

    let env = env();
    let disk = tempfile::tempdir().unwrap();
    let disk_trash = disk.path().join(files::VOLUME_TRASH_NAME);
    let lo = env.branch("placer", "Main");
    let (mod_id, archive) = env.archived(lo, "sodium.jar");
    let file = env.install_file(mod_id, "sodium.jar");

    {
        let _other_disk = files::simulated_volume::begin(disk_trash.clone());
        env.uninstall(lo, mod_id).unwrap();
    }

    assert!(!file.exists(), "the file left the instance");
    assert!(archive.is_file(), "the archive is untouched");
    let kept: Vec<PathBuf> = fs::read_dir(&disk_trash)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .collect();
    assert_eq!(
        kept.len(),
        1,
        "one item in the trash of the instance's disk"
    );
    assert_eq!(fs::read(&kept[0]).unwrap(), b"placed", "nothing lost");
    assert!(
        !files::trash_dir(env.root())
            .join(kept[0].file_name().unwrap())
            .exists(),
        "and nothing in the data folder's trash"
    );

    // The list sees it, and so does the emptying.
    let items = trash::list_items(env.root()).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].path, kept[0]);
    let bin = disk.path().join("bin");
    let report = trash::empty(&env.core, env.root(), &Bin(bin.clone())).unwrap();
    assert_eq!(report.sent.len(), 1);
    assert!(!kept[0].exists(), "gone from its trash");
    assert_eq!(
        fs::read(bin.join(kept[0].file_name().unwrap())).unwrap(),
        b"placed"
    );
    assert!(trash::list_items(env.root()).unwrap().is_empty());
}
