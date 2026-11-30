//! AP4: a downloaded pack is recognised by its content, installed by itself
//! in the instance it came from, and shown on the Packs page. Real adapters,
//! scratch data root, in-memory database: never a real game or `F:\ModLab`.

use super::*;
use modlab_core::download::{attach_to_loadout, capture};
use modlab_core::game_adapter::GameAdapter;
use modlab_core::{loadout, mod_table, Core};
use modlab_game_minecraft::MinecraftAdapter;
use modlab_game_skyrim::SkyrimAdapter;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;

struct Env {
    data: tempfile::TempDir,
    state: AppState,
}

fn env() -> Env {
    let data = tempfile::tempdir().unwrap();
    let state = AppState {
        core: Mutex::new(Core::open_in_memory().unwrap()),
        data_root: data.path().to_path_buf(),
        game_running: AtomicBool::new(false),
        session_stop: AtomicBool::new(false),
        minecraft_pid: Mutex::new(None),
        active_session_loadout: Mutex::new(None),
        active_game: Mutex::new(None),
        active_loadout: Mutex::new(None),
        in_flight: Mutex::new(Vec::new()),
        browser_page: Mutex::new(None),
        pending_origins: Mutex::new(Vec::new()),
        last_session: Mutex::new(None),
        busy_mods: Mutex::new(std::collections::HashSet::new()),
        msa_pending: Mutex::new(None),
    };
    Env { data, state }
}

fn write_zip(path: &Path, entries: &[(&str, &str)]) {
    let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
    for (name, body) in entries {
        zip.start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(body.as_bytes()).unwrap();
    }
    zip.finish().unwrap();
}

impl Env {
    fn minecraft(&self, name: &str) -> i64 {
        let core = self.state.core.lock().unwrap();
        loadout::create_instance(&core, MinecraftAdapter.id(), name)
            .unwrap()
            .id
    }

    /// The folder the instance's files live in (created on demand).
    fn instance_root(&self, loadout_id: i64) -> PathBuf {
        let core = self.state.core.lock().unwrap();
        modlab_core::instance_root::install_target(&core, registry(), self.root(), loadout_id)
            .unwrap()
            .unwrap()
            .instance_root
    }

    fn root(&self) -> &Path {
        self.data.path()
    }

