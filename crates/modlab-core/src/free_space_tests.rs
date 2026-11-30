//! « Libérer de l'espace », on a scratch data root and an in-memory database.
//! Two made-up games stand in for the adapters: `extracting` (the archive is
//! not needed once installed, like Skyrim) and `keeping` (the default, like
//! Minecraft). The real adapters answer in their own crates.

use super::*;
use crate::download::{self, attach_to_loadout, capture_unmerged_with_origin};
use crate::game_adapter::{
    ConfigLocation, GameAdapter, GameCapabilities, GameInstall, LocationQuery, ModsLocation,
    PathSlot,
};
use crate::loadout::{self, STATUS_ARCHIVED};
use crate::{install, mod_lifecycle};
use std::fs;

macro_rules! game {
    ($name:ident, $id:literal, $unneeded:literal) => {
        struct $name;
        impl GameAdapter for $name {
            fn id(&self) -> &'static str {
                $id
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
                $unneeded
            }
        }
    };
}

game!(Extracting, "extracting", true);
game!(Keeping, "keeping", false);

static EXTRACTING: Extracting = Extracting;
static KEEPING: Keeping = Keeping;

struct Env {
    core: Core,
    data: tempfile::TempDir,
    registry: AdapterRegistry,
}

fn env() -> Env {
    Env {
        core: Core::open_in_memory().unwrap(),
        data: tempfile::tempdir().unwrap(),
        registry: AdapterRegistry::new(vec![&EXTRACTING, &KEEPING]),
    }
}

impl Env {
    fn root(&self) -> &Path {
        self.data.path()
    }

    fn instance(&self, game: &str, name: &str) -> i64 {
        loadout::create(&self.core, game, name).unwrap().id
    }

    /// An archived line on a real file `downloads/<file_name>`.
    fn archived(&self, loadout_id: i64, file_name: &str) -> (i64, PathBuf) {
        let path = self.root().join("downloads").join(file_name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, format!("bytes of {file_name}")).unwrap();
        (self.line_on(loadout_id, file_name, &path), path)
    }

    /// One more line, in another branch, on a file that is already there.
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

    /// Install as a folder `mods/<id>` (what an extracting game does).
    fn install(&self, mod_id: i64) -> PathBuf {
        let dir = install::mod_dir(self.root(), mod_id);
        fs::create_dir_all(dir.join("meshes")).unwrap();
        fs::write(dir.join("meshes").join("a.nif"), b"mesh").unwrap();
        download::mark_installed(&self.core, mod_id, &dir).unwrap();
        dir
    }

    fn archive_id(&self, mod_id: i64) -> i64 {
        archives::for_mod(&self.core, mod_id).unwrap().unwrap().id
    }

    fn archive(&self, mod_id: i64) -> Archive {
        archives::for_mod(&self.core, mod_id).unwrap().unwrap()
    }

    fn ids(&self) -> Vec<i64> {
        candidates(&self.core, &self.registry)
            .unwrap()
            .into_iter()
            .map(|archive| archive.id)
            .collect()
    }

    fn free(&self, ids: &[i64]) -> FreeReport {
        free(&self.core, self.root(), &self.registry, ids).unwrap()
    }

    fn journal(&self, kind: &str) -> Vec<Vec<String>> {
        crate::transaction::list(&self.core, 50)
            .unwrap()
            .into_iter()
            .filter(|record| record.kind == kind)
            .map(|record| record.steps)
            .collect()
    }

    fn event_count(&self, kind: &str) -> i64 {
        self.core
            .db
            .query_row("SELECT COUNT(*) FROM event WHERE kind = ?1", [kind], |r| {
                r.get(0)
            })
            .unwrap()
    }
}

// ------------------------------------------------------------ which archives

#[test]
fn an_archive_whose_only_line_is_installed_is_concerned() {
    let env = env();
    let lo = env.instance("extracting", "Main");
    let (mod_id, archive) = env.archived(lo, "lux.7z");
    env.install(mod_id);

    assert_eq!(env.ids(), vec![env.archive_id(mod_id)]);
    let preview = preview(&env.core, &env.registry).unwrap();
    assert_eq!(preview.items.len(), 1);
    assert_eq!(preview.items[0].path, archive);
    assert_eq!(preview.bytes, fs::metadata(&archive).unwrap().len());
}

