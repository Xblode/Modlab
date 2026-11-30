//! « Libérer de l'espace »: set aside the archives that are no longer needed to
//! play, because every mod that uses them is installed and the game extracts
//! its archives (see [`GameAdapter::archive_unneeded_once_installed`]).
//!
//! Nothing is deleted. Each archive file goes to the internal trash
//! ([`crate::files::trash_for_rollback`]) and its row becomes `trashed`
//! ([`archives::trash_archive`], with `trashed_to`). The installed mods keep
//! working and show nothing alarming; uninstalling one later means getting its
//! archive back, which « Retélécharger » does (the file comes back from the
//! trash while it is still there, see [`crate::redownload`]).
//!
//! **Which archives.** An archive is concerned only when ALL of these hold:
//! - it is `ready` (not being hashed, not cut, not already set aside);
//! - it has at least one live line (a mod not soft-deleted), in any instance
//!   and any branch, and EVERY such line is `installed` with its installed
//!   files still on disk (an installed line whose files are gone would have
//!   nothing left but the archive);
//! - every line is listed in branches of games whose adapter says the archive
//!   is not needed once installed (a game nobody registered says no);
//! - no transfer writes to it, and no unfiled capture (a download not yet
//!   attached to an instance) points at it.
//!
//! One line still archived, downloading or being verified, anywhere, keeps the
//! archive where it is. The decision is taken again for each archive at the
//! moment it is moved ([`free`]), from the ids the person confirmed: what
//! changed in between is skipped, never freed.
//!
//! **Atomicity.** Per archive: the file moves under a guard that puts it back
//! when dropped, the row is written, the result is checked, and only then is
//! the guard committed. Any failure puts the file back and leaves the row as it
//! was; the archive is reported as failed and the run goes on with the others.
//! The host holds the same app-wide claim as « Vider la corbeille » for the
//! whole call, and the call refuses while an archive is being verified (the
//! rollback of that step puts a file back from the trash).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::adapter_registry::AdapterRegistry;
use crate::archives::{self, Archive, ArchiveState};
use crate::files;
use crate::loadout::STATUS_INSTALLED;
use crate::transaction::Transaction;
use crate::{Core, CoreError, Result};

/// One archive that can be (or was) set aside.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreeItem {
    pub archive_id: i64,
    pub file_name: String,
    pub path: PathBuf,
    /// Size of the file on disk when it was measured.
    pub bytes: u64,
}

/// What [`free`] would do, measured on the disk: how many archives and how
/// many bytes they hold.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FreePreview {
    pub items: Vec<FreeItem>,
    pub bytes: u64,
}

/// An archive that was not moved, with the reason (French, for the screen).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Left {
    pub archive_id: i64,
    pub file_name: String,
    pub reason: String,
}

/// What [`free`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FreeReport {
    /// Moved to the internal trash, row `trashed`.
    pub freed: Vec<FreeItem>,
    /// Not moved because it was no longer concerned when its turn came (a line
    /// was uninstalled meanwhile, the file had gone, ...). Nothing changed.
    pub skipped: Vec<Left>,
    /// The move or the write failed: the file is back where it was and the row
    /// is as it was.
    pub failed: Vec<Left>,
    /// Set when the journal entry could not be written. The moves are done.
    pub journal_error: Option<String>,
}

impl FreeReport {
    /// Bytes of the archives that were set aside.
    #[must_use]
    pub fn freed_bytes(&self) -> u64 {
        self.freed.iter().map(|item| item.bytes).sum()
    }
}

/// The archives concerned, from the database alone (no file is touched: call
/// [`measure`] after letting go of the database lock). Oldest first.
pub fn candidates(core: &Core, registry: &AdapterRegistry) -> Result<Vec<Archive>> {
    let mut found = Vec::new();
    for archive in archives::in_state(core, ArchiveState::Ready)? {
        if is_concerned(core, registry, &archive)? {
            found.push(archive);
        }
    }
    Ok(found)
}