    /// An archived row for a download `file_name` made by `write`.
    fn archived(&self, loadout_id: i64, file_name: &str, write: impl FnOnce(&Path)) -> i64 {
        let path = self.root().join("downloads").join(file_name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        write(&path);
        let core = self.state.core.lock().unwrap();
        let download = capture(
            &core,
            &format!("https://example.test/{file_name}"),
            file_name,
            &path,
            None,
        )
        .unwrap()
        .id();
        attach_to_loadout(&core, download, loadout_id, None).unwrap()
    }

    fn table(&self, loadout_id: i64) -> Vec<mod_table::ModTableRow> {
        let core = self.state.core.lock().unwrap();
        mod_table::mod_table(&core, registry(), loadout_id).unwrap()
    }

    fn packs(&self, loadout_id: i64) -> Vec<mod_table::ModTableRow> {
        let core = self.state.core.lock().unwrap();
        mod_table::pack_rows(&core, registry(), loadout_id).unwrap()
    }

    fn lines(&self, loadout_id: i64) -> Vec<modlab_game_minecraft::content::PackLine> {
        let root = self.instance_root(loadout_id);
        modlab_game_minecraft::content::list_packs(&root, &self.packs(loadout_id))
    }

    fn fill(&self, loadout_id: i64) -> usize {
        let core = self.state.core.lock().unwrap();
        modlab_core::download_page::fill_branch(&core, registry(), loadout_id).unwrap()
    }
}

fn texture_zip(path: &Path) {
    write_zip(
        path,
        &[
            ("pack.mcmeta", "{}"),
            ("assets/minecraft/textures/a.png", "x"),
        ],
    );
}

#[test]
fn a_texture_pack_is_installed_in_its_own_instance_and_moves_to_packs() {
    let env = env();
    let first = env.minecraft("Un");
    let second = env.minecraft("Deux");
    let mod_id = env.archived(first, "Faithful.zip", texture_zip);

    let placed = settle_now(&env.state, mod_id, first).unwrap();

    assert_eq!(placed.outcome, "installed", "{placed:?}");
    let in_first = env.instance_root(first).join("resourcepacks");
    let in_second = env.instance_root(second).join("resourcepacks");
    assert!(in_first.join("Faithful.zip").is_file());
    assert!(!in_second.join("Faithful.zip").exists());
    assert!(env.table(first).is_empty(), "not in the Mods table");
    let packs = env.packs(first);
    assert_eq!(packs.len(), 1);
    assert_eq!(packs[0].status, "installed");
    let lines = env.lines(first);
    assert_eq!(
        lines.len(),
        1,
        "one line, not the row plus the file: {lines:?}"
    );
    assert_eq!(lines[0].kind.as_deref(), Some("resource"));
    assert!(lines[0].installed);
}

#[test]
fn a_shader_pack_goes_to_shaderpacks() {
    let env = env();
    let lo = env.minecraft("Un");
    let mod_id = env.archived(lo, "Complementary.zip", |path| {
        write_zip(
            path,
            &[("shaders/final.fsh", "x"), ("shaders/lib/a.glsl", "x")],
        );
    });

    let placed = settle_now(&env.state, mod_id, lo).unwrap();

    assert_eq!(placed.outcome, "installed", "{placed:?}");
    assert!(env
        .instance_root(lo)
        .join("shaderpacks")
        .join("Complementary.zip")
        .is_file());
    assert_eq!(env.lines(lo)[0].kind.as_deref(), Some("shader"));
}

#[test]
fn a_mod_stays_in_mods_without_a_mention_and_is_not_installed() {
    let env = env();
    let lo = env.minecraft("Un");
    let mod_id = env.archived(lo, "pack-of-mods.zip", |path| {
        write_zip(path, &[("mods/sodium.jar", "x"), ("config/a.json", "x")]);
    });

    let placed = settle_now(&env.state, mod_id, lo).unwrap();

    assert_eq!(placed.outcome, "mods");
    let table = env.table(lo);
    assert_eq!(table.len(), 1);
    assert!(!table[0].unclassified, "a normal mod carries no mention");
    assert_eq!(
        table[0].status, "archived",
        "nothing is installed by itself"
    );
    assert!(env.packs(lo).is_empty());
}

#[test]
fn a_mod_jar_that_ships_a_pack_mcmeta_is_a_mod() {
    let env = env();
    let lo = env.minecraft("Un");
    let mod_id = env.archived(lo, "sodium.jar", |path| {
        write_zip(
            path,
            &[
                ("pack.mcmeta", "{}"),
                ("fabric.mod.json", "{}"),
                ("a/B.class", "x"),
            ],
        );
    });

    let placed = settle_now(&env.state, mod_id, lo).unwrap();

    assert_eq!(placed.outcome, "mods");
    assert!(env.packs(lo).is_empty());
    assert!(!env.table(lo)[0].unclassified);
}

#[test]
fn mixed_unknown_unreadable_empty_cut_and_rar_stay_in_mods_with_the_mention() {
    let env = env();
    let lo = env.minecraft("Un");
    let mut ids = Vec::new();
    ids.push(env.archived(lo, "mixed.zip", |path| {
        write_zip(path, &[("a.jar", "x"), ("pack.mcmeta", "{}")]);
    }));
    ids.push(env.archived(lo, "unknown.zip", |path| {
        write_zip(path, &[("Data/meshes/a.nif", "x"), ("other/b.txt", "x")]);
    }));
    ids.push(env.archived(lo, "broken.zip", |path| {
        fs::write(path, b"not a zip").unwrap();
    }));
    ids.push(env.archived(lo, "empty.zip", |path| write_zip(path, &[])));
    ids.push(env.archived(lo, "huge.zip", |path| {
        // More entries than the listing returns: the end of it is unknown, so a
        // pack is never claimed from the part that was read.
        let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("pack.mcmeta", options).unwrap();
        zip.write_all(b"{}").unwrap();
        for i in 0..50_100 {
            zip.start_file(format!("assets/{i}.png"), options).unwrap();
        }
        zip.finish().unwrap();
    }));
    ids.push(env.archived(lo, "archive.rar", |path| {
        fs::write(path, b"Rar!\x1a\x07").unwrap();
    }));

    for id in &ids {
        let placed = settle_now(&env.state, *id, lo).unwrap();
        assert_eq!(placed.outcome, "unclassified", "mod {id}: {placed:?}");
    }

    let table = env.table(lo);
    assert_eq!(table.len(), ids.len());
    for row in &table {
        assert!(row.unclassified, "{}", row.name);
        assert_eq!(row.status, "archived", "{}: not installed", row.name);
    }
    assert!(env.packs(lo).is_empty());
    let root = env.instance_root(lo);
    assert!(!root.join("resourcepacks").join("mixed.zip").exists());
}

#[test]
fn a_failed_automatic_install_leaves_the_line_in_mods_with_a_message() {
    let env = env();
    let lo = env.minecraft("Un");
    // The destination folder cannot be used: a file sits where it should be.
    let packs = env.instance_root(lo).join("resourcepacks");
    let _ = fs::remove_dir_all(&packs);
    fs::write(&packs, b"in the way").unwrap();
    let mod_id = env.archived(lo, "Faithful.zip", texture_zip);

    let placed = settle_now(&env.state, mod_id, lo).unwrap();

    assert_eq!(placed.outcome, "failed", "{placed:?}");
    assert!(placed.message.as_deref().unwrap_or("").contains("Faithful"));
    let table = env.table(lo);
    assert_eq!(table.len(), 1, "back in Mods");
    assert_eq!(table[0].status, "archived");
    assert!(table[0].unclassified);
    assert!(env.packs(lo).is_empty());
    assert!(
        env.root().join("downloads").join("Faithful.zip").is_file(),
        "the download is untouched"
    );
    assert!(
        !env.root().join("staging").join(mod_id.to_string()).exists(),
        "no staging left behind"
    );
}

#[test]
fn a_pack_dropped_in_the_folder_by_hand_shows_once() {
    let env = env();
    let lo = env.minecraft("Un");
    let folder = env.instance_root(lo).join("resourcepacks");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("ByHand.zip"), b"x").unwrap();