#[test]
fn an_archive_shared_by_two_installed_instances_is_one_archive_to_free() {
    let env = env();
    let first = env.instance("extracting", "Un");
    let second = env.instance("extracting", "Deux");
    let (one, archive) = env.archived(first, "lux.7z");
    let two = env.line_on(second, "lux.7z", &archive);
    env.install(one);
    env.install(two);
    assert_eq!(env.archive_id(one), env.archive_id(two));

    assert_eq!(env.ids(), vec![env.archive_id(one)]);
    assert_eq!(preview(&env.core, &env.registry).unwrap().items.len(), 1);
}

#[test]
fn one_archived_line_anywhere_keeps_the_archive() {
    let env = env();
    let first = env.instance("extracting", "Un");
    let second = env.instance("extracting", "Deux");
    let (one, archive) = env.archived(first, "lux.7z");
    let two = env.line_on(second, "lux.7z", &archive);
    env.install(one);
    // `two` is still archived: it needs the file to be installed one day.
    assert_eq!(
        loadout::entries(&env.core, second).unwrap()[0].status,
        STATUS_ARCHIVED
    );
    assert!(env.ids().is_empty());
    assert!(preview(&env.core, &env.registry).unwrap().items.is_empty());
    let report = env.free(&[env.archive_id(one)]);
    assert!(report.freed.is_empty());
    assert_eq!(report.skipped.len(), 1, "a confirmed id is judged again");
    assert!(archive.is_file());
    assert_eq!(env.archive(two).state, ArchiveState::Ready);
}

#[test]
fn a_second_line_in_the_same_instance_that_is_not_installed_keeps_it_too() {
    let env = env();
    let lo = env.instance("extracting", "Main");
    let (one, archive) = env.archived(lo, "lux.7z");
    env.line_on(lo, "lux (1).7z", &archive);
    env.install(one);

    assert!(env.ids().is_empty());
}

#[test]
fn a_game_that_keeps_its_archives_is_never_concerned() {
    let env = env();
    let lo = env.instance("keeping", "Main");
    let (mod_id, archive) = env.archived(lo, "sodium.jar");
    env.install(mod_id);

    assert!(env.ids().is_empty());
    assert!(env.free(&[env.archive_id(mod_id)]).freed.is_empty());
    assert!(archive.is_file());
}

#[test]
fn an_archive_shared_with_a_game_that_keeps_it_is_not_concerned() {
    let env = env();
    let skyrim = env.instance("extracting", "Un");
    let other = env.instance("keeping", "Deux");
    let (one, archive) = env.archived(skyrim, "shared.7z");
    let two = env.line_on(other, "shared.7z", &archive);
    env.install(one);
    env.install(two);

    assert!(env.ids().is_empty());
}

#[test]
fn a_game_nobody_registered_is_not_concerned() {
    let env = env();
    let lo = env.instance("unknown-game", "Main");
    let (mod_id, _) = env.archived(lo, "lux.7z");
    env.install(mod_id);

    assert!(env.ids().is_empty());
}

#[test]
fn a_line_that_is_downloading_or_an_archive_being_verified_is_not_concerned() {
    let env = env();
    let lo = env.instance("extracting", "Main");
    let (one, _) = env.archived(lo, "a.7z");
    let (two, _) = env.archived(lo, "b.7z");
    env.install(one);
    env.install(two);
    assert_eq!(env.ids().len(), 2);

    // `b` is being hashed.
    env.core
        .db
        .execute(
            "UPDATE archive SET state = 'hashing' WHERE id = ?1",
            [env.archive_id(two)],
        )
        .unwrap();
    assert_eq!(env.ids(), vec![env.archive_id(one)]);

    // A transfer writes to `a`.
    env.core
        .db
        .execute(
            "UPDATE download SET phase = 'progress' WHERE archive_id = ?1",
            [env.archive_id(one)],
        )
        .unwrap();
    assert!(env.ids().is_empty());
}

#[test]
fn an_installed_line_whose_files_are_gone_keeps_its_archive() {
    let env = env();
    let lo = env.instance("extracting", "Main");
    let (mod_id, _) = env.archived(lo, "lux.7z");
    let dir = env.install(mod_id);
    fs::remove_dir_all(&dir).unwrap();

    assert!(env.ids().is_empty(), "the archive is the only copy left");
}

