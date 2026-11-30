//! The end of a download: the content hash, and what it says about duplicates.
//!
//! A file that just landed is `hashing` (see [`super::settle_for_verification`]).
//! The host then runs three steps, the slow one without any lock on the
//! database (a game archive runs into the gigabytes):
//!
//! 1. [`plan_verification`] (under the lock) reads the row and says which file
//!    to read;
//! 2. [`compute_hash`] (no lock) reads it, retrying once;
//! 3. [`finish_verification`] (under the lock) decides, from the hash alone:
//!    - nobody has this hash: the row becomes `ready` and keeps it
//!      ([`Verdict::Registered`]);
//!    - a `ready` archive with this hash and the same size has its file on
//!      disk: the new file goes to the internal trash at once, and every mod
//!      and ledger row of the new archive points at the existing one
//!      ([`Verdict::Merged`]);
//!    - the archive with this hash has lost its file: the new file takes its
//!      place ([`Verdict::Replaced`], nothing goes to the trash);
//!    - in both cases, a mod line of the new archive that now shares its
//!      archive with a live line of the same instance is a second line for the
//!      same mod: it is hidden (soft delete, recoverable, journaled) and its
//!      ledger row dropped ([`RetiredLine`]); the existing line is untouched;
//!    - anything else (hash unreadable, sizes disagree, trash refuses, the
//!      row changed meanwhile): the row is `ready` with no hash, and the
//!      reason is journaled ([`Verdict::Unverified`]).
//!
//! Two files are the same only when their hashes and sizes are. A name, or a
//! size, never merges anything. Nothing here deletes a file: a duplicate is
//! moved to `<data root>/trash` ([`crate::files::move_to_trash`]), and put back
//! if the database refuses the change. [`verify`] runs the three steps in a
//! row for callers that own the `Core` (tests, the CLI).
//!
//! Whatever happens, a row never stays `hashing` after [`finish_verification`]
//! (and one left behind by a crash is freed at the next start-up).
//!
//! The background pass over files that were already there ([`super::reconcile`])
//! reuses the same decision ([`finish_background`]), with one difference: both
//! files are old, so the one that stays is the older row (`first_seen_at`, then
//! the smaller id), not "the one that was already on file".

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::transaction::Transaction;
use crate::{files, store, Core, CoreError, Result};

use super::{
    disk_size, find_by_hash, get, live_lines_in_instance, path_key, set_state_and_size,
    transfer_under_way, Archive, ArchiveState,
};

/// Wait before the one retry of an unreadable file (an antivirus scan or the
/// browser may still hold it for a moment).
const RETRY_PAUSE: Duration = Duration::from_millis(300);

/// What to hash, taken under the database lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyJob {
    pub archive_id: i64,
    pub path: PathBuf,
    /// Size on disk when the job was planned, `None` when there was no file.
    pub size: Option<u64>,
}

/// A second line for a mod the instance already has, hidden after a merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetiredLine {
    /// The line that was hidden (soft delete: it can be brought back).
    pub mod_id: i64,
    pub name: String,
    pub loadout_id: Option<i64>,
    /// The line of the same instance that stays as it was.
    pub kept_mod_id: i64,
}

/// What [`finish_verification`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// First file with this content: `ready`, hash recorded.
    Registered,
    /// Same content as an archive already on file. The new file is in the
    /// trash at `trashed_to`; the rows that pointed at it now point at
    /// `kept_id`, whose file is `kept_path`.
    Merged {
        kept_id: i64,
        kept_path: PathBuf,
        discarded_path: PathBuf,
        trashed_to: PathBuf,
        retired: Vec<RetiredLine>,
    },
    /// Same content as an archive whose file was gone: the new file took its
    /// place (`archive_id`, now at the new path). Nothing went to the trash.
    Replaced {
        archive_id: i64,
        previous_path: PathBuf,
        retired: Vec<RetiredLine>,
    },
    /// No conclusion: the row is `ready` (or `missing`) without a hash.
    Unverified { reason: String },
    /// The row was no longer waiting for this result; nothing was changed.
    Stale,
}

