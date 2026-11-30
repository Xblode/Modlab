//! The list of archives: one row per file ModLab keeps in a downloads folder,
//! and the only module that writes the `archive` table.
//!
//! Not to be confused with [`crate::archive`], which reads the *content* of an
//! archive (entries, extraction). This module is about the file as an object
//! with a life: where it is, whether it is whole, which mods and instances
//! depend on it.
//!
//! What a row says:
//! - `path` / `path_key`: where the file sits, and the normalised key that
//!   makes two spellings of one path the same row.
//! - `state`: [`ArchiveState`]. `ready` the file is on disk and whole,
//!   `missing` it is not there, `incomplete` a transfer is running or was cut,
//!   `hashing` the file just landed and its content hash is being computed
//!   (the mod cannot be installed meanwhile), `trashed` the file went to the
//!   internal trash (see [`trash_archive`]) and `trashed_to` remembers where.
//! - `hash`: BLAKE3 of the content (`store::hash_file`). Filled when a
//!   download finishes (see [`verify`]); a file that was already on disk has
//!   none until the background pass computes it ([`run_pass`], see
//!   [`reconcile`]). One hash, one row: the partial unique index enforces it.
//!
//! `mod_.archive_id` and `download.archive_id` point at a row. `mod_.archive_path`
//! stays written next to it (a mirror) until a later step retires it.
//!
//! Reading file bytes and moving a duplicate to the trash happen in [`verify`]
//! and in [`reconcile`] (which calls the same decision, [`verify::finish_background`]).
//! Everything else here asks the disk for a size and an existence.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::OptionalExtension;

use crate::db_backup::Backup;
use crate::transaction::Transaction;
use crate::{Core, CoreError, Result};

mod known;
mod reconcile;
mod verify;
pub use known::{decide_before_download, find_known, KnownArchive, PreDownload};
pub use reconcile::{run_pass, Control, MergedPair, Report};
pub(crate) use verify::in_sql_transaction;
pub use verify::{
    compute_hash, compute_hash_until, finish_verification, plan_verification, retire_second_line,
    trash_duplicate_file, verify, Hashed, RetiredLine, TrashOutcome, Verdict, VerifyJob,
};

/// Where an archive stands. Stored as text; a value outside this list is
/// refused when read back rather than guessed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveState {
    /// The file is on disk and whole (as far as size and existence tell).
    Ready,
    /// The row exists, the file does not.
    Missing,
    /// A transfer is running, or was cut: the file, if any, is partial.
    Incomplete,
    /// The file landed and its hash is being computed. Transient: a row never
    /// stays here (see [`verify`]), and the mod it serves cannot be installed.
    Hashing,
    /// Moved to the internal trash by [`trash_archive`] (Supprimer, once no
    /// instance uses the archive any more). `path` still names where the file
    /// was, [`Archive::trashed_to`] where it is now.
    Trashed,
}

impl ArchiveState {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Missing => "missing",
            Self::Incomplete => "incomplete",
            Self::Hashing => "hashing",
            Self::Trashed => "trashed",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "ready" => Some(Self::Ready),
            "missing" => Some(Self::Missing),
            "incomplete" => Some(Self::Incomplete),
            "hashing" => Some(Self::Hashing),
            "trashed" => Some(Self::Trashed),
            _ => None,
        }
    }
}

/// One row of the `archive` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Archive {
    pub id: i64,
    /// Content hash. `None` until it is computed (at the end of a download,
    /// or by a later step for a file that was already there).
    pub hash: Option<String>,
    pub size_bytes: Option<i64>,
    pub path: PathBuf,
    pub path_key: String,
    pub file_name: String,
    pub state: ArchiveState,
    pub first_seen_at: String,
    /// Where the file sits in the internal trash. Set only while the state is
    /// `trashed`.
    pub trashed_to: Option<PathBuf>,
}

const COLUMNS: &str =
    "id, hash, size_bytes, path, path_key, file_name, state, first_seen_at, trashed_to";

fn read_archive(row: &rusqlite::Row<'_>) -> rusqlite::Result<Archive> {
    let state: String = row.get(6)?;
    let state = ArchiveState::parse(&state).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            6,
            rusqlite::types::Type::Text,
            format!("état d'archive inconnu : {state}").into(),
        )
    })?;
    let path: String = row.get(3)?;
    Ok(Archive {
        id: row.get(0)?,
        hash: row.get(1)?,
        size_bytes: row.get(2)?,
        path: PathBuf::from(path),
        path_key: row.get(4)?,
        file_name: row.get(5)?,
        state,
        first_seen_at: row.get(7)?,
        trashed_to: row.get::<_, Option<String>>(8)?.map(PathBuf::from),
    })
}

