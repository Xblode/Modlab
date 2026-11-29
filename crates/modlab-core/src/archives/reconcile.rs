//! AP3: the background pass over archives that were already there.
//!
//! Archives recorded before the content hash existed have none, some files
//! were cut by an interrupted transfer, some are gone, and a few mods stayed
//! « downloading » after an old bug. [`run_pass`] settles all of that, one
//! archive at a time:
//!
//! 1. **Stale downloads** (a mod still `downloading` with no transfer under way):
//!    a whole file (index readable, expected size reached) is promoted like a
//!    finished download ([`download::complete`]); anything else becomes an
//!    `archived` line whose archive is `incomplete` (« à retélécharger »).
//!    Nothing is deleted, line or file.
//! 2. **Missing files**: a `ready` archive whose file is gone becomes `missing`.
//! 3. **Each archive** `ready` without a hash, and each `missing` or
//!    `incomplete` one whose file is there (again): a cut or unreadable file is
//!    `incomplete` and kept; a whole one is hashed. A hash already on file with
//!    the same size is a duplicate: the older row stays, the other file goes to
//!    the internal trash, rows are pointed at the kept archive, and a second line
//!    for the same mod in an instance is hidden (all of it
//!    [`super::verify::finish_background`], the decision AP2 takes after a
//!    download).
//!
//! The database lock is held for the short steps only (choosing, deciding,
//! writing). Reading a file, the slow part, happens with the lock free. The
//! pass can be stopped between two chunks of a read and resumes where it left
//! off at the next start: an archive that has its hash is never read again,
//! and nothing is kept in memory between runs. When the pass did something it
//! writes one journal entry, `archives.reconciled`; when it did nothing it
//! writes nothing.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use rusqlite::OptionalExtension;

use crate::archive::{check_integrity, Integrity};
use crate::transaction::Transaction;
use crate::{download, Core, CoreError, Result};

use super::verify::{compute_hash_until, finish_background, Hashed, Verdict, VerifyJob};
use super::{
    attach_download, attach_mod, clear_hash, disk_size, file_stamp, get, judged_stamp, register,
    register_incomplete, set_judged, set_state_and_size, transfer_under_way, Archive, ArchiveState,
};

/// The safety copy of the database taken before the first change a pass makes.
const BACKUP_SUFFIX: &str = ".before-reconcile.bak";

/// How long the pass waits before it looks again while it is paused.
pub(super) const PAUSE_POLL: Duration = Duration::from_millis(500);

fn never() -> bool {
    false
}

fn no_transfer(_download_id: i64) -> bool {
    false
}

fn no_background(_on: bool) {}

/// Ends the host's low-priority mode when the read it surrounds is over, on
/// every path out of it.
struct EndBackground<'a>(&'a dyn Fn(bool));

impl Drop for EndBackground<'_> {
    fn drop(&mut self) {
        (self.0)(false);
    }
}

/// What the host tells the pass while it runs.
pub struct Control<'a> {
    stop: &'a AtomicBool,
    paused: &'a dyn Fn() -> bool,
    live_transfer: &'a dyn Fn(i64) -> bool,
    background: &'a dyn Fn(bool),
}

impl<'a> Control<'a> {
    /// A pass that runs until `stop` is raised (the app is closing) or it is done.
    #[must_use]
    pub fn new(stop: &'a AtomicBool) -> Self {
        Self {
            stop,
            paused: &never,
            live_transfer: &no_transfer,
            background: &no_background,
        }
    }

    /// `background(true)` is called just before the pass reads a file and
    /// `background(false)` right after, never while the database lock is held:
    /// the host lowers its thread to background priority for the read only, so
    /// that waiting for the lock never happens at low priority.
    #[must_use]
    pub fn background_mode(mut self, background: &'a dyn Fn(bool)) -> Self {
        self.background = background;
        self
    }

    /// Run a read (file bytes or an archive index) in background mode.
    fn reading<T>(&self, job: impl FnOnce() -> T) -> T {
        (self.background)(true);
        let _end = EndBackground(self.background);
        job()
    }

    /// The pass waits, between two archives, for as long as `paused` says true
    /// (a game is running). A read already under way is finished first.
    #[must_use]
    pub fn pause_while(mut self, paused: &'a dyn Fn() -> bool) -> Self {
        self.paused = paused;
        self
    }

