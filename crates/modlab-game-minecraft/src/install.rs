//! Install a downloaded Minecraft file into an instance folder.
//!
//! A `.jar` is copied as-is into `mods/`. A `.zip` is only extracted so it
//! can be classified: jars at the root or in `mods/` are copied into `mods/`,
//! a resource pack (`pack.mcmeta`) or a shader pack (`shaders/`) is copied
//! as the original archive. Nothing here looks for a `Data/` folder.

use std::fs;
use std::path::{Path, PathBuf};

use modlab_core::game_adapter::{
    ArchiveSource, GameSection, PrepareInstall, PreparedMod, StagedMod,
};
use modlab_core::install::InstallAdjustments;
use modlab_core::progress::Tally;

use crate::instance::{self, read_jar};

const REFUSAL: &str = "Cette archive ne contient ni mod (.jar à la racine ou dans mods/), \
     ni resource pack (pack.mcmeta), ni shader pack (dossier shaders).";

const BAD_FORMAT: &str = "Minecraft n'installe pas ce format. Attendu : un .jar, ou un .zip \
     qui contient des .jar, un resource pack ou un shader pack.";

enum PackKind {
    Jars(Vec<PathBuf>),
    ResourcePack,
    ShaderPack,
}

pub fn stage(
    data_root: &Path,
    mod_id: i64,
    source: &ArchiveSource<'_>,
) -> Result<StagedMod, String> {
    let archive = source.archive_path;
    if !archive.is_file() {
        return Err(format!("fichier introuvable : {}", archive.display()));
    }
    if is_jar_name(archive) {
        return Ok(staged(
            source.name,
            "jar",
            archive.to_path_buf(),
            archive.to_path_buf(),
            None,
        ));
    }
    let ext = archive
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext != "zip" {
        return Ok(staged(
            source.name,
            "unknown",
            archive.to_path_buf(),
            archive.to_path_buf(),
            Some(BAD_FORMAT.to_string()),
        ));
    }

    let staged_dir = data_root.join("staging").join(mod_id.to_string());
    if staged_dir.exists() {
        modlab_core::files::move_to_trash(data_root, &staged_dir).map_err(|e| e.to_string())?;
    }
    fs::create_dir_all(&staged_dir).map_err(|e| e.to_string())?;
    if let Err(err) =
        modlab_core::archive::extract_with_progress(archive, &staged_dir, source.progress)
    {
        let _ = modlab_core::files::move_to_trash(data_root, &staged_dir);
        return Err(err.to_string());
    }
    match classify_tree(&staged_dir) {
        Ok(PackKind::Jars(_)) => Ok(staged(
            source.name,
            "jars",
            staged_dir.clone(),
            staged_dir,
            None,
        )),
        Ok(PackKind::ResourcePack) => Ok(staged(
            source.name,
            "resource-pack",
            staged_dir.clone(),
            staged_dir,
            None,
        )),
        Ok(PackKind::ShaderPack) => Ok(staged(
            source.name,
            "shader-pack",
            staged_dir.clone(),
            staged_dir,
            None,
        )),
        Err(message) => Ok(staged(
            source.name,
            "unknown",
            staged_dir.clone(),
            staged_dir,
            Some(message),
        )),
    }
}

fn staged(
    name: &str,
    shape: &str,
    staged_path: PathBuf,
    content_root: PathBuf,
    refusal: Option<String>,
) -> StagedMod {
    StagedMod {
        name: name.to_string(),
        shape: shape.to_string(),
        needs_wizard: false,
        staged_path,
        content_root,
        refusal,
    }
}

pub fn prepare(job: &PrepareInstall<'_>) -> Result<PreparedMod, String> {
    if job.instance_root.is_none() {
        return Err("Cette instance Minecraft n'a pas de dossier.".into());
    }
    let mods = job
        .mods_dir
        .ok_or("Dossier mods/ introuvable pour cette instance.")?;
    let packs = job
        .resource_packs
        .ok_or("Dossier resourcepacks/ introuvable pour cette instance.")?;
    let shaders = job
        .shader_packs
        .ok_or("Dossier shaderpacks/ introuvable pour cette instance.")?;

    if job.content_root.is_file() && is_jar_name(job.content_root) {
        return place_many(job, &[job.content_root.to_path_buf()], mods);
    }

    match classify_tree(job.content_root)? {
        PackKind::Jars(jars) => place_many(job, &jars, mods),
        PackKind::ResourcePack => place_many(job, &[job.archive_path.to_path_buf()], packs),
        PackKind::ShaderPack => place_many(job, &[job.archive_path.to_path_buf()], shaders),
    }
}

