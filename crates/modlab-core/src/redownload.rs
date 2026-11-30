//! « Retélécharger »: get back the archive of a line that has none to go back
//! to (`trashed` by « Libérer de l'espace » or by another instance's
//! Supprimer, `missing`, or `incomplete`).
//!
//! The Core never fetches anything (the human clicks « Download » on the
//! source's own page: ModLab does not automate downloads from Nexus). What it
//! does, in order, for the line the person clicked:
//!
//! 1. **The file is still in the internal trash** (`trashed`, `trashed_to`
//!    exists, inside `<racine>/trash`): it goes back to its own place, the row
//!    is `ready` again with its hash, nothing is downloaded
//!    ([`Redownload::Restored`]). A file that no longer reads as a whole archive
//!    (cut, corrupt, other size than recorded) is never put back as `ready`: it
//!    stays in the trash and the person is sent to the source instead.
//! 2. **The file is back on its path** (`missing`, then found): the row reads it
//!    again ([`archives::register`]) and is `ready`.
//! 3. **A cut file sits on the path** (`incomplete`): it is set aside to the
//!    internal trash first (the row becomes `trashed`), so the new download
//!    lands on the SAME path and finds the SAME row (see below).
//! 4. **Otherwise** [`Redownload::Fetch`] gives the facts needed to open the
//!    right page: the host, the page of the mod, and the id of the exact file
//!    when the download recorded it. The Core stores the strings and never
//!    interprets them; the host builds the link.
//!
//! **How the downloaded file is attached.** The new transfer lands on the same
//! path as the old file (the path is free), so [`archives::register`] reads the
//! existing row (`trashed`, `missing` or `incomplete`) again and makes it `ready`
//! with a fresh hash; AP5 does not fire (it only knows `ready` files). The
//! transfer creates a second line next to the one the person had: once the file
//! is verified, [`archives::retire_second_line`] hides that second line (the
//! same rule as any mod downloaded twice into one instance), so there is one
//! line and one archive row at the end.

use std::path::{Path, PathBuf};

use crate::archives::{self, ArchiveState};
use crate::loadout::{self, STATUS_ARCHIVED, STATUS_DOWNLOADING};
use crate::transaction::Transaction;
use crate::{archive, files, Core, CoreError, Result};

/// Where the person has to look, as the download recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub mod_name: String,
    /// The name the archive had (what the download should be called).
    pub file_name: String,
    /// Opaque host token (`nexus`, `curseforge`, ...).
    pub source_host: Option<String>,
    /// The page of the mod, as stored (no query).
    pub page_url: Option<String>,
    /// The id the source gave the exact file, when the download recorded it.
    pub file_id: Option<String>,
    /// Set when a cut file was moved to the internal trash to free the path.
    pub set_aside: Option<PathBuf>,
}

/// What [`prepare`] did, or what the person must do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Redownload {
    /// The archive is there and whole: nothing to get.
    AlreadyThere,
    /// The file is back on its path and the row is `ready`.
    Restored { path: PathBuf, from_trash: bool },
    /// The file has to be downloaded again, by the person.
    Fetch(Source),
}

/// Prepare the retrieval of the archive of `mod_id` in branch `loadout_id`.
/// See the module documentation. Refused (nothing moved) when the line is
/// not archived, is downloading, or its archive is being verified or written.
pub fn prepare(core: &Core, data_root: &Path, loadout_id: i64, mod_id: i64) -> Result<Redownload> {
    let row = loadout::entries(core, loadout_id)?
        .into_iter()
        .find(|row| row.mod_id == mod_id)
        .ok_or_else(|| {
            CoreError::Message("Ce mod n'est plus dans la liste de cette instance.".to_string())
        })?;
    if row.status == STATUS_DOWNLOADING {
        return Err(CoreError::Message(format!(
            "« {} » est en cours de téléchargement : attends la fin du transfert.",
            row.name
        )));
    }
    if row.status != STATUS_ARCHIVED {
        return Err(CoreError::Message(format!(
            "« {} » est installé : il n'y a rien à retélécharger.",
            row.name
        )));
    }
    let Some(archive) = archives::for_mod(core, mod_id)? else {
        return Err(CoreError::Message(format!(
            "« {} » n'a pas d'archive enregistrée : il n'y a rien à retrouver.",
            row.name
        )));
    };
    if archive.state == ArchiveState::Hashing {
        return Err(CoreError::Message(format!(
            "« {} » est en cours de vérification : attends un instant.",
            row.name
        )));
    }
    if archives::transfer_under_way(core, archive.id)? {
        return Err(CoreError::Message(format!(
            "Un téléchargement de « {} » est déjà en cours : attends la fin du transfert.",
            row.name
        )));
    }
    let on_path = archives::disk_size(&archive.path).is_some();

    match archive.state {
        ArchiveState::Ready if on_path => Ok(Redownload::AlreadyThere),
        ArchiveState::Trashed => {
            if let Some(from) = restorable(data_root, &archive) {
                if on_path {
                    return Err(CoreError::Message(format!(
                        "Un autre fichier occupe déjà la place de l'archive de « {} » ({}). \
                         Déplace-le ou renomme-le, puis réessaie : rien n'a été touché.",
                        row.name,
                        archive.path.display()
                    )));
                }
                restore_from_trash(core, &row.name, archive.id, &from, &archive.path)?;
                return Ok(Redownload::Restored {
                    path: archive.path,
                    from_trash: true,
                });
            }
            Ok(Redownload::Fetch(source(
                core, mod_id, &row.name, &archive, None,
            )?))
        }
        ArchiveState::Missing if on_path => {
            // The file is back on its path: read it again, the row follows.
            archives::register(core, &archive.path, &archive.file_name, None)?;
            journal_found_again(core, &row.name, &archive.path);
            Ok(Redownload::Restored {
                path: archive.path,
                from_trash: false,
            })
        }
        ArchiveState::Incomplete if on_path => {
            // The cut file leaves the path, so the new download takes this
            // path and this row.
            let guard = files::trash_for_rollback(data_root, &archive.path)?;
            let Some(guard) = guard else {
                return Ok(Redownload::Fetch(source(
                    core, mod_id, &row.name, &archive, None,
                )?));
            };
            archives::trash_archive(core, archive.id, guard.trashed_path())?;
            let set_aside = guard.trashed_path().to_path_buf();
            guard.commit();
            let payload = serde_json::json!({
                "archive": archive.id,
                "trashed_to": set_aside.display().to_string(),
                "reason": "redownload",
            });
            let _ = core.log_event("archive.trashed", &payload.to_string());
            Ok(Redownload::Fetch(source(
                core,
                mod_id,
                &row.name,
                &archive,
                Some(set_aside),
            )?))
        }
        // `ready` with no file, `missing` or `incomplete` with nothing on the
        // path: there is nothing to move, the new download lands here.
        _ => Ok(Redownload::Fetch(source(
            core, mod_id, &row.name, &archive, None,
        )?)),
    }
}