    /// `live_transfer(download_id)` is true while a transfer of this run is
    /// writing that ledger row's file: its mod is not a stale download and its
    /// file is not judged.
    #[must_use]
    pub fn live_transfers(mut self, live_transfer: &'a dyn Fn(i64) -> bool) -> Self {
        self.live_transfer = live_transfer;
        self
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Block while paused. False when the pass was stopped meanwhile.
    fn wait_turn(&self) -> bool {
        while (self.paused)() && !self.stopped() {
            std::thread::sleep(PAUSE_POLL);
        }
        !self.stopped()
    }
}

/// Two archives with the same content: the name that stayed and the name that
/// went to the trash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedPair {
    pub kept: String,
    pub trashed: String,
}

/// What a pass did. The names are file names for archives and mod names for
/// lines. [`Report::is_empty`] is true when it did nothing (no journal entry).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    /// Archives whose content hash was computed and recorded.
    pub hashed: usize,
    pub merged: Vec<MergedPair>,
    /// Second lines for a mod an instance already had, hidden (recoverable).
    pub retired_lines: Vec<String>,
    /// Archives found cut or unreadable: `incomplete`, kept.
    pub cut: Vec<String>,
    /// Archives whose file was not there: `missing`.
    pub missing: Vec<String>,
    /// `missing` or `incomplete` archives whose file is there again.
    pub revived: Vec<String>,
    /// Stale downloads promoted to archived mods.
    pub promoted: Vec<String>,
    /// Stale downloads whose file is not whole: « à retélécharger ».
    pub to_redownload: Vec<String>,
    /// What could not be done (the file stays where it is).
    pub problems: Vec<String>,
    /// The pass was stopped before the end. Not a reason to write an entry.
    pub interrupted: bool,
    /// The safety copy of the database made by this pass, just before its
    /// first change (once: a copy already there is left alone).
    pub backup: Option<PathBuf>,
    backup_done: bool,
}

impl Report {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.hashed == 0
            && self.merged.is_empty()
            && self.retired_lines.is_empty()
            && self.cut.is_empty()
            && self.missing.is_empty()
            && self.revived.is_empty()
            && self.promoted.is_empty()
            && self.to_redownload.is_empty()
            && self.problems.is_empty()
            && self.backup.is_none()
    }
}

/// Before the first change a pass makes, copy the database next to itself
/// (`<db>.before-reconcile.bak`, once, checked). If the copy cannot be made the
/// pass stops with an error, having changed nothing, and says so in the
/// journal. An in-memory database (tests) has nothing to copy.
fn backup_first(core: &Core, report: &mut Report) -> Result<()> {
    if report.backup_done {
        return Ok(());
    }
    let Some(db_path) = core.db.path().filter(|path| !path.is_empty()) else {
        report.backup_done = true;
        return Ok(());
    };
    match crate::db_backup::copy_once(&core.db, Path::new(db_path), BACKUP_SUFFIX) {
        Ok(backup) => {
            report.backup_done = true;
            if backup.created {
                report.backup = Some(backup.path);
            }
            Ok(())
        }
        Err(e) => {
            let payload = serde_json::json!({ "error": e.to_string() });
            // The journal may be the thing that is failing; nothing more to do then.
            let _ = core.log_event("archives.reconcile_refused", &payload.to_string());
            Err(e)
        }
    }
}

fn with_core<T>(core: &Mutex<Core>, job: impl FnOnce(&Core) -> Result<T>) -> Result<T> {
    let guard = core.lock().map_err(|_| {
        CoreError::Message("la base de données n'est plus utilisable (erreur interne)".to_string())
    })?;
    job(&guard)
}

/// Run one pass (see the module docs). Returns what it did; the journal entry
/// is written before it returns, also when the pass was stopped or failed
/// halfway, so that what was done is always told.
pub fn run_pass(core: &Mutex<Core>, data_root: &Path, control: &Control<'_>) -> Result<Report> {
    let mut report = Report::default();
    let outcome = steps(core, data_root, control, &mut report);
    report.interrupted = control.stopped();
    if !report.is_empty() {
        with_core(core, |core| write_report(core, &report))?;
    }
    outcome.map(|()| report)
}

fn steps(
    core: &Mutex<Core>,
    data_root: &Path,
    control: &Control<'_>,
    report: &mut Report,
) -> Result<()> {
    settle_stale_downloads(core, data_root, control, report)?;
    if control.stopped() {
        return Ok(());
    }
    sweep_missing(core, control, report)?;
    if control.stopped() {
        return Ok(());
    }
    check_archives(core, data_root, control, report)
}