/// The normalised form of a path used to recognise one file under different
/// spellings: separators unified, ASCII lower-cased, Windows `\\?\` prefix
/// dropped. Not a canonical path (nothing is resolved on disk).
#[must_use]
pub fn path_key(path: &Path) -> String {
    let mut s = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    if let Some(rest) = s.strip_prefix("//?/") {
        s = rest.to_string();
    }
    s
}

/// Last component of a stored path, whichever separator wrote it.
fn file_name_of(path: &str) -> String {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
        .to_string()
}

/// Size of a regular file on disk, `None` when there is none.
pub(crate) fn disk_size(path: &Path) -> Option<i64> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    i64::try_from(meta.len()).ok()
}

fn find_row(core: &Core, key: &str) -> Result<Option<(i64, ArchiveState, Option<i64>)>> {
    let found = core
        .db
        .query_row(
            "SELECT id, state, size_bytes FROM archive WHERE path_key = ?1",
            [key],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            },
        )
        .optional()?;
    found
        .map(|(id, state, size)| {
            ArchiveState::parse(&state)
                .map(|state| (id, state, size))
                .ok_or_else(|| CoreError::Message(format!("état d'archive inconnu : {state}")))
        })
        .transpose()
}

fn insert_row(
    core: &Core,
    path: &str,
    key: &str,
    file_name: &str,
    state: ArchiveState,
    size: Option<i64>,
) -> Result<i64> {
    core.db.execute(
        "INSERT INTO archive (path, path_key, file_name, state, size_bytes) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        (path, key, file_name, state.as_str(), size),
    )?;
    Ok(core.db.last_insert_rowid())
}

fn set_state_and_size(core: &Core, id: i64, state: ArchiveState, size: Option<i64>) -> Result<()> {
    core.db.execute(
        "UPDATE archive SET state = ?1, size_bytes = ?2 WHERE id = ?3",
        (state.as_str(), size, id),
    )?;
    Ok(())
}

fn clear_hash(core: &Core, id: i64) -> Result<()> {
    core.db
        .execute("UPDATE archive SET hash = NULL WHERE id = ?1", [id])?;
    Ok(())
}

/// The archive row for a file that has landed (or is being recorded as it
/// is). Finds the row by [`path_key`] and creates it when absent. The state
/// comes from the disk: a file there is `ready` (its size read from the disk,
/// else `size`), no file is `missing`.
///
/// On a row that already exists, a `missing` or `incomplete` state is
/// re-read from the disk (this is how a finished transfer becomes `ready`);
/// a `ready` row keeps its state and only gains a size it lacked; a
/// `hashing` row is left alone. A `missing`, `incomplete` or `trashed` row
/// that finds its file again loses its hash (the bytes may differ now) and
/// becomes `ready`; a `trashed` row whose file is not back stays `trashed`.
/// Never reads file bytes.
pub fn register(core: &Core, path: &Path, file_name: &str, size: Option<i64>) -> Result<i64> {
    let key = path_key(path);
    let on_disk = disk_size(path);
    let Some((id, state, stored_size)) = find_row(core, &key)? else {
        let (state, size) = match on_disk {
            Some(len) => (ArchiveState::Ready, Some(len)),
            None => (ArchiveState::Missing, size),
        };
        return insert_row(
            core,
            &path.display().to_string(),
            &key,
            file_name,
            state,
            size,
        );
    };
    match state {
        ArchiveState::Missing | ArchiveState::Incomplete => {
            let (state, size) = match on_disk {
                Some(len) => (ArchiveState::Ready, Some(len)),
                None => (ArchiveState::Missing, size.or(stored_size)),
            };
            set_state_and_size(core, id, state, size)?;
            if state == ArchiveState::Ready {
                // A file is on that path again, and it may not be the one
                // the stored hash described: the hash is not trusted any more.
                clear_hash(core, id)?;
            }
        }
        ArchiveState::Ready => {
            if stored_size.is_none() {
                if let Some(size) = on_disk.or(size) {
                    set_state_and_size(core, id, ArchiveState::Ready, Some(size))?;
                }
            }
        }
        ArchiveState::Trashed => {
            // The same file name was downloaded again after the archive went
            // to the trash: what counts is the file now on the path. The row
            // is read again from the disk like a `missing` one, and its hash
            // is not trusted (the bytes may differ). The copy in the trash
            // stays there.
            if let Some(len) = on_disk {
                set_state_and_size(core, id, ArchiveState::Ready, Some(len))?;
                clear_hash(core, id)?;
                core.db
                    .execute("UPDATE archive SET trashed_to = NULL WHERE id = ?1", [id])?;
            }
        }
        ArchiveState::Hashing => {}
    }
    Ok(id)
}