fn place_many(
    job: &PrepareInstall<'_>,
    sources: &[PathBuf],
    dest_dir: &Path,
) -> Result<PreparedMod, String> {
    if sources.is_empty() {
        return Err(REFUSAL.to_string());
    }
    let total: u64 = sources
        .iter()
        .filter_map(|source| fs::metadata(source).ok())
        .map(|meta| meta.len())
        .sum();
    let tally = Tally::new(total, job.progress);
    let mut placed = Vec::new();
    for source in sources {
        match instance::place_file_with_progress(job.data_root, source, dest_dir, &mut |n| {
            tally.add(n);
        }) {
            Ok(dest) => placed.push(dest),
            Err(err) => {
                trash_all(job.data_root, &placed);
                return Err(err);
            }
        }
    }
    tally.finish();
    let primary = placed[0].clone();
    match write_record(job.data_root, job.mod_id, &placed) {
        Ok(record) => placed.push(record),
        Err(err) => {
            trash_all(job.data_root, &placed);
            return Err(err);
        }
    }
    Ok(PreparedMod::Files {
        primary,
        placed,
        adjustments: adjustments_for(&sources[0]),
    })
}

fn adjustments_for(path: &Path) -> InstallAdjustments {
    let version = read_jar(path)
        .ok()
        .flatten()
        .and_then(|(_, _, version)| version);
    InstallAdjustments {
        rename_to: None,
        version_if_empty: version,
    }
}

/// The files to take out of the instance when an INSTALLED mod goes (the Core
/// asks for installed rows only: the `source` of an archived row is its
/// download, never an installed file).
///
/// - The files the record `placed/mod-N.txt` names, each found under either
///   of its two names (`x.jar` or `x.jar.disabled`: Désactiver renames the
///   file and does not touch the record).
/// - When the record names nothing that is still there (no record, an empty
///   one, a stale one), the row's own file: `source`, in the same two forms,
///   when it sits under `instances/` or is a mod jar. A pack or any other
///   file outside `instances/` is never listed.
/// - The record itself, last.
pub fn retract(data_root: &Path, mod_id: i64, source: &Path) -> Option<Vec<PathBuf>> {
    fn add(paths: &mut Vec<PathBuf>, path: PathBuf) {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    let mut paths: Vec<PathBuf> = Vec::new();
    for recorded in read_record(data_root, mod_id) {
        if let Some(found) = instance::existing_file(&recorded) {
            add(&mut paths, found);
        }
    }
    if paths.is_empty() {
        let instances = data_root.join("instances");
        let downloads = data_root.join("downloads");
        if let Some(own) = instance::existing_file(source) {
            // The downloads folder holds archives, never installed files.
            let own_file = !own.starts_with(&downloads);
            if own_file && (own.starts_with(&instances) || instance::is_mod_jar(&own)) {
                add(&mut paths, own);
            }
        }
    }
    let record = record_path(data_root, mod_id);
    if record.is_file() {
        add(&mut paths, record);
    }
    if paths.is_empty() {
        None
    } else {
        Some(paths)
    }
}

fn record_path(data_root: &Path, mod_id: i64) -> PathBuf {
    data_root.join("placed").join(format!("mod-{mod_id}.txt"))
}

fn write_record(data_root: &Path, mod_id: i64, files: &[PathBuf]) -> Result<PathBuf, String> {
    let path = record_path(data_root, mod_id);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let body = files
        .iter()
        .map(|file| file.display().to_string())
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&path, body).map_err(|e| e.to_string())?;
    Ok(path)
}

fn read_record(data_root: &Path, mod_id: i64) -> Vec<PathBuf> {
    let Ok(text) = fs::read_to_string(record_path(data_root, mod_id)) else {
        return Vec::new();
    };
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .collect()
}

fn trash_all(data_root: &Path, paths: &[PathBuf]) {
    for path in paths {
        if path.exists() {
            let _ = modlab_core::files::move_to_trash(data_root, path);
        }
    }
}

fn is_jar_name(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("jar"))
}

/// The one rule that tells what an archive holds, as a pure function of the
/// names of its files (`/`-separated, relative to the archive root). Jars at
/// the root or in `mods/` first, then `pack.mcmeta`, then `shaders/`; a
/// single wrapping folder is stepped into when only noise files sit beside it.
/// The extracted folder and the zip listing both go through here
/// ([`classify_tree`], [`download_page`]), so they cannot disagree.
fn classify_names(names: &[String]) -> Result<Classified, String> {
    let names: Vec<String> = names
        .iter()
        .map(|name| name.replace('\\', "/").trim_start_matches("./").to_string())
        .filter(|name| !name.is_empty() && !name.ends_with('/'))
        .collect();
    let mut prefix = String::new();
    loop {
        let rests: Vec<&str> = names
            .iter()
            .filter_map(|name| name.strip_prefix(prefix.as_str()))
            .collect();
        let mut jars: Vec<String> = Vec::new();
        let mut has_mcmeta = false;
        let mut has_shaders = false;
        let mut dirs: Vec<&str> = Vec::new();
        let mut files: Vec<&str> = Vec::new();
        for rest in &rests {
            match rest.split_once('/') {
                None => {
                    if is_jar_file_name(rest) {
                        jars.push(format!("{prefix}{rest}"));
                    }
                    if rest.eq_ignore_ascii_case("pack.mcmeta") {
                        has_mcmeta = true;
                    }
                    if !rest.starts_with('.') {
                        files.push(rest);
                    }
                }
                Some((dir, inner)) => {
                    if dir.eq_ignore_ascii_case("mods")
                        && !inner.contains('/')
                        && is_jar_file_name(inner)
                    {
                        jars.push(format!("{prefix}{dir}/{inner}"));
                    }
                    if dir.eq_ignore_ascii_case("shaders") {
                        has_shaders = true;
                    }
                    if !dir.starts_with('.') && !dirs.contains(&dir) {
                        dirs.push(dir);
                    }
                }
            }
        }
        if !jars.is_empty() {
            jars.sort();
            return Ok(Classified {
                kind: PackKind::Jars(jars.into_iter().map(PathBuf::from).collect()),
                mixed: has_mcmeta || has_shaders,
            });
        }
        if has_mcmeta {
            return Ok(Classified {
                kind: PackKind::ResourcePack,
                mixed: false,
            });
        }
        if has_shaders {
            return Ok(Classified {
                kind: PackKind::ShaderPack,
                mixed: false,
            });
        }
        let noise = files.iter().all(|name| is_noise(name));
        if dirs.len() == 1 && noise {
            prefix = format!("{prefix}{}/", dirs[0]);
            continue;
        }
        return Err(REFUSAL.to_string());
    }
}