    let lines = env.lines(lo);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].name, "ByHand.zip");
    assert!(lines[0].mod_id.is_none());
    assert_eq!(env.lines(lo).len(), 1, "a second look gives the same line");
}

#[test]
fn an_old_pack_in_mods_moves_to_packs_without_being_installed() {
    let env = env();
    let lo = env.minecraft("Un");
    let old = env.archived(lo, "OldPack.zip", texture_zip);
    let jar = env.archived(lo, "mod.zip", |path| {
        write_zip(path, &[("mods/a.jar", "x")]);
    });
    assert_eq!(env.fill(lo), 2);

    let table = env.table(lo);
    assert_eq!(table.len(), 1);
    assert_eq!(table[0].mod_id, jar);
    let packs = env.packs(lo);
    assert_eq!(packs.len(), 1);
    assert_eq!(packs[0].mod_id, old);
    assert_eq!(packs[0].status, "archived", "no retroactive install");
    let root = env.instance_root(lo);
    assert!(!root.join("resourcepacks").join("OldPack.zip").exists());
    let lines = env.lines(lo);
    assert_eq!(lines.len(), 1);
    assert!(!lines[0].installed, "it offers « Installer »");
    assert_eq!(
        env.fill(lo),
        0,
        "once judged, a second opening reads nothing"
    );
}

#[test]
fn an_old_installed_pack_in_mods_moves_to_packs_as_installed() {
    let env = env();
    let lo = env.minecraft("Un");
    let mod_id = env.archived(lo, "OldPack.zip", texture_zip);
    // Installed before pages existed: install it, then forget the page.
    install_pack(&env.state, mod_id, lo).unwrap();
    {
        let core = env.state.core.lock().unwrap();
        modlab_core::download_page::forget(&core, mod_id).unwrap();
    }
    env.fill(lo);

    assert!(env.table(lo).is_empty());
    let lines = env.lines(lo);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].installed);
}

#[test]
fn uninstalling_an_automatic_install_goes_back_to_the_archive() {
    let env = env();
    let lo = env.minecraft("Un");
    let mod_id = env.archived(lo, "Faithful.zip", texture_zip);
    assert_eq!(
        settle_now(&env.state, mod_id, lo).unwrap().outcome,
        "installed"
    );
    let placed = env
        .instance_root(lo)
        .join("resourcepacks")
        .join("Faithful.zip");
    assert!(placed.is_file());

    commands::mods::run_uninstall(&env.state, mod_id, lo).unwrap();

    assert!(!placed.exists(), "the placed file left the instance");
    assert!(env.root().join("downloads").join("Faithful.zip").is_file());
    let packs = env.packs(lo);
    assert_eq!(packs.len(), 1);
    assert_eq!(packs[0].status, "archived");
    let lines = env.lines(lo);
    assert_eq!(lines.len(), 1);
    assert!(!lines[0].installed, "« Installer » is offered again");
}

