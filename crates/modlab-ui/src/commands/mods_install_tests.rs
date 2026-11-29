//! Behaviour of the install and inspect flow, pinned before lot C1 moved it
//! out of the host. Real adapters, fake games, a scratch data root: never
//! the real game nor `F:\ModLab`.
//!
//! Tests tagged T4, T6, T7 and T10 are the characterization set of lot C1.
//! T8 (the `content_root` check) was added with the security fix.

use super::*;
use modlab_core::download::{attach_to_loadout, capture};
use modlab_core::game_adapter::{PreparedMod, StagedMod};
use std::fs;
use std::io::Write;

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

impl Env {
    fn root(&self) -> &Path {
        self.data.path()
    }

    /// A Skyrim branch whose game paths point at empty scratch folders, so
    /// nothing reads the real game.
    fn skyrim(&self) -> i64 {
        let core = self.state.core.lock().unwrap();
        let created = loadout::create(&core, SkyrimAdapter.id(), "Test").unwrap();
        for slot in ["root", "data_dir"] {
            let dir = self.root().join("fake-skyrim").join(slot);
            fs::create_dir_all(&dir).unwrap();
            core.set_game_path_override(SkyrimAdapter.id(), slot, &dir.display().to_string())
                .unwrap();
        }
        created.id
    }

    fn minecraft(&self) -> i64 {
        let core = self.state.core.lock().unwrap();
        loadout::create_instance(&core, MinecraftAdapter.id(), "Pack")
            .unwrap()
            .id
    }

    /// An archived row whose download is `file_name` in a scratch folder.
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

    fn staging(&self, mod_id: i64) -> PathBuf {
        self.root().join("staging").join(mod_id.to_string())
    }

    fn mod_dir(&self, mod_id: i64) -> PathBuf {
        self.root().join("mods").join(mod_id.to_string())
    }

    fn status(&self, loadout_id: i64, mod_id: i64) -> String {
        let core = self.state.core.lock().unwrap();
        loadout::entries(&core, loadout_id)
            .unwrap()
            .into_iter()
            .find(|row| row.mod_id == mod_id)
            .unwrap()
            .status
    }

    /// Every file and folder name directly in the internal trash.
    fn trash(&self) -> Vec<PathBuf> {
        match fs::read_dir(modlab_core::files::trash_dir(self.root())) {
            Ok(read) => read.flatten().map(|entry| entry.path()).collect(),
            Err(_) => Vec::new(),
        }
    }

    fn trash_holds(&self, file_name: &str) -> bool {
        fn walk(dir: &Path, name: &str) -> bool {
            fs::read_dir(dir).into_iter().flatten().flatten().any(|e| {
                e.file_name().to_string_lossy().ends_with(name)
                    || (e.path().is_dir() && walk(&e.path(), name))
            })
        }
        walk(&modlab_core::files::trash_dir(self.root()), file_name)
    }

    /// Read and copy, without committing: what `run_install` does first.
    fn prepare(
        &self,
        mod_id: i64,
        loadout_id: i64,
        content_root: &Path,
        picked: &[&str],
        guided: bool,
    ) -> Result<(install_flow::InstallJob, PreparedMod), String> {
        let picked: Vec<String> = picked.iter().map(|id| id.to_string()).collect();
        let job = {
            let core = self.state.core.lock().unwrap();
            let read_branch = |core: &Core| Ok(fomod_branch(core, loadout_id)?.into_guided());
            install_flow::InstallJob::load(
                &core,
                registry(),
                self.root(),
                mod_id,
                loadout_id,
                if guided { Some(&read_branch) } else { None },
            )?
        };
        let prepared = job.prepare(self.root(), content_root, &picked, None)?;
        Ok((job, prepared))
    }

    fn commit(&self, job: &install_flow::InstallJob, prepared: PreparedMod) -> Result<(), String> {
        let core = self.state.core.lock().unwrap();
        job.commit(&core, self.root(), prepared)
    }