#[test]
fn a_file_captured_but_not_yet_attached_keeps_the_archive() {
    let env = env();
    let lo = env.instance("extracting", "Main");
    let (mod_id, archive) = env.archived(lo, "lux.7z");
    env.install(mod_id);
    // The same file captured again, filed into no instance yet.
    capture_unmerged_with_origin(
        &env.core,
        "https://example.test/lux-again.7z",
        "lux.7z",
        &archive,
        None,
        None,
    )
    .unwrap();

    assert!(env.ids().is_empty());
}

#[test]
fn an_archive_nobody_uses_is_not_concerned() {
    let env = env();
    let path = env.root().join("downloads").join("orphan.7z");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"x").unwrap();
    archives::register(&env.core, &path, "orphan.7z", None).unwrap();

    assert!(env.ids().is_empty());
}

#[test]
fn a_candidate_whose_file_is_gone_is_left_out_of_the_preview() {
    let env = env();
    let lo = env.instance("extracting", "Main");
    let (mod_id, archive) = env.archived(lo, "lux.7z");
    env.install(mod_id);
    fs::remove_file(&archive).unwrap();

    assert_eq!(env.ids().len(), 1, "the row still says ready");
    assert!(preview(&env.core, &env.registry).unwrap().items.is_empty());
}

// --------------------------------------------------------------- the move

#[test]
fn freeing_moves_the_file_to_the_trash_and_marks_the_row() {
    let env = env();
    let lo = env.instance("extracting", "Main");
    let (mod_id, archive) = env.archived(lo, "lux.7z");
    let dir = env.install(mod_id);
    let before = fs::metadata(&archive).unwrap().len();

    let report = env.free(&[env.archive_id(mod_id)]);

    assert_eq!(report.freed.len(), 1);
    assert_eq!(report.freed_bytes(), before);
    assert!(report.failed.is_empty() && report.skipped.is_empty());
    assert!(report.journal_error.is_none());
    assert!(!archive.exists(), "the archive left its place");
    let row = env.archive(mod_id);
    assert_eq!(row.state, ArchiveState::Trashed);
    let trashed = row.trashed_to.expect("the place in the trash is recorded");
    assert!(trashed.is_file());
    assert!(trashed.starts_with(files::trash_dir(env.root())));
    assert_eq!(fs::metadata(&trashed).unwrap().len(), before, "same bytes");
    // The installed mod is untouched.
    assert!(dir.join("meshes").join("a.nif").is_file());
    assert_eq!(
        loadout::entries(&env.core, lo).unwrap()[0].status,
        STATUS_INSTALLED
    );
}

#[test]
fn a_shared_archive_is_moved_once_and_both_installed_lines_stay_quiet() {
    let env = env();
    let first = env.instance("extracting", "Un");
    let second = env.instance("extracting", "Deux");
    let (one, archive) = env.archived(first, "lux.7z");
    let two = env.line_on(second, "lux.7z", &archive);
    env.install(one);
    env.install(two);

    let report = env.free(&[env.archive_id(one)]);

    assert_eq!(report.freed.len(), 1);
    assert_eq!(env.archive(one).state, ArchiveState::Trashed);
    assert_eq!(env.archive(two).id, env.archive(one).id);
    // Nothing alarming: neither line is flagged as a problem...
    assert!(archives::problem_flags(&env.core).unwrap().is_empty());
    // ...but both know their archive is gone, for Désinstaller.
    let gone = archives::archive_gone_mods(&env.core).unwrap();
    assert!(gone.contains(&one) && gone.contains(&two));
    assert!(env.ids().is_empty(), "nothing is freed twice");
}

#[test]
fn the_run_is_journaled_once_and_each_move_is_an_event() {
    let env = env();
    let lo = env.instance("extracting", "Main");
    let (one, _) = env.archived(lo, "a.7z");
    let (two, _) = env.archived(lo, "b.7z");
    env.install(one);
    env.install(two);

    env.free(&[env.archive_id(one), env.archive_id(two)]);

    let runs = env.journal("archives.space_freed");
    assert_eq!(runs.len(), 1);
    assert!(runs[0][0].contains("2 archive(s)"), "{:?}", runs[0]);
    assert!(runs[0].iter().any(|step| step.starts_with("a.7z")));
    assert_eq!(env.event_count("archive.trashed"), 2);
}

