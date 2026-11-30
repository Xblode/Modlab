//! Install an archived mod: inspect, prepare, commit. The same steps for
//! every game; what a game does with the files is its adapter's business.
//!
//! The flow is split so a client can keep the database lock where it
//! belongs:
//!
//! 1. [`begin_inspection`] / [`InstallJob::load`] read what they need from
//!    the database (the caller holds the lock) and return owned data;
//! 2. [`PendingInspection::stage`] and [`InstallJob::prepare`] copy files
//!    with no lock held;
//! 3. [`InstallJob::commit`] runs plan → apply → verify → commit-or-rollback
//!    through [`crate::install`] (the caller holds the lock again).
//!
//! Nothing here deletes: a file that must go is moved to the internal trash.

use std::path::{Path, PathBuf};

use crate::adapter_registry::AdapterRegistry;
use crate::download::ArchivedMod;
use crate::game_adapter::{
    ArchiveSource, BranchFileState, GameAdapter, PrepareInstall, PreparedMod, StagedMod,
};
use crate::instance_root::InstallTarget;
use crate::progress::ProgressFn;
use crate::{download_page, files, install, loadout, mod_measure, Core};

/// Where a mod's temporary (unpacked) copy lives: `<data root>/staging/<mod id>`.
#[must_use]
pub fn staging_dir(data_root: &Path, mod_id: i64) -> PathBuf {
    data_root.join("staging").join(mod_id.to_string())
}

/// A path that came from the interface is trusted only when it sits under
/// this mod's own temporary folder (`<data root>/staging/<mod id>`). The
/// temporary folder of another mod does not count, and neither does a `..`
/// that climbs out of it: both sides are canonicalized first.
///
/// `also_allowed` is one extra path accepted as is: a game that installs the
/// downloaded file itself (a Minecraft `.jar`) has no unpacked copy, so its
/// content root is the archive.
pub fn ensure_under_staging(
    data_root: &Path,
    mod_id: i64,
    path: &Path,
    also_allowed: Option<&Path>,
) -> Result<(), String> {
    let content = std::fs::canonicalize(path).map_err(|_| {
        "L'archive extraite est introuvable dans le dossier temporaire.".to_string()
    })?;
    let is_the_archive = also_allowed
        .and_then(|archive| std::fs::canonicalize(archive).ok())
        .is_some_and(|archive| archive == content);
    if is_the_archive {
        return Ok(());
    }
    let stage = std::fs::canonicalize(staging_dir(data_root, mod_id))
        .map_err(|_| "Le dossier temporaire de ce mod est introuvable.".to_string())?;
    if content.starts_with(&stage) {
        Ok(())
    } else {
        Err(
            "Ce chemin n'est pas dans le dossier temporaire de ce mod : installation refusée."
                .into(),
        )
    }
}

/// The adapter of the game the mod's instance belongs to.
pub fn adapter_for_mod(
    core: &Core,
    registry: &AdapterRegistry,
    mod_id: i64,
) -> Result<&'static dyn GameAdapter, String> {
    let loadout_id = core
        .loadout_id_for_mod(mod_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "Ce mod n'est dans aucune instance.".to_string())?;
    registry
        .for_loadout(core, loadout_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "Ce jeu ne sait pas installer une archive.".to_string())
}

/// What an inspection needs from the database. Unpacking is done by
/// [`Self::stage`], with no lock held.
pub struct PendingInspection {
    pending: ArchivedMod,
    adapter: &'static dyn GameAdapter,
}

/// Refuse to unpack an archive whose file is smaller than the size recorded
/// at download time (a transfer that was cut short).
fn ensure_archive_complete(core: &Core, mod_id: i64, archive_path: &Path) -> Result<(), String> {
    let recorded = core
        .select_linked_download_size(mod_id)
        .map_err(|e| e.to_string())?;
    crate::archive::ensure_complete(archive_path, recorded).map_err(|e| e.to_string())
}