impl Verdict {
    /// A short word for events and logs.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Registered => "registered",
            Self::Merged { .. } => "merged",
            Self::Replaced { .. } => "replaced",
            Self::Unverified { .. } => "unverified",
            Self::Stale => "stale",
        }
    }
}

/// Which file to hash for an archive waiting in `hashing`. `None` when the
/// row is gone or is not `hashing` (a verification is not owed).
pub fn plan_verification(core: &Core, archive_id: i64) -> Result<Option<VerifyJob>> {
    let Some(row) = get(core, archive_id)? else {
        return Ok(None);
    };
    if row.state != ArchiveState::Hashing {
        return Ok(None);
    }
    let size = disk_size(&row.path).and_then(|len| u64::try_from(len).ok());
    Ok(Some(VerifyJob {
        archive_id,
        path: row.path,
        size,
    }))
}

/// Read the file and hash it (BLAKE3, `store::hash_file`). One retry after a
/// short pause; the error says both attempts failed. Holds no lock: call it
/// with the database free.
pub fn compute_hash(job: &VerifyJob) -> std::result::Result<String, String> {
    compute_hash_after(job, RETRY_PAUSE)
}

/// [`compute_hash`] with a chosen pause before the one retry.
pub(super) fn compute_hash_after(
    job: &VerifyJob,
    pause: Duration,
) -> std::result::Result<String, String> {
    match hash_with_retry(job, pause, &|| false) {
        Hashed::Done(hash) => Ok(hash),
        Hashed::Failed(reason) => Err(reason),
        Hashed::Stopped => Err("calcul interrompu".to_string()),
    }
}

/// How a hash computation that can be stopped ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hashed {
    Done(String),
    /// `stop` fired: nothing was concluded, the row is as it was.
    Stopped,
    /// Unreadable after two tries (the reason is in French, for the journal).
    Failed(String),
}

/// [`compute_hash`] that checks `stop` before every chunk read, so a background
/// pass ends within milliseconds when the app closes. Holds no lock.
pub fn compute_hash_until(job: &VerifyJob, stop: &dyn Fn() -> bool) -> Hashed {
    hash_with_retry(job, RETRY_PAUSE, stop)
}

fn hash_with_retry(job: &VerifyJob, pause: Duration, stop: &dyn Fn() -> bool) -> Hashed {
    let attempt = || store::hash_file_until(&job.path, stop);
    match attempt() {
        Ok(Some(hash)) => Hashed::Done(hash),
        Ok(None) => Hashed::Stopped,
        Err(_) => {
            if stop() {
                return Hashed::Stopped;
            }
            std::thread::sleep(pause);
            match attempt() {
                Ok(Some(hash)) => Hashed::Done(hash),
                Ok(None) => Hashed::Stopped,
                Err(e) => Hashed::Failed(format!(
                    "le fichier n'a pas pu être lu après deux essais ({}) : {e}",
                    job.path.display()
                )),
            }
        }
    }
}

/// Apply what the hash says (see the module docs). Takes the result of
/// [`compute_hash`] as is: an `Err` frees the row without a hash. Never
/// fails and never leaves the row `hashing`; a problem is journaled
/// (`archives.verification_skipped`).
pub fn finish_verification(
    core: &Core,
    data_root: &Path,
    job: &VerifyJob,
    hashed: std::result::Result<String, String>,
) -> Verdict {
    finish(core, data_root, job, hashed, Keeper::Existing, |row| {
        row.state == ArchiveState::Hashing
    })
}

/// [`finish_verification`] for a file that was already on disk: the row is
/// `hashing` (a mod promoted from a stale download) or `ready` with no hash
/// (recorded before archives had one). When the content is already on file the
/// older of the two rows stays (`first_seen_at`, then the smaller id) and the
/// other file goes to the internal trash. Everything else is the same decision.
pub(super) fn finish_background(
    core: &Core,
    data_root: &Path,
    job: &VerifyJob,
    hashed: std::result::Result<String, String>,
) -> Verdict {
    finish(core, data_root, job, hashed, Keeper::Oldest, |row| {
        row.state == ArchiveState::Hashing
            || (row.state == ArchiveState::Ready && row.hash.is_none())
    })
}