#[test]
fn a_run_that_changes_nothing_journals_nothing() {
    let env = env();
    let report = env.free(&[]);
    assert_eq!(report, FreeReport::default());
    assert!(env.journal("archives.space_freed").is_empty());
}

#[test]
fn an_id_asked_twice_is_moved_once() {
    let env = env();
    let lo = env.instance("extracting", "Main");
    let (mod_id, _) = env.archived(lo, "lux.7z");
    env.install(mod_id);
    let id = env.archive_id(mod_id);

    let report = env.free(&[id, id]);

    assert_eq!(report.freed.len(), 1);
    assert!(report.failed.is_empty() && report.skipped.is_empty());
}

#[test]
fn an_archive_confirmed_in_the_dialog_but_uninstalled_since_is_skipped() {
    let env = env();
    let lo = env.instance("extracting", "Main");
    let (mod_id, archive) = env.archived(lo, "lux.7z");
    env.install(mod_id);
    let id = env.archive_id(mod_id);
    // The person had confirmed this archive; then the mod was uninstalled.
    mod_lifecycle::uninstall(&env.core, &env.registry, env.root(), lo, mod_id).unwrap();

    let report = env.free(&[id]);

    assert!(report.freed.is_empty());
    assert_eq!(report.skipped.len(), 1);
    assert!(archive.is_file(), "the archive is needed again: untouched");
    assert_eq!(env.archive(mod_id).state, ArchiveState::Ready);
}

#[test]
fn an_id_that_was_never_in_the_preview_is_never_freed() {
    let env = env();
    let lo = env.instance("extracting", "Main");
    let (a, path_a) = env.archived(lo, "a.7z");
    let (b, path_b) = env.archived(lo, "b.7z");
    env.install(a);
    // `b` is still archived.
    let report = env.free(&[env.archive_id(b)]);

    assert!(report.freed.is_empty());
    assert!(path_a.is_file() && path_b.is_file());
    let nobody = env.free(&[9999]);
    assert_eq!(nobody.skipped.len(), 1);
}

#[test]
fn a_failed_write_puts_the_file_back_and_the_run_goes_on() {
    let env = env();
    let lo = env.instance("extracting", "Main");
    let (one, first) = env.archived(lo, "a.7z");
    let (two, second) = env.archived(lo, "b.7z");
    env.install(one);
    env.install(two);
    let (id_one, id_two) = (env.archive_id(one), env.archive_id(two));
    // The database refuses to record the first archive as trashed.
    env.core
        .db
        .execute_batch(&format!(
            "CREATE TRIGGER refuse_first BEFORE UPDATE OF state ON archive \
             WHEN NEW.state = 'trashed' AND NEW.id = {id_one} \
             BEGIN SELECT RAISE(ABORT, 'refused'); END;"
        ))
        .unwrap();

    let report = env.free(&[id_one, id_two]);

    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].archive_id, id_one);
    assert!(first.is_file(), "the file is back where it was");
    assert_eq!(env.archive(one).state, ArchiveState::Ready);
    assert!(env.archive(one).trashed_to.is_none());
    // The other one went through.
    assert_eq!(report.freed.len(), 1);
    assert!(!second.exists());
    assert_eq!(env.archive(two).state, ArchiveState::Trashed);
    let steps = &env.journal("archives.space_freed")[0];
    assert!(
        steps.iter().any(|step| step.starts_with("ÉCHEC")),
        "{steps:?}"
    );
}

#[test]
fn a_file_the_system_will_not_move_is_reported_and_stays() {
    let env = env();
    let lo = env.instance("extracting", "Main");
    let (mod_id, archive) = env.archived(lo, "lux.7z");
    env.install(mod_id);
    // The trash folder is a FILE: no move can land in it, the rename fails.
    fs::write(files::trash_dir(env.root()), b"in the way").unwrap();

    let report = env.free(&[env.archive_id(mod_id)]);

    assert_eq!(report.failed.len(), 1);
    assert!(archive.is_file());
    assert_eq!(env.archive(mod_id).state, ArchiveState::Ready);
}