/// Look the archive and its game up. The caller holds the database lock.
pub fn begin_inspection(
    core: &Core,
    registry: &AdapterRegistry,
    mod_id: i64,
) -> Result<PendingInspection, String> {
    let pending = crate::download::archived_mod(core, mod_id).map_err(|e| e.to_string())?;
    ensure_archive_complete(core, mod_id, &pending.archive_path)?;
    let adapter = adapter_for_mod(core, registry, mod_id)?;
    Ok(PendingInspection { pending, adapter })
}

impl PendingInspection {
    /// Unpack and classify, as the game does. A previous temporary folder of
    /// this mod goes to the trash first (the adapter does that). `progress`
    /// is told `(bytes unpacked, total)`; it is the slow part of an install.
    pub fn stage(
        &self,
        data_root: &Path,
        mod_id: i64,
        progress: Option<&ProgressFn<'_>>,
    ) -> Result<StagedMod, String> {
        self.adapter.stage_archive(
            data_root,
            mod_id,
            &ArchiveSource {
                name: &self.pending.name,
                archive_path: &self.pending.archive_path,
                progress,
            },
        )
    }
}

/// What a guided installer needs to know about the branch it joins: which
/// files are already there, and the game version when it could be read.
pub struct GuidedBranch {
    file_state: Box<dyn Fn(&str) -> BranchFileState>,
    game_version: Option<String>,
}

impl GuidedBranch {
    #[must_use]
    pub fn new(
        file_state: impl Fn(&str) -> BranchFileState + 'static,
        game_version: Option<String>,
    ) -> Self {
        Self {
            file_state: Box::new(file_state),
            game_version,
        }
    }
}

/// Reads the branch a guided install joins. Runs with the database lock held.
pub type ReadBranch<'a> = dyn Fn(&Core) -> Result<GuidedBranch, String> + 'a;

/// Everything one install reads from the database, owned, so the copy can
/// run without the lock.
pub struct InstallJob {
    adapter: &'static dyn GameAdapter,
    pending: ArchivedMod,
    target: Option<InstallTarget>,
    branch: Option<GuidedBranch>,
    mod_id: i64,
    loadout_id: i64,
    dest: PathBuf,
}

impl InstallJob {
    /// Read the archive row, the game and the instance folders. The caller
    /// holds the database lock. `guided` makes this a guided install (a
    /// FOMOD wizard) and reads the branch state through the given function.
    pub fn load(
        core: &Core,
        registry: &AdapterRegistry,
        data_root: &Path,
        mod_id: i64,
        loadout_id: i64,
        guided: Option<&ReadBranch<'_>>,
    ) -> Result<Self, String> {
        let pending = crate::download::archived_mod(core, mod_id).map_err(|e| e.to_string())?;
        ensure_archive_complete(core, mod_id, &pending.archive_path)?;
        let adapter = registry
            .for_loadout(core, loadout_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "Ce jeu ne sait pas installer une archive.".to_string())?;
        let target = crate::instance_root::install_target(core, registry, data_root, loadout_id)
            .map_err(|e| e.to_string())?;
        let branch = guided.map(|read| read(core)).transpose()?;
        Ok(Self {
            adapter,
            pending,
            target,
            branch,
            mod_id,
            loadout_id,
            dest: install::mod_dir(data_root, mod_id),
        })
    }

    /// Copy the files into place, no database access. `content_root` came
    /// from the interface: it has to be this mod's own temporary folder (or,
    /// for a plain install, the archive itself). `progress` is told
    /// `(bytes copied, total)`; a move within one volume reports nothing.
    pub fn prepare(
        &self,
        data_root: &Path,
        content_root: &Path,
        picked: &[String],
        progress: Option<&ProgressFn<'_>>,
    ) -> Result<PreparedMod, String> {
        let archive = self
            .branch
            .is_none()
            .then_some(self.pending.archive_path.as_path());
        ensure_under_staging(data_root, self.mod_id, content_root, archive)?;

        let target = self.target.as_ref();
        let missing = |_: &str| BranchFileState::Missing;
        let branch_file: &dyn Fn(&str) -> BranchFileState = match &self.branch {
            Some(branch) => &*branch.file_state,
            None => &missing,
        };
        let job = PrepareInstall {
            data_root,
            mod_id: self.mod_id,
            name: &self.pending.name,
            archive_path: &self.pending.archive_path,
            content_root,
            dest: &self.dest,
            instance_root: target.map(|target| target.instance_root.as_path()),
            mods_dir: target.map(|target| target.mods_dir.as_path()),
            resource_packs: target.map(|target| target.resource_packs.as_path()),
            shader_packs: target.map(|target| target.shader_packs.as_path()),
            picked,
            game_version: self
                .branch
                .as_ref()
                .and_then(|branch| branch.game_version.as_deref()),
            branch_file,
            progress,
        };
        match &self.branch {
            Some(_) => self.adapter.prepare_guided(&job),
            None => self.adapter.prepare_install(&job),
        }
    }