/// Who stays when two rows hold the same content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Keeper {
    /// The row already on file; the one just checked is the copy. A download
    /// that has just landed is always the newer file.
    Existing,
    /// The older row, whichever of the two is being checked.
    Oldest,
}

/// Which of two rows is older: `first_seen_at`, then the smaller id.
fn older_than(a: &Archive, b: &Archive) -> bool {
    match a.first_seen_at.cmp(&b.first_seen_at) {
        Ordering::Less => true,
        Ordering::Greater => false,
        Ordering::Equal => a.id < b.id,
    }
}

fn finish(
    core: &Core,
    data_root: &Path,
    job: &VerifyJob,
    hashed: std::result::Result<String, String>,
    keeper: Keeper,
    waiting: impl Fn(&Archive) -> bool,
) -> Verdict {
    let own = match get(core, job.archive_id) {
        Ok(Some(row)) if waiting(&row) && row.path_key == path_key(&job.path) => row,
        Ok(_) => return Verdict::Stale,
        Err(e) => {
            journal(
                core,
                "archives.verification_skipped",
                job.archive_id,
                &e.to_string(),
            );
            return Verdict::Stale;
        }
    };
    let outcome = match hashed {
        Err(reason) => Ok(release(core, &own, &reason)),
        Ok(hash) => conclude(core, data_root, &own, job, &hash, keeper),
    };
    outcome.unwrap_or_else(|e| release(core, &own, &e.to_string()))
}

/// Plan, hash and finish in one go, for a caller that owns the `Core`.
/// `Ok(None)` when no verification was owed.
pub fn verify(core: &Core, data_root: &Path, archive_id: i64) -> Result<Option<Verdict>> {
    let Some(job) = plan_verification(core, archive_id)? else {
        return Ok(None);
    };
    let hashed = compute_hash(&job);
    Ok(Some(finish_verification(core, data_root, &job, hashed)))
}

fn journal(core: &Core, kind: &str, archive_id: i64, reason: &str) {
    let payload = serde_json::json!({ "archive_id": archive_id, "reason": reason });
    // The journal may be the thing that is failing; nothing more to do then.
    let _ = core.log_event(kind, &payload.to_string());
}

/// Free a row that could not be verified: `ready` with no hash when its file
/// is there, `missing` when it is not. The reason is journaled.
fn release(core: &Core, own: &Archive, reason: &str) -> Verdict {
    let (state, size) = match disk_size(&own.path) {
        Some(len) => (ArchiveState::Ready, Some(len)),
        None => (ArchiveState::Missing, own.size_bytes),
    };
    if let Err(e) = set_state_and_size(core, own.id, state, size) {
        journal(
            core,
            "archives.verification_skipped",
            own.id,
            &format!("{reason} (et la ligne n'a pas pu être remise à jour : {e})"),
        );
    } else {
        journal(core, "archives.verification_skipped", own.id, reason);
    }
    Verdict::Unverified {
        reason: reason.to_string(),
    }
}

fn conclude(
    core: &Core,
    data_root: &Path,
    own: &Archive,
    job: &VerifyJob,
    hash: &str,
    keeper: Keeper,
) -> Result<Verdict> {
    let Some(len) = disk_size(&own.path) else {
        return Ok(release(
            core,
            own,
            "le fichier a disparu pendant la vérification",
        ));
    };
    if job
        .size
        .is_some_and(|planned| i64::try_from(planned).ok() != Some(len))
    {
        return Ok(release(
            core,
            own,
            "la taille du fichier a changé pendant la vérification",
        ));
    }
    match find_by_hash(core, hash)? {
        Some(existing) if existing.id != own.id => {
            against_existing(core, data_root, own, len, &existing, hash, keeper)
        }
        _ => {
            core.db.execute(
                "UPDATE archive SET hash = ?1, size_bytes = ?2, state = 'ready' \
                 WHERE id = ?3 AND state IN ('hashing', 'ready')",
                (hash, len, own.id),
            )?;
            Ok(Verdict::Registered)
        }
    }
}

