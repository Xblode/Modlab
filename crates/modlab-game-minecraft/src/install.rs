//! Install a downloaded Minecraft file into an instance folder.
//!
//! A `.jar` is placed as-is into `mods/`. A `.zip` is classified from its list
//! of file names: a resource pack (`pack.mcmeta`) or a shader pack (`shaders/`)
//! is placed as the original zip, never extracted. Only a zip of jars is
//! extracted (into `staging/`), and its jars are moved into `mods/`.
//!
//! Whatever comes straight from the managed archive (a `.jar`, a pack zip) is a
//! hard link to it, or a copy when the instance sits on another disk. The
//! record `placed/mod-N.txt` lists only files inside the instance folder.
//! Nothing here looks for a `Data/` folder.

use std::fs;
use std::path::{Path, PathBuf};

use modlab_core::game_adapter::{
    ArchiveSource, GameSection, PrepareInstall, PreparedMod, StagedMod,
};
use modlab_core::install::InstallAdjustments;
use modlab_core::progress::Tally;

use crate::instance::{self, read_jar, Placement};

const REFUSAL: &str = "Cette archive ne contient ni mod (.jar à la racine ou dans mods/), \
     ni resource pack (pack.mcmeta), ni shader pack (dossier shaders).";

const BAD_FORMAT: &str = "Minecraft n'installe pas ce format. Attendu : un .jar, ou un .zip \
     qui contient des .jar, un resource pack ou un shader pack.";