    /// Record the install: plan → apply → verify, then commit or roll back.
    /// The caller holds the database lock. The mod must still be an archived
    /// row of this instance: the copy ran without the lock, so a refusal here
    /// puts the prepared files back (directory) or in the trash (files).
    pub fn commit(
        &self,
        core: &Core,
        data_root: &Path,
        prepared: PreparedMod,
    ) -> Result<(), String> {
        if !self.is_in_loadout(core)? {
            abandon(data_root, prepared);
            return Err(
                "Ce mod n'est plus une archive en attente dans cette instance — installation annulée."
                    .into(),
            );
        }
        commit_prepared(core, data_root, self.loadout_id, self.mod_id, prepared)?;
        // A game whose installed files are live (Minecraft's jars) starts the
        // line enabled: a fresh row is born disabled because an archive
        // deploys nothing, and nothing else would turn it on.
        if self.adapter.enabled_once_installed() {
            if let Err(err) = loadout::set_enabled(core, self.loadout_id, self.mod_id, true) {
                eprintln!("[install] case non cochée : {err}");
            }
        }
        // Whatever started the install (the button, the automatic cycle), the
        // line is sorted again from its archive, so an installed pack is never
        // left on the Mods page.
        if let Err(err) = download_page::judge_mod(core, self.adapter, self.loadout_id, self.mod_id)
        {
            eprintln!("[install] page non mémorisée : {err}");
        }
        // Sizes and dates only. Archive walks and category resolution wait
        // for the branch hydration the client runs later.
        mod_measure::refresh_one(core, self.mod_id).map_err(|e| e.to_string())
    }

    /// Move the temporary folder to the trash once the install is recorded.
    pub fn discard_stage(&self, data_root: &Path) {
        self.adapter.discard_stage(data_root, self.mod_id);
    }

    fn is_in_loadout(&self, core: &Core) -> Result<bool, String> {
        let rows = loadout::entries(core, self.loadout_id).map_err(|e| e.to_string())?;
        Ok(rows.iter().any(|row| row.mod_id == self.mod_id))
    }
}

fn commit_prepared(
    core: &Core,
    data_root: &Path,
    loadout_id: i64,
    mod_id: i64,
    prepared: PreparedMod,
) -> Result<(), String> {
    match prepared {
        PreparedMod::Directory {
            dest,
            swap,
            adjustments,
        } => install::commit_prepared_install(core, loadout_id, mod_id, &dest, adjustments, swap)
            .map_err(|e| e.to_string()),
        PreparedMod::Files {
            primary,
            placed,
            adjustments,
        } => {
            let committed =
                install::commit_placed_path(core, loadout_id, mod_id, &primary, adjustments);
            if let Err(err) = committed {
                trash_placed(data_root, &placed);
                return Err(err.to_string());
            }
            Ok(())
        }
    }
}

/// Undo a prepared install nobody will commit.
fn abandon(data_root: &Path, prepared: PreparedMod) {
    match prepared {
        PreparedMod::Directory { swap, .. } => drop(swap),
        PreparedMod::Files { placed, .. } => trash_placed(data_root, &placed),
    }
}

