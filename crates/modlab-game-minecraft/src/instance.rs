//! Reading — and writing into — a real modded Minecraft instance's `mods/`
//! folder. Everything here is allowed to know what a `.jar` is and how
//! Fabric/Quilt/Forge declare themselves; none of it belongs in
//! `modlab-core`. See `.bframe/ARCHITECTURE.md`.
//!
//! Same read/decide-then-act split as `modlab_game_skyrim::mo2`: `scan_dir`
//! and `read_jar` only parse, `to_import_entries` maps to the Core's generic
//! shape, and only `import_instance` / `install_jar` write anything.
//!
//! **How each loader declares a mod**, and what this does about it:
//! - **Fabric** — `fabric.mod.json` at the jar root (JSON: `id`, `name`,
//!   `version`).
//! - **Quilt** — `quilt.mod.json` at the jar root, everything nested under a
//!   `quilt_loader` object.
//! - **Forge and NeoForge** — both ship `META-INF/mods.toml` with the same
//!   `[[mods]]` table. NeoForge additionally accepts
//!   `META-INF/neoforge.mods.toml`, which is the *only* signal here that
//!   separates the two; a jar using the shared filename is reported as
//!   `Forge` rather than guessing between them.
//! - **Anything else** — a resource-only jar, or a format this doesn't know,
//!   still becomes an entry named from its filename with no version. It is
//!   never silently dropped: a jar sitting in `mods/` is something the human
//!   put there, and a mod manager that hides files is worse than one that
//!   says "I don't know what this is".
//!
//! Deployment note (§3.1, `deployment_label: "dossier mods/"`): unlike
//! Skyrim's USVFS overlay, which writes nothing to real disk (ADR 0001),
//! Minecraft mods are *real files copied into the game's own `mods/`
//! folder*. `install_jar` is therefore a genuine filesystem mutation and
//! cleans up after itself on failure — see its own docs.

use serde::Deserialize;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use modlab_core::game_adapter::GameAdapter;
use modlab_core::{instance_root, loadout, Core};

/// Which loader a jar declares itself for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModLoader {
    Fabric,
    Quilt,
    /// Ships the shared `META-INF/mods.toml` — Forge, or a NeoForge mod
    /// using the compatibility filename. See the module docs.
    Forge,
    NeoForge,
    /// No loader manifest this module recognizes. Not "vanilla" as a claim
    /// about the instance — just "this jar didn't say".
    Unknown,
}

impl ModLoader {
    /// Stable id for clients (the UI badges it, the CLI prints it).
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            ModLoader::Fabric => "fabric",
            ModLoader::Quilt => "quilt",
            ModLoader::Forge => "forge",
            ModLoader::NeoForge => "neoforge",
            ModLoader::Unknown => "unknown",
        }
    }
}

/// One `.jar` found in a `mods/` folder, with whatever its own manifest
/// declared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledMod {
    /// The manifest's display name or id if it had one, else the jar's file
    /// stem — always something readable, never empty.
    pub name: String,
    /// `None` when no manifest declared one — never a guess.
    pub version: Option<String>,
    pub jar_path: PathBuf,
    pub loader: ModLoader,
    /// Minecraft disables a mod by renaming it `*.jar.disabled` — the same
    /// convention every launcher uses, so ModLab reads and writes it rather
    /// than inventing its own.
    pub enabled: bool,
}

/// What one `mods/` folder holds, plus the loader its jars agree on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceMods {
    pub loader: ModLoader,
    pub mods: Vec<InstalledMod>,
}

impl InstanceMods {
    /// Map to the Core's generic import shape — the Core never learns what a
    /// jar is, exactly as `mo2::to_import_entries` keeps it from learning
    /// what MO2 is.
    #[must_use]
    pub fn to_import_entries(&self) -> Vec<loadout::ImportEntry> {
        self.mods
            .iter()
            .map(|m| loadout::ImportEntry {
                name: m.name.clone(),
                source_path: m.jar_path.clone(),
                enabled: m.enabled,
                version: m.version.clone(),
            })
            .collect()
    }
}

#[derive(Deserialize)]
struct FabricManifest {
    id: Option<String>,
    name: Option<String>,
    version: Option<String>,
}

#[derive(Deserialize)]
struct QuiltManifest {
    quilt_loader: QuiltLoader,
}

#[derive(Deserialize)]
struct QuiltLoader {
    id: Option<String>,
    version: Option<String>,
    metadata: Option<QuiltMetadata>,
}

#[derive(Deserialize)]
struct QuiltMetadata {
    name: Option<String>,
}

#[derive(Deserialize)]
struct ForgeManifest {
    #[serde(default)]
    mods: Vec<ForgeMod>,
}

#[derive(Deserialize)]
struct ForgeMod {
    #[serde(rename = "modId")]
    mod_id: Option<String>,
    #[serde(rename = "displayName")]
    display_name: Option<String>,
    version: Option<String>,
}

/// Read one jar's loader manifest. `Ok(None)` means "opened fine, no
/// manifest this module knows" — a normal outcome, not a failure. `Err` is
/// reserved for the jar not opening at all.
pub fn read_jar(jar_path: &Path) -> io::Result<Option<(ModLoader, String, Option<String>)>> {
    let file = File::open(jar_path)?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    if let Some(m) = entry_as_json::<FabricManifest>(&mut archive, "fabric.mod.json") {
        let name = m.name.or(m.id).unwrap_or_else(|| jar_stem(jar_path));
        return Ok(Some((ModLoader::Fabric, name, m.version)));
    }
    if let Some(m) = entry_as_json::<QuiltManifest>(&mut archive, "quilt.mod.json") {
        let name = m
            .quilt_loader
            .metadata
            .and_then(|meta| meta.name)
            .or(m.quilt_loader.id)
            .unwrap_or_else(|| jar_stem(jar_path));
        return Ok(Some((ModLoader::Quilt, name, m.quilt_loader.version)));
    }
    // NeoForge's own filename first: it is the only thing that distinguishes
    // it from Forge without guessing (see module docs).
    for (entry_name, loader) in [
        ("META-INF/neoforge.mods.toml", ModLoader::NeoForge),
        ("META-INF/mods.toml", ModLoader::Forge),
    ] {
        if let Some(m) = entry_as_toml::<ForgeManifest>(&mut archive, entry_name) {
            if let Some(first) = m.mods.into_iter().next() {
                let name = first
                    .display_name
                    .or(first.mod_id)
                    .unwrap_or_else(|| jar_stem(jar_path));
                return Ok(Some((loader, name, first.version)));
            }
        }
    }
    // Pre-1.13 Forge jars only have `mcmod.info`; a malformed one stays unknown.
    if let Some(text) = entry_text(&mut archive, "mcmod.info") {
        if let Some(first) = crate::archive_meta::parse_mcmod_info(&text)
            .into_iter()
            .next()
        {
            let name = first
                .name
                .or(first.mod_id)
                .unwrap_or_else(|| jar_stem(jar_path));
            return Ok(Some((ModLoader::Forge, name, first.version)));
        }
    }
    Ok(None)
}

fn entry_as_json<T: for<'de> Deserialize<'de>>(
    archive: &mut zip::ZipArchive<File>,
    entry_name: &str,
) -> Option<T> {
    serde_json::from_str(&entry_text(archive, entry_name)?).ok()
}

fn entry_as_toml<T: for<'de> Deserialize<'de>>(
    archive: &mut zip::ZipArchive<File>,
    entry_name: &str,
) -> Option<T> {
    toml::from_str(&entry_text(archive, entry_name)?).ok()
}

fn entry_text(archive: &mut zip::ZipArchive<File>, entry_name: &str) -> Option<String> {
    let mut entry = archive.by_name(entry_name).ok()?;
    let mut contents = String::new();
    entry.read_to_string(&mut contents).ok()?;
    Some(contents)
}