    /// The whole install, as the commands run it.
    fn install(
        &self,
        mod_id: i64,
        loadout_id: i64,
        content_root: &Path,
        picked: &[&str],
        guided: bool,
    ) -> Result<(), String> {
        let picked: Vec<String> = picked.iter().map(|id| id.to_string()).collect();
        run_install(
            &self.state,
            mod_id,
            loadout_id,
            &content_root.display().to_string(),
            &picked,
            guided,
            None,
        )
        .map(|_| ())
    }

    /// The body of `inspect_archived_mod`, without the Tauri wrapper.
    fn inspect(&self, mod_id: i64) -> Result<StagedMod, String> {
        let inspection = {
            let core = self.state.core.lock().unwrap();
            install_flow::begin_inspection(&core, registry(), mod_id)?
        };
        inspection.stage(self.root(), mod_id, None)
    }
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

/// A download that stands in for a real one: a whole zip (a jar is a zip) with
/// one small entry. The install checks that an archive is whole before it
/// reads it, so a file of arbitrary bytes would be refused as cut.
fn write_placeholder(path: &Path) {
    write_zip(path, &[("placeholder.txt", "x")]);
}

fn write_tree(root: &Path, files: &[(&str, &str)]) {
    for (name, body) in files {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }
}

// ---------------------------------------------------------------- T4

#[test]
fn t4_a_failed_file_commit_sends_the_placed_files_to_the_trash_and_the_row_goes_back() {
    let env = env();
    let loadout_id = env.minecraft();
    let mod_id = env.archived(loadout_id, "sodium.jar", |path| write_placeholder(path));
    let content_root = env.root().join("downloads").join("sodium.jar");
    let (job, prepared) = env
        .prepare(mod_id, loadout_id, &content_root, &[], false)
        .unwrap();
    let PreparedMod::Files {
        primary,
        placed,
        adjustments,
    } = prepared
    else {
        panic!("a jar is a file drop-in");
    };
    assert!(primary.is_file());
    // The row would point at a file that is not there: verification fails.
    let ghost = primary.with_file_name("ghost.jar");
    let broken = PreparedMod::Files {
        primary: ghost,
        placed,
        adjustments,
    };

    let err = env.commit(&job, broken).unwrap_err();

    assert!(!err.is_empty());
    assert!(!primary.exists(), "the placed jar left the instance");
    assert!(env.trash_holds("sodium.jar"), "and went to the trash");
    assert_eq!(env.status(loadout_id, mod_id), loadout::STATUS_ARCHIVED);
    assert!(content_root.is_file(), "the download itself is untouched");
}

#[test]
fn t4_a_row_that_is_no_longer_archived_drops_the_prepared_files() {
    let env = env();
    let loadout_id = env.minecraft();
    let mod_id = env.archived(loadout_id, "lithium.jar", |path| write_placeholder(path));
    let content_root = env.root().join("downloads").join("lithium.jar");
    let (job, prepared) = env
        .prepare(mod_id, loadout_id, &content_root, &[], false)
        .unwrap();
    let PreparedMod::Files { primary, .. } = &prepared else {
        panic!("a jar is a file drop-in");
    };
    let primary = primary.clone();
    {
        let core = env.state.core.lock().unwrap();
        modlab_core::download::mark_installed(&core, mod_id, &primary).unwrap();
    }

    let err = env.commit(&job, prepared).unwrap_err();

    assert!(err.contains("archive en attente"), "{err}");
    assert!(!primary.exists());
    assert!(env.trash_holds("lithium.jar"));
    assert_eq!(env.status(loadout_id, mod_id), loadout::STATUS_INSTALLED);
}

#[test]
fn t4_a_jar_install_lands_in_mods_and_the_stage_is_cleared() {
    let env = env();
    let loadout_id = env.minecraft();
    let mod_id = env.archived(loadout_id, "iris.jar", |path| write_placeholder(path));
    let content_root = env.root().join("downloads").join("iris.jar");

    env.install(mod_id, loadout_id, &content_root, &[], false)
        .unwrap();

    assert_eq!(env.status(loadout_id, mod_id), loadout::STATUS_INSTALLED);
    let rows = {
        let core = env.state.core.lock().unwrap();
        loadout::entries(&core, loadout_id).unwrap()
    };
    let installed = &rows[0].source_path;
    assert_eq!(installed.file_name().unwrap(), "iris.jar");
    assert!(installed.is_file());
    assert!(!env.mod_dir(mod_id).exists(), "no Skyrim mod folder");
}

// ---------------------------------------------------------------- T6

/// Two plugins in one `SelectExactlyOne` group: `s0-g0-p0` ships `a.txt`,
/// `s0-g0-p1` ships `b.txt`.
const FOMOD_XML: &str = r#"<config>
  <moduleName>Test</moduleName>
  <installSteps order="Explicit"><installStep name="S">
    <optionalFileGroups order="Explicit">
      <group name="G" type="SelectExactlyOne"><plugins order="Explicit">
        <plugin name="A"><files><file source="a.txt" destination="a.txt"/></files>
          <typeDescriptor><type name="Optional"/></typeDescriptor></plugin>
        <plugin name="B"><files><file source="b.txt" destination="b.txt"/></files>
          <typeDescriptor><type name="Optional"/></typeDescriptor></plugin>
      </plugins></group>
    </optionalFileGroups>
  </installStep></installSteps>
</config>"#;

fn fomod_mod(env: &Env, xml: &str) -> (i64, i64, PathBuf) {
    let loadout_id = env.skyrim();
    let mod_id = env.archived(loadout_id, "fomod.zip", |path| write_placeholder(path));
    let content = env.staging(mod_id);
    write_tree(
        &content,
        &[
            ("fomod/ModuleConfig.xml", xml),
            ("a.txt", "A"),
            ("b.txt", "B"),
        ],
    );
    (loadout_id, mod_id, content)
}

#[test]
fn t6_a_fomod_choice_lands_in_mods_id() {
    let env = env();
    let (loadout_id, mod_id, content) = fomod_mod(&env, FOMOD_XML);

    env.install(mod_id, loadout_id, &content, &["s0-g0-p0"], true)
        .unwrap();

    let dest = env.mod_dir(mod_id);
    assert_eq!(fs::read(dest.join("a.txt")).unwrap(), b"A");
    assert!(!dest.join("b.txt").exists(), "only the chosen plugin");
    assert!(!dest.join("fomod").exists());
    assert_eq!(env.status(loadout_id, mod_id), loadout::STATUS_INSTALLED);
    assert!(!env.staging(mod_id).exists(), "the stage is cleared");
}

#[test]
fn t6_a_choice_that_breaks_a_group_rule_is_refused() {
    let env = env();
    let (loadout_id, mod_id, content) = fomod_mod(&env, FOMOD_XML);

    // "Exactly one" with none checked.
    let err = env
        .install(mod_id, loadout_id, &content, &[], true)
        .unwrap_err();
    assert!(err.contains("choisis une option"), "{err}");
    assert!(!env.mod_dir(mod_id).exists(), "nothing was copied");
    assert_eq!(env.status(loadout_id, mod_id), loadout::STATUS_ARCHIVED);
}

#[test]
fn t6_two_checks_in_an_exactly_one_group_are_settled_to_one() {
    let env = env();
    let (loadout_id, mod_id, content) = fomod_mod(&env, FOMOD_XML);

    env.install(
        mod_id,
        loadout_id,
        &content,
        &["s0-g0-p0", "s0-g0-p1"],
        true,
    )
    .unwrap();

    let dest = env.mod_dir(mod_id);
    assert!(dest.join("a.txt").is_file() ^ dest.join("b.txt").is_file());
    assert_eq!(env.status(loadout_id, mod_id), loadout::STATUS_INSTALLED);
}

#[test]
fn t6_a_source_that_leaves_the_archive_is_refused() {
    let env = env();
    let xml = r#"<config><requiredInstallFiles>
        <file source="../outside.txt" destination="x.txt"/>
      </requiredInstallFiles></config>"#;
    let (loadout_id, mod_id, content) = fomod_mod(&env, xml);
    fs::write(env.staging(mod_id).with_file_name("outside.txt"), "secret").unwrap();

    let err = env
        .install(mod_id, loadout_id, &content, &[], true)
        .unwrap_err();

    assert!(err.contains("refusé"), "{err}");
    assert!(!env.mod_dir(mod_id).exists());
    assert_eq!(env.status(loadout_id, mod_id), loadout::STATUS_ARCHIVED);
}

#[test]
fn t6_a_destination_with_dotdot_or_an_absolute_path_is_refused() {
    let outside = tempfile::tempdir().unwrap();
    let absolute = outside.path().join("abs.txt");
    for destination in [
        "../escaped.txt".to_string(),
        absolute.display().to_string().replace('\\', "/"),
    ] {
        let env = env();
        let xml = format!(
            r#"<config><requiredInstallFiles>
        <file source="a.txt" destination="{destination}"/>
      </requiredInstallFiles></config>"#
        );
        let (loadout_id, mod_id, content) = fomod_mod(&env, &xml);

        let result = env.install(mod_id, loadout_id, &content, &[], true);

        let err = result.expect_err(&destination);
        assert!(err.contains("refusé"), "{err}");
        assert!(
            !env.root().join("mods").join("escaped.txt").exists(),
            "nothing may be written outside the mod folder"
        );
        assert!(!absolute.exists(), "nothing at the absolute path either");
        assert!(!env.mod_dir(mod_id).exists());
        assert_eq!(env.status(loadout_id, mod_id), loadout::STATUS_ARCHIVED);
    }
}

// ---------------------------------------------------------------- T7

fn shape_of(env: &Env, loadout_id: i64, file_name: &str, entries: &[(&str, &str)]) -> StagedMod {
    let mod_id = env.archived(loadout_id, file_name, |path| write_zip(path, entries));
    env.inspect(mod_id).unwrap()
}

#[test]
fn t7_skyrim_archive_shapes_are_told_apart() {
    let env = env();
    let loadout_id = env.skyrim();

    let fomod = shape_of(
        &env,
        loadout_id,
        "fomod.zip",
        &[("fomod/ModuleConfig.xml", "<config/>"), ("a.txt", "A")],
    );
    assert_eq!(fomod.shape, "fomod");
    assert!(fomod.needs_wizard);
    assert!(fomod.refusal.is_none());

    let bare = shape_of(&env, loadout_id, "bare.zip", &[("meshes/a.nif", "m")]);
    assert_eq!(bare.shape, "bare-data");
    assert!(!bare.needs_wizard);

    let wrapped = shape_of(
        &env,
        loadout_id,
        "wrapped.zip",
        &[("Data/meshes/a.nif", "m")],
    );
    assert_eq!(wrapped.shape, "wrapped-data");

    let engine = shape_of(
        &env,
        loadout_id,
        "engine.zip",
        &[("skse64_loader.exe", "x"), ("skse64_1_6.dll", "x")],
    );
    assert_eq!(engine.shape, "engine-root");

    let unknown = shape_of(&env, loadout_id, "unknown.zip", &[("weird.bin", "x")]);
    assert_eq!(unknown.shape, "unknown");
    assert!(unknown.refusal.is_none(), "Skyrim does not refuse here");
    assert!(unknown.content_root.starts_with(env.root().join("staging")));
}

#[test]
fn t7_minecraft_archive_shapes_are_told_apart() {
    let env = env();
    let loadout_id = env.minecraft();

    let jar_id = env.archived(loadout_id, "sodium.jar", |path| write_placeholder(path));
    let jar = env.inspect(jar_id).unwrap();
    assert_eq!(jar.shape, "jar");
    assert!(jar.refusal.is_none());
    assert!(
        !env.root().join("staging").exists(),
        "a jar is not extracted"
    );

    let jars = shape_of(
        &env,
        loadout_id,
        "jars.zip",
        &[("a.jar", "x"), ("b.jar", "y")],
    );
    assert_eq!(jars.shape, "jars");

    let pack = shape_of(&env, loadout_id, "pack.zip", &[("pack.mcmeta", "{}")]);
    assert_eq!(pack.shape, "resource-pack");

    let shader = shape_of(&env, loadout_id, "shader.zip", &[("shaders/a.fsh", "x")]);
    assert_eq!(shader.shape, "shader-pack");

    let refused = shape_of(&env, loadout_id, "nothing.zip", &[("readme.txt", "x")]);
    assert_eq!(refused.shape, "unknown");
    assert!(
        refused.refusal.is_some(),
        "a zip with nothing usable is refused"
    );
    assert!(refused
        .refusal
        .unwrap()
        .contains("Cette archive ne contient ni mod"));

    let rar_id = env.archived(loadout_id, "mods.rar", |path| {
        fs::write(path, b"rar").unwrap()
    });
    let rar = env.inspect(rar_id).unwrap();
    assert_eq!(rar.shape, "unknown");
    assert!(rar.refusal.unwrap().contains("n'installe pas ce format"));
}

#[test]
fn t7_inspecting_again_sends_the_old_stage_to_the_trash() {
    for minecraft in [false, true] {
        let env = env();
        let (loadout_id, entries): (i64, &[(&str, &str)]) = if minecraft {
            (env.minecraft(), &[("a.jar", "x")])
        } else {
            (env.skyrim(), &[("meshes/a.nif", "m")])
        };
        let mod_id = env.archived(loadout_id, "twice.zip", |path| write_zip(path, entries));

        let first = env.inspect(mod_id).unwrap();
        assert_eq!(first.staged_path, env.staging(mod_id));
        fs::write(first.staged_path.join("marker.txt"), "old").unwrap();

        let second = env.inspect(mod_id).unwrap();

        assert_eq!(second.staged_path, env.staging(mod_id));
        assert!(!second.staged_path.join("marker.txt").exists());
        assert!(env.trash_holds("marker.txt"), "minecraft={minecraft}");
        assert_eq!(env.trash().len(), 1);
    }
}

// --------------------------------------------------------------- T10

#[test]
fn t10_skyrim_unknown_shape_is_installed_as_is_under_mods_id() {
    let env = env();
    let loadout_id = env.skyrim();
    let mod_id = env.archived(loadout_id, "weird.zip", |path| {
        write_zip(path, &[("weird.bin", "x"), ("tool/readme.docx", "y")])
    });
    let staged = env.inspect(mod_id).unwrap();
    assert_eq!(staged.shape, "unknown");
    assert!(staged.refusal.is_none());

    env.install(mod_id, loadout_id, &staged.content_root, &[], false)
        .unwrap();

    let dest = env.mod_dir(mod_id);
    assert_eq!(fs::read(dest.join("weird.bin")).unwrap(), b"x");
    assert_eq!(
        fs::read(dest.join("tool").join("readme.docx")).unwrap(),
        b"y"
    );
    assert_eq!(env.status(loadout_id, mod_id), loadout::STATUS_INSTALLED);
    assert!(!env.staging(mod_id).exists(), "the stage is cleared");
}

// ---------------------------------------------- the old unit tests, on the real path

#[test]
fn a_failed_install_leaves_no_partial_mod_and_a_good_one_uninstalls_to_the_trash() {
    let env = env();
    let loadout_id = env.skyrim();
    let game = env.root().join("fake-skyrim").join("data_dir");
    fs::write(game.join("Skyrim.esm"), b"VANILLA").unwrap();
    let mod_id = env.archived(loadout_id, "mod.zip", |path| write_placeholder(path));
    let content = env.staging(mod_id);
    write_tree(&content, &[("meshes/a.nif", "mesh")]);

    let missing = env.staging(mod_id).join("missing-content");
    let err = env.install(mod_id, loadout_id, &missing, &[], false);
    assert!(err.is_err(), "{err:?}");
    assert!(!env.mod_dir(mod_id).exists(), "no partial folder");
    assert_eq!(fs::read(game.join("Skyrim.esm")).unwrap(), b"VANILLA");
    assert_eq!(env.status(loadout_id, mod_id), loadout::STATUS_ARCHIVED);

    env.install(mod_id, loadout_id, &content, &[], false)
        .unwrap();
    let dest = env.mod_dir(mod_id);
    assert_eq!(
        fs::read(dest.join("meshes").join("a.nif")).unwrap(),
        b"mesh"
    );
    assert_eq!(fs::read(game.join("Skyrim.esm")).unwrap(), b"VANILLA");

    let trashed = {
        let core = env.state.core.lock().unwrap();
        modlab_core::install::uninstall_mod(&core, env.root(), loadout_id, mod_id, &dest)
            .unwrap()
            .expect("extracted files moved to the trash")
    };
    assert!(!dest.exists());
    assert_eq!(
        fs::read(trashed.join("meshes").join("a.nif")).unwrap(),
        b"mesh"
    );
}

// ---------------------------------------------------------------- T8

#[test]
fn t8_a_content_root_outside_this_mods_stage_is_refused() {
    let env = env();
    let (loadout_id, mod_id, content) = fomod_mod(&env, FOMOD_XML);
    // Another mod's stage, with a perfectly valid FOMOD in it.
    let other_id = env.archived(loadout_id, "other.zip", |path| write_placeholder(path));
    let other = env.staging(other_id);
    write_tree(
        &other,
        &[
            ("fomod/ModuleConfig.xml", FOMOD_XML),
            ("a.txt", "A"),
            ("b.txt", "B"),
        ],
    );
    // A folder that is not under staging at all.
    let outside = env.root().join("elsewhere");
    write_tree(
        &outside,
        &[
            ("fomod/ModuleConfig.xml", FOMOD_XML),
            ("a.txt", "A"),
            ("b.txt", "B"),
        ],
    );
    // A `..` that climbs out of this stage and into another one.
    let climbing = content.join("..").join(other_id.to_string());

    for bad in [&other, &outside, &climbing, &env.root().join("staging")] {
        for guided in [true, false] {
            let err = env
                .install(mod_id, loadout_id, bad, &["s0-g0-p0"], guided)
                .unwrap_err();
            assert!(err.contains("dossier temporaire"), "{bad:?}: {err}");
        }
        let err = install_flow::ensure_under_staging(env.root(), mod_id, bad, None).unwrap_err();
        assert!(err.contains("dossier temporaire"), "{bad:?}: {err}");
        assert!(!env.mod_dir(mod_id).exists(), "nothing was copied");
        assert_eq!(env.status(loadout_id, mod_id), loadout::STATUS_ARCHIVED);
    }

    // The mod's own stage still passes, and so does a sub-folder of it.
    install_flow::ensure_under_staging(env.root(), mod_id, &content, None).unwrap();
    install_flow::ensure_under_staging(env.root(), mod_id, &content.join("fomod"), None).unwrap();
    env.install(mod_id, loadout_id, &content, &["s0-g0-p0"], true)
        .unwrap();
}

// ------------------------------------------- C2-0: Désinstaller, Supprimer, Activer

/// Characterization (C2-0), Skyrim, whole `uninstall_mod` command body: the
/// extracted folder goes to the trash, the row is archived again and points
/// back at its archive, and the archive file is untouched.
#[test]
fn c2_skyrim_uninstall_archives_the_row_trashes_the_folder_and_keeps_the_archive() {
    let env = env();
    let loadout_id = env.skyrim();
    let mod_id = env.archived(loadout_id, "mod.zip", |path| write_placeholder(path));
    let archive = env.root().join("downloads").join("mod.zip");
    let content = env.staging(mod_id);
    write_tree(&content, &[("meshes/a.nif", "mesh")]);
    env.install(mod_id, loadout_id, &content, &[], false)
        .unwrap();
    assert!(env.mod_dir(mod_id).join("meshes").join("a.nif").is_file());

    run_uninstall(&env.state, mod_id, loadout_id).unwrap();

    assert!(!env.mod_dir(mod_id).exists(), "the folder left mods/<id>");
    assert!(env.trash_holds("a.nif"), "and went to the trash");
    assert!(archive.is_file(), "the archive stays on disk");
    assert_eq!(env.status(loadout_id, mod_id), loadout::STATUS_ARCHIVED);
    let core = env.state.core.lock().unwrap();
    let row = loadout::entries(&core, loadout_id)
        .unwrap()
        .into_iter()
        .find(|row| row.mod_id == mod_id)
        .unwrap();
    assert_eq!(row.source_path, archive, "the row points at the archive");
}

/// Characterization (C2-0), Minecraft: Désactiver then Désinstaller. The
/// record still names `x.jar` while the file is `x.jar.disabled`, so the
/// renamed jar is NOT trashed: the row is archived but the jar stays in the
/// instance `mods/`. Current behavior, to change in C2a/C2b (bug).
#[test]
fn c2_minecraft_disable_then_uninstall_leaves_the_disabled_jar_in_mods() {
    let env = env();
    let loadout_id = env.minecraft();
    let mod_id = env.archived(loadout_id, "iris.jar", |path| write_placeholder(path));
    let archive = env.root().join("downloads").join("iris.jar");
    env.install(mod_id, loadout_id, &archive, &[], false)
        .unwrap();
    let installed = {
        let core = env.state.core.lock().unwrap();
        loadout::entries(&core, loadout_id).unwrap()[0]
            .source_path
            .clone()
    };
    let mods = installed.parent().unwrap().to_path_buf();
    {
        let core = env.state.core.lock().unwrap();
        assert!(
            modlab_game_minecraft::instance::set_mod_enabled(&core, loadout_id, mod_id, false)
                .unwrap()
        );
    }
    let disabled = mods.join("iris.jar.disabled");
    assert!(disabled.is_file());

    run_uninstall(&env.state, mod_id, loadout_id).unwrap();

    assert_eq!(env.status(loadout_id, mod_id), loadout::STATUS_ARCHIVED);
    // Current behavior, to change in C2a/C2b: the renamed jar is left behind.
    assert!(disabled.is_file(), "iris.jar.disabled stays in mods/");
    assert!(!env.trash_holds("iris.jar.disabled"));
    assert!(
        env.trash_holds(&format!("mod-{mod_id}.txt")),
        "only the placed-files record went to the trash"
    );
    assert!(archive.is_file(), "the archive stays");
}

/// Characterization (C2-0), Skyrim: `delete_mod` is a Tauri command, so it is
/// not callable here. It never calls `claim_mod`, and the two steps it runs
/// for Skyrim (`sync_engine_mod_direct_install`, `download::remove`) check no
/// busy flag: Supprimer is accepted while an install holds the mod's claim.
/// Current behavior, to change in C2a/C2b. This runs the Skyrim body of the
/// command; the wrapper itself would need Tauri's `test` feature.
#[test]
fn c2_skyrim_delete_is_not_refused_while_an_install_holds_the_mod_claim() {
    let env = env();
    let loadout_id = env.skyrim();
    let mod_id = env.archived(loadout_id, "mod.zip", |path| write_placeholder(path));
    let content = env.staging(mod_id);
    write_tree(&content, &[("meshes/a.nif", "mesh")]);
    env.install(mod_id, loadout_id, &content, &[], false)
        .unwrap();

    let claim = env.state.claim_mod(mod_id).unwrap();
    assert!(
        env.state.claim_mod(mod_id).is_err(),
        "an install or uninstall would be refused here"
    );
    {
        let core = env.state.core.lock().unwrap();
        // The body of `delete_mod` for a non-Minecraft game.
        let mut guard =
            sync_engine_mod_direct_install(&core, &env.state, loadout_id, mod_id, false).unwrap();
        download::remove(&core, mod_id).unwrap();
        if let Some(g) = guard.as_mut() {
            g.commit();
        }
        assert!(loadout::entries(&core, loadout_id).unwrap().is_empty());
    }
    drop(claim);

    // Nothing left disk: the extracted folder and the archive both stay.
    assert!(env.mod_dir(mod_id).join("meshes").join("a.nif").is_file());
    assert!(env.root().join("downloads").join("mod.zip").is_file());
}