/// Ask the disk for the size of each candidate. A candidate whose file is not
/// there has nothing to free and is left out. No database access.
#[must_use]
pub fn measure(candidates: &[Archive]) -> FreePreview {
    let mut preview = FreePreview::default();
    for archive in candidates {
        let Some(bytes) = archives::disk_size(&archive.path).and_then(|n| u64::try_from(n).ok())
        else {
            continue;
        };
        preview.bytes += bytes;
        preview.items.push(FreeItem {
            archive_id: archive.id,
            file_name: archive.file_name.clone(),
            path: archive.path.clone(),
            bytes,
        });
    }
    preview
}

/// [`candidates`] then [`measure`], for a caller that owns the `Core` (tests,
/// the CLI).
pub fn preview(core: &Core, registry: &AdapterRegistry) -> Result<FreePreview> {
    Ok(measure(&candidates(core, registry)?))
}

/// Move the confirmed archives to the internal trash. See the module
/// documentation. `ids` are archive ids from a preview; each one is judged
/// again here and skipped when it is no longer concerned.
///
/// Refused (nothing moved) while an archive is being verified.
pub fn free(
    core: &Core,
    data_root: &Path,
    registry: &AdapterRegistry,
    ids: &[i64],
) -> Result<FreeReport> {
    if archives::any_verifying(core)? {
        return Err(CoreError::Message(
            "Une archive est en cours de vérification : réessaie dans un instant.".to_string(),
        ));
    }
    let concerned: HashSet<i64> = candidates(core, registry)?
        .into_iter()
        .map(|archive| archive.id)
        .collect();
    let mut report = FreeReport::default();
    let mut seen = HashSet::new();
    for &id in ids {
        if !seen.insert(id) {
            continue;
        }
        let Some(archive) = archives::get(core, id)? else {
            report.skipped.push(Left {
                archive_id: id,
                file_name: format!("archive {id}"),
                reason: "cette archive n'existe plus".to_string(),
            });
            continue;
        };
        if !concerned.contains(&id) {
            report.skipped.push(Left {
                archive_id: id,
                file_name: archive.file_name,
                reason: "elle est encore nécessaire (un mod n'est plus installé, ou un transfert la touche)"
                    .to_string(),
            });
            continue;
        }
        move_one(core, data_root, archive, &mut report);
    }
    record(core, &mut report);
    Ok(report)
}

/// One archive: file under guard, row, check, commit. Anything wrong puts the
/// file back and leaves the row as it was.
fn move_one(core: &Core, data_root: &Path, archive: Archive, report: &mut FreeReport) {
    let fail = |report: &mut FreeReport, archive: &Archive, reason: String| {
        report.failed.push(Left {
            archive_id: archive.id,
            file_name: archive.file_name.clone(),
            reason,
        });
    };
    let Some(bytes) = archives::disk_size(&archive.path).and_then(|n| u64::try_from(n).ok()) else {
        report.skipped.push(Left {
            archive_id: archive.id,
            file_name: archive.file_name,
            reason: "le fichier n'est plus à sa place".to_string(),
        });
        return;
    };
    let guard = match files::trash_for_rollback(data_root, &archive.path) {
        Ok(Some(guard)) => guard,
        Ok(None) => {
            report.skipped.push(Left {
                archive_id: archive.id,
                file_name: archive.file_name,
                reason: "le fichier n'est plus à sa place".to_string(),
            });
            return;
        }
        // The file is still where it was (a locked file, another volume).
        Err(err) => return fail(report, &archive, err.to_string()),
    };
    if let Err(err) = archives::trash_archive(core, archive.id, guard.trashed_path()) {
        // `guard` drops here: the file goes back.
        return fail(report, &archive, err.to_string());
    }
    let recorded = archives::get(core, archive.id)
        .ok()
        .flatten()
        .is_some_and(|row| {
            row.state == ArchiveState::Trashed
                && row.trashed_to.as_deref() == Some(guard.trashed_path())
        });
    if !recorded || !guard.trashed_path().exists() || archive.path.exists() {
        // The row or the disk does not say what was meant: undo both.
        let _ = archives::untrash_archive(core, archive.id, ArchiveState::Ready);
        return fail(
            report,
            &archive,
            "vérification échouée : l'archive n'est pas dans la corbeille".to_string(),
        );
    }
    let trashed_to = guard.trashed_path().to_path_buf();
    guard.commit();
    let payload = serde_json::json!({
        "archive": archive.id,
        "trashed_to": trashed_to.display().to_string(),
        "reason": "free_space",
    });
    // The journal is a record, not a condition: the move is done.
    let _ = core.log_event("archive.trashed", &payload.to_string());
    report.freed.push(FreeItem {
        archive_id: archive.id,
        file_name: archive.file_name,
        path: archive.path,
        bytes,
    });
}