/// What [`classify_names`] found. `mixed`: jars sit beside a pack marker at
/// the same level; the jars win to install, but the archive is not a plain mod.
struct Classified {
    kind: PackKind,
    mixed: bool,
}

/// The extracted folder, read through [`classify_names`]. Jar paths come back
/// absolute (under `extracted`).
fn classify_tree(extracted: &Path) -> Result<PackKind, String> {
    if !extracted.is_dir() {
        return Err("archive extraite introuvable".into());
    }
    let mut names = Vec::new();
    collect_file_names(extracted, extracted, &mut names)?;
    let kind = classify_names(&names)?.kind;
    Ok(match kind {
        PackKind::Jars(jars) => {
            PackKind::Jars(jars.iter().map(|jar| extracted.join(jar)).collect())
        }
        other => other,
    })
}

/// Every file under `dir` as a `/`-separated path relative to `root`. Not
/// capped: the folder is already on disk and the install needs the whole truth.
fn collect_file_names(root: &Path, dir: &Path, out: &mut Vec<String>) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        if kind.is_dir() {
            collect_file_names(root, &entry.path(), out)?;
        } else if let Ok(rel) = entry.path().strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(())
}

fn is_jar_file_name(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("jar"))
}

/// Which page a downloaded archive belongs to, from its file names.
/// A jar's own content (class files, mod metadata) is a mod, whatever else
/// it carries (many mods ship a `pack.mcmeta`). A plain archive of jars is a
/// mod; a resource or shader pack with no jar goes to Packs; a mix of jars and
/// a pack, or anything else, has no confident answer.
pub(crate) fn download_page(names: &[String]) -> Option<GameSection> {
    if looks_like_a_jar(names) {
        return Some(GameSection::Mods);
    }
    match classify_names(names) {
        Ok(Classified {
            kind: PackKind::Jars(_),
            mixed: false,
        }) => Some(GameSection::Mods),
        Ok(Classified {
            kind: PackKind::ResourcePack | PackKind::ShaderPack,
            ..
        }) => Some(GameSection::Packs),
        _ => None,
    }
}

/// `"resource"` or `"shader"` when the names are a pack of that kind (the
/// same rule as the install), else `None`.
pub(crate) fn pack_kind(names: &[String]) -> Option<&'static str> {
    match classify_names(names) {
        Ok(Classified {
            kind: PackKind::ResourcePack,
            ..
        }) => Some("resource"),
        Ok(Classified {
            kind: PackKind::ShaderPack,
            ..
        }) => Some("shader"),
        _ => None,
    }
}

fn looks_like_a_jar(names: &[String]) -> bool {
    names.iter().any(|name| {
        let name = name.replace('\\', "/").to_ascii_lowercase();
        name.ends_with(".class")
            || matches!(
                name.as_str(),
                "fabric.mod.json"
                    | "quilt.mod.json"
                    | "mcmod.info"
                    | "meta-inf/mods.toml"
                    | "meta-inf/neoforge.mods.toml"
                    | "meta-inf/manifest.mf"
            )
    })
}