#[test]
fn an_archive_whose_file_vanished_is_skipped_not_failed() {
    let env = env();
    let lo = env.instance("extracting", "Main");
    let (mod_id, archive) = env.archived(lo, "lux.7z");
    env.install(mod_id);
    fs::remove_file(&archive).unwrap();

    let report = env.free(&[env.archive_id(mod_id)]);

    assert!(report.freed.is_empty() && report.failed.is_empty());
    assert_eq!(report.skipped.len(), 1);
    assert_eq!(env.archive(mod_id).state, ArchiveState::Ready);
}

#[test]
fn freeing_is_refused_while_an_archive_is_being_verified() {
    let env = env();
    let lo = env.instance("extracting", "Main");
    let (one, archive) = env.archived(lo, "a.7z");
    let (two, _) = env.archived(lo, "b.7z");
    env.install(one);
    env.install(two);
    env.core
        .db
        .execute(
            "UPDATE archive SET state = 'hashing' WHERE id = ?1",
            [env.archive_id(two)],
        )
        .unwrap();

    let err = free(&env.core, env.root(), &env.registry, &[env.archive_id(one)]).unwrap_err();

    assert!(err.to_string().contains("vérification"), "{err}");
    assert!(archive.is_file(), "nothing moved");
}

// ---------------------------------------------------- afterwards

#[test]
fn uninstalling_a_line_whose_archive_was_freed_still_works_and_then_asks_for_a_new_download() {
    let env = env();
    let lo = env.instance("extracting", "Main");
    let (mod_id, archive) = env.archived(lo, "lux.7z");
    let dir = env.install(mod_id);
    env.free(&[env.archive_id(mod_id)]);
    // What the table reads to warn before Désinstaller.
    assert!(archives::archive_gone_mods(&env.core)
        .unwrap()
        .contains(&mod_id));

    mod_lifecycle::uninstall(&env.core, &env.registry, env.root(), lo, mod_id).unwrap();

    assert!(!dir.exists(), "the installed files went to the trash");
    let row = loadout::entries(&env.core, lo).unwrap().remove(0);
    assert_eq!(row.status, STATUS_ARCHIVED);
    assert!(
        !archive.exists(),
        "the archive was not brought back by magic"
    );
    // The line is now an archive to get back: flagged, and no longer a "gone" install.
    assert_eq!(
        archives::problem_flags(&env.core).unwrap().get(&mod_id),
        Some(&ArchiveState::Trashed)
    );
    assert!(archives::archive_gone_mods(&env.core).unwrap().is_empty());
    assert!(env.archive(mod_id).trashed_to.unwrap().is_file());
}

#[test]
fn an_installed_line_with_its_archive_in_place_is_not_flagged_as_gone() {
    let env = env();
    let lo = env.instance("extracting", "Main");
    let (mod_id, _) = env.archived(lo, "lux.7z");
    env.install(mod_id);

    assert!(archives::archive_gone_mods(&env.core).unwrap().is_empty());
}

#[test]
fn the_table_says_nothing_alarming_on_an_installed_line_whose_archive_was_freed() {
    let env = env();
    let lo = env.instance("extracting", "Main");
    let (mod_id, _) = env.archived(lo, "lux.7z");
    env.install(mod_id);
    let before = crate::mod_table::mod_table(&env.core, &env.registry, lo).unwrap();
    assert!(!before[0].archive_gone, "the archive is in place");

    env.free(&[env.archive_id(mod_id)]);

    let rows = crate::mod_table::mod_table(&env.core, &env.registry, lo).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, STATUS_INSTALLED);
    assert_eq!(rows[0].archive_problem, None, "no warning on the line");
    assert!(rows[0].archive_gone, "only Désinstaller reads this");

    // Once uninstalled, the line is an archive to get back: now it is flagged.
    mod_lifecycle::uninstall(&env.core, &env.registry, env.root(), lo, mod_id).unwrap();
    let rows = crate::mod_table::mod_table(&env.core, &env.registry, lo).unwrap();
    assert_eq!(rows[0].archive_problem.as_deref(), Some("trashed"));
    assert!(!rows[0].archive_gone);
}