fn jar_stem(jar_path: &Path) -> String {
    let name = jar_path.file_name().unwrap_or_default().to_string_lossy();
    // `foo.jar.disabled` → `foo`, `foo.jar` → `foo`.
    name.trim_end_matches(".disabled")
        .trim_end_matches(".jar")
        .to_string()
}

/// Is this a mod jar (enabled), a disabled one, or neither?
pub(crate) fn jar_state(path: &Path) -> Option<bool> {
    let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    if name.ends_with(".jar") {
        Some(true)
    } else if name.ends_with(".jar.disabled") {
        Some(false)
    } else {
        None
    }
}

/// Every mod jar directly inside `mods_dir`, sorted by name. A missing or
/// empty folder is not an error — an instance with no mods yet is a normal
/// starting point — it just yields an empty list.
pub fn scan_dir(mods_dir: &Path) -> io::Result<InstanceMods> {
    let mut mods = Vec::new();
    if mods_dir.is_dir() {
        for entry in fs::read_dir(mods_dir)? {
            let path = entry?.path();
            let Some(enabled) = jar_state(&path) else {
                continue;
            };
            // A jar that won't open is still reported, by filename: the
            // human can see ModLab found it and decide, instead of the scan
            // quietly pretending the file isn't there.
            let found = read_jar(&path).ok().flatten();
            let (loader, name, version) =
                found.unwrap_or_else(|| (ModLoader::Unknown, jar_stem(&path), None));
            mods.push(InstalledMod {
                name,
                version,
                jar_path: path,
                loader,
                enabled,
            });
        }
    }
    mods.sort_by_key(|m| m.name.to_lowercase());
    let loader = mods
        .iter()
        .map(|m| m.loader)
        .find(|l| *l != ModLoader::Unknown)
        .unwrap_or(ModLoader::Unknown);
    Ok(InstanceMods { loader, mods })
}

/// `<instance root>/mods` — the one place Minecraft loads mods from, for
/// every loader.
#[must_use]
pub fn mods_dir(instance_root: &Path) -> PathBuf {
    instance_root.join("mods")
}

/// `<instance root>/config` — loader config (Forge, Fabric, NeoForge).
/// Same anchoring as `mods_dir`: derived from the instance root, not a
/// second detection pass.
#[must_use]
pub fn config_dir(instance_root: &Path) -> PathBuf {
    instance_root.join("config")
}

/// Import an existing modded instance into a new ModLab loadout: scan
/// `<instance_root>/mods`, map, create, fill. The counterpart of
/// `mo2::import_into`, and like it, **reads only** — not a single jar is
/// moved, renamed or copied.
///
/// All or nothing: the instance and its mods are written in one transaction,
/// so a failure leaves no empty instance and no orphan rows. A name already
/// taken is refused. This variant creates no folder for the new instance (a
/// later `instance_root::backfill` does); the app uses [`import_instance_in`].
pub fn import_instance(
    core: &Core,
    instance_root: &Path,
    loadout_name: &str,
) -> Result<(loadout::Loadout, usize), String> {
    import_with(core, None, instance_root, loadout_name)
}

/// [`import_instance`] that also creates the new instance's own folder under
/// `data_root`, in the same all-or-nothing step: when anything fails the
/// folder goes to the internal trash and nothing stays in the database.
pub fn import_instance_in(
    core: &Core,
    data_root: &Path,
    instance_root: &Path,
    loadout_name: &str,
) -> Result<(loadout::Loadout, usize), String> {
    let folder = instance_root::InstanceFolder {
        data_root,
        policy: crate::MinecraftAdapter.instance_root_policy(),
    };
    import_with(core, Some(folder), instance_root, loadout_name)
}

fn import_with(
    core: &Core,
    folder: Option<instance_root::InstanceFolder<'_>>,
    instance_root: &Path,
    loadout_name: &str,
) -> Result<(loadout::Loadout, usize), String> {
    if !instance_root.is_dir() {
        return Err(format!(
            "dossier d'instance introuvable : {}",
            instance_root.display()
        ));
    }
    let scanned = scan_dir(&mods_dir(instance_root)).map_err(|e| e.to_string())?;
    if scanned.mods.is_empty() {
        return Err(format!(
            "aucun mod trouvé dans {}",
            mods_dir(instance_root).display()
        ));
    }
    let entries = scanned.to_import_entries();
    instance_root::create_instance(
        core,
        folder,
        crate::MinecraftAdapter.id(),
        loadout_name,
        |core, created| loadout::import_mods(core, created.id, &entries),
    )
    .map_err(|e| e.to_string())
}

/// How a file reaches the instance folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// A hard link to the source (the managed archive), so the file takes no
    /// second copy of the space. Copies instead when the link is impossible
    /// (another disk, a file system without links).
    Link,
    /// The source is a temporary file ModLab made (an extracted jar): moved
    /// into place, copied when it cannot be moved.
    Move,
    /// An independent copy.
    Copy,
}

/// Copy one file into `dest_dir` under its own name.
///
/// The copy lands on a temporary name in the same directory and is renamed
/// into place. An existing file of the same name is refused. A failed copy
/// moves the temporary file to the trash instead of deleting it.
pub fn place_file(data_root: &Path, source: &Path, dest_dir: &Path) -> Result<PathBuf, String> {
    place_file_with_progress(data_root, source, dest_dir, Placement::Copy, &mut |_| {})
}