fn is_noise(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower == "thumbs.db" || lower == "desktop.ini" {
        return true;
    }
    Path::new(&lower)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext,
                "txt" | "md" | "pdf" | "url" | "html" | "htm" | "rtf" | "jpg" | "jpeg" | "png"
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use modlab_core::download::{attach_to_loadout, capture};
    use modlab_core::game_adapter::GameAdapter;
    use modlab_core::{loadout, Core};
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    fn write_zip(path: &Path, entries: &[(&str, &str)]) {
        let file = fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        for (name, body) in entries {
            zip.start_file(*name, SimpleFileOptions::default()).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    fn archived(core: &Core, loadout_id: i64, archive: &Path) -> i64 {
        let id = capture(
            core,
            "https://example.test/mod.jar",
            archive.file_name().unwrap().to_str().unwrap(),
            archive,
            None,
        )
        .unwrap()
        .id();
        attach_to_loadout(core, id, loadout_id, None).unwrap()
    }

    #[test]
    fn a_jar_lands_in_the_instance_mods_folder_and_skyrim_paths_stay_untouched() {
        let data = tempfile::tempdir().unwrap();
        let core = Core::open_in_memory().unwrap();
        let created = loadout::create_instance(&core, "minecraft", "Décube").unwrap();
        let root = modlab_core::instance_root::ensure_instance_root(
            &core,
            data.path(),
            created.instance_id,
            crate::MinecraftAdapter.instance_root_policy(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            root.file_name().unwrap(),
            ".decube",
            "the folder is .<slug> under instances/minecraft"
        );
        assert!(root.starts_with(data.path().join("instances").join("minecraft")));

        let downloads = data.path().join("downloads");
        fs::create_dir_all(&downloads).unwrap();
        let jar = downloads.join("sodium.jar");
        fs::write(&jar, b"fake jar").unwrap();
        let mod_id = archived(&core, created.id, &jar);

        let adapter = crate::MinecraftAdapter;
        let staged = adapter
            .stage_archive(
                data.path(),
                mod_id,
                &ArchiveSource {
                    name: "Sodium",
                    archive_path: &jar,
                    progress: None,
                },
            )
            .unwrap();
        assert_eq!(staged.shape, "jar");
        assert!(staged.refusal.is_none());
        assert!(
            !data.path().join("staging").exists(),
            "a jar is not extracted"
        );

        let prepared = adapter
            .prepare_install(&PrepareInstall {
                data_root: data.path(),
                mod_id,
                name: "Sodium",
                archive_path: &jar,
                content_root: &staged.content_root,
                dest: &data.path().join("mods").join(mod_id.to_string()),
                instance_root: Some(&root),
                mods_dir: Some(&root.join("mods")),
                resource_packs: Some(&root.join("resourcepacks")),
                shader_packs: Some(&root.join("shaderpacks")),
                picked: &[],
                game_version: None,
                branch_file: &modlab_core::game_adapter::BranchFileState::missing,
                progress: None,
            })
            .unwrap();
        let modlab_core::game_adapter::PreparedMod::Files {
            primary,
            placed,
            adjustments,
        } = prepared
        else {
            panic!("a jar is a file drop-in");
        };
        assert_eq!(primary, root.join("mods").join("sodium.jar"));
        assert!(primary.is_file());
        assert_eq!(fs::read(&primary).unwrap(), b"fake jar");
        assert!(jar.is_file(), "the download is left in place");
        assert!(adjustments.version_if_empty.is_none());
        assert!(!data.path().join("mods").exists(), "no Skyrim mod folder");
        assert!(!root.join("Data").exists());

        modlab_core::install::commit_placed_path(&core, created.id, mod_id, &primary, adjustments)
            .unwrap();
        let row = loadout::entries(&core, created.id).unwrap();
        assert_eq!(row[0].status, loadout::STATUS_INSTALLED);
        assert_eq!(row[0].source_path, primary);

        let retracted = adapter
            .retract_files(data.path(), mod_id, &row[0].source_path)
            .expect("the placed jar is listed");
        assert!(retracted.iter().any(|path| path == &primary));
        assert!(!placed.is_empty());
    }

    #[test]
    fn a_zip_of_jars_is_copied_into_mods_and_a_data_folder_is_refused() {
        let data = tempfile::tempdir().unwrap();
        let core = Core::open_in_memory().unwrap();
        let created = loadout::create(&core, "minecraft", "decube").unwrap();
        let root = modlab_core::instance_root::ensure_instance_root(
            &core,
            data.path(),
            created.instance_id,
            crate::MinecraftAdapter.instance_root_policy(),
        )
        .unwrap()
        .unwrap();

        let downloads = data.path().join("downloads");
        fs::create_dir_all(&downloads).unwrap();
        let zip_path = downloads.join("pack.zip");
        write_zip(
            &zip_path,
            &[
                ("mods/sodium.jar", "jar-a"),
                ("lithium.jar", "jar-b"),
                ("readme.txt", "note"),
            ],
        );
        let mod_id = archived(&core, created.id, &zip_path);
        let staged = crate::MinecraftAdapter
            .stage_archive(
                data.path(),
                mod_id,
                &ArchiveSource {
                    name: "Pack",
                    archive_path: &zip_path,
                    progress: None,
                },
            )
            .unwrap();
        assert_eq!(staged.shape, "jars");
        let prepared = crate::MinecraftAdapter
            .prepare_install(&PrepareInstall {
                data_root: data.path(),
                mod_id,
                name: "Pack",
                archive_path: &zip_path,
                content_root: &staged.content_root,
                dest: &data.path().join("mods").join("9"),
                instance_root: Some(&root),
                mods_dir: Some(&root.join("mods")),
                resource_packs: Some(&root.join("resourcepacks")),
                shader_packs: Some(&root.join("shaderpacks")),
                picked: &[],
                game_version: None,
                branch_file: &modlab_core::game_adapter::BranchFileState::missing,
                progress: None,
            })
            .unwrap();
        let modlab_core::game_adapter::PreparedMod::Files { placed, .. } = prepared else {
            panic!("jars are files");
        };
        let names: Vec<_> = placed
            .iter()
            .filter_map(|path| path.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        assert!(names.iter().any(|name| name == "sodium.jar"));
        assert!(names.iter().any(|name| name == "lithium.jar"));
        assert!(root.join("mods").join("sodium.jar").is_file());
        assert!(root.join("mods").join("lithium.jar").is_file());

        let bad = downloads.join("skyrim.zip");
        write_zip(
            &bad,
            &[("Data/meshes/x.nif", "mesh"), ("plugin.esp", "esp")],
        );
        let bad_id = archived(&core, created.id, &bad);
        let refused = crate::MinecraftAdapter
            .stage_archive(
                data.path(),
                bad_id,
                &ArchiveSource {
                    name: "Skyrim mod",
                    archive_path: &bad,
                    progress: None,
                },
            )
            .unwrap();
        assert_eq!(refused.shape, "unknown");
        let message = refused.refusal.expect("a French refusal");
        assert!(message.contains("pack.mcmeta"), "{message}");
        assert!(!message.contains("Data"), "{message}");
    }

    #[test]
    fn a_resource_pack_and_a_shader_pack_keep_their_zip() {
        let data = tempfile::tempdir().unwrap();
        let core = Core::open_in_memory().unwrap();
        let created = loadout::create(&core, "minecraft", "decube").unwrap();
        let root = modlab_core::instance_root::ensure_instance_root(
            &core,
            data.path(),
            created.instance_id,
            crate::MinecraftAdapter.instance_root_policy(),
        )
        .unwrap()
        .unwrap();
        let downloads = data.path().join("downloads");
        fs::create_dir_all(&downloads).unwrap();

        let pack = downloads.join("faithful.zip");
        write_zip(&pack, &[("pack.mcmeta", "{}"), ("assets/x.png", "png")]);
        let pack_id = archived(&core, created.id, &pack);
        let staged = crate::MinecraftAdapter
            .stage_archive(
                data.path(),
                pack_id,
                &ArchiveSource {
                    name: "Faithful",
                    archive_path: &pack,
                    progress: None,
                },
            )
            .unwrap();
        assert_eq!(staged.shape, "resource-pack");
        let prepared = crate::MinecraftAdapter
            .prepare_install(&PrepareInstall {
                data_root: data.path(),
                mod_id: pack_id,
                name: "Faithful",
                archive_path: &pack,
                content_root: &staged.content_root,
                dest: &data.path().join("mods").join("1"),
                instance_root: Some(&root),
                mods_dir: Some(&root.join("mods")),
                resource_packs: Some(&root.join("resourcepacks")),
                shader_packs: Some(&root.join("shaderpacks")),
                picked: &[],
                game_version: None,
                branch_file: &modlab_core::game_adapter::BranchFileState::missing,
                progress: None,
            })
            .unwrap();
        let modlab_core::game_adapter::PreparedMod::Files { primary, .. } = prepared else {
            panic!("the zip is copied whole");
        };
        assert_eq!(primary, root.join("resourcepacks").join("faithful.zip"));
        assert!(primary.is_file());

        let shader = downloads.join("complementary.zip");
        write_zip(&shader, &[("shaders/final.fsh", "void main(){}")]);
        let shader_id = archived(&core, created.id, &shader);
        let staged = crate::MinecraftAdapter
            .stage_archive(
                data.path(),
                shader_id,
                &ArchiveSource {
                    name: "Complementary",
                    archive_path: &shader,
                    progress: None,
                },
            )
            .unwrap();
        assert_eq!(staged.shape, "shader-pack");
        let prepared = crate::MinecraftAdapter
            .prepare_install(&PrepareInstall {
                data_root: data.path(),
                mod_id: shader_id,
                name: "Complementary",
                archive_path: &shader,
                content_root: &staged.content_root,
                dest: &data.path().join("mods").join("2"),
                instance_root: Some(&root),
                mods_dir: Some(&root.join("mods")),
                resource_packs: Some(&root.join("resourcepacks")),
                shader_packs: Some(&root.join("shaderpacks")),
                picked: &[],
                game_version: None,
                branch_file: &modlab_core::game_adapter::BranchFileState::missing,
                progress: None,
            })
            .unwrap();
        let modlab_core::game_adapter::PreparedMod::Files { primary, .. } = prepared else {
            panic!("shader zip");
        };
        assert_eq!(primary, root.join("shaderpacks").join("complementary.zip"));
    }

    // Characterization (AP0) of `classify_tree`: the base for the AP4 parity
    // test against the future name-based rule.

    fn touch(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"x").unwrap();
    }

    fn jar_names(kind: PackKind) -> Vec<String> {
        let PackKind::Jars(jars) = kind else {
            panic!("expected jars");
        };
        jars.iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn classify_tree_finds_jars_at_the_root() {
        let dir = tempfile::tempdir().unwrap();
        touch(&dir.path().join("b.jar"));
        touch(&dir.path().join("a.JAR"));
        touch(&dir.path().join("readme.txt"));
        let kind = classify_tree(dir.path()).unwrap();
        assert_eq!(jar_names(kind), vec!["a.JAR", "b.jar"]);
    }

    #[test]
    fn classify_tree_finds_jars_inside_mods() {
        let dir = tempfile::tempdir().unwrap();
        touch(&dir.path().join("mods").join("sodium.jar"));
        touch(&dir.path().join("config").join("sodium.json"));
        let kind = classify_tree(dir.path()).unwrap();
        assert_eq!(jar_names(kind), vec!["sodium.jar"]);
    }

    #[test]
    fn classify_tree_unwraps_a_single_wrapping_folder() {
        let dir = tempfile::tempdir().unwrap();
        touch(&dir.path().join("Pack v1").join("mods").join("lithium.jar"));
        touch(&dir.path().join("Thumbs.db"));
        let kind = classify_tree(dir.path()).unwrap();
        assert_eq!(jar_names(kind), vec!["lithium.jar"]);
    }

    #[test]
    fn classify_tree_recognises_a_resource_pack_by_pack_mcmeta() {
        let dir = tempfile::tempdir().unwrap();
        touch(&dir.path().join("pack.mcmeta"));
        touch(&dir.path().join("assets").join("minecraft").join("a.png"));
        assert!(matches!(
            classify_tree(dir.path()),
            Ok(PackKind::ResourcePack)
        ));
    }

    #[test]
    fn classify_tree_recognises_a_resource_pack_inside_a_wrapping_folder() {
        let dir = tempfile::tempdir().unwrap();
        touch(&dir.path().join("Wrapped").join("pack.mcmeta"));
        assert!(matches!(
            classify_tree(dir.path()),
            Ok(PackKind::ResourcePack)
        ));
    }

    #[test]
    fn classify_tree_recognises_a_shader_pack_by_its_shaders_folder() {
        let dir = tempfile::tempdir().unwrap();
        touch(&dir.path().join("shaders").join("final.fsh"));
        assert!(matches!(
            classify_tree(dir.path()),
            Ok(PackKind::ShaderPack)
        ));
    }

    #[test]
    fn classify_tree_lets_jars_win_over_pack_mcmeta_in_a_mixed_archive() {
        let dir = tempfile::tempdir().unwrap();
        touch(&dir.path().join("mod.jar"));
        touch(&dir.path().join("pack.mcmeta"));
        let kind = classify_tree(dir.path()).unwrap();
        assert_eq!(jar_names(kind), vec!["mod.jar"]);
    }

    #[test]
    fn classify_tree_lets_pack_mcmeta_win_over_shaders_when_both_exist() {
        let dir = tempfile::tempdir().unwrap();
        touch(&dir.path().join("pack.mcmeta"));
        touch(&dir.path().join("shaders").join("final.fsh"));
        assert!(matches!(
            classify_tree(dir.path()),
            Ok(PackKind::ResourcePack)
        ));
    }

    #[test]
    fn classify_tree_refuses_an_empty_tree_and_unknown_content() {
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(classify_tree(empty.path()).err().as_deref(), Some(REFUSAL));

        let unknown = tempfile::tempdir().unwrap();
        touch(&unknown.path().join("Data").join("meshes").join("a.nif"));
        touch(&unknown.path().join("other").join("b.txt"));
        assert_eq!(
            classify_tree(unknown.path()).err().as_deref(),
            Some(REFUSAL)
        );

        let missing = unknown.path().join("nope");
        assert!(classify_tree(&missing).is_err());
    }

    #[test]
    fn classify_tree_ignores_noise_files_and_hidden_entries_when_unwrapping() {
        let dir = tempfile::tempdir().unwrap();
        touch(&dir.path().join("readme.md"));
        touch(&dir.path().join("desktop.ini"));
        touch(&dir.path().join(".DS_Store"));
        touch(&dir.path().join(".hidden").join("x.bin"));
        touch(&dir.path().join("inner").join("pack.mcmeta"));
        assert!(matches!(
            classify_tree(dir.path()),
            Ok(PackKind::ResourcePack)
        ));

        // A real non-noise file beside the single folder blocks unwrapping.
        let blocked = tempfile::tempdir().unwrap();
        touch(&blocked.path().join("data.bin"));
        touch(&blocked.path().join("inner").join("pack.mcmeta"));
        assert!(classify_tree(blocked.path()).is_err());
    }

    // AP4: the name-based rule and the folder rule are one rule.

    fn summary(result: Result<PackKind, String>, root: Option<&Path>) -> String {
        match result {
            Ok(PackKind::Jars(jars)) => {
                let mut names: Vec<String> = jars
                    .iter()
                    .map(|jar| match root {
                        Some(root) => jar
                            .strip_prefix(root)
                            .unwrap()
                            .to_string_lossy()
                            .replace('\\', "/"),
                        None => jar.to_string_lossy().replace('\\', "/"),
                    })
                    .collect();
                names.sort();
                format!("jars {names:?}")
            }
            Ok(PackKind::ResourcePack) => "resource".into(),
            Ok(PackKind::ShaderPack) => "shader".into(),
            Err(message) => format!("refused {message}"),
        }
    }

    fn parity_fixtures() -> Vec<Vec<&'static str>> {
        vec![
            vec!["b.jar", "a.JAR", "readme.txt"],
            vec!["mods/sodium.jar", "config/sodium.json"],
            vec!["Pack v1/mods/lithium.jar", "Thumbs.db"],
            vec!["pack.mcmeta", "assets/minecraft/a.png"],
            vec!["Wrapped/pack.mcmeta"],
            vec!["shaders/final.fsh"],
            vec!["mod.jar", "pack.mcmeta"],
            vec!["pack.mcmeta", "shaders/final.fsh"],
            vec!["Data/meshes/a.nif", "other/b.txt"],
            vec![
                "readme.md",
                "desktop.ini",
                ".DS_Store",
                ".hidden/x.bin",
                "inner/pack.mcmeta",
            ],
            vec!["data.bin", "inner/pack.mcmeta"],
            vec!["Outer/Inner/pack.mcmeta"],
            vec!["Outer/Inner/shaders/a.fsh", "Outer/notes.txt"],
            vec!["Mods/a.jar", "Shaders/x.fsh"],
        ]
    }

    #[test]
    fn a_zip_listing_and_the_extracted_folder_always_get_the_same_answer() {
        for fixture in parity_fixtures() {
            let dir = tempfile::tempdir().unwrap();
            let folder = dir.path().join("folder");
            fs::create_dir_all(&folder).unwrap();
            for name in &fixture {
                touch(&folder.join(name));
            }
            let zip = dir.path().join("a.zip");
            let entries: Vec<(&str, &str)> = fixture.iter().map(|name| (*name, "x")).collect();
            write_zip(&zip, &entries);

            let (names, truncated) = modlab_core::archive::list_entry_names(&zip);
            assert!(!truncated);
            let from_zip = summary(classify_names(&names).map(|c| c.kind), None);
            let from_folder = summary(classify_tree(&folder), Some(&folder));
            assert_eq!(from_zip, from_folder, "fixture {fixture:?}");
        }
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| (*name).to_string()).collect()
    }

    #[test]
    fn download_page_sorts_textures_shaders_jars_and_the_rest() {
        let textures = names(&["pack.mcmeta", "pack.png", "assets/minecraft/a.png"]);
        let shaders = names(&["shaders/final.fsh", "shaders/lib/a.glsl"]);
        let jars = names(&["mods/sodium.jar", "config/a.json"]);
        let wrapped = names(&[
            "My Textures/pack.mcmeta",
            "My Textures/assets/a.png",
            "readme.txt",
        ]);
        assert_eq!(download_page(&textures), Some(GameSection::Packs));
        assert_eq!(download_page(&shaders), Some(GameSection::Packs));
        assert_eq!(download_page(&wrapped), Some(GameSection::Packs));
        assert_eq!(download_page(&jars), Some(GameSection::Mods));
        // Mixed: a mod and a pack in one archive has no confident answer.
        assert_eq!(download_page(&names(&["a.jar", "pack.mcmeta"])), None);
        assert_eq!(download_page(&names(&["a.jar", "shaders/x.fsh"])), None);
        // Empty, unknown.
        assert_eq!(download_page(&[]), None);
        assert_eq!(download_page(&names(&["Data/a.nif", "x/y.txt"])), None);
    }

    #[test]
    fn a_mod_jar_with_a_pack_mcmeta_inside_is_a_mod_not_a_pack() {
        let jar = names(&[
            "META-INF/MANIFEST.MF",
            "fabric.mod.json",
            "pack.mcmeta",
            "assets/mod/lang/en_us.json",
            "com/example/Main.class",
        ]);
        assert_eq!(download_page(&jar), Some(GameSection::Mods));
        let forge = names(&["pack.mcmeta", "META-INF/mods.toml"]);
        assert_eq!(download_page(&forge), Some(GameSection::Mods));
    }

    #[test]
    fn the_adapter_answers_through_the_contract() {
        use modlab_core::game_adapter::GameAdapter;
        let pack = names(&["pack.mcmeta"]);
        assert_eq!(
            crate::MinecraftAdapter.download_page(&pack),
            Some(GameSection::Packs)
        );
    }

    /// C2a: after Désactiver the record still names `x.jar` while the file is
    /// `x.jar.disabled`: the renamed jar is listed (under its real name), then
    /// the record. Before, only the record was.
    #[test]
    fn retract_after_a_disable_lists_the_renamed_jar_and_the_record() {
        let data = tempfile::tempdir().unwrap();
        let mods = data.path().join("instances").join("minecraft").join("mods");
        fs::create_dir_all(&mods).unwrap();
        let jar = mods.join("sodium.jar");
        fs::write(&jar, b"jar").unwrap();
        let record = write_record(data.path(), 7, std::slice::from_ref(&jar)).unwrap();
        let disabled = mods.join("sodium.jar.disabled");
        fs::rename(&jar, &disabled).unwrap();

        // The row's source_path follows the rename (see `set_mod_enabled`).
        let listed = retract(data.path(), 7, &disabled).expect("the jar and the record");

        assert_eq!(listed, vec![disabled.clone(), record.clone()]);
        // The same answer when the row still says `x.jar` (a stale source).
        assert_eq!(retract(data.path(), 7, &jar), Some(vec![disabled, record]));
    }

    /// C2a: every file of a multi-jar install is found under either name, and
    /// a jar that was re-enabled after being recorded as disabled too.
    #[test]
    fn retract_finds_each_recorded_file_enabled_or_disabled() {
        let data = tempfile::tempdir().unwrap();
        let mods = data.path().join("instances").join("minecraft").join("mods");
        fs::create_dir_all(&mods).unwrap();
        let (a, b) = (mods.join("a.jar"), mods.join("b.jar"));
        fs::write(&a, b"a").unwrap();
        fs::write(mods.join("b.jar.disabled"), b"b").unwrap();
        let record = write_record(data.path(), 8, &[a.clone(), b.clone()]).unwrap();

        let listed = retract(data.path(), 8, &a).unwrap();

        assert_eq!(listed, vec![a, mods.join("b.jar.disabled"), record]);
    }

    /// C2a: a pack whose `placed/mod-N.txt` is EMPTY. The empty record no
    /// longer hides the fallback on `source_path`: the pack and the record are
    /// both listed. Before, only the record was, and the pack stayed.
    #[test]
    fn retract_with_an_empty_record_lists_the_pack_and_the_record() {
        let data = tempfile::tempdir().unwrap();
        let packs = data
            .path()
            .join("instances")
            .join("minecraft")
            .join("resourcepacks");
        fs::create_dir_all(&packs).unwrap();
        let pack = packs.join("faithful.zip");
        fs::write(&pack, b"zip").unwrap();
        let record = record_path(data.path(), 3);
        fs::create_dir_all(record.parent().unwrap()).unwrap();
        fs::write(&record, b"").unwrap();

        let listed = retract(data.path(), 3, &pack).expect("the pack and the record");

        assert_eq!(listed, vec![pack, record]);
    }

    /// With NO record, the placed pack is found only through `source_path`,
    /// and only when it sits under `instances/` (or is a mod jar, see below).
    /// Anything else gives `None`: nothing to trash.
    #[test]
    fn retract_without_a_record_falls_back_on_a_source_inside_instances_only() {
        let data = tempfile::tempdir().unwrap();
        let packs = data
            .path()
            .join("instances")
            .join("minecraft")
            .join("shaderpacks");
        fs::create_dir_all(&packs).unwrap();
        let pack = packs.join("complementary.zip");
        fs::write(&pack, b"zip").unwrap();
        assert!(!record_path(data.path(), 4).exists());

        assert_eq!(retract(data.path(), 4, &pack), Some(vec![pack.clone()]));

        let downloads = data.path().join("downloads");
        fs::create_dir_all(&downloads).unwrap();
        let archive = downloads.join("complementary.zip");
        fs::write(&archive, b"zip").unwrap();
        assert_eq!(
            retract(data.path(), 4, &archive),
            None,
            "a source outside instances/ is never listed"
        );
        assert_eq!(
            retract(data.path(), 4, &packs.join("gone.zip")),
            None,
            "nor a source that is not a file"
        );
    }

    /// The downloads folder holds archives: a source there is never listed,
    /// jar or not.
    #[test]
    fn retract_never_lists_a_file_of_the_downloads_folder() {
        let data = tempfile::tempdir().unwrap();
        let downloads = data.path().join("downloads");
        fs::create_dir_all(&downloads).unwrap();
        let jar = downloads.join("sodium.jar");
        fs::write(&jar, b"jar").unwrap();

        assert_eq!(retract(data.path(), 6, &jar), None);
    }

    /// C2a: a jar registered in place (an imported instance, outside
    /// `instances/`) is its own installed file: Supprimer trashes it, as it
    /// did before. A foreign non-jar file is still never listed.
    #[test]
    fn retract_lists_an_imported_jar_outside_instances_but_no_other_foreign_file() {
        let data = tempfile::tempdir().unwrap();
        let foreign = tempfile::tempdir().unwrap();
        let jar = foreign.path().join("lithium.jar");
        fs::write(&jar, b"jar").unwrap();
        let note = foreign.path().join("notes.txt");
        fs::write(&note, b"x").unwrap();

        assert_eq!(retract(data.path(), 5, &jar), Some(vec![jar.clone()]));
        let disabled = foreign.path().join("lithium.jar.disabled");
        fs::rename(&jar, &disabled).unwrap();
        assert_eq!(retract(data.path(), 5, &disabled), Some(vec![disabled]));
        assert_eq!(retract(data.path(), 5, &note), None);
    }
}