/// The archive row for a transfer that has not finished: same lookup as
/// [`register`], but a new row is `incomplete` whatever the disk holds (a
/// half-written file is there). A `missing` row becomes `incomplete`; any
/// other state is left alone.
pub fn register_incomplete(core: &Core, path: &Path, file_name: &str) -> Result<i64> {
    let key = path_key(path);
    match find_row(core, &key)? {
        Some((id, ArchiveState::Missing, size)) => {
            set_state_and_size(core, id, ArchiveState::Incomplete, size)?;
            Ok(id)
        }
        Some((id, _, _)) => Ok(id),
        None => insert_row(
            core,
            &path.display().to_string(),
            &key,
            file_name,
            ArchiveState::Incomplete,
            None,
        ),
    }
}

/// Bookkeeping rides on operations that worked before archives existed
/// (finishing a transfer, filing a capture). It must never turn one of them
/// into an error: a failure is journaled (`archives.attach_failed`) and the
/// row keeps a NULL `archive_id`, which the next start-up [`backfill`] picks
/// up. Everything below that links rows to archives goes through this.
fn tolerate(core: &Core, what: &str, result: Result<()>) {
    if let Err(error) = result {
        let payload = serde_json::json!({ "what": what, "error": error.to_string() });
        // The journal may be the thing that is failing; nothing more to do then.
        let _ = core.log_event("archives.attach_failed", &payload.to_string());
    }
}

/// Last component of a stored path (see `file_name_of`), for callers that
/// only have the path string.
pub(crate) fn stored_file_name(path: &str) -> String {
    file_name_of(path)
}

/// Point a mod at the archive its `archive_path` names, creating the row if
/// needed (`in_flight`: a transfer under way, so `incomplete`). Never fails.
pub(crate) fn link_mod(core: &Core, mod_id: i64, path: &str, in_flight: bool) {
    tolerate(
        core,
        "mod",
        (|| {
            let name = file_name_of(path);
            let id = if in_flight {
                register_incomplete(core, Path::new(path), &name)?
            } else {
                register(core, Path::new(path), &name, None)?
            };
            attach_mod(core, mod_id, id)
        })(),
    );
}

/// Same for a ledger row. Never fails.
pub(crate) fn link_download(
    core: &Core,
    download_id: i64,
    path: &str,
    file_name: &str,
    size: Option<i64>,
    in_flight: bool,
) {
    tolerate(
        core,
        "download",
        (|| {
            let id = if in_flight {
                register_incomplete(core, Path::new(path), file_name)?
            } else {
                register(core, Path::new(path), file_name, size)?
            };
            attach_download(core, download_id, id)
        })(),
    );
}

/// A transfer is whole: its row is read from the disk (`ready`, or `missing`
/// if the file is not there) and the mod and the ledger row both point at it.
/// Never fails.
pub(crate) fn settle(
    core: &Core,
    download_id: i64,
    mod_id: i64,
    path: &Path,
    file_name: &str,
    size: Option<i64>,
) {
    tolerate(
        core,
        "settle",
        (|| {
            let id = register(core, path, file_name, size)?;
            attach_mod(core, mod_id, id)?;
            attach_download(core, download_id, id)
        })(),
    );
}

/// A transfer is whole and its file is on disk: like [`settle`], and the row
/// moves to `hashing` at once, so the mod cannot be installed before the
/// content is checked. Any hash and size the row held are dropped: a file has
/// just landed on this path, and it may not be the one they described (the
/// human deleted the old one and downloaded again). Returns the archive to
/// hand to [`plan_verification`], `None` when there is nothing to verify (no
/// file on disk) or when a link failed (then the row is left as [`settle`]
/// leaves it and the next start-up fill repairs it). Never fails.
pub(crate) fn settle_for_verification(
    core: &Core,
    download_id: i64,
    mod_id: i64,
    path: &Path,
    file_name: &str,
    size: Option<i64>,
) -> Option<i64> {
    let mut to_verify = None;
    tolerate(
        core,
        "settle",
        (|| {
            let id = register(core, path, file_name, size)?;
            attach_mod(core, mod_id, id)?;
            attach_download(core, download_id, id)?;
            if begin_hashing(core, id, disk_size(path))? {
                to_verify = Some(id);
            }
            Ok(())
        })(),
    );
    to_verify
}

/// `ready` becomes `hashing`, with no hash and the size the disk says. False
/// for any other row.
fn begin_hashing(core: &Core, archive_id: i64, size: Option<i64>) -> Result<bool> {
    let changed = core.db.execute(
        "UPDATE archive SET state = 'hashing', hash = NULL, \
             size_bytes = COALESCE(?2, size_bytes) \
         WHERE id = ?1 AND state = 'ready'",
        (archive_id, size),
    )?;
    Ok(changed > 0)
}