fn against_existing(
    core: &Core,
    data_root: &Path,
    own: &Archive,
    len: i64,
    existing: &Archive,
    hash: &str,
    keeper: Keeper,
) -> Result<Verdict> {
    // A transfer is writing to one of the two files: nothing is merged, moved
    // or trashed now. (It is checked again here, under the lock, because the
    // hash was computed without it.)
    if transfer_under_way(core, own.id)? || transfer_under_way(core, existing.id)? {
        return Ok(release(
            core,
            own,
            &format!(
                "un transfert est en cours sur « {} » ou « {} » : fusion refusée",
                own.file_name, existing.file_name
            ),
        ));
    }
    let existing_len = disk_size(&existing.path);
    let known_sizes = [existing.size_bytes, existing_len];
    if let Some(other) = known_sizes.into_iter().flatten().find(|size| *size != len) {
        return Ok(release(
            core,
            own,
            &format!(
                "même empreinte que « {} » mais pas la même taille ({len} octets contre {other}) : \
                 fusion refusée",
                existing.file_name
            ),
        ));
    }
    match (existing.state, existing_len) {
        (ArchiveState::Ready, Some(_)) => {
            if keeper == Keeper::Oldest && older_than(own, existing) {
                // The row just checked is the older one: it stays, and the
                // other file (also an old one) is the copy.
                merge(core, data_root, existing, len, own, hash)
            } else {
                merge(core, data_root, own, len, existing, hash)
            }
        }
        (ArchiveState::Ready | ArchiveState::Missing, None) => replace(core, own, len, existing),
        (state, _) => Ok(release(
            core,
            own,
            &format!(
                "même empreinte que « {} », mais cette archive n'est pas utilisable (état : {}) : \
                 fusion refusée",
                existing.file_name,
                state.as_str()
            ),
        )),
    }
}

/// Run `steps` in one SQL transaction: all of them land, or none does.
pub(crate) fn in_sql_transaction<T>(core: &Core, steps: impl FnOnce() -> Result<T>) -> Result<T> {
    core.db.execute("BEGIN", [])?;
    match steps() {
        Ok(value) => match core.db.execute("COMMIT", []) {
            Ok(_) => Ok(value),
            Err(e) => {
                // A failed COMMIT leaves the transaction open: close it.
                let _ = core.db.execute("ROLLBACK", []);
                Err(e.into())
            }
        },
        Err(e) => {
            let _ = core.db.execute("ROLLBACK", []);
            Err(e)
        }
    }
}

/// The copy (`own`) goes to the trash, its rows move to the archive that
/// stays (`existing`), which also takes the hash and the size when it had
/// none yet (a row that was waiting to be hashed).
fn merge(
    core: &Core,
    data_root: &Path,
    own: &Archive,
    len: i64,
    existing: &Archive,
    hash: &str,
) -> Result<Verdict> {
    // Two rows can spell one file two ways (a `..`, a junction or a symbolic
    // link, a short 8.3 name): moving the "copy" to the trash would then take
    // the kept file away. Merging happens only when the two paths provably
    // resolve to two different files.
    if !provably_distinct(&own.path, &existing.path) {
        return Err(CoreError::Message(format!(
            "« {} » et « {} » sont le même fichier sur le disque (ou on ne peut pas le prouver) : \
             rien n'est mis à la corbeille, fusion refusée",
            own.file_name, existing.file_name
        )));
    }
    // Disk first: if the trash refuses, nothing else has changed and the
    // file is still where it was.
    let trashed_to = files::move_to_trash(data_root, &own.path).map_err(|e| {
        CoreError::Message(format!(
            "le doublon n'a pas pu être mis à la corbeille, il reste en place : {e}"
        ))
    })?;
    let kept = existing.path.display().to_string();
    let candidates = live_mods_of(core, own.id)?;
    let relinked = in_sql_transaction(core, || {
        core.db.execute(
            "UPDATE mod_ SET archive_id = ?1, archive_path = ?2, \
                 source_path = CASE WHEN status = 'archived' THEN ?2 ELSE source_path END \
             WHERE archive_id = ?3",
            (existing.id, &kept, own.id),
        )?;
        core.db.execute(
            "UPDATE download SET archive_id = ?1, path = ?2 WHERE archive_id = ?3",
            (existing.id, &kept, own.id),
        )?;
        relink_unattached(core, own, existing.id, &kept)?;
        // The copy's row goes first: the hash is unique, and the row that
        // stays may be the one that did not have it yet.
        core.db
            .execute("DELETE FROM archive WHERE id = ?1", [own.id])?;
        core.db.execute(
            "UPDATE archive SET hash = COALESCE(hash, ?1), size_bytes = ?2, state = 'ready' \
             WHERE id = ?3",
            (hash, len, existing.id),
        )?;
        Ok(())
    });
    if let Err(e) = relinked {
        // The database did not follow: put the file back where it was.
        if let Err(restore) = restore(&trashed_to, &own.path) {
            journal(
                core,
                "archives.restore_failed",
                own.id,
                &format!(
                    "le fichier est resté à la corbeille ({}) : {restore}",
                    trashed_to.display()
                ),
            );
        }
        return Err(e);
    }
    let mut tx = Transaction::new(core, "archives.duplicate_merged");
    tx.step(format!(
        "« {} » a le même contenu que « {} » (empreinte {}) : le doublon est à la corbeille ({})",
        own.file_name,
        existing.file_name,
        short(hash),
        trashed_to.display()
    ));
    tx.step(format!(
        "les mods et téléchargements de « {} » utilisent maintenant {}",
        own.file_name, kept
    ));
    let _ = tx.commit();
    let retired = retire_same_instance_duplicates(core, existing.id, &candidates);
    Ok(Verdict::Merged {
        kept_id: existing.id,
        kept_path: existing.path.clone(),
        discarded_path: own.path.clone(),
        trashed_to,
        retired,
    })
}