/// [`place_file`] with a [`Placement`], telling `on_bytes` how many bytes each
/// copied chunk carried (a link or a move reports the whole file at once).
///
/// A link never opens the shared file for writing, and the placed name can be
/// renamed or trashed without touching the other name.
pub fn place_file_with_progress(
    data_root: &Path,
    source: &Path,
    dest_dir: &Path,
    how: Placement,
    on_bytes: &mut dyn FnMut(u64),
) -> Result<PathBuf, String> {
    if !source.is_file() {
        return Err(format!("fichier introuvable : {}", source.display()));
    }
    fs::create_dir_all(dest_dir).map_err(|e| e.to_string())?;
    let file_name = source
        .file_name()
        .ok_or_else(|| format!("chemin sans nom de fichier : {}", source.display()))?;
    let dest = dest_dir.join(file_name);
    let already = || {
        format!(
            "{} est déjà installé — désinstalle-le d'abord",
            dest.display()
        )
    };
    // A disabled jar holds the name too: enabling it later would collide.
    let disabled_twin = (jar_state(source) == Some(true))
        .then(|| dest_dir.join(format!("{}.disabled", file_name.to_string_lossy())));
    if dest.exists() || disabled_twin.is_some_and(|twin| twin.exists()) {
        return Err(already());
    }
    let size = fs::metadata(source).map(|meta| meta.len()).unwrap_or(0);
    match how {
        Placement::Link => match fs::hard_link(source, &dest) {
            Ok(()) => {
                on_bytes(size);
                return Ok(dest);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => return Err(already()),
            // Another disk or no link support: copy, as before.
            Err(_) => {}
        },
        Placement::Move => {
            if fs::rename(source, &dest).is_ok() {
                on_bytes(size);
                return Ok(dest);
            }
        }
        Placement::Copy => {}
    }
    // The temporary name does not end in `.jar`: a leftover is never loaded.
    // It is a file ModLab made during this operation, so a failure deletes it
    // for good (decision "Minecraft (lot C3)", point 6).
    let _ = data_root;
    let staging = dest_dir.join(format!(
        ".modlab-installing-{}.part",
        file_name.to_string_lossy()
    ));
    if staging.is_file() {
        let _ = fs::remove_file(&staging);
    }
    if let Err(err) = modlab_core::files::copy_file_with_progress(source, &staging, on_bytes) {
        let _ = fs::remove_file(&staging);
        return Err(err.to_string());
    }
    if let Err(err) = fs::rename(&staging, &dest) {
        let _ = fs::remove_file(&staging);
        return Err(err.to_string());
    }
    Ok(dest)
}

/// Copy one `.jar` into `mods_dir` and register it in a loadout.
///
/// Same staging rename as [`place_file`]. If the database write fails, the
/// copied jar goes to the trash — it is not deleted. `mods_dir` is the
/// instance's mods folder, not a game install root. The new row is marked
/// `source_host = manual` (disk add, no platform page).
pub fn install_jar(
    core: &Core,
    loadout_id: i64,
    source_jar: &Path,
    mods_dir: &Path,
    data_root: &Path,
) -> Result<InstalledMod, String> {
    if jar_state(source_jar) != Some(true) {
        return Err(format!("ce n'est pas un .jar : {}", source_jar.display()));
    }
    let dest = place_file(data_root, source_jar, mods_dir)?;

    match register_jar_at(core, loadout_id, &dest) {
        Ok(installed) => Ok(installed),
        Err(e) => {
            // The database never learned about this jar, so leaving it in
            // `mods/` would mean Minecraft loads a mod ModLab doesn't know it
            // installed. Undo the one thing that did land.
            let _ = modlab_core::files::move_to_trash(data_root, &dest);
            Err(e)
        }
    }
}

/// Register a `.jar` that already sits in the instance `mods/` folder.
/// No copy. Refuses a path that is not a jar (or `.jar.disabled`), and skips
/// (`Ok(None)`) when this loadout already lists that path. Marked as a
/// manual source.
pub fn register_existing_jar(
    core: &Core,
    loadout_id: i64,
    jar_path: &Path,
) -> Result<Option<InstalledMod>, String> {
    if jar_state(jar_path).is_none() {
        return Err(format!("ce n'est pas un .jar : {}", jar_path.display()));
    }
    if loadout_has_source(core, loadout_id, jar_path)? {
        return Ok(None);
    }
    register_jar_at(core, loadout_id, jar_path).map(Some)
}

/// Scan `mods_dir` and register every jar this loadout does not yet list.
/// Jars stay where they are — same read-only-on-disk idea as
/// [`import_instance`], but for an existing loadout. Returns how many rows
/// were added.
pub fn sync_mods_dir(core: &Core, loadout_id: i64, mods_dir: &Path) -> Result<usize, String> {
    let scanned = scan_dir(mods_dir).map_err(|e| e.to_string())?;
    let mut added = 0;
    for found in scanned.mods {
        if loadout_has_source(core, loadout_id, &found.jar_path)? {
            continue;
        }
        register_jar_at(core, loadout_id, &found.jar_path)?;
        added += 1;
    }
    Ok(added)
}

fn register_jar_at(core: &Core, loadout_id: i64, jar_path: &Path) -> Result<InstalledMod, String> {
    let found = read_jar(jar_path).ok().flatten();
    let (loader, name, version) =
        found.unwrap_or_else(|| (ModLoader::Unknown, jar_stem(jar_path), None));
    let enabled = jar_state(jar_path) == Some(true);
    let installed = InstalledMod {
        name: name.clone(),
        version: version.clone(),
        jar_path: jar_path.to_path_buf(),
        loader,
        enabled,
    };
    let entry = loadout::ImportEntry {
        name,
        source_path: jar_path.to_path_buf(),
        enabled,
        version,
    };
    loadout::import_mods(core, loadout_id, &[entry]).map_err(|e| e.to_string())?;
    let mod_id = entries_mod_id_for(core, loadout_id, jar_path)?;
    loadout::mark_manual_source(core, mod_id).map_err(|e| e.to_string())?;
    Ok(installed)
}

fn loadout_has_source(core: &Core, loadout_id: i64, path: &Path) -> Result<bool, String> {
    let want = path_key(path);
    let rows = loadout::entries(core, loadout_id).map_err(|e| e.to_string())?;
    Ok(rows.iter().any(|row| path_key(&row.source_path) == want))
}

fn entries_mod_id_for(core: &Core, loadout_id: i64, path: &Path) -> Result<i64, String> {
    let want = path_key(path);
    loadout::entries(core, loadout_id)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|row| path_key(&row.source_path) == want)
        .map(|row| row.mod_id)
        .ok_or_else(|| format!("mod introuvable après import : {}", path.display()))
}

fn path_key(path: &Path) -> String {
    path.display()
        .to_string()
        .replace('\\', "/")
        .to_ascii_lowercase()
}

/// Suffix launchers use for a disabled mod jar — Prism, CurseForge, MultiMC.
/// Already the convention in this crate's scanner; keep it (not `.jardisabled`).
const JAR_DISABLED_SUFFIX: &str = ".jar.disabled";

/// `foo.jar` → `foo.jar.disabled`. Idempotent when already disabled.
fn disabled_jar_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if name.to_ascii_lowercase().ends_with(JAR_DISABLED_SUFFIX) {
        path.to_path_buf()
    } else {
        path.with_file_name(format!("{name}.disabled"))
    }
}

/// `foo.jar.disabled` → `foo.jar`. Idempotent when already enabled.
fn enabled_jar_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".disabled") {
        let keep = name.len().saturating_sub(".disabled".len());
        path.with_file_name(&name[..keep])
    } else {
        path.to_path_buf()
    }
}

/// The file a stored path stands for, as it is on disk now: the path itself
/// when it is a file, else (for a mod jar) its other form, `x.jar` ↔
/// `x.jar.disabled`. `None` when neither exists, or for anything that is not a
/// file and not a jar.
pub(crate) fn existing_file(stored: &Path) -> Option<PathBuf> {
    resolve_existing_jar(stored).ok()
}

/// Is this a mod jar, enabled or disabled (by its name)?
pub(crate) fn is_mod_jar(path: &Path) -> bool {
    jar_state(path).is_some()
}

/// Find the jar on disk for a stored path, tolerating a prior desync
/// (DB says `.jar` while the file is already `.jar.disabled`, or the reverse).
fn resolve_existing_jar(stored: &Path) -> io::Result<PathBuf> {
    if stored.is_file() {
        return Ok(stored.to_path_buf());
    }
    let alt = match jar_state(stored) {
        Some(true) => disabled_jar_path(stored),
        Some(false) => enabled_jar_path(stored),
        None => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("ce n'est pas un .jar : {}", stored.display()),
            ));
        }
    };
    if alt.is_file() {
        Ok(alt)
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("fichier introuvable : {}", stored.display()),
        ))
    }
}

/// Rename one jar on disk: `foo.jar` ↔ `foo.jar.disabled` to match `enabled`.
/// Returns the path that exists after the call. Idempotent when already right.
pub(crate) fn set_jar_enabled(jar_path: &Path, enabled: bool) -> io::Result<PathBuf> {
    let current = resolve_existing_jar(jar_path)?;
    let currently_enabled = jar_state(&current) == Some(true);
    if currently_enabled == enabled {
        return Ok(current);
    }
    let target = if enabled {
        enabled_jar_path(&current)
    } else {
        disabled_jar_path(&current)
    };
    if target.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "{} existe déjà — impossible de {}",
                target.display(),
                if enabled {
                    "réactiver le mod"
                } else {
                    "désactiver le mod"
                }
            ),
        ));
    }
    fs::rename(&current, &target)?;
    Ok(target)
}