/// Give a ledger row the archive its mod already has. Never fails.
pub(crate) fn share_with_mod(core: &Core, download_id: i64, mod_id: i64) {
    tolerate(
        core,
        "share",
        (|| {
            if let Some(archive) = for_mod(core, mod_id)? {
                attach_download(core, download_id, archive.id)?;
            }
            Ok(())
        })(),
    );
}

fn ensure_exists(core: &Core, archive_id: i64) -> Result<()> {
    if get(core, archive_id)?.is_none() {
        return Err(CoreError::Message(format!(
            "archive {archive_id} introuvable"
        )));
    }
    Ok(())
}

/// Point a mod at an archive. The mod's `archive_path` is not touched.
pub fn attach_mod(core: &Core, mod_id: i64, archive_id: i64) -> Result<()> {
    ensure_exists(core, archive_id)?;
    let changed = core.db.execute(
        "UPDATE mod_ SET archive_id = ?1 WHERE id = ?2",
        (archive_id, mod_id),
    )?;
    if changed == 0 {
        return Err(CoreError::Message(format!("mod {mod_id} introuvable")));
    }
    Ok(())
}

/// Point a ledger row at an archive. The row's `path` is not touched.
pub fn attach_download(core: &Core, download_id: i64, archive_id: i64) -> Result<()> {
    ensure_exists(core, archive_id)?;
    let changed = core.db.execute(
        "UPDATE download SET archive_id = ?1 WHERE id = ?2",
        (archive_id, download_id),
    )?;
    if changed == 0 {
        return Err(CoreError::Message(format!(
            "téléchargement {download_id} introuvable"
        )));
    }
    Ok(())
}

/// One archive by id.
pub fn get(core: &Core, archive_id: i64) -> Result<Option<Archive>> {
    core.db
        .query_row(
            &format!("SELECT {COLUMNS} FROM archive WHERE id = ?1"),
            [archive_id],
            read_archive,
        )
        .optional()
        .map_err(CoreError::from)
}

/// The archive a path names, whichever way the path is spelled.
pub fn find_by_path(core: &Core, path: &Path) -> Result<Option<Archive>> {
    core.db
        .query_row(
            &format!("SELECT {COLUMNS} FROM archive WHERE path_key = ?1"),
            [path_key(path)],
            read_archive,
        )
        .optional()
        .map_err(CoreError::from)
}

/// The archive a mod points at, `None` when it points at none. A
/// soft-deleted mod keeps its archive.
pub fn for_mod(core: &Core, mod_id: i64) -> Result<Option<Archive>> {
    core.db
        .query_row(
            "SELECT archive.id, archive.hash, archive.size_bytes, archive.path, \
                    archive.path_key, archive.file_name, archive.state, archive.first_seen_at, \
                    archive.trashed_to \
             FROM mod_ JOIN archive ON archive.id = mod_.archive_id \
             WHERE mod_.id = ?1",
            [mod_id],
            read_archive,
        )
        .optional()
        .map_err(CoreError::from)
}