/// The file in the trash that can come back as a `ready` archive, `None` when
/// there is none: no recorded place, nothing there, a place outside the trash,
/// a size other than the recorded one, or a file that does not read as a whole
/// archive.
fn restorable(data_root: &Path, archive: &archives::Archive) -> Option<PathBuf> {
    let from = archive.trashed_to.clone()?;
    let from_key = archives::path_key(&from);
    let inside = files::trash_dirs(data_root).iter().any(|dir| {
        let trash = archives::path_key(dir);
        from_key.starts_with(&format!("{}/", trash.trim_end_matches('/')))
    });
    if !inside || !from.is_file() {
        return None;
    }
    let len = archives::disk_size(&from)?;
    if archive.size_bytes.is_some_and(|recorded| recorded != len) {
        return None;
    }
    if matches!(
        archive::check_integrity(&from),
        archive::Integrity::Damaged(_)
    ) {
        return None;
    }
    Some(from)
}

/// Put the file back on its path (never over another file) and the row back to
/// `ready`. If the row cannot be written, the file goes back to the trash.
fn restore_from_trash(
    core: &Core,
    name: &str,
    archive_id: i64,
    from: &Path,
    to: &Path,
) -> Result<()> {
    if to.exists() {
        return Err(CoreError::Message(format!(
            "Un fichier occupe déjà {} : rien n'a été touché.",
            to.display()
        )));
    }
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::rename(from, to).map_err(|err| {
        CoreError::Message(format!(
            "L'archive n'a pas pu revenir de la corbeille de ModLab ({err}). Elle y est toujours."
        ))
    })?;
    let undo = |reason: String| {
        // Best effort: the file goes back where it was.
        let _ = std::fs::rename(to, from);
        CoreError::Message(reason)
    };
    if let Err(err) = archives::untrash_archive(core, archive_id, ArchiveState::Ready) {
        return Err(undo(format!(
            "L'archive de « {name} » n'a pas pu être remise en service : {err}. Elle est restée dans la corbeille."
        )));
    }
    let now_ready = archives::get(core, archive_id)
        .ok()
        .flatten()
        .is_some_and(|row| row.state == ArchiveState::Ready && row.trashed_to.is_none());
    if !now_ready || !to.is_file() || from.exists() {
        let _ = core.db.execute(
            "UPDATE archive SET state = 'trashed', trashed_to = ?1 WHERE id = ?2",
            (from.display().to_string(), archive_id),
        );
        return Err(undo(format!(
            "Vérification échouée : l'archive de « {name} » n'est pas revenue. Elle est restée dans la corbeille."
        )));
    }
    let mut tx = Transaction::new(core, "archive.restored");
    tx.step(format!(
        "l'archive de « {name} » est revenue de la corbeille de ModLab : {}",
        to.display()
    ));
    let _ = tx.commit();
    Ok(())
}

fn journal_found_again(core: &Core, name: &str, path: &Path) {
    let mut tx = Transaction::new(core, "archive.found_again");
    tx.step(format!(
        "le fichier de l'archive de « {name} » est de nouveau là : {}",
        path.display()
    ));
    let _ = tx.commit();
}

/// The facts of the line's download that say where to go.
fn source(
    core: &Core,
    mod_id: i64,
    mod_name: &str,
    archive: &archives::Archive,
    set_aside: Option<PathBuf>,
) -> Result<Source> {
    // The clicked line first; what it lacks is read from the other live lines
    // of the same archive (one file, one page, one file id).
    let mut stmt = core.db.prepare(
        "SELECT source_host, page_url, source_file_id FROM mod_ \
         WHERE archive_id = ?1 AND deleted_at IS NULL \
         ORDER BY (id = ?2) DESC, id",
    )?;
    let lines = stmt
        .query_map((archive.id, mod_id), |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Source {
        mod_name: mod_name.to_string(),
        file_name: archive.file_name.clone(),
        source_host: lines.iter().find_map(|line| clean(line.0.clone())),
        page_url: lines.iter().find_map(|line| clean(line.1.clone())),
        file_id: lines.iter().find_map(|line| clean(line.2.clone())),
        set_aside,
    })
}

fn clean(value: Option<String>) -> Option<String> {
    value
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

#[cfg(test)]
#[path = "redownload_tests.rs"]
mod tests;
