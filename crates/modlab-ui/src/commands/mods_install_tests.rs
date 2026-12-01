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
    let state = AppState::for_tests(Core::open_in_memory().unwrap(), data.path().to_path_buf());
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
        self.minecraft_named("Pack")
    }

    /// A game session on `loadout_id`, held until the guard is dropped.
    fn play(&self, loadout_id: i64) -> modlab_core::session::SessionGuard<'_> {
        let core = self.state.core.lock().unwrap();
        self.state
            .session
            .begin_for_loadout(&core, loadout_id)
            .unwrap()
    }

    fn minecraft_named(&self, name: &str) -> i64 {
        let core = self.state.core.lock().unwrap();
        loadout::create_instance(&core, MinecraftAdapter.id(), name)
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

    /// Where the row's file is (the installed file, for an installed row).
    fn source_of(&self, loadout_id: i64, mod_id: i64) -> PathBuf {
        let core = self.state.core.lock().unwrap();
        loadout::entries(&core, loadout_id)
            .unwrap()
            .into_iter()
            .find(|row| row.mod_id == mod_id)
            .unwrap()
            .source_path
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

/// C2a, Minecraft: Désactiver then Désinstaller. The record still names
/// `x.jar` while the file is `x.jar.disabled`: the renamed jar now goes to the
/// trash too, and `mods/` is clean. (Was the C2-0 characterization of the bug.)
#[test]
fn c2_minecraft_disable_then_uninstall_trashes_the_disabled_jar() {
    let env = env();
    let loadout_id = env.minecraft();
    let mod_id = env.archived(loadout_id, "iris.jar", |path| write_placeholder(path));
    let archive = env.root().join("downloads").join("iris.jar");
    env.install(mod_id, loadout_id, &archive, &[], false)
        .unwrap();
    let installed = env.source_of(loadout_id, mod_id);
    let mods = installed.parent().unwrap().to_path_buf();
    run_set_enabled(&env.state, loadout_id, mod_id, false).unwrap();
    let disabled = mods.join("iris.jar.disabled");
    assert!(disabled.is_file());

    run_uninstall(&env.state, mod_id, loadout_id).unwrap();

    assert_eq!(env.status(loadout_id, mod_id), loadout::STATUS_ARCHIVED);
    assert!(!disabled.exists(), "iris.jar.disabled left mods/");
    assert!(!installed.exists());
    assert!(env.trash_holds("iris.jar.disabled"));
    assert!(
        env.trash_holds(&format!("mod-{mod_id}.txt")),
        "so did the record"
    );
    assert!(archive.is_file(), "the archive stays");
}

/// C2a, Minecraft: Supprimer on an installed jar (here also disabled): the
/// jar and the archive both go to the trash.
#[test]
fn c2_minecraft_delete_of_a_disabled_jar_trashes_the_jar_and_the_archive() {
    let env = env();
    let loadout_id = env.minecraft();
    let mod_id = env.archived(loadout_id, "iris.jar", |path| write_placeholder(path));
    let archive = env.root().join("downloads").join("iris.jar");
    env.install(mod_id, loadout_id, &archive, &[], false)
        .unwrap();
    let installed = env.source_of(loadout_id, mod_id);
    run_set_enabled(&env.state, loadout_id, mod_id, false).unwrap();
    let disabled = installed.with_file_name("iris.jar.disabled");
    assert!(disabled.is_file());

    let rows = run_delete(&env.state, mod_id, loadout_id).unwrap();

    assert!(rows.is_empty(), "the line is gone");
    assert!(!disabled.exists() && !installed.exists());
    assert!(!archive.exists(), "the archive left downloads/");
    assert!(env.trash_holds("iris.jar.disabled"));
    let core = env.state.core.lock().unwrap();
    let kept = modlab_core::archives::for_mod(&core, mod_id)
        .unwrap()
        .unwrap();
    assert_eq!(kept.state, modlab_core::archives::ArchiveState::Trashed);
    assert!(kept.trashed_to.unwrap().is_file());
}

/// C2a, Minecraft: Supprimer of an ARCHIVED `.jar` row whose archive another
/// instance uses leaves that archive alone (was the bug: it went to the trash).
#[test]
fn c2_minecraft_delete_of_an_archived_jar_row_keeps_an_archive_another_instance_uses() {
    let env = env();
    let first = env.minecraft_named("Un");
    let second = env.minecraft_named("Deux");
    let one = env.archived(first, "iris.jar", |path| write_placeholder(path));
    let archive = env.root().join("downloads").join("iris.jar");
    // The second instance's line sits on the very same file.
    let two = env.archived(second, "iris.jar", |_| {});
    assert!(archive.is_file());

    let rows = run_delete(&env.state, one, first).unwrap();

    assert!(rows.is_empty());
    assert!(archive.is_file(), "the other instance keeps its archive");
    assert!(env.trash().is_empty(), "nothing went to the trash");
    assert_eq!(env.status(second, two), loadout::STATUS_ARCHIVED);

    run_delete(&env.state, two, second).unwrap();
    assert!(!archive.exists(), "the last instance takes it away");
    assert!(env.trash_holds("iris.jar"));
}

/// C2a, Skyrim, whole `delete_mod` body: the extracted folder AND the archive
/// go to the trash (checked on disk), the line is gone, the sheet stays.
/// (Replaces the C2-0 characterization where nothing left the disk.)
#[test]
fn c2_skyrim_delete_trashes_the_folder_and_the_archive() {
    let env = env();
    let loadout_id = env.skyrim();
    let mod_id = env.archived(loadout_id, "mod.zip", |path| write_placeholder(path));
    let archive = env.root().join("downloads").join("mod.zip");
    let content = env.staging(mod_id);
    write_tree(&content, &[("meshes/a.nif", "mesh")]);
    env.install(mod_id, loadout_id, &content, &[], false)
        .unwrap();
    assert!(env.mod_dir(mod_id).join("meshes").join("a.nif").is_file());

    let rows = run_delete(&env.state, mod_id, loadout_id).unwrap();

    assert!(rows.is_empty());
    assert!(!env.mod_dir(mod_id).exists(), "mods/<id> left the disk");
    assert!(!archive.exists(), "the archive left downloads/");
    assert!(env.trash_holds("a.nif") && env.trash_holds("mod.zip"));
    let core = env.state.core.lock().unwrap();
    let facts = modlab_core::download::mod_facts(&core, mod_id)
        .unwrap()
        .unwrap();
    assert!(facts.deleted, "hidden, the sheet is still in the library");
}

/// C2a: Supprimer takes the mod's claim like Désinstaller does. (Replaces the
/// C2-0 characterization `c2_skyrim_delete_is_not_refused_while_an_install_
/// holds_the_mod_claim`: it is refused now, and nothing moves.)
#[test]
fn c2_delete_and_uninstall_are_refused_while_an_operation_holds_the_mod_claim() {
    let env = env();
    let loadout_id = env.skyrim();
    let mod_id = env.archived(loadout_id, "mod.zip", |path| write_placeholder(path));
    let content = env.staging(mod_id);
    write_tree(&content, &[("meshes/a.nif", "mesh")]);
    env.install(mod_id, loadout_id, &content, &[], false)
        .unwrap();

    let claim = env.state.claim_mod(mod_id).unwrap();
    let delete = run_delete(&env.state, mod_id, loadout_id).unwrap_err();
    let uninstall = run_uninstall(&env.state, mod_id, loadout_id).unwrap_err();
    drop(claim);

    assert!(delete.contains("opération en cours"), "{delete}");
    assert!(uninstall.contains("opération en cours"), "{uninstall}");
    assert!(env.mod_dir(mod_id).join("meshes").join("a.nif").is_file());
    assert!(env.root().join("downloads").join("mod.zip").is_file());
    assert_eq!(env.status(loadout_id, mod_id), loadout::STATUS_INSTALLED);
    // The claim is released: the same call now goes through.
    run_delete(&env.state, mod_id, loadout_id).unwrap();
}

/// C2a: a Minecraft session blocks Désinstaller AND Supprimer (a running JVM
/// holds the jars), and nothing moves; Skyrim is unchanged.
#[test]
fn c2_a_running_minecraft_session_blocks_uninstall_and_delete() {
    let env = env();
    let loadout_id = env.minecraft();
    let mod_id = env.archived(loadout_id, "iris.jar", |path| write_placeholder(path));
    let archive = env.root().join("downloads").join("iris.jar");
    env.install(mod_id, loadout_id, &archive, &[], false)
        .unwrap();
    let installed = env.source_of(loadout_id, mod_id);
    let game = env.play(loadout_id);

    let uninstall = run_uninstall(&env.state, mod_id, loadout_id).unwrap_err();
    let delete = run_delete(&env.state, mod_id, loadout_id).unwrap_err();

    assert!(uninstall.contains("Une partie est en cours"), "{uninstall}");
    assert!(delete.contains("Une partie est en cours"), "{delete}");
    assert!(installed.is_file() && archive.is_file(), "nothing moved");
    assert_eq!(env.status(loadout_id, mod_id), loadout::STATUS_INSTALLED);
    assert!(env.trash().is_empty());
    // The claims of the refused calls were released.
    drop(env.state.claim_mod(mod_id).unwrap());

    // Another instance (Skyrim) is free during the Minecraft game.
    let skyrim = env.skyrim();
    let other = env.archived(skyrim, "mod.zip", |path| write_placeholder(path));
    run_delete(&env.state, other, skyrim).unwrap();
    drop(game);
    run_uninstall(&env.state, mod_id, loadout_id).unwrap();
    assert!(!installed.exists());
}

/// C2a: an archive being verified (`hashing`, right after a download) blocks
/// Supprimer, and so does a line that is still downloading.
#[test]
fn c2_an_archive_being_verified_or_downloading_blocks_delete() {
    let env = env();
    let loadout_id = env.skyrim();
    let path = env.root().join("downloads").join("fresh.zip");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let (mod_id, downloading) = {
        let core = env.state.core.lock().unwrap();
        let started = modlab_core::download::begin(
            &core,
            "https://example.test/fresh.zip",
            "fresh.zip",
            &path,
            loadout_id,
        )
        .unwrap();
        let other = modlab_core::download::begin(
            &core,
            "https://example.test/slow.zip",
            "slow.zip",
            &env.root().join("downloads").join("slow.zip"),
            loadout_id,
        )
        .unwrap();
        write_placeholder(&path);
        let size = i64::try_from(fs::metadata(&path).unwrap().len()).unwrap();
        let finished =
            modlab_core::download::complete(&core, started.download_id, Some(size), None, None)
                .unwrap();
        assert!(finished.archive_to_verify.is_some(), "the hash is owed");
        (started.mod_id, other.mod_id)
    };

    let verifying = run_delete(&env.state, mod_id, loadout_id).unwrap_err();
    let transfer = run_delete(&env.state, downloading, loadout_id).unwrap_err();

    assert!(verifying.contains("vérification"), "{verifying}");
    assert!(transfer.contains("téléchargement"), "{transfer}");
    assert!(path.is_file(), "the file did not move");
    assert_eq!(env.status(loadout_id, mod_id), loadout::STATUS_ARCHIVED);
    assert_eq!(
        env.status(loadout_id, downloading),
        loadout::STATUS_DOWNLOADING
    );
}

fn enabled_of(env: &Env, loadout_id: i64, mod_id: i64) -> bool {
    let core = env.state.core.lock().unwrap();
    loadout::entries(&core, loadout_id)
        .unwrap()
        .into_iter()
        .find(|row| row.mod_id == mod_id)
        .unwrap()
        .enabled
}

/// C2b, Minecraft: Désactiver renames the placed jar and moves the row with
/// it; Activer puts it back. The archive in downloads/ is never touched.
#[test]
fn c2b_minecraft_disable_and_enable_rename_the_placed_jar_only() {
    let env = env();
    let loadout_id = env.minecraft();
    let mod_id = env.archived(loadout_id, "iris.jar", |path| write_placeholder(path));
    let archive = env.root().join("downloads").join("iris.jar");
    env.install(mod_id, loadout_id, &archive, &[], false)
        .unwrap();
    let installed = env.source_of(loadout_id, mod_id);

    run_set_enabled(&env.state, loadout_id, mod_id, false).unwrap();
    let disabled = installed.with_file_name("iris.jar.disabled");
    assert!(disabled.is_file() && !installed.exists());
    assert_eq!(env.source_of(loadout_id, mod_id), disabled);
    assert!(!enabled_of(&env, loadout_id, mod_id));
    assert!(archive.is_file(), "the archive keeps its name");

    run_set_enabled(&env.state, loadout_id, mod_id, true).unwrap();
    assert!(installed.is_file() && !disabled.exists());
    assert_eq!(env.source_of(loadout_id, mod_id), installed);
    assert!(enabled_of(&env, loadout_id, mod_id));
}

/// C2b: Skyrim has no file to rename: only the flag changes.
#[test]
fn c2b_skyrim_enable_and_disable_only_flip_the_flag() {
    let env = env();
    let loadout_id = env.skyrim();
    let mod_id = env.archived(loadout_id, "mod.zip", |path| write_placeholder(path));
    let content = env.staging(mod_id);
    write_tree(&content, &[("meshes/a.nif", "mesh")]);
    env.install(mod_id, loadout_id, &content, &[], false)
        .unwrap();
    let before = env.source_of(loadout_id, mod_id);

    run_set_enabled(&env.state, loadout_id, mod_id, false).unwrap();

    assert!(!enabled_of(&env, loadout_id, mod_id));
    assert_eq!(env.source_of(loadout_id, mod_id), before);
    assert!(env.mod_dir(mod_id).join("meshes").join("a.nif").is_file());
}

/// C2b: refused while an operation holds the mod, while a Minecraft session
/// runs, and for a line that is only archived; nothing moves.
#[test]
fn c2b_set_enabled_is_refused_when_busy_running_or_not_installed() {
    let env = env();
    let loadout_id = env.minecraft();
    let mod_id = env.archived(loadout_id, "iris.jar", |path| write_placeholder(path));
    let archive = env.root().join("downloads").join("iris.jar");

    // Archived: install it first.
    let archived = run_set_enabled(&env.state, loadout_id, mod_id, false).unwrap_err();
    assert!(archived.contains("installe-le d'abord"), "{archived}");
    assert!(archive.is_file(), "the archive was not renamed");
    assert!(!env
        .root()
        .join("downloads")
        .join("iris.jar.disabled")
        .exists());

    env.install(mod_id, loadout_id, &archive, &[], false)
        .unwrap();
    let installed = env.source_of(loadout_id, mod_id);

    let flag_before = enabled_of(&env, loadout_id, mod_id);
    let claim = env.state.claim_mod(mod_id).unwrap();
    let busy = run_set_enabled(&env.state, loadout_id, mod_id, false).unwrap_err();
    drop(claim);
    assert!(busy.contains("opération en cours"), "{busy}");

    let game = env.play(loadout_id);
    let running = run_set_enabled(&env.state, loadout_id, mod_id, false).unwrap_err();
    drop(game);
    assert!(running.contains("Une partie est en cours"), "{running}");

    assert!(installed.is_file(), "nothing moved");
    assert_eq!(enabled_of(&env, loadout_id, mod_id), flag_before);
    // The claims were released: the call now goes through.
    run_set_enabled(&env.state, loadout_id, mod_id, false).unwrap();
}

/// A running Skyrim session does not block Minecraft mods: only the running
/// game's own instance is concerned. The same calls go through.
#[test]
fn c3_a_running_skyrim_session_does_not_block_minecraft_mods() {
    let env = env();
    let skyrim = env.skyrim();
    let loadout_id = env.minecraft();
    let mod_id = env.archived(loadout_id, "iris.jar", write_placeholder);
    let archive = env.root().join("downloads").join("iris.jar");
    env.install(mod_id, loadout_id, &archive, &[], false)
        .unwrap();
    let _game = env.play(skyrim);

    run_set_enabled(&env.state, loadout_id, mod_id, false).unwrap();
    run_set_enabled(&env.state, loadout_id, mod_id, true).unwrap();
    run_uninstall(&env.state, mod_id, loadout_id).unwrap();
    assert_eq!(env.status(loadout_id, mod_id), loadout::STATUS_ARCHIVED);
    run_delete(&env.state, mod_id, loadout_id).unwrap();
}

/// A running Minecraft session blocks Désinstaller, Supprimer and Activer on
/// a mod of its own instance (any branch of it), and nothing moves.
#[test]
fn c3_a_running_minecraft_session_blocks_its_own_instance_mods() {
    let env = env();
    let loadout_id = env.minecraft();
    let mod_id = env.archived(loadout_id, "iris.jar", write_placeholder);
    let archive = env.root().join("downloads").join("iris.jar");
    env.install(mod_id, loadout_id, &archive, &[], false)
        .unwrap();
    let installed = env.source_of(loadout_id, mod_id);
    let flag_before = enabled_of(&env, loadout_id, mod_id);
    let game = env.play(loadout_id);

    let uninstall = run_uninstall(&env.state, mod_id, loadout_id).unwrap_err();
    let delete = run_delete(&env.state, mod_id, loadout_id).unwrap_err();
    let toggle = run_set_enabled(&env.state, loadout_id, mod_id, false).unwrap_err();

    for err in [&uninstall, &delete, &toggle] {
        assert!(err.contains("Une partie est en cours"), "{err}");
    }
    assert!(installed.is_file() && archive.is_file(), "nothing moved");
    assert_eq!(env.status(loadout_id, mod_id), loadout::STATUS_INSTALLED);
    assert_eq!(enabled_of(&env, loadout_id, mod_id), flag_before);
    assert!(env.trash().is_empty());

    drop(game);
    run_set_enabled(&env.state, loadout_id, mod_id, false).unwrap();
}

/// Installer is not blocked while a game runs (the decision says it stays
/// allowed, to be picked up at the next launch). The
/// jar lands in the instance `mods/` folder even with the flag raised.
#[test]
fn c3_installing_a_minecraft_mod_is_allowed_during_a_session() {
    let env = env();
    let loadout_id = env.minecraft();
    let mod_id = env.archived(loadout_id, "iris.jar", |path| write_placeholder(path));
    let archive = env.root().join("downloads").join("iris.jar");
    let game = env.play(loadout_id);

    env.install(mod_id, loadout_id, &archive, &[], false)
        .unwrap();

    drop(game);
    assert_eq!(env.status(loadout_id, mod_id), loadout::STATUS_INSTALLED);
    assert!(env.source_of(loadout_id, mod_id).is_file());
}

// ------------------------------------------------------------------- C3b

/// One Minecraft mod installed through the install flow, and a second branch
/// of the same instance. Returns `(main, side, mod_id, live jar)`.
fn two_branches_with_a_jar(env: &Env) -> (i64, i64, i64, PathBuf) {
    let main = env.minecraft();
    let mod_id = env.archived(main, "iris.jar", write_placeholder);
    let archive = env.root().join("downloads").join("iris.jar");
    env.install(mod_id, main, &archive, &[], false).unwrap();
    let jar = env.source_of(main, mod_id);
    let side = {
        let core = env.state.core.lock().unwrap();
        loadout::create_branch(&core, main, "Side").unwrap().id
    };
    (main, side, mod_id, jar)
}

/// C3-0 observation, answered: a Minecraft mod installed through the flow
/// starts enabled (its jar is live in `mods/`); Skyrim's still starts off.
#[test]
fn c3b_a_fresh_minecraft_install_starts_enabled_and_a_skyrim_one_does_not() {
    let env = env();
    let (main, _side, mod_id, jar) = two_branches_with_a_jar(&env);
    assert!(jar.is_file());
    assert!(enabled_of(&env, main, mod_id));

    let skyrim = env.skyrim();
    let sky_mod = env.archived(skyrim, "mod.zip", write_placeholder);
    let content = env.staging(sky_mod);
    write_tree(&content, &[("meshes/a.nif", "mesh")]);
    env.install(sky_mod, skyrim, &content, &[], false).unwrap();
    assert!(!enabled_of(&env, skyrim, sky_mod));
}

/// Branch change: the jar follows the branch, both ways; a game running
/// defers it, says so, and touches nothing.
#[test]
fn c3b_the_branch_change_renames_the_jar_and_a_running_game_defers_it() {
    let env = env();
    let (main, side, mod_id, jar) = two_branches_with_a_jar(&env);
    let disabled = jar.with_file_name("iris.jar.disabled");
    {
        let core = env.state.core.lock().unwrap();
        loadout::set_enabled(&core, side, mod_id, false).unwrap();
    }

    assert_eq!(
        crate::commands::launch_minecraft::run_sync_branch_files(&env.state, side),
        Ok(None)
    );
    assert!(disabled.is_file() && !jar.exists());

    let game = env.play(main);
    let notice = crate::commands::launch_minecraft::run_sync_branch_files(&env.state, main)
        .unwrap()
        .expect("a message");
    assert!(notice.contains("prochain lancement"), "{notice}");
    assert!(disabled.is_file() && !jar.exists(), "nothing moved");
    drop(game);

    assert_eq!(
        crate::commands::launch_minecraft::run_sync_branch_files(&env.state, main),
        Ok(None)
    );
    assert!(jar.is_file() && !disabled.exists());
}

/// A file that cannot be put in order: the branch change only reports it,
/// and the launch refuses, naming the file, before anything else is done.
#[test]
fn c3b_a_jar_that_cannot_be_renamed_stops_the_launch_with_a_clear_message() {
    let env = env();
    let (_main, side, mod_id, jar) = two_branches_with_a_jar(&env);
    {
        let core = env.state.core.lock().unwrap();
        loadout::set_enabled(&core, side, mod_id, false).unwrap();
    }
    // The name the jar must take is already used: the rename is refused, as a
    // jar held open by another program would be.
    let in_the_way = jar.with_file_name("iris.jar.disabled");
    fs::write(&in_the_way, b"in the way").unwrap();

    let notice = crate::commands::launch_minecraft::run_sync_branch_files(&env.state, side)
        .unwrap()
        .expect("a message");
    assert!(
        notice.contains("iris") && notice.contains("prochain lancement"),
        "{notice}"
    );
    assert!(jar.is_file(), "the jar stays as it was");

    let Err(refused) = crate::commands::launch_minecraft::prepare_minecraft(
        &env.state,
        side,
        Some("Player"),
        false,
    ) else {
        panic!("the launch must be refused");
    };
    assert!(refused.contains("Lancement annulé"), "{refused}");
    assert!(refused.contains("iris"), "{refused}");
    assert!(jar.is_file());
    assert_eq!(fs::read(&in_the_way).unwrap(), b"in the way");
}

// ------------------------------------------- lot E1: what a game session blocks

/// Lot E decision: a running game (Skyrim here, as for Minecraft) refuses
/// Activer/Désactiver, Désinstaller and Supprimer of a mod of ITS OWN instance
/// (any branch of it), and nothing moves. Installer stays allowed, and another
/// instance is not blocked.
#[test]
fn a_running_skyrim_session_blocks_the_mods_of_its_own_instance_only() {
    let env = env();
    let loadout_id = env.skyrim();
    let mod_id = env.archived(loadout_id, "mod.zip", write_placeholder);
    let content = env.staging(mod_id);
    write_tree(&content, &[("meshes/a.nif", "mesh")]);
    env.install(mod_id, loadout_id, &content, &[], false)
        .unwrap();
    let flag_before = enabled_of(&env, loadout_id, mod_id);
    // Another Skyrim instance, with its own installed mod.
    let other = {
        let core = env.state.core.lock().unwrap();
        loadout::create(&core, SkyrimAdapter.id(), "Other")
            .unwrap()
            .id
    };
    let other_mod = env.archived(other, "other.zip", write_placeholder);
    let other_content = env.staging(other_mod);
    write_tree(&other_content, &[("meshes/b.nif", "mesh")]);
    env.install(other_mod, other, &other_content, &[], false)
        .unwrap();
    // A second archived mod of the played instance, to install during the game.
    let late_mod = env.archived(loadout_id, "late.zip", write_placeholder);
    let late_content = env.staging(late_mod);
    write_tree(&late_content, &[("meshes/c.nif", "mesh")]);

    let game = env.play(loadout_id);

    let toggle = run_set_enabled(&env.state, loadout_id, mod_id, true).unwrap_err();
    let uninstall = run_uninstall(&env.state, mod_id, loadout_id).unwrap_err();
    let delete = run_delete(&env.state, mod_id, loadout_id).unwrap_err();
    for err in [&toggle, &uninstall, &delete] {
        assert!(err.starts_with("Une partie est en cours : "), "{err}");
    }
    assert_eq!(env.status(loadout_id, mod_id), loadout::STATUS_INSTALLED);
    assert_eq!(enabled_of(&env, loadout_id, mod_id), flag_before);
    assert!(env.trash().is_empty(), "nothing moved");
    // The claims of the refused calls were released.
    drop(env.state.claim_mod(mod_id).unwrap());

    // Installer is allowed on the played instance.
    env.install(late_mod, loadout_id, &late_content, &[], false)
        .unwrap();
    assert_eq!(env.status(loadout_id, late_mod), loadout::STATUS_INSTALLED);

    // Another instance is free: the same three calls go through.
    run_set_enabled(&env.state, other, other_mod, true).unwrap();
    run_uninstall(&env.state, other_mod, other).unwrap();
    assert_eq!(env.status(other, other_mod), loadout::STATUS_ARCHIVED);
    run_delete(&env.state, other_mod, other).unwrap();

    // The game ends: the played instance is free again.
    drop(game);
    run_set_enabled(&env.state, loadout_id, mod_id, true).unwrap();
    run_uninstall(&env.state, mod_id, loadout_id).unwrap();
    assert_eq!(env.status(loadout_id, mod_id), loadout::STATUS_ARCHIVED);
    assert!(env.trash_holds("a.nif"));
    run_delete(&env.state, mod_id, loadout_id).unwrap();
}

/// A session on a branch refuses the mods of every branch of its instance.
#[test]
fn a_running_session_blocks_a_sibling_branch_of_the_same_instance() {
    let env = env();
    let (main, side, mod_id, _jar) = two_branches_with_a_jar(&env);
    let game = env.play(main);
    let toggle = run_set_enabled(&env.state, side, mod_id, false).unwrap_err();
    assert!(toggle.starts_with("Une partie est en cours : "), "{toggle}");
    drop(game);
    run_set_enabled(&env.state, side, mod_id, false).unwrap();
}

/// The SKSE files sit in the game folder every Skyrim instance shares: while
/// a game runs, Activer, Désinstaller and Supprimer of the engine mod are
/// refused with the SKSE sentence even when the game runs on ANOTHER
/// instance (the instance rule alone would let them through); nothing moves.
/// On the played instance the common rule answers first (same refusal).
#[test]
fn a_running_session_blocks_the_skse_mod_whatever_the_instance() {
    let env = env();
    let played = env.skyrim();
    let loadout_id = {
        let core = env.state.core.lock().unwrap();
        loadout::create(&core, SkyrimAdapter.id(), "Other")
            .unwrap()
            .id
    };
    let mod_id = env.archived(loadout_id, "skse.zip", write_placeholder);
    let content = env.staging(mod_id);
    write_tree(
        &content,
        &[
            ("skse64_loader.exe", "loader"),
            ("skse64_1_6_1170.dll", "dll"),
        ],
    );
    env.install(mod_id, loadout_id, &content, &[], false)
        .unwrap();
    let installed = env.source_of(loadout_id, mod_id);
    let flag_before = enabled_of(&env, loadout_id, mod_id);
    assert!(installed.join("skse64_loader.exe").is_file());
    let game = env.play(played);

    let toggle = run_set_enabled(&env.state, loadout_id, mod_id, false).unwrap_err();
    let uninstall = run_uninstall(&env.state, mod_id, loadout_id).unwrap_err();
    let delete = run_delete(&env.state, mod_id, loadout_id).unwrap_err();

    for err in [&toggle, &uninstall, &delete] {
        assert_eq!(
            err,
            "Une partie est en cours : SKSE ne peut pas être modifié avant sa fin."
        );
    }
    assert!(
        installed.join("skse64_loader.exe").is_file(),
        "nothing moved"
    );
    assert_eq!(env.status(loadout_id, mod_id), loadout::STATUS_INSTALLED);
    assert_eq!(enabled_of(&env, loadout_id, mod_id), flag_before);
    assert!(env.trash().is_empty());

    drop(game);
    run_set_enabled(&env.state, loadout_id, mod_id, false).unwrap();
}