/// Every archive row in one state, oldest first.
pub(crate) fn in_state(core: &Core, state: ArchiveState) -> Result<Vec<Archive>> {
    let mut stmt = core.db.prepare(&format!(
        "SELECT {COLUMNS} FROM archive WHERE state = ?1 ORDER BY id"
    ))?;
    let rows = stmt
        .query_map([state.as_str()], read_archive)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// The archive that holds this content, `None` when no row has the hash.
pub fn find_by_hash(core: &Core, hash: &str) -> Result<Option<Archive>> {
    core.db
        .query_row(
            &format!("SELECT {COLUMNS} FROM archive WHERE hash = ?1"),
            [hash],
            read_archive,
        )
        .optional()
        .map_err(CoreError::from)
}

/// The mods whose archive is being verified right now (state `hashing`):
/// the Mods table shows them as « Vérification ».
pub fn verifying_mods(core: &Core) -> Result<HashSet<i64>> {
    let mut stmt = core.db.prepare(
        "SELECT mod_.id FROM mod_ JOIN archive ON archive.id = mod_.archive_id \
         WHERE archive.state = 'hashing'",
    )?;
    let ids = stmt
        .query_map([], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    Ok(ids)
}

/// Refuse to go on while the mod's archive is being verified. The install
/// path calls this before it reads the file.
pub fn ensure_not_verifying(core: &Core, mod_id: i64, name: &str) -> Result<()> {
    if for_mod(core, mod_id)?.is_some_and(|archive| archive.state == ArchiveState::Hashing) {
        return Err(CoreError::Message(format!(
            "« {name} » est en cours de vérification : attends un instant avant de l'installer."
        )));
    }
    Ok(())
}

/// True while a transfer is writing to this archive's file: a mod of it is
/// still `downloading`, or a ledger row of it is `queued` or `progress`. Such a
/// file is neither judged, merged, moved nor trashed.
pub(crate) fn transfer_under_way(core: &Core, archive_id: i64) -> Result<bool> {
    let busy: bool = core.db.query_row(
        "SELECT EXISTS (SELECT 1 FROM mod_ WHERE archive_id = ?1 \
                        AND status = 'downloading' AND deleted_at IS NULL) \
             OR EXISTS (SELECT 1 FROM download WHERE archive_id = ?1 \
                        AND phase IN ('queued', 'progress'))",
        [archive_id],
        |row| row.get(0),
    )?;
    Ok(busy)
}

/// Size and modification time (nanoseconds since 1970) of a file: what the
/// background pass remembers about a file it has judged, so that it reads it
/// again only if it changed.
pub(crate) fn file_stamp(path: &Path) -> Option<(i64, i64)> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let size = i64::try_from(meta.len()).ok()?;
    let nanos = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some((size, i64::try_from(nanos).unwrap_or(i64::MAX)))
}

/// The stamp of the file when this row was last judged, if it was.
pub(crate) fn judged_stamp(core: &Core, archive_id: i64) -> Result<Option<(i64, i64)>> {
    let found: Option<(Option<i64>, Option<i64>)> = core
        .db
        .query_row(
            "SELECT judged_size, judged_mtime FROM archive WHERE id = ?1",
            [archive_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(found.and_then(|(size, mtime)| size.zip(mtime)))
}

/// Remember (or, with `None`, forget) the stamp of the file as it was judged.
pub(crate) fn set_judged(core: &Core, archive_id: i64, stamp: Option<(i64, i64)>) -> Result<()> {
    core.db.execute(
        "UPDATE archive SET judged_size = ?1, judged_mtime = ?2 WHERE id = ?3",
        (stamp.map(|s| s.0), stamp.map(|s| s.1), archive_id),
    )?;
    Ok(())
}

/// Refuse to install from an archive the list knows to be cut (`incomplete`:
/// « à retélécharger ») or whose file is gone (`missing` and nothing at `path`).
/// A `missing` row whose file is back is let through: the file is what counts,
/// and the next background pass puts the row right. The install path calls this
/// after [`ensure_not_verifying`].
pub fn ensure_file_usable(core: &Core, mod_id: i64, name: &str, path: &Path) -> Result<()> {
    let Some(archive) = for_mod(core, mod_id)? else {
        return Ok(());
    };
    match archive.state {
        ArchiveState::Incomplete => Err(CoreError::Message(format!(
            "« {name} » : l'archive est incomplète ou abîmée, elle ne peut pas être installée. Retélécharge-la."
        ))),
        ArchiveState::Trashed if disk_size(path).is_none() => Err(CoreError::Message(format!(
            "« {name} » : l'archive est dans la corbeille de ModLab. Retélécharge-la."
        ))),
        ArchiveState::Missing if disk_size(path).is_none() => {
            Err(CoreError::Message(format!(
                "« {name} » : le fichier de l'archive est introuvable ({}). Retélécharge-la ou remets le fichier à sa place.",
                path.display()
            )))
        }
        _ => Ok(()),
    }
}

/// How an archive line should be flagged in the Mods table: `Some("incomplete")`
/// (« à retélécharger »), `Some("missing")` (« fichier introuvable »),
/// `Some("trashed")` (the archive went to the trash because another instance's
/// Supprimer was the last to use it: « à retélécharger » too), or `None`. Only the mods that are archived and can be installed carry a flag;
/// an installed mod does not need its archive to work.
pub fn problem_flags(core: &Core) -> Result<HashMap<i64, ArchiveState>> {
    let mut stmt = core.db.prepare(
        "SELECT mod_.id, archive.state FROM mod_ JOIN archive ON archive.id = mod_.archive_id          WHERE mod_.status = 'archived' AND archive.state IN ('incomplete', 'missing', 'trashed')",
    )?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, state)| ArchiveState::parse(&state).map(|state| (id, state)))
        .collect())
}