/// A row that names the discarded file but never got its `archive_id` (a link
/// that failed earlier and waits for the next start-up fill) follows the others:
/// the file it names is going to the trash.
fn relink_unattached(core: &Core, own: &Archive, to_id: i64, to_path: &str) -> Result<()> {
    let rows = |sql: &str| -> Result<Vec<i64>> {
        let mut stmt = core.db.prepare(sql)?;
        let found = stmt
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(found
            .into_iter()
            .filter(|(_, path)| path_key(Path::new(path)) == own.path_key)
            .map(|(id, _)| id)
            .collect())
    };
    let mods = rows(
        "SELECT id, archive_path FROM mod_ WHERE archive_id IS NULL AND archive_path IS NOT NULL",
    )?;
    for id in mods {
        core.db.execute(
            "UPDATE mod_ SET archive_id = ?1, archive_path = ?2,                  source_path = CASE WHEN status = 'archived' THEN ?2 ELSE source_path END              WHERE id = ?3",
            (to_id, to_path, id),
        )?;
    }
    let downloads = rows("SELECT id, path FROM download WHERE archive_id IS NULL")?;
    for id in downloads {
        core.db.execute(
            "UPDATE download SET archive_id = ?1, path = ?2 WHERE id = ?3",
            (to_id, to_path, id),
        )?;
    }
    Ok(())
}

/// True only when both paths can be resolved (links, junctions, `..`, case and
/// short 8.3 names followed, as the system does) and lead to two different
/// files. Anything else, a path that cannot be resolved included, is "not
/// proven": the caller must not move either file. A hard link is a second name
/// for the same bytes, so moving one name loses nothing and is not tested here.
fn provably_distinct(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a != b && path_key(&a) != path_key(&b),
        _ => false,
    }
}

/// Put a trashed file back. Refuses to overwrite anything.
fn restore(trashed: &Path, original: &Path) -> std::io::Result<()> {
    if original.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "un fichier occupe déjà l'emplacement d'origine",
        ));
    }
    std::fs::rename(trashed, original)
}