#[test]
fn skyrim_is_never_read_and_stays_in_mods() {
    let env = env();
    let lo = {
        let core = env.state.core.lock().unwrap();
        loadout::create(&core, SkyrimAdapter.id(), "Test")
            .unwrap()
            .id
    };
    let mod_id = env.archived(lo, "Textures.zip", texture_zip);

    assert!(settle_now(&env.state, mod_id, lo).is_none());
    assert_eq!(env.fill(lo), 0);
    assert_eq!(env.table(lo).len(), 1);
    assert!(!env.table(lo)[0].unclassified);
    assert_eq!(
        SkyrimAdapter.download_page(&["pack.mcmeta".to_string()]),
        None
    );
    let core = env.state.core.lock().unwrap();
    assert!(modlab_core::download_page::placements(&core)
        .unwrap()
        .is_empty());
}

#[test]
fn the_page_column_is_added_once_and_a_reopened_database_still_works() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("modlab.db");
    {
        let core = Core::open(&db).unwrap();
        loadout::create(&core, MinecraftAdapter.id(), "x").unwrap();
    }
    let again = Core::open(&db).expect("reopening runs the migration again, harmlessly");
    assert!(modlab_core::download_page::placements(&again)
        .unwrap()
        .is_empty());
}

// ---- Every way in ends the same: never in Mods, installed, on Packs, kind known.

fn assert_pack_settled(env: &Env, lo: i64, mod_id: i64, file: &str, kind: &str) {
    assert!(
        env.table(lo).iter().all(|row| row.mod_id != mod_id),
        "a pack is never in the Mods table"
    );
    let packs = env.packs(lo);
    assert_eq!(packs.len(), 1);
    assert_eq!(packs[0].status, "installed");
    assert_eq!(packs[0].page, "packs");
    let folder = if kind == "resource" {
        "resourcepacks"
    } else {
        "shaderpacks"
    };
    assert!(env.instance_root(lo).join(folder).join(file).is_file());
    let lines = env.lines(lo);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0].kind.as_deref(), Some(kind));
    assert!(lines[0].installed);
}

#[test]
fn way_in_a_captured_file_filed_by_hand_is_never_in_mods_and_is_installed() {
    // `attach_download`: the transfer had no instance, the capture is filed later.
    let env = env();
    let lo = env.minecraft("Un");
    let mod_id = env.archived(lo, "Faithful.zip", texture_zip);
    assert!(
        env.table(lo).iter().all(|row| row.mod_id != mod_id),
        "not in Mods even before the install"
    );
    assert_eq!(env.packs(lo).len(), 1);
    let line = &env.lines(lo)[0];
    assert!(!line.installed);
    assert_eq!(line.kind.as_deref(), Some("resource"), "kind known early");

    let placed = settle_now(&env.state, mod_id, lo).unwrap();

    assert_eq!(placed.outcome, "installed");
    assert_pack_settled(&env, lo, mod_id, "Faithful.zip", "resource");
}

#[test]
fn way_in_the_add_button_files_a_zip_and_installs_a_pack() {
    let env = env();
    let lo = env.minecraft("Un");
    let picked = env.root().join("picked").join("Complementary.zip");
    fs::create_dir_all(picked.parent().unwrap()).unwrap();
    write_zip(&picked, &[("shaders/final.fsh", "x")]);
    let mut filed = Vec::new();
    {
        let core = env.state.core.lock().unwrap();
        let added =
            commands::loadouts::import_manual_minecraft(&core, env.root(), lo, &picked, &mut filed)
                .unwrap();
        assert_eq!(added, 1);
    }
    assert_eq!(filed.len(), 1, "a zip is filed as an archive, not refused");
    assert!(env.table(lo).is_empty(), "never in Mods");

    let placed = settle_now(&env.state, filed[0], lo).unwrap();

    assert_eq!(placed.outcome, "installed", "{placed:?}");
    assert_pack_settled(&env, lo, filed[0], "Complementary.zip", "shader");
}