fn file_name_of_archive(archive: &Archive) -> String {
    archive.file_name.clone()
}

fn name_of_file(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

// ---------------------------------------------------------------------------
// 1. Stale downloads
// ---------------------------------------------------------------------------

/// A mod still `downloading` that nothing is transferring.
struct StaleMod {
    mod_id: i64,
    name: String,
    download_id: Option<i64>,
    path: PathBuf,
    /// The size the transfer announced or recorded, when known.
    expected: Option<i64>,
}

/// What the file of a stale download turned out to be.
enum StaleFile {
    Whole { len: i64 },
    Cut { len: i64, why: String },
    Absent,
}

fn list_stale(core: &Core, live: &dyn Fn(i64) -> bool) -> Result<Vec<StaleMod>> {
    let mods: Vec<(i64, String, Option<String>, Option<i64>)> = {
        let mut stmt = core.db.prepare(
            "SELECT id, name, archive_path, size_bytes FROM mod_ \
             WHERE status = 'downloading' AND deleted_at IS NULL ORDER BY id",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    let mut stale = Vec::new();
    for (mod_id, name, archive_path, mod_size) in mods {
        let ledger: Option<(i64, String, Option<i64>)> = core
            .db
            .query_row(
                "SELECT id, path, size_bytes FROM download WHERE mod_id = ?1 \
                 ORDER BY id DESC LIMIT 1",
                [mod_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if ledger.as_ref().is_some_and(|(id, _, _)| live(*id)) {
            continue;
        }
        let (download_id, path, expected) = match ledger {
            Some((id, path, size)) => (Some(id), path, size.or(mod_size)),
            None => match archive_path {
                Some(path) if !path.trim().is_empty() => (None, path, mod_size),
                _ => continue,
            },
        };
        stale.push(StaleMod {
            mod_id,
            name,
            download_id,
            path: PathBuf::from(path),
            expected: expected.filter(|n| *n > 0),
        });
    }
    Ok(stale)
}

/// Look at the file of a stale download. Reads the index of the archive only.
fn inspect_stale(stale: &StaleMod) -> StaleFile {
    let Some(len) = disk_size(&stale.path) else {
        return StaleFile::Absent;
    };
    if len == 0 {
        return StaleFile::Cut {
            len,
            why: "le fichier est vide".to_string(),
        };
    }
    if let Some(expected) = stale.expected.filter(|expected| len < *expected) {
        return StaleFile::Cut {
            len,
            why: format!("{len} octets sur {expected} attendus"),
        };
    }
    match check_integrity(&stale.path) {
        Integrity::Damaged(why) => StaleFile::Cut { len, why },
        Integrity::Intact | Integrity::Unchecked => StaleFile::Whole { len },
    }
}

fn settle_stale_downloads(
    core: &Mutex<Core>,
    data_root: &Path,
    control: &Control<'_>,
    report: &mut Report,
) -> Result<()> {
    let stale = with_core(core, |core| list_stale(core, control.live_transfer))?;
    for item in stale {
        if !control.wait_turn() {
            return Ok(());
        }
        let found = control.reading(|| inspect_stale(&item));
        let to_verify = with_core(core, |core| {
            settle_one_stale(core, &item, &found, control, report)
        })?;
        if let Some(archive_id) = to_verify {
            hash_promoted(core, data_root, archive_id, control, report)?;
        }
    }
    Ok(())
}

/// What settling a stale download did.
enum Settled {
    /// The line had left `downloading` meanwhile: nothing was written.
    Nothing,
    /// Promoted (the archive to hash, when [`download::complete`] left one).
    Promoted(Option<i64>),
    /// Archived, its archive `incomplete` (or `missing`): to download again.
    ToRedownload,
}

/// Apply what the file said, under the lock. Returns the archive to hash when
/// the mod was promoted through [`download::complete`]. A failure is reported
/// and leaves the line as it was; only a refused safety copy is an error (the
/// pass stops, nothing was changed).
fn settle_one_stale(
    core: &Core,
    item: &StaleMod,
    found: &StaleFile,
    control: &Control<'_>,
    report: &mut Report,
) -> Result<Option<i64>> {
    // A transfer may have started on this very file while it was read.
    if item
        .download_id
        .is_some_and(|download_id| (control.live_transfer)(download_id))
    {
        return Ok(None);
    }
    backup_first(core, report)?;
    let applied = match found {
        StaleFile::Whole { len } => promote_stale(core, item, *len),
        StaleFile::Cut { len, why } => {
            mark_stale_to_redownload(core, item, Some(*len), &format!("fichier coupé ({why})"))
        }
        StaleFile::Absent => mark_stale_to_redownload(core, item, None, "fichier absent"),
    };
    Ok(match applied {
        Ok(Settled::Promoted(to_verify)) => {
            report.promoted.push(item.name.clone());
            to_verify
        }
        Ok(Settled::ToRedownload) => {
            report.to_redownload.push(item.name.clone());
            None
        }
        Ok(Settled::Nothing) => None,
        Err(e) => {
            report.problems.push(format!(
                "« {} » est resté en téléchargement et n'a pas pu être réglé : {e}",
                item.name
            ));
            None
        }
    })
}

/// A whole file: the same promotion as a transfer that has just finished.
/// The archive comes back when [`download::complete`] left it `hashing`.
fn promote_stale(core: &Core, item: &StaleMod, len: i64) -> Result<Settled> {
    if let Some(download_id) = item.download_id {
        match download::complete(core, download_id, Some(len), None, None) {
            Ok(finished) => {
                journal_stale(core, item, "archivé, le fichier est complet");
                return Ok(Settled::Promoted(finished.archive_to_verify));
            }
            Err(e) => {
                // Fall through to the direct promotion below: the file is whole.
                journal_stale(core, item, &format!("promotion directe ({e})"));
            }
        }
    }
    if !core.promote_downloading_mod(item.mod_id)? {
        return Ok(Settled::Nothing);
    }
    let file_name = name_of_file(&item.path);
    let archive_id = register(core, &item.path, &file_name, Some(len))?;
    attach_mod(core, item.mod_id, archive_id)?;
    if let Some(download_id) = item.download_id {
        attach_download(core, download_id, archive_id)?;
        core.set_download_phase(download_id, download::PHASE_ARCHIVED)?;
    }
    journal_stale(core, item, "archivé, le fichier est complet");
    Ok(Settled::Promoted(None))
}

/// A file that is cut, empty or not there: the line stays, as an archive that
/// must be downloaded again. Nothing is deleted.
fn mark_stale_to_redownload(
    core: &Core,
    item: &StaleMod,
    len: Option<i64>,
    why: &str,
) -> Result<Settled> {
    if !core.promote_downloading_mod(item.mod_id)? {
        return Ok(Settled::Nothing);
    }
    let file_name = name_of_file(&item.path);
    let archive_id = register_incomplete(core, &item.path, &file_name)?;
    let current = get(core, archive_id)?
        .ok_or_else(|| CoreError::Message(format!("archive {archive_id} introuvable")))?;
    // A file that is simply not there on a row that said `ready` is `missing`
    // for everyone who shares it; every other case is a cut transfer.
    let state = if len.is_none() && current.state == ArchiveState::Ready {
        ArchiveState::Missing
    } else if current.state == ArchiveState::Hashing {
        current.state
    } else {
        ArchiveState::Incomplete
    };
    if state != current.state || len.is_some() {
        set_state_and_size(core, archive_id, state, len.or(current.size_bytes))?;
        clear_hash(core, archive_id)?;
    }
    attach_mod(core, item.mod_id, archive_id)?;
    if let Some(download_id) = item.download_id {
        attach_download(core, download_id, archive_id)?;
        core.set_download_phase(download_id, download::PHASE_FAILED)?;
    }
    journal_stale(core, item, &format!("à retélécharger, {why}"));
    Ok(Settled::ToRedownload)
}

fn journal_stale(core: &Core, item: &StaleMod, what: &str) {
    let mut tx = Transaction::new(core, "archives.stale_download");
    tx.step(format!(
        "« {} » était resté en téléchargement ({}) : {what}",
        item.name,
        item.path.display()
    ));
    // The journal may be the thing that is failing; nothing more to do then.
    let _ = tx.commit();
}

/// The archive a promoted mod waits on is `hashing`: hash it and conclude, the
/// same three steps as after a download, with the lock free for the read.
fn hash_promoted(
    core: &Mutex<Core>,
    data_root: &Path,
    archive_id: i64,
    control: &Control<'_>,
    report: &mut Report,
) -> Result<()> {
    let job = with_core(core, |core| super::plan_verification(core, archive_id))?;
    let Some(job) = job else {
        return Ok(());
    };
    let stop = || control.stopped();
    match control.reading(|| compute_hash_until(&job, &stop)) {
        // Stopped: the row stays `hashing` and is freed at the next start-up.
        Hashed::Stopped => Ok(()),
        Hashed::Done(hash) => with_core(core, |core| {
            let verdict = finish_background(core, data_root, &job, Ok(hash));
            record(core, &name_of_file(&job.path), verdict, report);
            Ok(())
        }),
        Hashed::Failed(reason) => with_core(core, |core| {
            let verdict = finish_background(core, data_root, &job, Err(reason));
            record(core, &name_of_file(&job.path), verdict, report);
            Ok(())
        }),
    }
}

// ---------------------------------------------------------------------------
// 2. Missing files
// ---------------------------------------------------------------------------

fn sweep_missing(core: &Mutex<Core>, control: &Control<'_>, report: &mut Report) -> Result<()> {
    let ready: Vec<(i64, String)> = with_core(core, |core| {
        let mut stmt = core
            .db
            .prepare("SELECT id, path FROM archive WHERE state = 'ready' ORDER BY id")?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    })?;
    // The disk is asked with the lock free.
    let mut gone = Vec::new();
    for (id, path) in ready {
        if control.stopped() {
            return Ok(());
        }
        if disk_size(Path::new(&path)).is_none() {
            gone.push((id, path));
        }
    }
    for (id, path) in gone {
        with_core(core, |core| {
            let Some(row) = get(core, id)? else {
                return Ok(());
            };
            // The row may have moved on while the disk was asked.
            if row.state != ArchiveState::Ready
                || row.path.display().to_string() != path
                || disk_size(&row.path).is_some()
            {
                return Ok(());
            }
            backup_first(core, report)?;
            set_state_and_size(core, id, ArchiveState::Missing, row.size_bytes)?;
            report.missing.push(file_name_of_archive(&row));
            Ok(())
        })?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 3. Archives to check
// ---------------------------------------------------------------------------

/// What reading one archive's file (lock free) found.
enum Inspected {
    /// Nothing to do for this row now.
    Nothing,
    Absent,
    /// Cut or unreadable; `stamp` is the file as it was judged.
    Cut {
        len: i64,
        why: String,
        stamp: Option<(i64, i64)>,
    },
    Hashed {
        len: i64,
        hashed: Hashed,
        stamp: Option<(i64, i64)>,
    },
}

struct CheckJob {
    archive: Archive,
    /// The file as it was when this row was last judged unreadable or left
    /// unmerged: the same file is not read or reported again.
    judged: Option<(i64, i64)>,
    /// The size recorded when the file was downloaded, when known.
    expected: Option<i64>,
}

/// Rows to look at: `ready` with no hash, and `missing` or `incomplete` ones
/// (the file may be there again). Ids only; each row is read again when its
/// turn comes.
fn candidates(core: &Core) -> Result<Vec<i64>> {
    let mut stmt = core.db.prepare(
        "SELECT id FROM archive \
         WHERE (state = 'ready' AND hash IS NULL) OR state IN ('missing', 'incomplete') \
         ORDER BY id",
    )?;
    let ids = stmt
        .query_map([], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids)
}

fn plan_check(core: &Core, id: i64) -> Result<Option<CheckJob>> {
    let Some(archive) = get(core, id)? else {
        return Ok(None);
    };
    let wanted = match archive.state {
        ArchiveState::Ready => archive.hash.is_none(),
        ArchiveState::Missing | ArchiveState::Incomplete => true,
        ArchiveState::Hashing | ArchiveState::Trashed => false,
    };
    if !wanted {
        return Ok(None);
    }
    // A transfer is writing this file: it is not judged.
    if transfer_under_way(core, id)? {
        return Ok(None);
    }
    let expected: Option<i64> = core.db.query_row(
        "SELECT MAX(size_bytes) FROM download WHERE archive_id = ?1",
        [id],
        |row| row.get(0),
    )?;
    Ok(Some(CheckJob {
        judged: judged_stamp(core, id)?,
        archive,
        expected: expected.filter(|n| *n > 0),
    }))
}

/// Read the file of one archive: its index first (cheap), its content only if
/// the index is whole. No lock is held.
fn inspect(job: &CheckJob, control: &Control<'_>) -> Inspected {
    let archive = &job.archive;
    let Some(len) = disk_size(&archive.path) else {
        return if archive.state == ArchiveState::Ready {
            Inspected::Absent
        } else {
            Inspected::Nothing
        };
    };
    let stamp = file_stamp(&archive.path);
    // Judged before, and the file has not changed since: nothing to read.
    if stamp.is_some() && stamp == job.judged {
        return Inspected::Nothing;
    }
    if len == 0 {
        return Inspected::Cut {
            len,
            why: "le fichier est vide".to_string(),
            stamp,
        };
    }
    if let Some(expected) = job.expected.filter(|expected| len < *expected) {
        return Inspected::Cut {
            len,
            why: format!("{len} octets sur {expected} attendus"),
            stamp,
        };
    }
    let stop = || control.stopped();
    control.reading(|| {
        if let Integrity::Damaged(why) = check_integrity(&archive.path) {
            return Inspected::Cut { len, why, stamp };
        }
        let verify_job = VerifyJob {
            archive_id: archive.id,
            path: archive.path.clone(),
            size: u64::try_from(len).ok(),
        };
        Inspected::Hashed {
            len,
            hashed: compute_hash_until(&verify_job, &stop),
            stamp,
        }
    })
}

fn check_archives(
    core: &Mutex<Core>,
    data_root: &Path,
    control: &Control<'_>,
    report: &mut Report,
) -> Result<()> {
    let ids = with_core(core, candidates)?;
    // A row that could not be settled stays a candidate: each id is tried once.
    let mut tried: HashSet<i64> = HashSet::new();
    for id in ids {
        if !control.wait_turn() {
            return Ok(());
        }
        if !tried.insert(id) {
            continue;
        }
        let Some(job) = with_core(core, |core| plan_check(core, id))? else {
            continue;
        };
        let inspected = inspect(&job, control);
        if let Inspected::Hashed {
            hashed: Hashed::Stopped,
            ..
        } = inspected
        {
            return Ok(());
        }
        with_core(core, |core| {
            apply_check(core, data_root, &job, inspected, report)
        })?;
    }
    Ok(())
}

/// Write what the file said, under the lock. The row is read again first: if
/// it changed while the file was read, nothing is written.
fn apply_check(
    core: &Core,
    data_root: &Path,
    job: &CheckJob,
    inspected: Inspected,
    report: &mut Report,
) -> Result<()> {
    let Some(row) = get(core, job.archive.id)? else {
        return Ok(());
    };
    if row.state != job.archive.state
        || row.path_key != job.archive.path_key
        || row.hash != job.archive.hash
    {
        return Ok(());
    }
    // A transfer may have started on this file while it was read: nothing is
    // written, merged or trashed now.
    if !matches!(inspected, Inspected::Nothing) && transfer_under_way(core, row.id)? {
        return Ok(());
    }
    match inspected {
        Inspected::Nothing
        | Inspected::Hashed {
            hashed: Hashed::Stopped,
            ..
        } => Ok(()),
        Inspected::Absent => {
            // One more look, now that the lock is held: the file may be back.
            if disk_size(&row.path).is_some() {
                return Ok(());
            }
            backup_first(core, report)?;
            set_state_and_size(core, row.id, ArchiveState::Missing, row.size_bytes)?;
            report.missing.push(file_name_of_archive(&row));
            Ok(())
        }
        Inspected::Cut { len, why, stamp } => {
            backup_first(core, report)?;
            // Kept where it is, and not read or told again unless it changes.
            if row.state != ArchiveState::Incomplete {
                report.cut.push(file_name_of_archive(&row));
                journal_cut(core, &row, &why);
            }
            set_state_and_size(core, row.id, ArchiveState::Incomplete, Some(len))?;
            clear_hash(core, row.id)?;
            set_judged(core, row.id, stamp)?;
            Ok(())
        }
        Inspected::Hashed { len, hashed, stamp } => {
            backup_first(core, report)?;
            if row.state != ArchiveState::Ready {
                // The file is there again (or whole after all): ready, with no
                // hash until the line below records one.
                set_state_and_size(core, row.id, ArchiveState::Ready, Some(len))?;
                clear_hash(core, row.id)?;
                set_judged(core, row.id, None)?;
                report.revived.push(file_name_of_archive(&row));
            }
            let read_failed = matches!(hashed, Hashed::Failed(_));
            let verify_job = VerifyJob {
                archive_id: row.id,
                path: row.path.clone(),
                size: u64::try_from(len).ok(),
            };
            let verdict = match hashed {
                Hashed::Done(hash) => finish_background(core, data_root, &verify_job, Ok(hash)),
                Hashed::Failed(reason) => {
                    finish_background(core, data_root, &verify_job, Err(reason))
                }
                Hashed::Stopped => return Ok(()),
            };
            // A file that could not be merged (the trash refuses, same file under
            // two names, other size) is not tried again until it changes. A file
            // that could not be read is: the next start may find it free.
            if matches!(verdict, Verdict::Unverified { .. }) && !read_failed {
                set_judged(core, row.id, stamp)?;
            }
            record(core, &row.file_name, verdict, report);
            Ok(())
        }
    }
}

fn journal_cut(core: &Core, row: &Archive, why: &str) {
    let mut tx = Transaction::new(core, "archives.incomplete");
    tx.step(format!(
        "« {} » est coupée ou illisible ({why}) : gardée, à retélécharger ({})",
        row.file_name,
        row.path.display()
    ));
    // The journal may be the thing that is failing; nothing more to do then.
    let _ = tx.commit();
}

/// Turn what [`finish_background`] decided into report lines (lock held).
fn record(core: &Core, file_name: &str, verdict: Verdict, report: &mut Report) {
    match verdict {
        Verdict::Registered => report.hashed += 1,
        Verdict::Merged {
            kept_path,
            discarded_path,
            retired,
            ..
        } => {
            report.hashed += 1;
            report.merged.push(MergedPair {
                kept: name_of_file(&kept_path),
                trashed: name_of_file(&discarded_path),
            });
            for line in &retired {
                report.retired_lines.push(retired_line_text(core, line));
            }
        }
        Verdict::Replaced {
            previous_path,
            retired,
            ..
        } => {
            report.hashed += 1;
            report.revived.push(name_of_file(&previous_path));
            for line in &retired {
                report.retired_lines.push(retired_line_text(core, line));
            }
        }
        Verdict::Unverified { reason } => {
            report.problems.push(format!("« {file_name} » : {reason}"));
        }
        Verdict::Stale => {}
    }
}

fn retired_line_text(core: &Core, line: &super::RetiredLine) -> String {
    let kept: Option<String> = core
        .db
        .query_row(
            "SELECT name FROM mod_ WHERE id = ?1",
            [line.kept_mod_id],
            |row| row.get(0),
        )
        .optional()
        .ok()
        .flatten();
    match kept {
        Some(kept) => format!("« {} » (déjà là : « {} »)", line.name, kept),
        None => format!("« {} »", line.name),
    }
}

// ---------------------------------------------------------------------------
// The report
// ---------------------------------------------------------------------------

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 {
        format!("{n} {one}")
    } else {
        format!("{n} {many}")
    }
}

fn write_report(core: &Core, report: &Report) -> Result<()> {
    let mut tx = Transaction::new(core, "archives.reconciled");
    if report.hashed > 0 {
        tx.step(format!(
            "{} (empreinte calculée)",
            plural(report.hashed, "archive hachée", "archives hachées")
        ));
    }
    for pair in &report.merged {
        tx.step(format!(
            "doublon fusionné : « {} » gardée, « {} » mise à la corbeille",
            pair.kept, pair.trashed
        ));
    }
    for line in &report.retired_lines {
        tx.step(format!("ligne en double retirée (récupérable) : {line}"));
    }
    for name in &report.cut {
        tx.step(format!(
            "archive coupée ou illisible, gardée, à retélécharger : « {name} »"
        ));
    }
    for name in &report.missing {
        tx.step(format!("fichier introuvable : « {name} »"));
    }
    for name in &report.revived {
        tx.step(format!("fichier retrouvé : « {name} »"));
    }
    for name in &report.promoted {
        tx.step(format!(
            "mod resté en téléchargement, fichier complet, archivé : « {name} »"
        ));
    }
    for name in &report.to_redownload {
        tx.step(format!(
            "mod resté en téléchargement, fichier absent ou coupé, à retélécharger : « {name} »"
        ));
    }
    for problem in &report.problems {
        tx.step(format!("non réglé : {problem}"));
    }
    if let Some(backup) = &report.backup {
        tx.step(format!(
            "copie de sécurité de la base avant les changements : {}",
            backup.display()
        ));
    }
    if report.interrupted {
        tx.step("passe interrompue : elle reprendra au prochain lancement");
    }
    tx.commit()?;
    Ok(())
}