/// The INSTALLED lines whose archive is not there to go back to: its state is
/// `trashed` (set aside by « Libérer de l'espace » or by another instance's
/// Supprimer), `missing` or `incomplete`. The mod works, so the table shows
/// nothing alarming ([`problem_flags`] only flags archived lines); this is only
/// what Désinstaller reads to warn first, because the line then goes back to
/// an archive that has to be downloaded again.
pub fn archive_gone_mods(core: &Core) -> Result<HashSet<i64>> {
    let mut stmt = core.db.prepare(
        "SELECT mod_.id FROM mod_ JOIN archive ON archive.id = mod_.archive_id \
         WHERE mod_.status = 'installed' \
           AND archive.state IN ('incomplete', 'missing', 'trashed')",
    )?;
    let ids = stmt
        .query_map([], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    Ok(ids)
}

/// Start-up: `hashing` is a transient state, so a row still in it was left
/// by a verification the app did not finish (closed, crashed). Each goes back
/// to what the disk says (`ready` with no hash, or `missing`) and the
/// computation is left to a later step. Returns how many rows it freed.
pub(crate) fn recover_interrupted(core: &Core) -> Result<usize> {
    let stuck: Vec<(i64, String)> = {
        let mut stmt = core
            .db
            .prepare("SELECT id, path FROM archive WHERE state = 'hashing' ORDER BY id")?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    for (id, path) in &stuck {
        let (state, size) = match disk_size(Path::new(path)) {
            Some(len) => (ArchiveState::Ready, Some(len)),
            None => (ArchiveState::Missing, None),
        };
        core.db.execute(
            "UPDATE archive SET state = ?1, size_bytes = COALESCE(?2, size_bytes) WHERE id = ?3",
            (state.as_str(), size, id),
        )?;
    }
    if !stuck.is_empty() {
        let ids: Vec<i64> = stuck.iter().map(|(id, _)| *id).collect();
        let payload = serde_json::json!({ "archives": ids });
        core.log_event("archives.verification_interrupted", &payload.to_string())?;
    }
    Ok(stuck.len())
}

/// The instances that use an archive, by id, sorted: those with a mod that
/// points at it, that mod not soft-deleted, and still listed in one of the
/// instance's branches. A soft-deleted mod does not count. An instance that
/// sits in the trash does count: bringing it back must find its archives.
/// A branch that belongs to no instance (`instance_id` empty, an old row)
/// still counts: it stands for itself, as the negative of its own id, so an
/// archive it uses is never taken for unused.
pub fn instances_using(core: &Core, archive_id: i64) -> Result<Vec<i64>> {
    let mut stmt = core.db.prepare(
        "SELECT DISTINCT COALESCE(loadout.instance_id, -loadout.id) AS owner \
         FROM mod_ \
         JOIN loadout_entry ON loadout_entry.mod_id = mod_.id \
         JOIN loadout ON loadout.id = loadout_entry.loadout_id \
         WHERE mod_.archive_id = ?1 AND mod_.deleted_at IS NULL \
         ORDER BY owner",
    )?;
    let ids = stmt
        .query_map([archive_id], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids)
}

/// The live lines of an instance that use an archive: mods not soft-deleted,
/// listed in a branch of that instance (any branch, a branch in the trash
/// excepted), not still downloading. `(mod id, name)`, oldest first. This is
/// what « already in this instance » means.
pub fn live_lines_in_instance(
    core: &Core,
    instance_id: i64,
    archive_id: i64,
) -> Result<Vec<(i64, String)>> {
    let mut stmt = core.db.prepare(
        "SELECT DISTINCT mod_.id, mod_.name          FROM mod_          JOIN loadout_entry ON loadout_entry.mod_id = mod_.id          JOIN loadout ON loadout.id = loadout_entry.loadout_id          WHERE mod_.archive_id = ?1 AND mod_.deleted_at IS NULL            AND mod_.status <> 'downloading'            AND loadout.instance_id = ?2 AND loadout.deleted_at IS NULL          ORDER BY mod_.id",
    )?;
    let lines = stmt
        .query_map((archive_id, instance_id), |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(lines)
}

/// The instance a branch belongs to.
pub fn instance_of_loadout(core: &Core, loadout_id: i64) -> Result<Option<i64>> {
    let found: Option<Option<i64>> = core
        .db
        .query_row(
            "SELECT instance_id FROM loadout WHERE id = ?1",
            [loadout_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.flatten())
}

/// Drop an archive row that nothing points at and whose file is not a
/// finished one (`missing`, `incomplete` or `hashing`): the leftover of a
/// transfer that turned out to duplicate a file already on file. Returns
/// whether a row was dropped. Never touches the disk, and never drops a
/// `ready` or `trashed` row, nor one a mod or a ledger row still points at.
pub fn discard_if_unused(core: &Core, archive_id: i64) -> Result<bool> {
    let dropped = core.db.execute(
        "DELETE FROM archive WHERE id = ?1 \
           AND state IN ('missing', 'incomplete', 'hashing') \
           AND NOT EXISTS (SELECT 1 FROM mod_ WHERE archive_id = ?1) \
           AND NOT EXISTS (SELECT 1 FROM download WHERE archive_id = ?1)",
        [archive_id],
    )?;
    Ok(dropped > 0)
}

/// Record that an archive's file went to the internal trash, at `trashed_to`.
/// The row stays (with its hash and its `path`, the place the file came from)
/// and the state becomes `trashed`. The caller has already moved the file, in
/// the same unit of work (see [`crate::mod_lifecycle`]). Refused for a row
/// that is being hashed or is already trashed. Never touches the disk.
pub fn trash_archive(core: &Core, archive_id: i64, trashed_to: &Path) -> Result<()> {
    let changed = core.db.execute(
        "UPDATE archive SET state = 'trashed', trashed_to = ?1 \
         WHERE id = ?2 AND state IN ('ready', 'missing', 'incomplete')",
        (trashed_to.display().to_string(), archive_id),
    )?;
    if changed == 0 {
        return Err(CoreError::Message(format!(
            "l'archive {archive_id} ne peut pas passer à la corbeille (introuvable, en vérification ou déjà à la corbeille)"
        )));
    }
    Ok(())
}

/// Undo [`trash_archive`] after a failure further on: the row gets back the
/// state it had and forgets the trash location. A row that is not `trashed`
/// is left alone. Never touches the disk.
pub fn untrash_archive(core: &Core, archive_id: i64, previous: ArchiveState) -> Result<()> {
    core.db.execute(
        "UPDATE archive SET state = ?1, trashed_to = NULL WHERE id = ?2 AND state = 'trashed'",
        (previous.as_str(), archive_id),
    )?;
    Ok(())
}

/// True while any archive is being verified (state `hashing`): its file has
/// just landed and a hash is being computed. The rollback of that step puts
/// a file back from the internal trash, so the trash must not be emptied.
pub fn any_verifying(core: &Core) -> Result<bool> {
    let any: bool = core.db.query_row(
        "SELECT EXISTS (SELECT 1 FROM archive WHERE state = 'hashing')",
        [],
        |row| row.get(0),
    )?;
    Ok(any)
}

/// The internal trash no longer holds these items (sent to the Windows
/// recycle bin, or deleted on request): every `trashed` archive whose
/// `trashed_to` is one of them forgets the location. The state stays
/// `trashed`: the row, its hash and the place the file came from are kept,
/// the file can be downloaded again. `gone` holds [`path_key`]s. Returns how
/// many rows changed. Never touches the disk.
pub fn forget_trash_locations(core: &Core, gone: &HashSet<String>) -> Result<usize> {
    if gone.is_empty() {
        return Ok(0);
    }
    let rows: Vec<(i64, String)> = {
        let mut stmt = core.db.prepare(
            "SELECT id, trashed_to FROM archive \
             WHERE state = 'trashed' AND trashed_to IS NOT NULL",
        )?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    let mut changed = 0;
    for (id, to) in rows {
        if gone.contains(&path_key(Path::new(&to))) {
            changed += core.db.execute(
                "UPDATE archive SET trashed_to = NULL WHERE id = ?1 AND state = 'trashed'",
                [id],
            )?;
        }
    }
    Ok(changed)
}

/// What the start-up pass did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Backfill {
    pub created: usize,
    pub ready: usize,
    pub missing: usize,
    pub incomplete: usize,
    pub mods_attached: usize,
    pub downloads_attached: usize,
}

impl Backfill {
    fn is_empty(&self) -> bool {
        self.created == 0 && self.mods_attached == 0 && self.downloads_attached == 0
    }
}

/// A file named by an existing `mod_.archive_path` that has no row yet.
struct Candidate {
    path: String,
    size: Option<i64>,
    /// Some mod row with this path says `downloading`.
    in_flight: bool,
}

/// Start-up pass for a database that predates the table (and any row a
/// later write left unattached): one row per distinct [`path_key`] among
/// the `mod_.archive_path` values, then every mod and ledger row whose path
/// matches gets its `archive_id`. Soft-deleted mods are attached too.
/// Nothing is hashed; the disk is only asked for existence and size.
///
/// Idempotent: it only looks at rows whose `archive_id` is empty, so a second
/// run finds nothing to do, writes nothing and journals nothing. All writes
/// land in one SQL transaction, or none does.
///
/// Doubles such as `X (2).zip` are not merged: each path is its own row.
pub(crate) fn backfill(core: &Core) -> Result<Backfill> {
    let mods: Vec<(i64, String, Option<i64>, String)> = {
        let mut stmt = core.db.prepare(
            "SELECT id, archive_path, size_bytes, status FROM mod_ \
             WHERE archive_id IS NULL AND archive_path IS NOT NULL \
               AND TRIM(archive_path) <> '' ORDER BY id",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    let downloads: Vec<(i64, String, Option<i64>)> = {
        let mut stmt = core.db.prepare(
            "SELECT id, path, size_bytes FROM download \
             WHERE archive_id IS NULL AND TRIM(path) <> '' ORDER BY id",
        )?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    if mods.is_empty() && downloads.is_empty() {
        return Ok(Backfill::default());
    }

    let mut known: HashMap<String, i64> = {
        let mut stmt = core.db.prepare("SELECT path_key, id FROM archive")?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<HashMap<String, i64>>>()?;
        rows
    };

    // Plan first, in memory, so a database with nothing to do opens no
    // transaction at all.
    let mut order: Vec<String> = Vec::new();
    let mut candidates: HashMap<String, Candidate> = HashMap::new();
    for (_, path, size, status) in &mods {
        let key = path_key(Path::new(path));
        if known.contains_key(&key) {
            continue;
        }
        let in_flight = status == crate::loadout::STATUS_DOWNLOADING;
        match candidates.get_mut(&key) {
            Some(candidate) => {
                candidate.size = candidate.size.or(*size);
                candidate.in_flight |= in_flight;
            }
            None => {
                order.push(key.clone());
                candidates.insert(
                    key,
                    Candidate {
                        path: path.clone(),
                        size: *size,
                        in_flight,
                    },
                );
            }
        }
    }
    for (_, path, size) in &downloads {
        if let Some(candidate) = candidates.get_mut(&path_key(Path::new(path))) {
            candidate.size = candidate.size.or(*size);
        }
    }

    // Every disk question is asked here, before the SQL transaction opens:
    // a slow or absent drive must not hold the database lock.
    let planned: Vec<(&String, &Candidate, ArchiveState, Option<i64>)> = order
        .iter()
        .map(|key| {
            let candidate = &candidates[key];
            let (state, size) = match (disk_size(Path::new(&candidate.path)), candidate.in_flight) {
                (Some(len), false) => (ArchiveState::Ready, Some(len)),
                (Some(len), true) => (ArchiveState::Incomplete, Some(len)),
                (None, _) => (ArchiveState::Missing, candidate.size),
            };
            (key, candidate, state, size)
        })
        .collect();

    let mut report = Backfill::default();
    core.db.execute("BEGIN", [])?;
    let result = (|| -> Result<()> {
        for (key, candidate, state, size) in &planned {
            let (state, size) = (*state, *size);
            let id = insert_row(
                core,
                &candidate.path,
                key,
                &file_name_of(&candidate.path),
                state,
                size,
            )?;
            known.insert((*key).clone(), id);
            report.created += 1;
            match state {
                ArchiveState::Ready => report.ready += 1,
                ArchiveState::Missing => report.missing += 1,
                ArchiveState::Incomplete => report.incomplete += 1,
                ArchiveState::Hashing | ArchiveState::Trashed => {}
            }
        }
        for (mod_id, path, _, _) in &mods {
            if let Some(id) = known.get(&path_key(Path::new(path))) {
                core.db.execute(
                    "UPDATE mod_ SET archive_id = ?1 WHERE id = ?2 AND archive_id IS NULL",
                    (id, mod_id),
                )?;
                report.mods_attached += 1;
            }
        }
        for (download_id, path, _) in &downloads {
            if let Some(id) = known.get(&path_key(Path::new(path))) {
                core.db.execute(
                    "UPDATE download SET archive_id = ?1 WHERE id = ?2 AND archive_id IS NULL",
                    (id, download_id),
                )?;
                report.downloads_attached += 1;
            }
        }
        Ok(())
    })();
    match result {
        Ok(()) => {
            core.db.execute("COMMIT", [])?;
            Ok(report)
        }
        Err(e) => {
            let _ = core.db.execute("ROLLBACK", []);
            Err(CoreError::Message(format!(
                "la liste des archives n'a pas pu être remplie, rien n'a été modifié : {e}"
            )))
        }
    }
}

/// Run [`backfill`] and journal it as one committed transaction when it did
/// something or when a safety copy was just taken. A run with nothing to do
/// writes no event.
pub(crate) fn migrate_existing(core: &Core, backup: Option<&Backup>) -> Result<()> {
    let report = backfill(core)?;
    if report.is_empty() && backup.is_none() {
        return Ok(());
    }
    let mut tx = Transaction::new(core, "archives.migrated");
    if let Some(backup) = backup {
        if backup.created {
            tx.step(format!(
                "copie de sauvegarde de la base avant la liste des archives : {}",
                backup.path.display()
            ));
        } else {
            // Not taken now: say which one is kept, and from when.
            let from = crate::mod_measure::modified_iso(&backup.path)
                .map_or_else(|| "date inconnue".to_string(), |at| format!("du {at}"));
            tx.step(format!(
                "copie de sauvegarde déjà présente, conservée ({from}) : {}",
                backup.path.display()
            ));
        }
    }
    tx.step(format!(
        "{} archives enregistrées ({} présentes, {} manquantes, {} incomplètes)",
        report.created, report.ready, report.missing, report.incomplete
    ));
    tx.step(format!(
        "{} mods et {} téléchargements rattachés à leur archive",
        report.mods_attached, report.downloads_attached
    ));
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod known_tests;
#[cfg(test)]
mod reconcile_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod verify_tests;