#[test]
fn way_in_a_reused_archive_in_another_instance_is_installed_there() {
    let env = env();
    let first = env.minecraft("Un");
    let second = env.minecraft("Deux");
    let in_first = env.archived(first, "Faithful.zip", texture_zip);
    let known = {
        let core = env.state.core.lock().unwrap();
        let archive = modlab_core::archives::for_mod(&core, in_first)
            .unwrap()
            .expect("the archive is on the list");
        modlab_core::archives::KnownArchive {
            archive_id: archive.id,
            path: archive.path.clone(),
            file_name: archive.file_name.clone(),
            size: archive.size_bytes.unwrap_or(0),
        }
    };
    let reused = {
        let core = env.state.core.lock().unwrap();
        modlab_core::download::reuse_known(
            &core,
            second,
            &known,
            "https://example.test/Faithful.zip",
            "Faithful.zip",
            None,
            None,
        )
        .unwrap()
    };
    assert!(env.table(second).iter().all(|row| row.mod_id != reused));

    let placed = settle_now(&env.state, reused, second).unwrap();

    assert_eq!(placed.outcome, "installed", "{placed:?}");
    assert_pack_settled(&env, second, reused, "Faithful.zip", "resource");
    assert!(
        !env.instance_root(first)
            .join("resourcepacks")
            .join("Faithful.zip")
            .exists(),
        "the other instance is untouched"
    );
}

#[test]
fn a_manual_install_of_a_pack_the_automatic_one_gave_up_on_leaves_mods_for_good() {
    let env = env();
    let lo = env.minecraft("Un");
    let packs = env.instance_root(lo).join("resourcepacks");
    let _ = fs::remove_dir_all(&packs);
    fs::write(&packs, b"in the way").unwrap();
    let mod_id = env.archived(lo, "Faithful.zip", texture_zip);
    assert_eq!(
        settle_now(&env.state, mod_id, lo).unwrap().outcome,
        "failed"
    );
    assert_eq!(env.table(lo).len(), 1, "stays in Mods after a failure");
    fs::remove_file(&packs).unwrap();

    // The Install button's own path.
    install_pack(&env.state, mod_id, lo).unwrap();

    assert_pack_settled(&env, lo, mod_id, "Faithful.zip", "resource");
}

#[test]
fn an_old_pack_installed_with_no_page_recorded_is_not_in_mods() {
    let env = env();
    let lo = env.minecraft("Un");
    let mod_id = env.archived(lo, "OldPack.zip", texture_zip);
    install_pack(&env.state, mod_id, lo).unwrap();
    {
        let core = env.state.core.lock().unwrap();
        modlab_core::download_page::forget(&core, mod_id).unwrap();
    }
    assert_pack_settled(&env, lo, mod_id, "OldPack.zip", "resource");
}

#[test]
fn the_install_waits_for_the_verification_of_the_archive() {
    let env = env();
    let lo = env.minecraft("Un");
    // A transfer that just finished: its archive is `hashing`, as in the app.
    let path = env.root().join("downloads").join("Faithful.zip");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    texture_zip(&path);
    let (mod_id, job, hashed) = {
        let core = env.state.core.lock().unwrap();
        let started = modlab_core::download::begin(
            &core,
            "https://example.test/Faithful.zip",
            "Faithful.zip",
            &path,
            lo,
        )
        .unwrap();
        let size = i64::try_from(fs::metadata(&path).unwrap().len()).unwrap();
        let finished =
            modlab_core::download::complete(&core, started.download_id, Some(size), None, None)
                .unwrap();
        let job = modlab_core::archives::plan_verification(
            &core,
            finished.archive_to_verify.expect("a hash is owed"),
        )
        .unwrap()
        .expect("the archive is waiting for its hash");
        let hashed = modlab_core::archives::compute_hash(&job);
        (started.mod_id, job, hashed)
    };
    assert!(
        env.table(lo).iter().all(|row| row.mod_id != mod_id),
        "never in Mods while it is being verified"
    );
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(400));
            let core = env.state.core.lock().unwrap();
            modlab_core::archives::finish_verification(&core, env.root(), &job, hashed);
        });
        let placed = settle_now(&env.state, mod_id, lo).unwrap();
        assert_eq!(placed.outcome, "installed", "{placed:?}");
    });
    assert_pack_settled(&env, lo, mod_id, "Faithful.zip", "resource");
}

