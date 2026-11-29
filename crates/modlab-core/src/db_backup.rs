//! A safety copy of the SQLite file, taken next to it before a migration that
//! adds a table to a database already holding someone's data.
//!
//! The copy is made by SQLite itself (`VACUUM INTO`), so it is consistent even
//! if a page is mid-write, then checked (it opens, passes `quick_check`, and
//! every table has the same row count as the source) and only then renamed to
//! its final name. A file at the final name is therefore always a complete
//! copy, and an existing one is never overwritten: the copy is the state
//! *before* the migration, taken once.

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use crate::{CoreError, Result};

/// A safety copy that is on disk after [`copy_once`].
pub(crate) struct Backup {
    pub path: PathBuf,
    /// False when a copy by that name already existed and was left untouched.
    pub created: bool,
}

fn sibling(db_path: &Path, suffix: &str) -> PathBuf {
    let mut name = db_path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(suffix);
    db_path.with_file_name(name)
}

fn fail(detail: impl std::fmt::Display) -> CoreError {
    CoreError::Message(format!(
        "Impossible de sauvegarder la base avant de la mettre à jour : {detail}. \
         La mise à jour n'a pas été appliquée et rien n'a été modifié."
    ))
}

/// Row count of every user table, by name, to compare a copy with its source.
fn table_counts(conn: &Connection) -> rusqlite::Result<Vec<(String, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT name FROM sqlite_master \
         WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    names
        .into_iter()
        .map(|name| {
            let count = conn.query_row(
                &format!("SELECT COUNT(*) FROM \"{}\"", name.replace('"', "\"\"")),
                [],
                |row| row.get(0),
            )?;
            Ok((name, count))
        })
        .collect()
}

fn verify(source: &Connection, copy: &Path) -> std::result::Result<(), String> {
    let conn = Connection::open_with_flags(copy, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("la copie ne s'ouvre pas ({e})"))?;
    let verdict: String = conn
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .map_err(|e| format!("la copie ne peut pas être vérifiée ({e})"))?;
    if verdict != "ok" {
        return Err(format!("la copie est abîmée ({verdict})"));
    }
    let wanted = table_counts(source).map_err(|e| e.to_string())?;
    let found = table_counts(&conn).map_err(|e| e.to_string())?;
    if wanted != found {
        return Err("la copie ne contient pas les mêmes données que la base".to_string());
    }
    Ok(())
}

/// Copy the database next to itself as `<file name><suffix>`, once.
///
/// If that file already exists nothing is done and nothing is overwritten. On
/// any failure the half-written temporary file is removed and an error in
/// French comes back: the caller must then stop before changing the schema.
pub(crate) fn copy_once(source: &Connection, db_path: &Path, suffix: &str) -> Result<Backup> {
    let target = sibling(db_path, suffix);
    if target.exists() {
        return Ok(Backup {
            path: target,
            created: false,
        });
    }
    let tmp = sibling(db_path, &format!("{suffix}.tmp"));
    // A leftover from an interrupted attempt of ours, never a finished copy.
    if tmp.exists() {
        fs::remove_file(&tmp).map_err(|e| fail(format!("ancien fichier temporaire : {e}")))?;
    }
    let tmp_str = tmp
        .to_str()
        .ok_or_else(|| fail("le chemin de la base n'est pas du texte valide"))?;
    let outcome = source
        .execute("VACUUM INTO ?1", [tmp_str])
        .map_err(|e| e.to_string())
        .and_then(|_| verify(source, &tmp))
        .and_then(|()| fs::rename(&tmp, &target).map_err(|e| e.to_string()));
    if let Err(detail) = outcome {
        let _ = fs::remove_file(&tmp);
        return Err(fail(detail));
    }
    Ok(Backup {
        path: target,
        created: true,
    })
}