/// The existing archive lost its file: the new one is that archive now, at
/// the new path. Every row that pointed at either follows.
fn replace(core: &Core, own: &Archive, len: i64, existing: &Archive) -> Result<Verdict> {
    let here = own.path.display().to_string();
    let candidates = live_mods_of(core, own.id)?;
    in_sql_transaction(core, || {
        core.db.execute(
            "UPDATE mod_ SET archive_id = ?1 WHERE archive_id = ?2",
            (existing.id, own.id),
        )?;
        core.db.execute(
            "UPDATE download SET archive_id = ?1 WHERE archive_id = ?2",
            (existing.id, own.id),
        )?;
        // The new row goes first: its path key is the one the old row takes.
        core.db
            .execute("DELETE FROM archive WHERE id = ?1", [own.id])?;
        core.db.execute(
            "UPDATE archive SET path = ?1, path_key = ?2, file_name = ?3, \
                 state = 'ready', size_bytes = ?4 WHERE id = ?5",
            (&here, &own.path_key, &own.file_name, len, existing.id),
        )?;
        // The mirrors of everyone on that archive, the new rows and the old.
        core.db.execute(
            "UPDATE mod_ SET archive_path = ?1, \
                 source_path = CASE WHEN status = 'archived' THEN ?1 ELSE source_path END \
             WHERE archive_id = ?2",
            (&here, existing.id),
        )?;
        core.db.execute(
            "UPDATE download SET path = ?1 WHERE archive_id = ?2",
            (&here, existing.id),
        )?;
        Ok(())
    })?;
    let mut tx = Transaction::new(core, "archives.file_replaced");
    tx.step(format!(
        "« {} » reprend la place de l'archive connue dont le fichier avait disparu ({})",
        own.file_name,
        existing.path.display()
    ));
    let _ = tx.commit();
    let retired = retire_same_instance_duplicates(core, existing.id, &candidates);
    Ok(Verdict::Replaced {
        archive_id: existing.id,
        previous_path: existing.path.clone(),
        retired,
    })
}

/// The live mods that point at an archive (soft-deleted ones do not count).
fn live_mods_of(core: &Core, archive_id: i64) -> Result<Vec<i64>> {
    let mut stmt = core
        .db
        .prepare("SELECT id FROM mod_ WHERE archive_id = ?1 AND deleted_at IS NULL ORDER BY id")?;
    let ids = stmt
        .query_map([archive_id], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids)
}

/// The `candidates` were the lines of the file that has just been merged into
/// `archive_id`. One that now shares the archive with another live line of
/// the same instance (any branch) is the same mod twice: it is hidden, same
/// soft delete as « remove » (recoverable), and its ledger row is dropped. The
/// line that was there first is not touched. Journaled; a failure is journaled
/// too and leaves the line in place (two lines are better than a lost one).
fn retire_same_instance_duplicates(
    core: &Core,
    archive_id: i64,
    candidates: &[i64],
) -> Vec<RetiredLine> {
    let mut retired = Vec::new();
    for &mod_id in candidates {
        match retire_if_duplicate(core, archive_id, mod_id, candidates) {
            Ok(Some(line)) => retired.push(line),
            Ok(None) => {}
            Err(e) => journal(
                core,
                "archives.verification_skipped",
                archive_id,
                &e.to_string(),
            ),
        }
    }
    retired
}