#[test]
fn way_in_the_browser_download_of_a_big_texture_pack_is_installed() {
    // The real shape of the browser path: begin, complete (archive `hashing`),
    // verify, then settle. A real texture pack holds far more than 4000 files:
    // it used to be cut by the listing cap and left in Mods as « non classé ».
    let env = env();
    let lo = env.minecraft("Un");
    let path = env.root().join("downloads").join("Faithful-64x.zip");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    {
        let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        for i in 0..9_000 {
            zip.start_file(format!("assets/minecraft/textures/block/t{i}.png"), options)
                .unwrap();
        }
        zip.start_file("pack.mcmeta", options).unwrap();
        zip.write_all(b"{}").unwrap();
        zip.finish().unwrap();
    }
    let (mod_id, job, hashed) = {
        let core = env.state.core.lock().unwrap();
        let started = modlab_core::download::begin(
            &core,
            "https://example.test/Faithful-64x.zip",
            "Faithful-64x.zip",
            &path,
            lo,
        )
        .unwrap();
        let size = i64::try_from(fs::metadata(&path).unwrap().len()).unwrap();
        let finished =
            modlab_core::download::complete(&core, started.download_id, Some(size), None, None)
                .unwrap();
        let job = modlab_core::archives::plan_verification(
            &core,
            finished.archive_to_verify.expect("a hash is owed"),
        )
        .unwrap()
        .unwrap();
        let hashed = modlab_core::archives::compute_hash(&job);
        (started.mod_id, job, hashed)
    };
    assert!(
        env.table(lo).iter().all(|row| row.mod_id != mod_id),
        "never in Mods, not even while verifying"
    );
    {
        let core = env.state.core.lock().unwrap();
        modlab_core::archives::finish_verification(&core, env.root(), &job, hashed);
    }

    let placed = settle_now(&env.state, mod_id, lo).unwrap();

    assert_eq!(placed.outcome, "installed", "{placed:?}");
    assert_pack_settled(&env, lo, mod_id, "Faithful-64x.zip", "resource");
}

/// C2a: a pack whose `placed/mod-N.txt` is empty. Désinstaller now takes the
/// pack out of the instance as well as the (empty) record. (Was the C2-0
/// characterization where only the record left and the pack stayed.)
#[test]
fn c2_uninstalling_a_pack_with_an_empty_record_trashes_the_pack() {
    let env = env();
    let lo = env.minecraft("Un");
    let mod_id = env.archived(lo, "Faithful.zip", texture_zip);
    assert_eq!(
        settle_now(&env.state, mod_id, lo).unwrap().outcome,
        "installed"
    );
    let placed = env
        .instance_root(lo)
        .join("resourcepacks")
        .join("Faithful.zip");
    let record = env.root().join("placed").join(format!("mod-{mod_id}.txt"));
    assert!(placed.is_file() && record.is_file());
    fs::write(&record, b"").unwrap();

    commands::mods::run_uninstall(&env.state, mod_id, lo).unwrap();

    assert!(!placed.exists(), "the pack left resourcepacks/");
    assert!(!record.exists(), "and so did the record");
    assert!(env.root().join("downloads").join("Faithful.zip").is_file());
    assert_eq!(env.packs(lo)[0].status, "archived");
    let in_trash = fs::read_dir(env.root().join("trash")).unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with("Faithful.zip")
    });
    assert!(in_trash, "the pack sits in the internal trash");
}

/// Characterization (C2-0): with no record at all, the pack is found through
/// the row's `source_path` (it sits under `instances/`) and goes to the trash.
#[test]
fn c2_uninstalling_a_pack_with_no_record_trashes_it_through_the_source_path() {
    let env = env();
    let lo = env.minecraft("Un");
    let mod_id = env.archived(lo, "Faithful.zip", texture_zip);
    assert_eq!(
        settle_now(&env.state, mod_id, lo).unwrap().outcome,
        "installed"
    );
    let placed = env
        .instance_root(lo)
        .join("resourcepacks")
        .join("Faithful.zip");
    fs::remove_file(env.root().join("placed").join(format!("mod-{mod_id}.txt"))).unwrap();

    commands::mods::run_uninstall(&env.state, mod_id, lo).unwrap();

    assert!(!placed.exists(), "the pack left the instance");
    assert!(env.root().join("downloads").join("Faithful.zip").is_file());
    assert_eq!(env.packs(lo)[0].status, "archived");
}