fn trash_placed(data_root: &Path, placed: &[PathBuf]) {
    for path in placed {
        if path.exists() {
            let _ = files::move_to_trash(data_root, path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn an_archive_smaller_than_its_recorded_download_size_is_refused() {
        let core = Core::open_in_memory().unwrap();
        let lo = loadout::create(&core, "skyrimse", "Main").unwrap();
        let dir = tempfile::tempdir().unwrap();
        // `.rar`: a format whose content is not read, so only the size speaks.
        let path = dir.path().join("big.rar");
        let started = crate::download::begin(
            &core,
            "https://example.test/big.rar",
            "big.rar",
            &path,
            lo.id,
        )
        .unwrap();
        // The row says 5 Mo were downloaded; only 1 Mo is on disk.
        crate::download::complete(&core, started.download_id, Some(5 * 1_048_576), None, None)
            .unwrap();
        fs::write(&path, vec![0_u8; 1_048_576]).unwrap();

        let err = ensure_archive_complete(&core, started.mod_id, &path).unwrap_err();
        assert!(err.contains("incomplète (1.0 Mo sur 5.0 Mo)"), "{err}");

        fs::write(&path, vec![0_u8; 5 * 1_048_576]).unwrap();
        ensure_archive_complete(&core, started.mod_id, &path).unwrap();
    }

    #[test]
    fn a_cut_zip_is_refused_even_when_its_recorded_size_is_the_cut_size() {
        use std::io::Write;
        let core = Core::open_in_memory().unwrap();
        let lo = loadout::create(&core, "skyrimse", "Main").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cut.zip");
        let mut writer = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        writer
            .start_file("a.bin", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(&vec![7_u8; 40_000]).unwrap();
        writer.finish().unwrap();
        let bytes = fs::read(&path).unwrap();
        fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
        let cut_size = i64::try_from(fs::metadata(&path).unwrap().len()).unwrap();

        let started = crate::download::begin(
            &core,
            "https://example.test/cut.zip",
            "cut.zip",
            &path,
            lo.id,
        )
        .unwrap();
        crate::download::complete(&core, started.download_id, Some(cut_size), None, None).unwrap();

        let err = ensure_archive_complete(&core, started.mod_id, &path).unwrap_err();
        assert!(err.contains("incomplète ou abîmée"), "{err}");
        fs::write(&path, &bytes).unwrap();
        ensure_archive_complete(&core, started.mod_id, &path).unwrap();
    }

    #[test]
    fn only_this_mods_own_stage_is_accepted() {
        let data = tempfile::tempdir().unwrap();
        let mine = staging_dir(data.path(), 7);
        let other = staging_dir(data.path(), 8);
        fs::create_dir_all(mine.join("inner")).unwrap();
        fs::create_dir_all(&other).unwrap();
        let elsewhere = data.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();

        ensure_under_staging(data.path(), 7, &mine, None).unwrap();
        ensure_under_staging(data.path(), 7, &mine.join("inner"), None).unwrap();
        for bad in [
            &other,
            &elsewhere,
            &data.path().join("staging"),
            &mine.join("..").join("8"),
            &mine.join("missing"),
        ] {
            let err = ensure_under_staging(data.path(), 7, bad, None).unwrap_err();
            assert!(err.contains("temporaire"), "{bad:?}: {err}");
        }
        // `staging/70` is not `staging/7` with a longer name.
        let lookalike = staging_dir(data.path(), 70);
        fs::create_dir_all(&lookalike).unwrap();
        assert!(ensure_under_staging(data.path(), 7, &lookalike, None).is_err());
    }

    #[test]
    fn a_mod_with_no_stage_has_nothing_to_accept() {
        let data = tempfile::tempdir().unwrap();
        let err = ensure_under_staging(data.path(), 1, data.path(), None).unwrap_err();
        assert!(err.contains("temporaire"), "{err}");
    }

    #[test]
    fn the_archive_itself_is_accepted_only_when_the_caller_names_it() {
        let data = tempfile::tempdir().unwrap();
        fs::create_dir_all(staging_dir(data.path(), 3)).unwrap();
        let jar = data.path().join("downloads").join("a.jar");
        fs::create_dir_all(jar.parent().unwrap()).unwrap();
        fs::write(&jar, b"x").unwrap();
        let other = data.path().join("downloads").join("b.jar");
        fs::write(&other, b"x").unwrap();

        assert!(ensure_under_staging(data.path(), 3, &jar, None).is_err());
        ensure_under_staging(data.path(), 3, &jar, Some(&jar)).unwrap();
        assert!(ensure_under_staging(data.path(), 3, &other, Some(&jar)).is_err());
    }
}