/// The Minecraft side of Activer/Désactiver (the adapter's
/// `set_enabled_files`): rename EVERY jar of the mod, `foo.jar` ↔
/// `foo.jar.disabled`, to match `enabled`, and say what was done.
///
/// The jars are the row's own file (`source`) and the ones the mod's record
/// `placed/mod-N.txt` names (`recorded`: a zip of several jars places several).
/// Each is found under either of its two names. When a rename fails midway
/// (a jar held open by a running game, a name already taken), the ones already
/// done are put back and the error is returned: all of the mod or none of it.
///
/// `None` when there is nothing to do on disk: a virtual loader row, anything
/// that is not a mod jar (a pack zip), or every jar already in the right form
/// under the stored name. When the stored name is stale (the file exists
/// under its other form, already right), no rename happens but the row's new
/// `source` is returned.
pub(crate) fn enabled_change(
    source: &Path,
    recorded: &[PathBuf],
    enabled: bool,
) -> Result<Option<modlab_core::game_adapter::EnabledChange>, String> {
    use modlab_core::game_adapter::EnabledChange;
    if source
        .to_string_lossy()
        .starts_with(crate::branch_loader::SOURCE_PREFIX)
    {
        return Ok(None);
    }
    // The row's own jar first, then the recorded ones not already counted.
    let mut files: Vec<PathBuf> = Vec::new();
    let mut primary: Option<PathBuf> = None;
    if jar_state(source).is_some() {
        match resolve_existing_jar(source) {
            Ok(found) => {
                primary = Some(found.clone());
                files.push(found);
            }
            // A stale row is tolerated while the record still names jars.
            Err(err) if recorded.is_empty() => return Err(err.to_string()),
            Err(_) => {}
        }
    }
    for path in recorded {
        let Ok(found) = resolve_existing_jar(path) else {
            continue;
        };
        let key = path_key(&enabled_jar_path(&found));
        if jar_state(&found).is_some()
            && !files
                .iter()
                .any(|file| path_key(&enabled_jar_path(file)) == key)
        {
            files.push(found);
        }
    }
    if files.is_empty() {
        return Ok(None);
    }

    let mut renames: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut new_source = source.to_path_buf();
    for file in &files {
        let target = match set_jar_enabled(file, enabled) {
            Ok(target) => target,
            Err(err) => {
                for (from, to) in renames.iter().rev() {
                    let _ = fs::rename(to, from);
                }
                let name = file
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                return Err(format!("{name} : {err}"));
            }
        };
        if target != *file {
            renames.push((file.clone(), target.clone()));
        }
        if primary.as_ref() == Some(file) {
            new_source = target;
        }
    }
    if renames.is_empty() && path_key(&new_source) == path_key(source) {
        return Ok(None);
    }
    Ok(Some(EnabledChange {
        source: new_source,
        renames,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;

    #[test]
    fn mods_and_config_are_children_of_the_instance_root() {
        let root = Path::new(r"F:\instances\fabric");
        assert_eq!(mods_dir(root), root.join("mods"));
        assert_eq!(config_dir(root), root.join("config"));
    }

    /// Real, minimal zip fixtures built at test time — `fixtures/README.md`
    /// explains why these are not checked in as binary files: a format that
    /// actually gets parsed needs a fixture generated against that format.
    fn jar_with(dir: &Path, file_name: &str, entries: &[(&str, &str)]) -> PathBuf {
        let path = dir.join(file_name);
        let file = File::create(&path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        for (entry_name, contents) in entries {
            zip.start_file(*entry_name, SimpleFileOptions::default())
                .unwrap();
            zip.write_all(contents.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        path
    }

    fn fabric_jar(dir: &Path, file_name: &str, id: &str, name: &str, version: &str) -> PathBuf {
        jar_with(
            dir,
            file_name,
            &[(
                "fabric.mod.json",
                &format!(
                    r#"{{"schemaVersion":1,"id":"{id}","name":"{name}","version":"{version}"}}"#
                ),
            )],
        )
    }

    #[test]
    fn reads_a_fabric_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let jar = fabric_jar(dir.path(), "sodium.jar", "sodium", "Sodium", "0.5.8");

        let (loader, name, version) = read_jar(&jar).unwrap().expect("manifest found");

        assert_eq!(loader, ModLoader::Fabric);
        assert_eq!(name, "Sodium");
        assert_eq!(version.as_deref(), Some("0.5.8"));
    }

    #[test]
    fn reads_a_quilt_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let jar = jar_with(
            dir.path(),
            "qsl.jar",
            &[(
                "quilt.mod.json",
                r#"{"quilt_loader":{"id":"qsl","version":"7.0.0",
                    "metadata":{"name":"Quilt Standard Libraries"}}}"#,
            )],
        );

        let (loader, name, version) = read_jar(&jar).unwrap().expect("manifest found");

        assert_eq!(loader, ModLoader::Quilt);
        assert_eq!(name, "Quilt Standard Libraries");
        assert_eq!(version.as_deref(), Some("7.0.0"));
    }

    #[test]
    fn reads_a_forge_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let jar = jar_with(
            dir.path(),
            "jei.jar",
            &[(
                "META-INF/mods.toml",
                "modLoader=\"javafml\"\nloaderVersion=\"[47,)\"\n\n\
                 [[mods]]\nmodId=\"jei\"\nversion=\"15.2.0.27\"\ndisplayName=\"Just Enough Items\"\n",
            )],
        );

        let (loader, name, version) = read_jar(&jar).unwrap().expect("manifest found");

        assert_eq!(loader, ModLoader::Forge);
        assert_eq!(name, "Just Enough Items");
        assert_eq!(version.as_deref(), Some("15.2.0.27"));
    }

    /// The only signal that separates NeoForge from Forge without guessing.
    #[test]
    fn a_neoforge_specific_manifest_is_not_reported_as_forge() {
        let dir = tempfile::tempdir().unwrap();
        let jar = jar_with(
            dir.path(),
            "neomod.jar",
            &[(
                "META-INF/neoforge.mods.toml",
                "[[mods]]\nmodId=\"neomod\"\nversion=\"1.0.0\"\ndisplayName=\"Neo Mod\"\n",
            )],
        );

        let (loader, name, _) = read_jar(&jar).unwrap().expect("manifest found");

        assert_eq!(loader, ModLoader::NeoForge);
        assert_eq!(name, "Neo Mod");
    }

    #[test]
    fn a_jar_without_a_known_manifest_is_named_from_its_filename_not_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let mods = dir.path().join("mods");
        fs::create_dir_all(&mods).unwrap();
        jar_with(&mods, "mystery-pack-1.2.jar", &[("assets/thing.png", "x")]);

        let scanned = scan_dir(&mods).unwrap();

        assert_eq!(scanned.mods.len(), 1, "an unknown jar is still listed");
        assert_eq!(scanned.mods[0].name, "mystery-pack-1.2");
        assert_eq!(scanned.mods[0].version, None, "no version is invented");
        assert_eq!(scanned.mods[0].loader, ModLoader::Unknown);
    }

    #[test]
    fn scan_reads_disabled_jars_and_agrees_on_the_loader() {
        let dir = tempfile::tempdir().unwrap();
        let mods = dir.path().join("mods");
        fs::create_dir_all(&mods).unwrap();
        fabric_jar(&mods, "sodium.jar", "sodium", "Sodium", "0.5.8");
        fabric_jar(
            &mods,
            "lithium.jar.disabled",
            "lithium",
            "Lithium",
            "0.11.2",
        );
        fs::write(mods.join("notes.txt"), b"not a mod").unwrap();

        let scanned = scan_dir(&mods).unwrap();

        assert_eq!(scanned.loader, ModLoader::Fabric);
        assert_eq!(scanned.mods.len(), 2, "the .txt is not a mod");
        let lithium = scanned.mods.iter().find(|m| m.name == "Lithium").unwrap();
        let sodium = scanned.mods.iter().find(|m| m.name == "Sodium").unwrap();
        assert!(!lithium.enabled, ".jar.disabled means disabled");
        assert!(sodium.enabled);
    }

    #[test]
    fn missing_mods_folder_is_empty_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let scanned = scan_dir(&dir.path().join("mods")).unwrap();
        assert!(scanned.mods.is_empty());
        assert_eq!(scanned.loader, ModLoader::Unknown);
    }

    #[test]
    fn imports_an_instance_into_a_loadout_with_versions() {
        let core = Core::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mods = mods_dir(dir.path());
        fs::create_dir_all(&mods).unwrap();
        fabric_jar(&mods, "sodium.jar", "sodium", "Sodium", "0.5.8");
        fabric_jar(
            &mods,
            "lithium.jar.disabled",
            "lithium",
            "Lithium",
            "0.11.2",
        );

        let (created, imported) = import_instance(&core, dir.path(), "Survie Fabric").unwrap();

        assert_eq!(imported, 2);
        assert_eq!(created.instance_name, "Survie Fabric");
        let rows = loadout::entries(&core, created.id).unwrap();
        let sodium = rows.iter().find(|r| r.name == "Sodium").unwrap();
        assert_eq!(
            sodium.version.as_deref(),
            Some("0.5.8"),
            "the jar's own version reaches the Core"
        );
        assert!(!rows.iter().find(|r| r.name == "Lithium").unwrap().enabled);
    }

    #[test]
    fn import_refuses_an_instance_with_no_mods_instead_of_creating_an_empty_loadout() {
        let core = Core::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(mods_dir(dir.path())).unwrap();

        let err = import_instance(&core, dir.path(), "Vide").unwrap_err();

        assert!(err.contains("aucun mod"), "the refusal says why: {err}");
        assert!(
            loadout::list(&core).unwrap().is_empty(),
            "nothing half-created"
        );
    }

    #[test]
    fn installs_a_jar_into_the_mods_folder_and_registers_it() {
        let core = Core::open_in_memory().unwrap();
        let instance = tempfile::tempdir().unwrap();
        let downloads = tempfile::tempdir().unwrap();
        let source = fabric_jar(downloads.path(), "sodium.jar", "sodium", "Sodium", "0.5.8");
        let lo = loadout::create(&core, "minecraft", "Survie").unwrap();

        let installed = install_jar(
            &core,
            lo.id,
            &source,
            &mods_dir(instance.path()),
            instance.path(),
        )
        .unwrap();

        assert_eq!(installed.name, "Sodium");
        assert_eq!(installed.version.as_deref(), Some("0.5.8"));
        assert!(
            mods_dir(instance.path()).join("sodium.jar").is_file(),
            "the jar really landed in mods/"
        );
        assert!(source.is_file(), "the source download is left alone");
        let rows = loadout::entries(&core, lo.id).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].version.as_deref(), Some("0.5.8"));
        assert_eq!(
            rows[0].source_host.as_deref(),
            Some(loadout::SOURCE_HOST_MANUAL)
        );
        let jar = mods_dir(instance.path()).join("sodium.jar");
        assert_eq!(
            rows[0].size_bytes,
            Some(i64::try_from(fs::metadata(&jar).unwrap().len()).unwrap())
        );
        assert!(rows[0].installed_at.is_some());
        // No staging leftovers.
        let strays: Vec<_> = fs::read_dir(mods_dir(instance.path()))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with(".modlab-"))
            .collect();
        assert!(strays.is_empty(), "staging file left behind: {strays:?}");
    }

    #[test]
    fn sync_registers_loose_jars_already_in_mods() {
        let core = Core::open_in_memory().unwrap();
        let instance = tempfile::tempdir().unwrap();
        let mods = mods_dir(instance.path());
        fs::create_dir_all(&mods).unwrap();
        let _ = fabric_jar(&mods, "sodium.jar", "sodium", "Sodium", "0.5.8");
        let lo = loadout::create(&core, "minecraft", "Survie").unwrap();

        let added = sync_mods_dir(&core, lo.id, &mods).unwrap();
        assert_eq!(added, 1);
        assert_eq!(sync_mods_dir(&core, lo.id, &mods).unwrap(), 0, "idempotent");
        let rows = loadout::entries(&core, lo.id).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "Sodium");
        assert_eq!(
            rows[0].source_host.as_deref(),
            Some(loadout::SOURCE_HOST_MANUAL)
        );
    }

    #[test]
    fn installing_over_an_existing_jar_is_refused_not_silently_overwritten() {
        let core = Core::open_in_memory().unwrap();
        let instance = tempfile::tempdir().unwrap();
        let downloads = tempfile::tempdir().unwrap();
        let mods = mods_dir(instance.path());
        fs::create_dir_all(&mods).unwrap();
        fs::write(mods.join("sodium.jar"), b"the human's own copy").unwrap();
        let source = fabric_jar(downloads.path(), "sodium.jar", "sodium", "Sodium", "0.5.8");
        let lo = loadout::create(&core, "minecraft", "Survie").unwrap();

        let err = install_jar(
            &core,
            lo.id,
            &source,
            &mods_dir(instance.path()),
            instance.path(),
        )
        .unwrap_err();

        assert!(err.contains("déjà installé"), "the refusal says why: {err}");
        assert_eq!(
            fs::read(mods.join("sodium.jar")).unwrap(),
            b"the human's own copy",
            "the existing file is untouched"
        );
    }

    #[test]
    fn set_jar_enabled_renames_jar_to_jar_disabled_and_back() {
        let dir = tempfile::tempdir().unwrap();
        let mods = dir.path().join("mods");
        fs::create_dir_all(&mods).unwrap();
        let jar = fabric_jar(&mods, "sodium.jar", "sodium", "Sodium", "0.5.8");

        let disabled = set_jar_enabled(&jar, false).unwrap();
        assert_eq!(disabled, mods.join("sodium.jar.disabled"));
        assert!(disabled.is_file());
        assert!(!jar.is_file());
        assert_eq!(jar_state(&disabled), Some(false));

        let enabled = set_jar_enabled(&disabled, true).unwrap();
        assert_eq!(enabled, mods.join("sodium.jar"));
        assert!(enabled.is_file());
        assert!(!disabled.is_file());
        assert_eq!(jar_state(&enabled), Some(true));

        // Idempotent when already in the requested state.
        assert_eq!(set_jar_enabled(&enabled, true).unwrap(), enabled);
    }

    #[test]
    fn set_mod_enabled_renames_disk_and_updates_source_path() {
        let core = Core::open_in_memory().unwrap();
        let instance = tempfile::tempdir().unwrap();
        let mods = mods_dir(instance.path());
        fs::create_dir_all(&mods).unwrap();
        let _ = fabric_jar(&mods, "sodium.jar", "sodium", "Sodium", "0.5.8");
        let lo = loadout::create(&core, "minecraft", "Survie").unwrap();
        assert_eq!(sync_mods_dir(&core, lo.id, &mods).unwrap(), 1);
        let mod_id = loadout::entries(&core, lo.id).unwrap()[0].mod_id;

        assert!(toggle(&core, lo.id, mod_id, false).unwrap());
        let rows = loadout::entries(&core, lo.id).unwrap();
        assert!(!rows[0].enabled);
        assert!(
            rows[0]
                .source_path
                .to_string_lossy()
                .ends_with("sodium.jar.disabled"),
            "source_path must track the rename: {:?}",
            rows[0].source_path
        );
        assert!(mods.join("sodium.jar.disabled").is_file());
        assert!(!mods.join("sodium.jar").exists());

        assert!(toggle(&core, lo.id, mod_id, true).unwrap());
        let rows = loadout::entries(&core, lo.id).unwrap();
        assert!(rows[0].enabled);
        assert!(
            rows[0]
                .source_path
                .to_string_lossy()
                .ends_with("sodium.jar"),
            "source_path restored: {:?}",
            rows[0].source_path
        );
        assert!(mods.join("sodium.jar").is_file());

        let scanned = scan_dir(&mods).unwrap();
        assert_eq!(scanned.mods.len(), 1);
        assert!(scanned.mods[0].enabled);
    }

    #[test]
    fn set_mod_enabled_is_a_noop_on_disk_for_virtual_loader_rows() {
        let core = Core::open_in_memory().unwrap();
        let lo = loadout::create(&core, "minecraft", "Survie").unwrap();
        let token = crate::branch_loader::source_token("neoforge", "26.3", Some("1.0"));
        loadout::import_mods(
            &core,
            lo.id,
            &[loadout::ImportEntry {
                name: "NeoForge".into(),
                source_path: PathBuf::from(&token),
                enabled: true,
                version: Some("1.0".into()),
            }],
        )
        .unwrap();
        let mod_id = loadout::entries(&core, lo.id).unwrap()[0].mod_id;

        assert!(toggle(&core, lo.id, mod_id, false).unwrap());
        let rows = loadout::entries(&core, lo.id).unwrap();
        assert!(!rows[0].enabled);
        assert_eq!(
            rows[0].source_path.to_string_lossy(),
            token,
            "virtual token must not be rewritten"
        );
    }

    #[test]
    fn removing_trashes_an_enabled_jar_out_of_mods() {
        let data = tempfile::tempdir().unwrap();
        let core = Core::open_in_memory().unwrap();
        let instance = tempfile::tempdir().unwrap();
        let mods = mods_dir(instance.path());
        fs::create_dir_all(&mods).unwrap();
        let _ = fabric_jar(&mods, "sodium.jar", "sodium", "Sodium", "0.5.8");
        let lo = loadout::create(&core, "minecraft", "Survie").unwrap();
        assert_eq!(sync_mods_dir(&core, lo.id, &mods).unwrap(), 1);
        let mod_id = loadout::entries(&core, lo.id).unwrap()[0].mod_id;

        supprimer(&core, data.path(), lo.id, mod_id).unwrap();

        assert!(
            !mods.join("sodium.jar").exists(),
            "enabled jar must leave mods/"
        );
        assert!(
            !mods.join("sodium.jar.disabled").exists(),
            "no disabled sibling either"
        );
        assert!(
            loadout::entries(&core, lo.id).unwrap().is_empty(),
            "row soft-deleted from the table"
        );
        let trash = data.path().join("trash");
        assert!(
            trash.is_dir()
                && fs::read_dir(&trash).unwrap().any(|e| e
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains("sodium")),
            "jar must sit in the data-root trash, not be deleted"
        );
    }

    #[test]
    fn removing_trashes_a_disabled_jar_out_of_mods() {
        let data = tempfile::tempdir().unwrap();
        let core = Core::open_in_memory().unwrap();
        let instance = tempfile::tempdir().unwrap();
        let mods = mods_dir(instance.path());
        fs::create_dir_all(&mods).unwrap();
        let _ = fabric_jar(&mods, "lithium.jar", "lithium", "Lithium", "0.12");
        let lo = loadout::create(&core, "minecraft", "Survie").unwrap();
        assert_eq!(sync_mods_dir(&core, lo.id, &mods).unwrap(), 1);
        let mod_id = loadout::entries(&core, lo.id).unwrap()[0].mod_id;
        assert!(toggle(&core, lo.id, mod_id, false).unwrap());
        assert!(mods.join("lithium.jar.disabled").is_file());

        supprimer(&core, data.path(), lo.id, mod_id).unwrap();

        assert!(!mods.join("lithium.jar").exists());
        assert!(
            !mods.join("lithium.jar.disabled").exists(),
            "disabled jar must leave mods/"
        );
        assert!(loadout::entries(&core, lo.id).unwrap().is_empty());
    }

    #[test]
    fn removing_a_virtual_loader_row_touches_no_file() {
        let data = tempfile::tempdir().unwrap();
        let core = Core::open_in_memory().unwrap();
        let lo = loadout::create(&core, "minecraft", "Survie").unwrap();
        let token = crate::branch_loader::source_token("neoforge", "26.3", Some("1.0"));
        loadout::import_mods(
            &core,
            lo.id,
            &[loadout::ImportEntry {
                name: "NeoForge".into(),
                source_path: PathBuf::from(&token),
                enabled: true,
                version: Some("1.0".into()),
            }],
        )
        .unwrap();
        let mod_id = loadout::entries(&core, lo.id).unwrap()[0].mod_id;

        supprimer(&core, data.path(), lo.id, mod_id).unwrap();

        assert!(loadout::entries(&core, lo.id).unwrap().is_empty());
        assert!(
            !data.path().join("trash").exists(),
            "virtual loader has no jar to trash"
        );
    }

    /// An archived row whose download is a real jar in `downloads`, filed
    /// into `loadout_id` (what a finished download looks like before any
    /// install). Returns the mod id and the archive path.
    fn archived_jar_row(core: &Core, loadout_id: i64, downloads: &Path) -> (i64, PathBuf) {
        let archive = fabric_jar(downloads, "sodium.jar", "sodium", "Sodium", "0.5.8");
        let size = i64::try_from(fs::metadata(&archive).unwrap().len()).unwrap();
        let download = modlab_core::download::capture_unmerged_with_origin(
            core,
            "https://example.test/sodium.jar",
            "sodium.jar",
            &archive,
            Some(size),
            None,
        )
        .unwrap()
        .id();
        let mod_id =
            modlab_core::download::attach_to_loadout(core, download, loadout_id, None).unwrap();
        (mod_id, archive)
    }

    /// C2b (was the C2-0 characterization): Activer/Désactiver on an ARCHIVED
    /// row whose archive is a `.jar` is refused, and the archive in the
    /// downloads folder keeps its name.
    #[test]
    fn set_enabled_on_an_archived_jar_row_is_refused_and_the_archive_stays() {
        let core = Core::open_in_memory().unwrap();
        let downloads = tempfile::tempdir().unwrap();
        let lo = loadout::create(&core, "minecraft", "Survie").unwrap();
        let (mod_id, archive) = archived_jar_row(&core, lo.id, downloads.path());
        let before = loadout::entries(&core, lo.id).unwrap();
        assert_eq!(before[0].status, loadout::STATUS_ARCHIVED);

        let err = toggle(&core, lo.id, mod_id, false).unwrap_err();

        assert!(err.contains("installe-le d'abord"), "{err}");
        assert!(archive.is_file(), "the archive keeps its name");
        assert!(!downloads.path().join("sodium.jar.disabled").exists());
        let after = loadout::entries(&core, lo.id).unwrap();
        assert_eq!(after[0].source_path, archive);
        assert_eq!(after[0].enabled, before[0].enabled);
    }

    /// C2b: a line already in the state asked for is left alone: no rename,
    /// nothing journaled.
    #[test]
    fn set_enabled_on_a_line_already_in_that_state_does_nothing() {
        let core = Core::open_in_memory().unwrap();
        let instance = tempfile::tempdir().unwrap();
        let mods = mods_dir(instance.path());
        fs::create_dir_all(&mods).unwrap();
        let _ = fabric_jar(&mods, "sodium.jar", "sodium", "Sodium", "0.5.8");
        let lo = loadout::create(&core, "minecraft", "Survie").unwrap();
        sync_mods_dir(&core, lo.id, &mods).unwrap();
        let mod_id = loadout::entries(&core, lo.id).unwrap()[0].mod_id;
        let journal = modlab_core::transaction::list(&core, 50).unwrap().len();

        assert!(!toggle(&core, lo.id, mod_id, true).unwrap());

        assert!(mods.join("sodium.jar").is_file());
        assert_eq!(
            modlab_core::transaction::list(&core, 50).unwrap().len(),
            journal,
            "nothing journaled"
        );
    }

    /// C2b: the jar is renamed first, then the row and the flag are written
    /// in one plan. When that write fails, the rename is undone: the file
    /// has its old name again and the row its old path and flag.
    #[test]
    fn a_database_failure_after_the_rename_puts_the_jar_back() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("modlab.db");
        let core = Core::open(&db_path).unwrap();
        let mods = mods_dir(&dir.path().join("instance"));
        fs::create_dir_all(&mods).unwrap();
        let _ = fabric_jar(&mods, "sodium.jar", "sodium", "Sodium", "0.5.8");
        let lo = loadout::create(&core, "minecraft", "Survie").unwrap();
        assert_eq!(sync_mods_dir(&core, lo.id, &mods).unwrap(), 1);
        let mod_id = loadout::entries(&core, lo.id).unwrap()[0].mod_id;
        // From now on, no `source_path` can be rewritten.
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER boom BEFORE UPDATE OF source_path ON mod_ \
                 BEGIN SELECT RAISE(ABORT, 'boom'); END;",
            )
            .unwrap();

        let err = toggle(&core, lo.id, mod_id, false).unwrap_err();

        assert!(err.contains("boom"), "{err}");
        assert!(mods.join("sodium.jar").is_file(), "the file is put back");
        assert!(!mods.join("sodium.jar.disabled").exists());
        let rows = loadout::entries(&core, lo.id).unwrap();
        assert!(rows[0].enabled, "the flag was not flipped");
        assert!(rows[0]
            .source_path
            .to_string_lossy()
            .ends_with("sodium.jar"));
    }

    /// C2b: a failure of the plan's check (here the flag write is undone by a
    /// trigger) also puts the jar and the row back.
    #[test]
    fn a_failed_check_after_the_rename_puts_the_jar_back() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("modlab.db");
        let core = Core::open(&db_path).unwrap();
        let mods = mods_dir(&dir.path().join("instance"));
        fs::create_dir_all(&mods).unwrap();
        let _ = fabric_jar(&mods, "sodium.jar", "sodium", "Sodium", "0.5.8");
        let lo = loadout::create(&core, "minecraft", "Survie").unwrap();
        sync_mods_dir(&core, lo.id, &mods).unwrap();
        let mod_id = loadout::entries(&core, lo.id).unwrap()[0].mod_id;
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER keep AFTER UPDATE OF enabled ON loadout_entry \
                 BEGIN UPDATE loadout_entry SET enabled = 1 \
                 WHERE loadout_id = NEW.loadout_id AND mod_id = NEW.mod_id; END;",
            )
            .unwrap();

        let err = toggle(&core, lo.id, mod_id, false).unwrap_err();

        assert!(err.contains("vérification échouée"), "{err}");
        assert!(mods.join("sodium.jar").is_file(), "the file is put back");
        assert!(!mods.join("sodium.jar.disabled").exists());
        let rows = loadout::entries(&core, lo.id).unwrap();
        assert!(rows[0]
            .source_path
            .to_string_lossy()
            .ends_with("sodium.jar"));
    }

    /// C2b, branches: the flag is per branch, the jar is shared. Disabling in
    /// one branch renames the shared file and the shared `source_path`; the
    /// other branch keeps `enabled = true` and nothing resynchronises it
    /// (no branch change touches files). FROZEN as it is today. Activer in
    /// that other branch repairs the file (the adapter is asked even though
    /// the flag already says enabled).
    #[test]
    fn a_forked_branch_keeps_its_flag_when_the_shared_file_is_renamed() {
        let core = Core::open_in_memory().unwrap();
        let instance = tempfile::tempdir().unwrap();
        let mods = mods_dir(instance.path());
        fs::create_dir_all(&mods).unwrap();
        let _ = fabric_jar(&mods, "sodium.jar", "sodium", "Sodium", "0.5.8");
        let main = loadout::create(&core, "minecraft", "Survie").unwrap();
        sync_mods_dir(&core, main.id, &mods).unwrap();
        let mod_id = loadout::entries(&core, main.id).unwrap()[0].mod_id;
        let fork = loadout::create_branch(&core, main.id, "essai").unwrap();

        assert!(toggle(&core, main.id, mod_id, false).unwrap());

        let in_main = loadout::entries(&core, main.id).unwrap().remove(0);
        let in_fork = loadout::entries(&core, fork.id).unwrap().remove(0);
        assert!(!in_main.enabled);
        assert!(in_fork.enabled, "the other branch still says enabled");
        assert!(mods.join("sodium.jar.disabled").is_file());
        assert!(!mods.join("sodium.jar").exists(), "while the file is off");
        assert_eq!(in_fork.source_path, in_main.source_path, "shared row");

        // Activer in the fork: the flag already matches, the file is repaired.
        assert!(toggle(&core, fork.id, mod_id, true).unwrap());
        assert!(mods.join("sodium.jar").is_file());
        // ... and now the main branch says disabled over an enabled file.
        assert!(!loadout::entries(&core, main.id).unwrap()[0].enabled);
    }

    /// C2b: a virtual loader line only flips the flag; its token stays.
    #[test]
    fn set_enabled_on_a_virtual_loader_row_flips_only_the_flag() {
        let core = Core::open_in_memory().unwrap();
        let lo = loadout::create(&core, "minecraft", "Survie").unwrap();
        let token = crate::branch_loader::source_token("neoforge", "26.3", Some("1.0"));
        loadout::import_mods(
            &core,
            lo.id,
            &[loadout::ImportEntry {
                name: "NeoForge".into(),
                source_path: PathBuf::from(&token),
                enabled: true,
                version: Some("1.0".into()),
            }],
        )
        .unwrap();
        let mod_id = loadout::entries(&core, lo.id).unwrap()[0].mod_id;

        assert!(toggle(&core, lo.id, mod_id, false).unwrap());

        let rows = loadout::entries(&core, lo.id).unwrap();
        assert!(!rows[0].enabled);
        assert_eq!(rows[0].source_path.to_string_lossy(), token);
    }

    fn minecraft_registry() -> modlab_core::adapter_registry::AdapterRegistry {
        modlab_core::adapter_registry::AdapterRegistry::new(vec![&crate::MinecraftAdapter])
    }

    /// Supprimer, through the Core's one orchestration (this crate no longer
    /// has a removal of its own).
    fn supprimer(
        core: &Core,
        data_root: &Path,
        loadout_id: i64,
        mod_id: i64,
    ) -> modlab_core::Result<modlab_core::mod_lifecycle::Removal> {
        modlab_core::mod_lifecycle::remove(
            core,
            &minecraft_registry(),
            data_root,
            loadout_id,
            mod_id,
        )
    }

    /// Activer/Désactiver, through the Core's one orchestration. `true` when
    /// something changed.
    fn toggle(core: &Core, loadout_id: i64, mod_id: i64, enabled: bool) -> Result<bool, String> {
        modlab_core::mod_lifecycle::set_enabled(
            core,
            &minecraft_registry(),
            &std::env::temp_dir(),
            loadout_id,
            mod_id,
            enabled,
        )
        .map_err(|e| e.to_string())
    }

    /// C2a (was `remove_mod_on_an_archived_row_trashes_an_archive_shared_with_
    /// another_instance`): removing an ARCHIVED row whose `.jar` archive is
    /// also used by another instance leaves the shared archive where it is,
    /// and the other line keeps pointing at a file that exists.
    #[test]
    fn removing_an_archived_row_keeps_an_archive_shared_with_another_instance() {
        let data = tempfile::tempdir().unwrap();
        let core = Core::open_in_memory().unwrap();
        let downloads = data.path().join("downloads");
        fs::create_dir_all(&downloads).unwrap();
        let first = loadout::create(&core, "minecraft", "Un").unwrap();
        let second = loadout::create(&core, "minecraft", "Deux").unwrap();
        let (first_mod, archive) = archived_jar_row(&core, first.id, &downloads);
        // The second instance gets its own line on the very same file, as a
        // reused known archive does.
        let download = modlab_core::download::capture_unmerged_with_origin(
            &core,
            "https://example.test/sodium-again.jar",
            "sodium.jar",
            &archive,
            None,
            None,
        )
        .unwrap()
        .id();
        let second_mod =
            modlab_core::download::attach_to_loadout(&core, download, second.id, None).unwrap();
        assert_ne!(first_mod, second_mod);

        let removal = modlab_core::mod_lifecycle::remove(
            &core,
            &minecraft_registry(),
            data.path(),
            first.id,
            first_mod,
        )
        .unwrap();

        assert!(loadout::entries(&core, first.id).unwrap().is_empty());
        assert_eq!(
            removal.archive,
            modlab_core::mod_lifecycle::ArchiveOutcome::Kept
        );
        assert!(archive.is_file(), "the shared archive did not move");
        assert!(
            !data.path().join("trash").exists(),
            "nothing went to the trash"
        );
        let other = loadout::entries(&core, second.id).unwrap();
        assert_eq!(other.len(), 1, "the other instance still lists its line");
        assert_eq!(other[0].archive_path.as_deref(), Some(archive.as_path()));
        assert!(other[0].archive_path.as_deref().unwrap().is_file());
    }

    /// C2a: the last instance to use a `.jar` archive takes it to the trash
    /// with the row, whatever the archive's extension (here `.jar`).
    #[test]
    fn removing_the_last_archived_jar_row_trashes_the_archive() {
        let data = tempfile::tempdir().unwrap();
        let core = Core::open_in_memory().unwrap();
        let downloads = data.path().join("downloads");
        fs::create_dir_all(&downloads).unwrap();
        let lo = loadout::create(&core, "minecraft", "Survie").unwrap();
        let (mod_id, archive) = archived_jar_row(&core, lo.id, &downloads);

        modlab_core::mod_lifecycle::remove(
            &core,
            &minecraft_registry(),
            data.path(),
            lo.id,
            mod_id,
        )
        .unwrap();

        assert!(!archive.exists());
        assert!(fs::read_dir(data.path().join("trash")).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains("sodium")));
    }

    // ---- Forge detection (lot C3c: `mcmod.info` is read).

    const LEGACY_FORGE_INFO: &str =
        r#"[{"modid":"oldmod","name":"Old Mod","version":"1.2.0","mcversion":"1.7.10"}]"#;

    /// A pre-1.13 Forge jar declares itself in `mcmod.info`: it is read as
    /// Forge, with its name and version, and so is the instance.
    #[test]
    fn a_legacy_forge_jar_with_only_mcmod_info_is_detected_as_forge() {
        let dir = tempfile::tempdir().unwrap();
        let mods = dir.path().join("mods");
        fs::create_dir_all(&mods).unwrap();
        let jar = jar_with(
            &mods,
            "oldmod-1.7.10-1.2.0.jar",
            &[
                ("mcmod.info", LEGACY_FORGE_INFO),
                ("com/example/OldMod.class", "bytes"),
            ],
        );

        let (loader, name, version) = read_jar(&jar).unwrap().unwrap();
        assert_eq!(loader, ModLoader::Forge);
        assert_eq!(name, "Old Mod");
        assert_eq!(version.as_deref(), Some("1.2.0"));

        let scanned = scan_dir(&mods).unwrap();
        assert_eq!(scanned.mods.len(), 1);
        assert_eq!(scanned.mods[0].loader, ModLoader::Forge);
        assert_eq!(scanned.mods[0].name, "Old Mod");
        assert_eq!(scanned.loader, ModLoader::Forge);
    }

    /// The `{"modList":[...]}` shape and a malformed file (trailing comma,
    /// raw line break in a string) are read too; an unreadable one is
    /// unknown, not an error.
    #[test]
    fn mcmod_info_shapes_and_broken_json_are_tolerated() {
        let dir = tempfile::tempdir().unwrap();
        let mods = dir.path().join("mods");
        fs::create_dir_all(&mods).unwrap();
        let wrapped = jar_with(
            &mods,
            "a.jar",
            &[(
                "mcmod.info",
                r#"{"modinfoversion":2,"modList":[{"modid":"a","name":"Mod A","version":"3"}]}"#,
            )],
        );
        assert_eq!(read_jar(&wrapped).unwrap().unwrap().1, "Mod A");
        let broken = jar_with(
            &mods,
            "b.jar",
            &[(
                "mcmod.info",
                "[{\"modid\":\"b\",\"name\":\"Mod B\",\"description\":\"line one\nline two\",},]",
            )],
        );
        assert_eq!(read_jar(&broken).unwrap().unwrap().1, "Mod B");
        let garbage = jar_with(&mods, "c.jar", &[("mcmod.info", "{ not json at all")]);
        assert!(read_jar(&garbage).unwrap().is_none());
    }

    /// Forge is recognised only through a `[[mods]]` entry of
    /// `META-INF/mods.toml`: the file alone, or one without that table, is not
    /// enough. The same goes for an unreadable one.
    #[test]
    fn a_mods_toml_without_a_mods_entry_is_not_detected_as_forge_current_behavior() {
        let dir = tempfile::tempdir().unwrap();
        let no_table = jar_with(
            dir.path(),
            "a.jar",
            &[("META-INF/mods.toml", "modLoader=\"javafml\"\n")],
        );
        let broken = jar_with(
            dir.path(),
            "b.jar",
            &[("META-INF/mods.toml", "this is [not toml")],
        );

        assert!(read_jar(&no_table).unwrap().is_none());
        assert!(read_jar(&broken).unwrap().is_none());
    }

    /// A jar that carries both a Fabric manifest and a Forge one is reported as
    /// Fabric by `read_jar` (one loader only, the first that matches).
    #[test]
    fn a_jar_with_fabric_and_forge_manifests_is_reported_as_fabric_current_behavior() {
        let dir = tempfile::tempdir().unwrap();
        let jar = jar_with(
            dir.path(),
            "both.jar",
            &[
                (
                    "fabric.mod.json",
                    r#"{"schemaVersion":1,"id":"both","name":"Both","version":"1.0"}"#,
                ),
                (
                    "META-INF/mods.toml",
                    "[[mods]]\nmodId=\"both\"\nversion=\"1.0\"\ndisplayName=\"Both\"\n",
                ),
            ],
        );

        let (loader, _, _) = read_jar(&jar).unwrap().unwrap();

        assert_eq!(loader, ModLoader::Fabric);
    }

    #[test]
    fn importing_twice_under_one_name_is_refused_and_leaves_one_instance() {
        let core = Core::open_in_memory().unwrap();
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("mods")).unwrap();
        assert!(import_instance(&core, root.path(), "Pack").is_err());
        assert!(loadout::list(&core).unwrap().is_empty());

        fabric_jar(
            &root.path().join("mods"),
            "sodium.jar",
            "sodium",
            "Sodium",
            "1",
        );
        let (first, n1) = import_instance(&core, root.path(), "Pack").unwrap();
        let events = core.event_count().unwrap();
        let second = import_instance(&core, root.path(), "pack");

        assert_eq!(n1, 1);
        assert!(second.unwrap_err().contains("déjà ce nom"));
        let live = loadout::list(&core).unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].instance_id, first.instance_id);
        assert_eq!(loadout::entries(&core, first.id).unwrap().len(), 1);
        assert_eq!(core.event_count().unwrap(), events, "nothing journaled");
        assert!(root.path().join("mods").join("sodium.jar").is_file());
    }

    #[test]
    fn import_in_creates_the_folder_and_a_failed_folder_leaves_nothing() {
        let core = Core::open_in_memory().unwrap();
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("mods")).unwrap();
        fabric_jar(
            &root.path().join("mods"),
            "sodium.jar",
            "sodium",
            "Sodium",
            "1",
        );
        let scratch = tempfile::tempdir().unwrap();

        // The data root is a file: the folder cannot be made, nothing is kept.
        let blocked = scratch.path().join("blocked");
        fs::write(&blocked, b"x").unwrap();
        assert!(import_instance_in(&core, &blocked, root.path(), "Pack").is_err());
        assert!(loadout::list(&core).unwrap().is_empty());
        assert_eq!(core.event_count().unwrap(), 0);

        let (created, n) = import_instance_in(&core, scratch.path(), root.path(), "Pack").unwrap();
        assert_eq!(n, 1);
        let own = instance_root::stored_instance_root(&core, created.instance_id)
            .unwrap()
            .unwrap();
        assert!(own.join("mods").is_dir());
        assert!(
            root.path().join("mods").join("sodium.jar").is_file(),
            "the source jars are not touched"
        );
    }
}