/// One journaled entry for the whole run, when it did or refused something.
fn record(core: &Core, report: &mut FreeReport) {
    if report.freed.is_empty() && report.failed.is_empty() && report.skipped.is_empty() {
        return;
    }
    let mut tx = Transaction::new(core, "archives.space_freed");
    tx.step(format!(
        "{} archive(s) mise(s) à la corbeille de ModLab ({} octets) : les mods installés restent en place, \
         il faudra retélécharger l'archive pour en désinstaller un puis le réinstaller",
        report.freed.len(),
        report.freed_bytes()
    ));
    for item in &report.freed {
        tx.step(format!("{} ({} octets)", item.file_name, item.bytes));
    }
    for left in &report.failed {
        tx.step(format!(
            "ÉCHEC, rien n'a bougé : {} ({})",
            left.file_name, left.reason
        ));
    }
    for left in &report.skipped {
        tx.step(format!(
            "ignorée, plus concernée : {} ({})",
            left.file_name, left.reason
        ));
    }
    if let Err(err) = tx.commit() {
        report.journal_error = Some(err.to_string());
    }
}

/// Is this `ready` archive one that can be set aside? See the module
/// documentation for the rule.
fn is_concerned(core: &Core, registry: &AdapterRegistry, archive: &Archive) -> Result<bool> {
    // A line is `(id, status, source_path)`.
    let lines: Vec<(i64, String, String)> = {
        let mut stmt = core.db.prepare(
            "SELECT id, status, source_path FROM mod_ \
             WHERE archive_id = ?1 AND deleted_at IS NULL ORDER BY id",
        )?;
        let rows = stmt
            .query_map([archive.id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    if lines.is_empty() {
        return Ok(false);
    }
    for (_, status, source_path) in &lines {
        if status != STATUS_INSTALLED || !Path::new(source_path).exists() {
            return Ok(false);
        }
    }
    let unfiled: bool = core.db.query_row(
        "SELECT EXISTS (SELECT 1 FROM download WHERE archive_id = ?1 AND mod_id IS NULL)",
        [archive.id],
        |row| row.get(0),
    )?;
    if unfiled || archives::transfer_under_way(core, archive.id)? {
        return Ok(false);
    }
    for (mod_id, _, _) in &lines {
        let mut stmt = core.db.prepare(
            "SELECT DISTINCT loadout.game_id FROM loadout_entry \
             JOIN loadout ON loadout.id = loadout_entry.loadout_id \
             WHERE loadout_entry.mod_id = ?1",
        )?;
        let games = stmt
            .query_map([mod_id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if games.is_empty() {
            // Listed nowhere: nothing says which game it belongs to.
            return Ok(false);
        }
        let all_extract = games.iter().all(|game| {
            registry
                .get(game)
                .is_some_and(|adapter| adapter.archive_unneeded_once_installed())
        });
        if !all_extract {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
#[path = "free_space_tests.rs"]
mod tests;