fn retire_if_duplicate(
    core: &Core,
    archive_id: i64,
    mod_id: i64,
    candidates: &[i64],
) -> Result<Option<RetiredLine>> {
    let placements: Vec<(i64, i64)> = {
        let mut stmt = core.db.prepare(
            "SELECT loadout.id, loadout.instance_id FROM loadout_entry              JOIN loadout ON loadout.id = loadout_entry.loadout_id              WHERE loadout_entry.mod_id = ?1 AND loadout.deleted_at IS NULL                AND loadout.instance_id IS NOT NULL",
        )?;
        let rows = stmt
            .query_map([mod_id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    for (loadout_id, instance_id) in placements {
        let first = live_lines_in_instance(core, instance_id, archive_id)?
            .into_iter()
            .find(|(id, _)| !candidates.contains(id));
        let Some((kept_mod_id, kept_name)) = first else {
            continue;
        };
        let (name, status): (String, String) = core.db.query_row(
            "SELECT name, status FROM mod_ WHERE id = ?1",
            [mod_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if status != crate::loadout::STATUS_ARCHIVED {
            // An installed line has files in the instance: hiding it would
            // take them out of the branch. Two lines are better than a lost one.
            let mut tx = Transaction::new(core, "archives.duplicate_line_kept");
            tx.step(format!(
                "« {name} » est déjà dans cette instance (ligne « {kept_name} ») mais elle est installée :                  les deux lignes sont gardées, à toi de choisir"
            ));
            let _ = tx.commit();
            return Ok(None);
        }
        core.soft_delete_mod(mod_id)?;
        core.db
            .execute("DELETE FROM download WHERE mod_id = ?1", [mod_id])?;
        let mut tx = Transaction::new(core, "archives.duplicate_line_retired");
        tx.step(format!(
            "« {name} » est déjà dans cette instance (ligne « {kept_name} ») : la ligne en double est retirée, elle reste récupérable"
        ));
        let _ = tx.commit();
        return Ok(Some(RetiredLine {
            mod_id,
            name,
            loadout_id: Some(loadout_id),
            kept_mod_id,
        }));
    }
    Ok(None)
}

/// A download whose file landed on the path of an archive the library already
/// had a row for (a `trashed`, `missing` or `incomplete` one that « Retélécharger »
/// asked for) was verified without any merge: the row simply became `ready`
/// again, with the line the human already had on it and the line the transfer
/// created. If that new line shares the archive with a live line of the same
/// instance (any branch) it is the same mod twice: it is hidden (soft delete,
/// recoverable, journaled) and its ledger row dropped, the existing line stays,
/// and learns the source file id of the file just downloaded when it had none.
/// `Ok(None)` when no such second line exists (the normal case of a fresh
/// download). Never touches the disk.
pub fn retire_second_line(
    core: &Core,
    archive_id: i64,
    mod_id: i64,
) -> Result<Option<RetiredLine>> {
    let retired = retire_if_duplicate(core, archive_id, mod_id, &[mod_id])?;
    if let Some(line) = &retired {
        core.db.execute(
            "UPDATE mod_ SET source_file_id = \
                 (SELECT source_file_id FROM mod_ WHERE id = ?1) \
             WHERE id = ?2 AND source_file_id IS NULL \
               AND (SELECT source_file_id FROM mod_ WHERE id = ?1) IS NOT NULL",
            (line.mod_id, line.kept_mod_id),
        )?;
    }
    Ok(retired)
}

fn short(hash: &str) -> &str {
    hash.get(..12).unwrap_or(hash)
}

/// What [`trash_duplicate_file`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrashOutcome {
    /// The redundant file is in the trash, at that path.
    Trashed(PathBuf),
    /// Same name and size perhaps, but not the same bytes: nothing was moved.
    Different,
    /// Nothing was moved, for this reason (same file, one of them missing).
    Kept(String),
}

/// Put a redundant copy in the internal trash, only after proving it is the
/// same file as `kept`: same size and same content hash. Never the kept file
/// itself, never when the kept file is missing. The replacement for the
/// `remove_file` the capture path used to call on a name-and-size match.
/// Reads both files: call it with the database free.
pub fn trash_duplicate_file(
    data_root: &Path,
    redundant: &Path,
    kept: &Path,
) -> Result<TrashOutcome> {
    if path_key(redundant) == path_key(kept) {
        return Ok(TrashOutcome::Kept("c'est le même fichier".to_string()));
    }
    if !provably_distinct(redundant, kept) {
        return Ok(TrashOutcome::Kept(
            "c'est le même fichier sur le disque (ou on ne peut pas le prouver)".to_string(),
        ));
    }
    if !kept.is_file() {
        return Ok(TrashOutcome::Kept(format!(
            "le fichier conservé est introuvable ({})",
            kept.display()
        )));
    }
    if !redundant.is_file() {
        return Ok(TrashOutcome::Kept(format!(
            "rien à écarter ({})",
            redundant.display()
        )));
    }
    if std::fs::metadata(redundant)?.len() != std::fs::metadata(kept)?.len() {
        return Ok(TrashOutcome::Different);
    }
    if store::hash_file(redundant)? != store::hash_file(kept)? {
        return Ok(TrashOutcome::Different);
    }
    Ok(TrashOutcome::Trashed(files::move_to_trash(
        data_root, redundant,
    )?))
}