/// Most file names read from a zip to tell a pack from jars (a texture pack
/// easily holds tens of thousands of files). A longer zip is extracted and
/// classified from the folder, as a zip of jars is.
const PACK_LISTING_CAP: usize = 200_000;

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

    // A pack is read from the zip listing and kept as the zip: no extraction.
    let (names, truncated) =
        modlab_core::archive::list_entry_names_up_to(archive, PACK_LISTING_CAP);
    if !truncated {
        let shape = match classify_names(&names) {
            Ok(Classified {
                kind: PackKind::ResourcePack,
                ..
            }) => Some("resource-pack"),
            Ok(Classified {
                kind: PackKind::ShaderPack,
                ..
            }) => Some("shader-pack"),
            _ => None,
        };
        if let Some(shape) = shape {
            return Ok(staged(
                source.name,
                shape,
                archive.to_path_buf(),
                archive.to_path_buf(),
                None,
            ));
        }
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

    let from_zip = job.content_root.is_file();
    let kind = if from_zip {
        // A pack kept as its zip (see `stage`): read its names again.
        let (names, truncated) =
            modlab_core::archive::list_entry_names_up_to(job.content_root, PACK_LISTING_CAP);
        if truncated {
            return Err(REFUSAL.to_string());
        }
        classify_names(&names)?.kind
    } else {
        classify_tree(job.content_root)?
    };
    match kind {
        // A zip of jars is extracted by `stage`: its content root is a folder.
        PackKind::Jars(_) if from_zip => Err(REFUSAL.to_string()),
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
        // Only a file ModLab extracted into this mod's staging folder is moved;
        // anything else (the managed archive, under any spelling of its path)
        // is linked, never moved out of `downloads/`.
        let how = if is_in_staging(job.data_root, job.mod_id, source) {
            Placement::Move
        } else {
            Placement::Link
        };
        match instance::place_file_with_progress(job.data_root, source, dest_dir, how, &mut |n| {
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
    let record = match job.instance_root {
        Some(root) => write_record(job.data_root, root, job.mod_id, &placed),
        None => Err("Cette instance Minecraft n'a pas de dossier.".to_string()),
    };
    match record {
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

/// True when `path`, resolved, sits under `staging/<mod_id>/`.
fn is_in_staging(data_root: &Path, mod_id: i64, path: &Path) -> bool {
    match (
        fs::canonicalize(path),
        fs::canonicalize(modlab_core::install_flow::staging_dir(data_root, mod_id)),
    ) {
        (Ok(path), Ok(staging)) => path.starts_with(staging),
        _ => false,
    }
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
///
/// `instance_root` is the folder the instance really uses. When it is known,
/// the record is trusted only for files directly in `mods/`, `resourcepacks/`
/// or `shaderpacks/` of THAT folder; when it is not (`None`), the shape of the
/// folder is the only check ([`is_instance_file_path`]).
pub fn retract(
    data_root: &Path,
    mod_id: i64,
    source: &Path,
    instance_root: Option<&Path>,
) -> Option<Vec<PathBuf>> {
    fn add(paths: &mut Vec<PathBuf>, path: PathBuf) {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    let mut paths: Vec<PathBuf> = Vec::new();
    for recorded in read_record(data_root, mod_id, instance_root) {
        if let Some(found) = instance::existing_file(&recorded) {
            if !is_symlink(&found) {
                add(&mut paths, found);
            }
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

/// The files the record `placed/mod-N.txt` names (as written: the enabled
/// names), for Activer/Désactiver to switch each of them. Same safety filter
/// as [`retract`]: nothing outside `mods/`, `resourcepacks/`, `shaderpacks/`.
pub(crate) fn recorded_files(data_root: &Path, mod_id: i64) -> Vec<PathBuf> {
    read_record(data_root, mod_id, None)
}

fn record_path(data_root: &Path, mod_id: i64) -> PathBuf {
    data_root.join("placed").join(format!("mod-{mod_id}.txt"))
}

/// Write the record. Refuses (and writes nothing) when a file is not inside
/// the instance folder: the record is what Désinstaller sends to the trash.
fn write_record(
    data_root: &Path,
    instance_root: &Path,
    mod_id: i64,
    files: &[PathBuf],
) -> Result<PathBuf, String> {
    if let Some(outside) = files.iter().find(|file| !is_inside(instance_root, file)) {
        return Err(format!(
            "{} n'est pas dans le dossier de l'instance : installation refusée.",
            outside.display()
        ));
    }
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

/// The paths of the record that can be a placed file. A line that climbs
/// (`..`), is relative, is a link, sits under `downloads/` (the managed
/// archives), is not directly in `mods/`, `resourcepacks/` or `shaderpacks/`,
/// or whose folder is not an instance folder is ignored: a damaged or forged
/// record cannot send anything else to the trash. The instance may sit
/// anywhere (its own chosen folder). With `instance_root` the folder must be
/// that root's own; without it, it must have the shape of an instance folder
/// (the layout ModLab creates: every folder of [`INSTANCE_LAYOUT`] is there).
fn read_record(data_root: &Path, mod_id: i64, instance_root: Option<&Path>) -> Vec<PathBuf> {
    let Ok(text) = fs::read_to_string(record_path(data_root, mod_id)) else {
        return Vec::new();
    };
    let downloads = data_root.join("downloads");
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .filter(|path| is_instance_file_path(&downloads, path, instance_root))
        .collect()
}

fn has_dot_segment(path: &Path) -> bool {
    path.components().any(|part| {
        matches!(
            part,
            std::path::Component::ParentDir | std::path::Component::CurDir
        )
    })
}

/// The folders ModLab creates in every Minecraft instance folder.
const INSTANCE_LAYOUT: &[&str] = &["mods", "config", "resourcepacks", "shaderpacks", "saves"];

fn is_instance_file_path(downloads: &Path, path: &Path, instance_root: Option<&Path>) -> bool {
    if !path.is_absolute() || has_dot_segment(path) || path.starts_with(downloads) {
        return false;
    }
    if is_symlink(path) {
        return false;
    }
    let Some(folder) = path.parent() else {
        return false;
    };
    let in_layout = folder
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            ["mods", "resourcepacks", "shaderpacks"]
                .iter()
                .any(|dir| name.eq_ignore_ascii_case(dir))
        });
    let Some(root) = folder.parent() else {
        return false;
    };
    let in_instance = match instance_root {
        Some(expected) => matches!(
            (fs::canonicalize(root), fs::canonicalize(expected)),
            (Ok(root), Ok(expected)) if root == expected
        ),
        None => INSTANCE_LAYOUT.iter().all(|dir| root.join(dir).is_dir()),
    };
    if !in_layout || !in_instance {
        return false;
    }
    // A linked folder must not lead into the downloads folder either.
    match (fs::canonicalize(folder), fs::canonicalize(downloads)) {
        (Ok(folder), Ok(downloads)) => !folder.starts_with(downloads),
        _ => true,
    }
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink())
}

/// True when `path` is a non-link absolute path under `root`, with no `..`,
/// and its folder, once resolved, is still under the resolved `root`.
fn is_inside(root: &Path, path: &Path) -> bool {
    if !path.is_absolute() || has_dot_segment(path) || !path.starts_with(root) || is_symlink(path) {
        return false;
    }
    match (
        path.parent().and_then(|p| fs::canonicalize(p).ok()),
        fs::canonicalize(root),
    ) {
        (Some(parent), Ok(root)) => parent.starts_with(root),
        _ => false,
    }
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
            .retract_files(data.path(), mod_id, &row[0].source_path, None)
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
        let record = write_record(
            data.path(),
            mods.parent().unwrap(),
            7,
            std::slice::from_ref(&jar),
        )
        .unwrap();
        let disabled = mods.join("sodium.jar.disabled");
        fs::rename(&jar, &disabled).unwrap();

        // The row's source_path follows the rename (see `set_mod_enabled`).
        let listed = retract(data.path(), 7, &disabled, None).expect("the jar and the record");

        assert_eq!(listed, vec![disabled.clone(), record.clone()]);
        // The same answer when the row still says `x.jar` (a stale source).
        assert_eq!(
            retract(data.path(), 7, &jar, None),
            Some(vec![disabled, record])
        );
    }

    /// C2a: every file of a multi-jar install is found under either name, and
    /// a jar that was re-enabled after being recorded as disabled too.
    #[test]
    fn retract_finds_each_recorded_file_enabled_or_disabled() {
        let data = tempfile::tempdir().unwrap();
        let mods = data.path().join("instances").join("minecraft").join("mods");
        fs::create_dir_all(&mods).unwrap();
        make_layout(mods.parent().unwrap());
        let (a, b) = (mods.join("a.jar"), mods.join("b.jar"));
        fs::write(&a, b"a").unwrap();
        fs::write(mods.join("b.jar.disabled"), b"b").unwrap();
        let record = write_record(
            data.path(),
            mods.parent().unwrap(),
            8,
            &[a.clone(), b.clone()],
        )
        .unwrap();

        let listed = retract(data.path(), 8, &a, None).unwrap();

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

        let listed = retract(data.path(), 3, &pack, None).expect("the pack and the record");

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

        assert_eq!(
            retract(data.path(), 4, &pack, None),
            Some(vec![pack.clone()])
        );

        let downloads = data.path().join("downloads");
        fs::create_dir_all(&downloads).unwrap();
        let archive = downloads.join("complementary.zip");
        fs::write(&archive, b"zip").unwrap();
        assert_eq!(
            retract(data.path(), 4, &archive, None),
            None,
            "a source outside instances/ is never listed"
        );
        assert_eq!(
            retract(data.path(), 4, &packs.join("gone.zip"), None),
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

        assert_eq!(retract(data.path(), 6, &jar, None), None);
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

        assert_eq!(retract(data.path(), 5, &jar, None), Some(vec![jar.clone()]));
        let disabled = foreign.path().join("lithium.jar.disabled");
        fs::rename(&jar, &disabled).unwrap();
        assert_eq!(
            retract(data.path(), 5, &disabled, None),
            Some(vec![disabled])
        );
        assert_eq!(retract(data.path(), 5, &note, None), None);
    }

    // ---- Characterization for lot C3 (Minecraft files in the instance).
    // They pin what the code does TODAY. A test that names `current_behavior`
    // or says `C3 will change this` is expected to be rewritten by the lot.

    /// One instance on disk, one branch, ready to place files.
    struct Fixture {
        data: tempfile::TempDir,
        core: Core,
        loadout_id: i64,
        instance_id: i64,
        root: PathBuf,
    }

    fn fixture() -> Fixture {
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
        fs::create_dir_all(data.path().join("downloads")).unwrap();
        Fixture {
            data,
            core,
            loadout_id: created.id,
            instance_id: created.instance_id,
            root,
        }
    }

    impl Fixture {
        fn download(&self, name: &str) -> PathBuf {
            self.data.path().join("downloads").join(name)
        }

        /// Stage then prepare, like the Core does for an archived row.
        fn place(&self, mod_id: i64, archive: &Path) -> Result<PreparedMod, String> {
            let adapter = crate::MinecraftAdapter;
            let staged = adapter.stage_archive(
                self.data.path(),
                mod_id,
                &ArchiveSource {
                    name: "Mod",
                    archive_path: archive,
                    progress: None,
                },
            )?;
            assert!(staged.refusal.is_none(), "{:?}", staged.refusal);
            adapter.prepare_install(&PrepareInstall {
                data_root: self.data.path(),
                mod_id,
                name: "Mod",
                archive_path: archive,
                content_root: &staged.content_root,
                dest: &self.data.path().join("mods").join(mod_id.to_string()),
                instance_root: Some(&self.root),
                mods_dir: Some(&self.root.join("mods")),
                resource_packs: Some(&self.root.join("resourcepacks")),
                shader_packs: Some(&self.root.join("shaderpacks")),
                picked: &[],
                game_version: None,
                branch_file: &modlab_core::game_adapter::BranchFileState::missing,
                progress: None,
            })
        }

        fn record(&self, mod_id: i64) -> PathBuf {
            self.data
                .path()
                .join("placed")
                .join(format!("mod-{mod_id}.txt"))
        }
    }

    fn files_of(prepared: PreparedMod) -> (PathBuf, Vec<PathBuf>) {
        let PreparedMod::Files {
            primary, placed, ..
        } = prepared
        else {
            panic!("a Minecraft file is a file drop-in");
        };
        (primary, placed)
    }

    /// C3a: the jar in the instance is a hard link to the download (same file
    /// on disk, no second copy of the space). Nothing is left behind.
    #[test]
    fn a_placed_jar_is_a_hard_link_to_the_download() {
        let fx = fixture();
        let jar = fx.download("sodium.jar");
        fs::write(&jar, b"original").unwrap();
        let mod_id = archived(&fx.core, fx.loadout_id, &jar);

        let (primary, _) = files_of(fx.place(mod_id, &jar).unwrap());

        assert_eq!(primary, fx.root.join("mods").join("sodium.jar"));
        assert_eq!(fs::read(&primary).unwrap(), b"original");
        assert!(same_file(&jar, &primary), "one file, two names");
        // Same bytes behind both names: a write through one shows in the other
        // (the accepted risk of the decision of 2026-11-30).
        fs::write(&primary, b"rewritten in the instance").unwrap();
        assert_eq!(fs::read(&jar).unwrap(), b"rewritten in the instance");
        let leftovers: Vec<_> = fs::read_dir(fx.root.join("mods"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(leftovers, vec!["sodium.jar".to_string()]);
    }

    /// Two names of one file: the bytes written through one are read through
    /// the other, and a rename of one leaves the other in place.
    fn same_file(a: &Path, b: &Path) -> bool {
        let marker = b"same-file-probe";
        let before = fs::read(a).unwrap();
        let probe = fs::OpenOptions::new().append(true).open(a);
        let Ok(mut probe) = probe else { return false };
        probe.write_all(marker).unwrap();
        drop(probe);
        let shows = fs::read(b).unwrap().ends_with(marker);
        fs::write(a, before).unwrap();
        shows
    }

    /// C3a: a copy placement (the fallback when a link is impossible, e.g.
    /// another disk) leaves an independent file.
    #[test]
    fn a_copy_placement_is_an_independent_file() {
        let fx = fixture();
        let jar = fx.download("lithium.jar");
        fs::write(&jar, b"original").unwrap();
        let mods = fx.root.join("mods");

        let placed = instance::place_file_with_progress(
            fx.data.path(),
            &jar,
            &mods,
            Placement::Copy,
            &mut |_| {},
        )
        .unwrap();

        assert!(!same_file(&jar, &placed));
        fs::write(&placed, b"changed").unwrap();
        assert_eq!(fs::read(&jar).unwrap(), b"original");
    }

    /// C3a: a link onto a name that is already taken is refused, and neither
    /// the existing file nor the download is touched.
    #[test]
    fn a_link_into_an_existing_name_is_refused_and_leaves_both_untouched() {
        let fx = fixture();
        let jar = fx.download("a.jar");
        fs::write(&jar, b"download").unwrap();
        let mods = fx.root.join("mods");
        fs::write(mods.join("a.jar"), b"already there").unwrap();

        let err = instance::place_file_with_progress(
            fx.data.path(),
            &jar,
            &mods,
            Placement::Link,
            &mut |_| {},
        )
        .unwrap_err();

        assert!(err.contains("déjà installé"), "{err}");
        assert_eq!(fs::read(mods.join("a.jar")).unwrap(), b"already there");
        assert_eq!(fs::read(&jar).unwrap(), b"download");
    }

    /// C3a: a pack is no longer extracted. The instance gets the ORIGINAL zip
    /// as a hard link, and `staging/` is never created.
    #[test]
    fn a_pack_is_linked_as_the_original_zip_and_never_extracted() {
        let fx = fixture();
        let zip_path = fx.download("faithful.zip");
        write_zip(&zip_path, &[("pack.mcmeta", "{}"), ("assets/x.png", "png")]);
        let mod_id = archived(&fx.core, fx.loadout_id, &zip_path);

        let (primary, placed) = files_of(fx.place(mod_id, &zip_path).unwrap());

        assert_eq!(primary, fx.root.join("resourcepacks").join("faithful.zip"));
        assert_eq!(
            fs::read(&primary).unwrap(),
            fs::read(&zip_path).unwrap(),
            "the original archive, byte for byte"
        );
        assert!(same_file(&zip_path, &primary), "a link, not a copy");
        assert!(
            !fx.data.path().join("staging").exists(),
            "a pack is not extracted"
        );
        assert!(
            !fx.root.join("resourcepacks").join("pack.mcmeta").exists(),
            "the extracted tree is never placed"
        );
        assert_eq!(placed, vec![primary, fx.record(mod_id)]);
    }

    /// C3a: a shader pack takes the same road into `shaderpacks/`.
    #[test]
    fn a_shader_pack_is_linked_into_shaderpacks_without_staging() {
        let fx = fixture();
        let zip_path = fx.download("complementary.zip");
        write_zip(&zip_path, &[("shaders/final.fsh", "void main(){}")]);
        let mod_id = archived(&fx.core, fx.loadout_id, &zip_path);

        let (primary, _) = files_of(fx.place(mod_id, &zip_path).unwrap());

        assert_eq!(
            primary,
            fx.root.join("shaderpacks").join("complementary.zip")
        );
        assert!(same_file(&zip_path, &primary));
        assert!(!fx.data.path().join("staging").exists());
    }

    /// C3a: the jars of a multi-jar zip are extracted to staging, then MOVED
    /// into `mods/` (no archive jar to link). The zip itself is untouched.
    #[test]
    fn the_jars_of_a_zip_are_moved_out_of_staging_into_mods() {
        let fx = fixture();
        let zip_path = fx.download("two.zip");
        write_zip(&zip_path, &[("a.jar", "jar-a"), ("b.jar", "jar-b")]);
        let zip_before = fs::read(&zip_path).unwrap();
        let mod_id = archived(&fx.core, fx.loadout_id, &zip_path);

        let (primary, _) = files_of(fx.place(mod_id, &zip_path).unwrap());

        assert_eq!(primary, fx.root.join("mods").join("a.jar"));
        assert_eq!(fs::read(&primary).unwrap(), b"jar-a");
        let staging = fx.data.path().join("staging").join(mod_id.to_string());
        assert!(!staging.join("a.jar").exists(), "moved, not copied");
        assert!(!staging.join("b.jar").exists());
        assert_eq!(fs::read(&zip_path).unwrap(), zip_before);
    }

    /// The `placed/` registry: `placed/mod-<id>.txt` lists one absolute path
    /// per line, the placed files only (not the record itself), all inside the
    /// instance folder; the prepared result carries the record path last.
    #[test]
    fn the_placed_record_lists_each_placed_file_one_per_line() {
        let fx = fixture();
        let zip_path = fx.download("two.zip");
        write_zip(&zip_path, &[("b.jar", "jar-b"), ("mods/a.jar", "jar-a")]);
        let mod_id = archived(&fx.core, fx.loadout_id, &zip_path);

        let (primary, placed) = files_of(fx.place(mod_id, &zip_path).unwrap());

        let mods = fx.root.join("mods");
        let record = fx.record(mod_id);
        // Sorted by the entry path inside the zip: `b.jar` < `mods/a.jar`.
        assert_eq!(primary, mods.join("b.jar"));
        assert_eq!(
            placed,
            vec![mods.join("b.jar"), mods.join("a.jar"), record.clone()]
        );
        let body = fs::read_to_string(&record).unwrap();
        let lines: Vec<&str> = body.lines().collect();
        assert_eq!(
            lines,
            vec![
                mods.join("b.jar").display().to_string(),
                mods.join("a.jar").display().to_string()
            ]
        );
        assert!(!body.ends_with('\n'), "no trailing newline");
        assert!(lines
            .iter()
            .all(|line| is_inside(&fx.root, Path::new(line))));
    }

    /// C3a: the record refuses a file that is not inside the instance folder,
    /// and writes nothing.
    #[test]
    fn the_record_refuses_a_path_outside_the_instance_folder() {
        let fx = fixture();
        let outside = fx.download("x.jar");
        fs::write(&outside, b"x").unwrap();
        let climbing = fx.root.join("mods").join("..").join("..").join("x.jar");
        let inside = fx.root.join("mods").join("ok.jar");
        fs::write(&inside, b"x").unwrap();

        for bad in [
            &outside,
            &climbing,
            &fx.root.join("nope").join("..").join("a.jar"),
        ] {
            let err =
                write_record(fx.data.path(), &fx.root, 1, std::slice::from_ref(bad)).unwrap_err();
            assert!(err.contains("dossier de l'instance"), "{err}");
        }
        // One bad line among good ones refuses the whole record.
        assert!(write_record(fx.data.path(), &fx.root, 1, &[inside.clone(), outside]).is_err());
        assert!(!fx.record(1).exists(), "nothing written");
        assert!(write_record(fx.data.path(), &fx.root, 1, &[inside]).is_ok());
    }

    /// C3a: reading a record ignores a line that leaves the instance layout:
    /// the managed archive, a `..` path, a relative path, a file elsewhere.
    /// Désinstaller can therefore never list the archive.
    #[test]
    fn a_forged_record_never_lists_the_archive_or_a_path_outside_the_instance() {
        let fx = fixture();
        let archive = fx.download("sodium.jar");
        fs::write(&archive, b"archive").unwrap();
        let good = fx.root.join("mods").join("good.jar");
        fs::write(&good, b"x").unwrap();
        let elsewhere = fx.data.path().join("notes").join("mods").join("n.jar");
        fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
        fs::write(&elsewhere, b"x").unwrap();
        let climbing = fx
            .root
            .join("mods")
            .join("..")
            .join("..")
            .join("..")
            .join("downloads")
            .join("sodium.jar");
        let body = [
            archive.display().to_string(),
            climbing.display().to_string(),
            "mods/relative.jar".to_string(),
            elsewhere.display().to_string(),
            good.display().to_string(),
        ]
        .join(
            "
",
        );
        fs::create_dir_all(fx.record(2).parent().unwrap()).unwrap();
        fs::write(fx.record(2), body).unwrap();

        let listed = retract(fx.data.path(), 2, Path::new("none.jar"), None).unwrap();

        assert_eq!(listed, vec![good, fx.record(2)]);
        assert_eq!(fs::read(&archive).unwrap(), b"archive");
    }

    /// When the second file of a multi-jar archive cannot be placed (same
    /// name already in `mods/`), the first one is sent to the internal trash
    /// and no record is written. The existing file is untouched, and so is
    /// the archive.
    #[test]
    fn a_collision_on_the_second_jar_trashes_the_first_and_writes_no_record() {
        let fx = fixture();
        let mods = fx.root.join("mods");
        fs::create_dir_all(&mods).unwrap();
        fs::write(mods.join("b.jar"), b"already there").unwrap();
        let zip_path = fx.download("two.zip");
        write_zip(&zip_path, &[("a.jar", "jar-a"), ("b.jar", "jar-b")]);
        let mod_id = archived(&fx.core, fx.loadout_id, &zip_path);

        let Err(err) = fx.place(mod_id, &zip_path) else {
            panic!("the second jar collides");
        };

        assert!(err.contains("déjà installé"), "{err}");
        assert!(!mods.join("a.jar").exists(), "the first jar left mods/");
        assert_eq!(fs::read(mods.join("b.jar")).unwrap(), b"already there");
        let trash = modlab_core::files::trash_dir(fx.data.path());
        let trashed: Vec<_> = fs::read_dir(&trash)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            trashed.iter().any(|name| name.ends_with("a.jar")),
            "{trashed:?}"
        );
        assert!(!fx.record(mod_id).exists());
    }

    /// The folders of a Minecraft instance folder, as ModLab creates them.
    fn make_layout(root: &Path) {
        for dir in INSTANCE_LAYOUT {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
    }

    /// C3a review: the archive reached through another spelling of its path
    /// (`..`) is linked, never moved out of `downloads/`.
    #[test]
    fn an_archive_named_by_another_spelling_is_linked_not_moved() {
        let fx = fixture();
        let jar = fx.download("sodium.jar");
        fs::write(&jar, b"archive").unwrap();
        let mod_id = archived(&fx.core, fx.loadout_id, &jar);
        let other_spelling = fx
            .data
            .path()
            .join("downloads")
            .join("..")
            .join("downloads")
            .join("sodium.jar");
        let result = crate::MinecraftAdapter
            .prepare_install(&PrepareInstall {
                data_root: fx.data.path(),
                mod_id,
                name: "Mod",
                archive_path: &jar,
                content_root: &other_spelling,
                dest: &fx.data.path().join("mods").join(mod_id.to_string()),
                instance_root: Some(&fx.root),
                mods_dir: Some(&fx.root.join("mods")),
                resource_packs: Some(&fx.root.join("resourcepacks")),
                shader_packs: Some(&fx.root.join("shaderpacks")),
                picked: &[],
                game_version: None,
                branch_file: &modlab_core::game_adapter::BranchFileState::missing,
                progress: None,
            })
            .unwrap();
        let (primary, _) = files_of(result);

        assert!(jar.is_file(), "the archive stayed in downloads/");
        assert_eq!(fs::read(&jar).unwrap(), b"archive");
        assert!(same_file(&jar, &primary), "linked");
    }

    /// C3a review: an instance whose folder is NOT under the data folder
    /// (chosen by the user) keeps its record: a pack and a multi-jar mod are
    /// both listed by Désinstaller.
    #[test]
    fn an_instance_outside_the_data_folder_is_retracted_through_its_record() {
        let mut fx = fixture();
        let outside = tempfile::tempdir().unwrap();
        let root = outside.path().join("my-instance");
        make_layout(&root);
        fx.root = root.clone();

        let pack = fx.download("faithful.zip");
        write_zip(&pack, &[("pack.mcmeta", "{}")]);
        let pack_id = archived(&fx.core, fx.loadout_id, &pack);
        let (pack_file, _) = files_of(fx.place(pack_id, &pack).unwrap());
        let zip_path = fx.download("two.zip");
        write_zip(&zip_path, &[("a.jar", "a"), ("b.jar", "b")]);
        let jars_id = archived(&fx.core, fx.loadout_id, &zip_path);
        let (jar_a, _) = files_of(fx.place(jars_id, &zip_path).unwrap());

        let listed = retract(fx.data.path(), pack_id, Path::new("none.zip"), None).unwrap();
        assert_eq!(listed, vec![pack_file, fx.record(pack_id)]);
        let listed = retract(fx.data.path(), jars_id, &jar_a, None).unwrap();
        assert_eq!(
            listed,
            vec![
                root.join("mods").join("a.jar"),
                root.join("mods").join("b.jar"),
                fx.record(jars_id)
            ]
        );
    }

    /// C3a review: a failed copy leaves no temporary file in `mods/`, and the
    /// temporary name is not loadable (no `.jar` ending).
    #[test]
    fn a_failed_copy_leaves_no_temporary_file_behind() {
        let fx = fixture();
        let jar = fx.download("x.jar");
        fs::write(&jar, b"bytes").unwrap();
        let mods = fx.root.join("mods");
        let dest = mods.join("x.jar");
        // The destination appears as a folder mid-copy: the final rename fails.
        let err = instance::place_file_with_progress(
            fx.data.path(),
            &jar,
            &mods,
            Placement::Copy,
            &mut |_| fs::create_dir_all(&dest).unwrap(),
        )
        .unwrap_err();

        assert!(!err.is_empty());
        let names: Vec<String> = fs::read_dir(&mods)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["x.jar".to_string()], "only the folder we made");
        assert_eq!(fs::read(&jar).unwrap(), b"bytes");
    }

    /// C3a review: a disabled jar holds its name too.
    #[test]
    fn a_disabled_jar_of_the_same_name_blocks_the_placement() {
        let fx = fixture();
        let jar = fx.download("x.jar");
        fs::write(&jar, b"new").unwrap();
        let mods = fx.root.join("mods");
        fs::write(mods.join("x.jar.disabled"), b"old").unwrap();

        let err = instance::place_file_with_progress(
            fx.data.path(),
            &jar,
            &mods,
            Placement::Link,
            &mut |_| {},
        )
        .unwrap_err();

        assert!(err.contains("déjà installé"), "{err}");
        assert!(!mods.join("x.jar").exists());
    }

    fn registry() -> modlab_core::adapter_registry::AdapterRegistry {
        modlab_core::adapter_registry::AdapterRegistry::new(vec![&crate::MinecraftAdapter])
    }

    /// A mod installed from a zip of two jars, committed on the row: the row
    /// points at `a.jar`, the record `placed/mod-N.txt` names both.
    fn install_two_jars(fx: &Fixture) -> i64 {
        let zip_path = fx.download("two.zip");
        write_zip(&zip_path, &[("a.jar", "jar-a"), ("b.jar", "jar-b")]);
        let mod_id = archived(&fx.core, fx.loadout_id, &zip_path);
        let PreparedMod::Files {
            primary,
            adjustments,
            ..
        } = fx.place(mod_id, &zip_path).unwrap()
        else {
            panic!("jars are files");
        };
        modlab_core::install::commit_placed_path(
            &fx.core,
            fx.loadout_id,
            mod_id,
            &primary,
            adjustments,
        )
        .unwrap();
        mod_id
    }

    fn set_enabled(fx: &Fixture, mod_id: i64, enabled: bool) -> modlab_core::Result<bool> {
        modlab_core::mod_lifecycle::set_enabled(
            &fx.core,
            &registry(),
            fx.data.path(),
            fx.loadout_id,
            mod_id,
            enabled,
        )
    }

    /// C3b: Désactiver / Activer on a mod installed from several jars renames
    /// every jar the record names, not only the one the row points at. The
    /// record is not touched by the renames.
    #[test]
    fn disabling_and_enabling_a_multi_jar_mod_renames_every_jar() {
        let fx = fixture();
        let mod_id = install_two_jars(&fx);
        let mods = fx.root.join("mods");
        let record_before = fs::read_to_string(fx.record(mod_id)).unwrap();
        assert!(mods.join("a.jar").is_file() && mods.join("b.jar").is_file());

        assert!(set_enabled(&fx, mod_id, false).unwrap());

        assert!(mods.join("a.jar.disabled").is_file());
        assert!(mods.join("b.jar.disabled").is_file());
        assert!(!mods.join("a.jar").exists() && !mods.join("b.jar").exists());
        let rows = loadout::entries(&fx.core, fx.loadout_id).unwrap();
        assert!(!rows[0].enabled);
        assert_eq!(rows[0].source_path, mods.join("a.jar.disabled"));
        assert_eq!(
            fs::read_to_string(fx.record(mod_id)).unwrap(),
            record_before
        );

        assert!(set_enabled(&fx, mod_id, true).unwrap());
        assert!(mods.join("a.jar").is_file() && mods.join("b.jar").is_file());
        assert!(!mods.join("a.jar.disabled").exists());
        assert!(!mods.join("b.jar.disabled").exists());
        let rows = loadout::entries(&fx.core, fx.loadout_id).unwrap();
        assert!(rows[0].enabled);
        assert_eq!(rows[0].source_path, mods.join("a.jar"));
    }

    /// C3b: when the second jar cannot be renamed (its new name is taken, as
    /// a locked file would also refuse), the first one is put back and the
    /// row is untouched: all of the mod or none of it.
    #[test]
    fn a_multi_jar_rename_that_fails_midway_puts_the_first_jar_back() {
        let fx = fixture();
        let mod_id = install_two_jars(&fx);
        let mods = fx.root.join("mods");
        fs::write(mods.join("b.jar.disabled"), b"in the way").unwrap();
        let flag_before = loadout::entries(&fx.core, fx.loadout_id).unwrap()[0].enabled;

        let err = set_enabled(&fx, mod_id, false).unwrap_err().to_string();

        assert!(err.contains("b.jar"), "{err}");
        assert!(mods.join("a.jar").is_file(), "the first jar is back");
        assert!(!mods.join("a.jar.disabled").exists());
        assert!(mods.join("b.jar").is_file());
        assert_eq!(
            fs::read(mods.join("b.jar.disabled")).unwrap(),
            b"in the way"
        );
        let rows = loadout::entries(&fx.core, fx.loadout_id).unwrap();
        assert_eq!(rows[0].enabled, flag_before);
        assert_eq!(rows[0].source_path, mods.join("a.jar"));
    }

    /// C3b / C3-0 observation: a mod installed through the install flow starts
    /// enabled, since its jars are live in `mods/`. (The row is born disabled,
    /// as for every game; the adapter's `enabled_once_installed` turns it on.)
    #[test]
    fn the_adapter_says_a_fresh_install_is_enabled() {
        assert!(crate::MinecraftAdapter.enabled_once_installed());
    }

    /// C3a, the critical one: a linked mod that is disabled, enabled,
    /// uninstalled and removed never alters the shared archive while another
    /// instance still uses it. Same bytes, same place.
    #[test]
    fn uninstalling_then_removing_a_linked_mod_leaves_the_shared_archive_intact() {
        let fx = fixture();
        let jar = fx.download("sodium.jar");
        fs::write(&jar, b"shared archive bytes").unwrap();
        let mod_id = archived(&fx.core, fx.loadout_id, &jar);
        // A second instance keeps a line on the same archive.
        let other = loadout::create_instance(&fx.core, "minecraft", "Autre").unwrap();
        let other_mod = archived(&fx.core, other.id, &jar);
        let archive_id = modlab_core::archives::for_mod(&fx.core, mod_id)
            .unwrap()
            .unwrap()
            .id;
        assert_eq!(
            modlab_core::archives::for_mod(&fx.core, other_mod)
                .unwrap()
                .unwrap()
                .id,
            archive_id,
            "one archive for both instances"
        );

        let PreparedMod::Files {
            primary,
            adjustments,
            ..
        } = fx.place(mod_id, &jar).unwrap()
        else {
            panic!("a jar is a file");
        };
        assert!(same_file(&jar, &primary), "the instance holds a link");
        modlab_core::install::commit_placed_path(
            &fx.core,
            fx.loadout_id,
            mod_id,
            &primary,
            adjustments,
        )
        .unwrap();
        let intact = |step: &str| {
            assert_eq!(
                fs::read(&jar).unwrap(),
                b"shared archive bytes",
                "archive after {step}"
            );
        };

        for enabled in [false, true] {
            modlab_core::mod_lifecycle::set_enabled(
                &fx.core,
                &registry(),
                fx.data.path(),
                fx.loadout_id,
                mod_id,
                enabled,
            )
            .unwrap();
        }
        intact("disable and enable");

        modlab_core::mod_lifecycle::uninstall(
            &fx.core,
            &registry(),
            fx.data.path(),
            fx.loadout_id,
            mod_id,
        )
        .unwrap();
        assert!(!primary.exists(), "the link left the instance");
        intact("uninstall");

        let removal = modlab_core::mod_lifecycle::remove(
            &fx.core,
            &registry(),
            fx.data.path(),
            fx.loadout_id,
            mod_id,
        )
        .unwrap();
        intact("remove");
        assert!(jar.is_file(), "the archive stays where it is");
        assert_eq!(
            removal.archive,
            modlab_core::mod_lifecycle::ArchiveOutcome::Kept,
            "another instance still uses it"
        );
    }

    /// Activer/Désactiver has nothing to rename for a pack: the adapter says
    /// "nothing to do on disk" and the zip stays where it is.
    #[test]
    fn disabling_a_pack_moves_no_file_current_behavior() {
        let fx = fixture();
        let zip_path = fx.download("faithful.zip");
        write_zip(&zip_path, &[("pack.mcmeta", "{}")]);
        let mod_id = archived(&fx.core, fx.loadout_id, &zip_path);
        let (primary, _) = files_of(fx.place(mod_id, &zip_path).unwrap());

        let change = crate::MinecraftAdapter
            .set_enabled_files(fx.data.path(), mod_id, &primary, false)
            .unwrap();

        assert!(change.is_none());
        assert!(primary.is_file());
        assert!(!primary.with_extension("zip.disabled").exists());
    }

    /// C3 will change this: a legacy Forge jar (`mcmod.info`, no `mods.toml`)
    /// is still sorted as a mod on the download page, through the file name
    /// list alone, even though no loader is read from it.
    #[test]
    fn a_legacy_forge_jar_is_sorted_as_a_mod_by_its_mcmod_info_current_behavior() {
        let legacy = names(&["mcmod.info", "pack.mcmeta", "assets/mod/lang/en_US.lang"]);
        assert_eq!(download_page(&legacy), Some(GameSection::Mods));
    }

    fn move_ops(
        from: &Path,
        to: &Path,
        other_disk: bool,
    ) -> modlab_core::relocate::TransferOps<'static> {
        let (from, to) = (from.to_path_buf(), to.to_path_buf());
        let mut ops = modlab_core::relocate::TransferOps::system();
        ops.same_volume = Box::new(move |_, _| !other_disk);
        ops.rename = Box::new(move |a, b| {
            if other_disk && a == from && b == to {
                Err(std::io::Error::from(std::io::ErrorKind::CrossesDevices))
            } else {
                fs::rename(a, b)
            }
        });
        ops
    }

    fn move_instance_to(fx: &Fixture, dest: &Path, other_disk: bool) {
        let registry =
            modlab_core::adapter_registry::AdapterRegistry::new(vec![&crate::MinecraftAdapter]);
        let ops = move_ops(&fx.root, dest, other_disk);
        // The base was repaired at start-up (a move refuses one that was not).
        fx.core
            .log_event(modlab_core::path_repair::MARKER, "{}")
            .unwrap();
        modlab_core::instance_move::move_instance(
            &fx.core,
            &registry,
            fx.data.path(),
            fx.instance_id,
            &dest.to_string_lossy(),
            &ops,
            None,
        )
        .unwrap();
    }

    /// D4: `placed/mod-N.txt` stores absolute paths. When the instance folder
    /// is moved to another disk (copied, the old one kept), the move rewrites
    /// the record, so `retract` lists the files of the NEW folder and never
    /// those of the old one.
    #[test]
    fn retract_follows_the_new_folder_after_a_move_to_another_disk() {
        let fx = fixture();
        let jar = fx.download("sodium.jar");
        fs::write(&jar, b"original").unwrap();
        let mod_id = archived(&fx.core, fx.loadout_id, &jar);
        let (old_jar, _) = files_of(fx.place(mod_id, &jar).unwrap());
        let old_root = fx.root.clone();

        let elsewhere = tempfile::tempdir().unwrap();
        let new_root = elsewhere.path().join("copy");
        move_instance_to(&fx, &new_root, true);
        let new_jar = new_root.join("mods").join("sodium.jar");
        assert!(new_jar.is_file(), "the copy holds the jar too");

        let listed = retract(
            fx.data.path(),
            mod_id,
            Path::new("none.jar"),
            Some(&new_root),
        );

        assert_eq!(listed, Some(vec![new_jar.clone(), fx.record(mod_id)]));
        assert!(
            !listed
                .unwrap()
                .iter()
                .any(|path| path.starts_with(&old_root)),
            "nothing of the old folder is listed"
        );
        assert!(
            old_jar.is_file() && new_jar.is_file(),
            "the old folder is kept"
        );
        assert!(
            !same_file(&jar, &new_jar),
            "the copied jar is a file of its own"
        );
    }

    /// D4: a jar placed on the same volume is a hard link to the download.
    /// Moving the instance on one disk is a rename: the two names still share
    /// one file, and the record, rewritten by the move, finds the jar.
    #[test]
    fn a_placed_jar_stays_linked_and_found_after_the_instance_folder_is_moved() {
        let fx = fixture();
        let jar = fx.download("sodium.jar");
        fs::write(&jar, b"original").unwrap();
        let mod_id = archived(&fx.core, fx.loadout_id, &jar);
        let (primary, _) = files_of(fx.place(mod_id, &jar).unwrap());
        assert!(same_file(&jar, &primary), "linked before the move");

        let renamed = fx.root.with_file_name("renamed-instance");
        move_instance_to(&fx, &renamed, false);
        let moved_jar = renamed.join("mods").join("sodium.jar");

        assert!(!fx.root.exists(), "a rename keeps nothing behind");
        assert!(moved_jar.is_file());
        assert!(same_file(&jar, &moved_jar), "still one file, two names");
        assert_eq!(fs::read(&moved_jar).unwrap(), b"original");
        // The record names the new folder: the jar is found through it, not
        // through a fallback.
        assert_eq!(
            retract(
                fx.data.path(),
                mod_id,
                Path::new("none.jar"),
                Some(&renamed)
            ),
            Some(vec![moved_jar.clone(), fx.record(mod_id)])
        );
    }

    /// With the real instance folder known, the record is checked against it,
    /// not against the shape of the folder: a file of another instance folder
    /// (even one that looks just like an instance) is not listed, and a file
    /// of the right folder is, whatever that folder looks like.
    #[test]
    fn retract_validates_the_record_against_the_real_instance_root() {
        let fx = fixture();
        let jar = fx.download("sodium.jar");
        fs::write(&jar, b"original").unwrap();
        let mod_id = archived(&fx.core, fx.loadout_id, &jar);
        let (placed, _) = files_of(fx.place(mod_id, &jar).unwrap());

        // The right folder: listed, with the record.
        let listed = retract(
            fx.data.path(),
            mod_id,
            Path::new("none.jar"),
            Some(&fx.root),
        );
        assert_eq!(listed, Some(vec![placed.clone(), fx.record(mod_id)]));

        // Another folder with the same shape: the record is not trusted.
        let other = tempfile::tempdir().unwrap();
        for dir in INSTANCE_LAYOUT {
            fs::create_dir_all(other.path().join(dir)).unwrap();
        }
        let listed = retract(
            fx.data.path(),
            mod_id,
            Path::new("none.jar"),
            Some(other.path()),
        );
        assert_eq!(listed, Some(vec![fx.record(mod_id)]), "only the record");
        assert!(placed.is_file(), "nothing was touched");

        // The same record without the folder falls back on the shape.
        let listed = retract(fx.data.path(), mod_id, Path::new("none.jar"), None);
        assert_eq!(listed, Some(vec![placed, fx.record(mod_id)]));
    }
}
