//! One-time repair of the relative paths stored in the database.
//!
//! Until the data root became a full path, a root such as `.modlab-dev` was
//! relative, and every path the engine built from it was stored relative too.
//! Such a path only means something from the folder the app was launched in.
//! This pass makes them complete: a relative path is resolved against the
//! launch folder *of this run* (which is what the app always did) and written
//! back absolute. Paths that are already absolute, including those outside the
//! data root (game folders, MO2), are left exactly as they are.
//!
//! Columns read: `mod_.source_path`, `mod_.archive_path`, `download.path`,
//! `archive.path` (with `archive.path_key` recomputed by
//! [`archives::path_key`]), `archive.trashed_to`, `instance.root_path`,
//! `instance_path_override.path`, `game_path_override.path`. The Minecraft
//! registers `placed/mod-N.txt` under the data root get the same treatment
//! line by line (each is copied to `mod-N.txt.before-absolute-paths.bak` first).
//! The journal (`event`) is never rewritten.
//!
//! Safety, in this order:
//! 0. the launch folder is checked first: every relative path is resolved
//!    against it and at least half of them must exist on disk. Otherwise the
//!    app was started from the wrong folder (a shortcut, a terminal): nothing
//!    is written, no marker is set, `repair.absolute_paths_unverified` is
//!    journaled once and the next start tries again;
//! 1. nothing is written if `path_key` would collide (the column is UNIQUE):
//!    the collision is journaled (`repair.absolute_paths_blocked`, once) and
//!    reported, and the next start tries again;
//! 2. a safety copy of the database (`<db>.before-absolute-paths.bak`) is taken
//!    before the first write, and when it cannot be made nothing is changed;
//! 3. every row is rewritten in one SQL transaction together with the journal
//!    entry [`MARKER`] that says the repair is done: all or nothing.
//!
//! Once: the marker makes every later start a no-op.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::archives;
use crate::data_root::absolute;
use crate::{Core, Result};

/// Journal kind that says the repair has been done.
pub const MARKER: &str = "repair.absolute_paths";
/// Journal kind that says the repair was refused because of a collision.
pub const BLOCKED: &str = "repair.absolute_paths_blocked";

/// Journal kind that says the launch folder could not be verified (once).
pub const UNVERIFIED: &str = "repair.absolute_paths_unverified";

const BACKUP_SUFFIX: &str = ".before-absolute-paths.bak";

/// `(table, column)` of every plain path the database stores. `archive.path`
/// is handled apart because its `path_key` moves with it. The moves of
/// folders (`relocate`) rewrite the very same columns.
pub(crate) const PATH_COLUMNS: &[(&str, &str)] = &[
    ("mod_", "source_path"),
    ("mod_", "archive_path"),
    ("download", "path"),
    ("archive", "trashed_to"),
    ("instance", "root_path"),
    ("instance_path_override", "path"),
    ("game_path_override", "path"),
];

/// What a move of folders says when this database still holds relative paths.
pub const INCOMPLETE_PATHS: &str = "Certains chemins de ta base ne sont pas encore complets : relance ModLab une fois, puis réessaie.";

/// What [`repair_relative_paths`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PathRepair {
    /// True when the repair had already been done: nothing was read or written.
    pub already_done: bool,
    /// Database values rewritten.
    pub rewritten: usize,
    /// Lines rewritten in the `placed/mod-N.txt` registers.
    pub register_lines: usize,
    /// Archives whose two spellings would have become one file: when this is
    /// not empty nothing was written. Each entry is a French sentence.
    pub collisions: Vec<String>,
    /// True when the launch folder does not look like the one the relative
    /// paths were written from: nothing was written, the next start retries.
    pub unverified: bool,
}

impl PathRepair {
    /// A French message for the person when the repair was refused.
    #[must_use]
    pub fn notice(&self) -> Option<String> {
        if self.unverified {
            return Some(
                "Les chemins de ta base n'ont pas pu être vérifiés depuis ce dossier de lancement : \
                 rien n'a été modifié."
                    .to_string(),
            );
        }
        if self.collisions.is_empty() {
            return None;
        }
        Some(format!(
            "Des chemins enregistrés par erreur en relatif n'ont pas pu être réparés : \
             {} archive(s) apparaîtraient en double. Rien n'a été modifié. Détail : {}",
            self.collisions.len(),
            self.collisions.join(" ; ")
        ))
    }
}

/// One value to write back.
struct Change {
    table: &'static str,
    column: &'static str,
    rowid: i64,
    value: String,
    /// For `archive.path` only: the new `path_key`.
    key: Option<String>,
}

/// `Some(absolute form)` when `raw` is a relative path, `None` when it is empty
/// or already complete.
fn made_absolute(launch_dir: &Path, raw: &str) -> Option<String> {
    if raw.trim().is_empty() || Path::new(raw).is_absolute() {
        return None;
    }
    absolute(&launch_dir.join(raw))
        .ok()
        .map(|path| path.to_string_lossy().into_owned())
}

/// Run the repair if it has not been done. `launch_dir` is the folder the
/// app was launched from (the one relative paths have always meant).
pub fn repair_relative_paths(
    core: &Core,
    data_root: &Path,
    launch_dir: &Path,
) -> Result<PathRepair> {
    let done: i64 = core.db.query_row(
        "SELECT COUNT(*) FROM event WHERE kind = ?1",
        [MARKER],
        |row| row.get(0),
    )?;
    if done > 0 {
        return Ok(PathRepair {
            already_done: true,
            ..PathRepair::default()
        });
    }

    let mut tally = Tally::default();
    let mut changes: Vec<Change> = Vec::new();
    for &(table, column) in PATH_COLUMNS {
        let mut stmt = core.db.prepare(&format!(
            "SELECT rowid, {column} FROM {table} WHERE {column} IS NOT NULL"
        ))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (rowid, raw) in rows {
            if let Some(value) = made_absolute(launch_dir, &raw) {
                tally.count(&value);
                changes.push(Change {
                    table,
                    column,
                    rowid,
                    value,
                    key: None,
                });
            }
        }
    }

    // Archives: the path and its key move together, and keys stay unique.
    let mut stmt = core
        .db
        .prepare("SELECT rowid, path, path_key FROM archive")?;
    let archive_rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    let mut final_keys: HashMap<String, Vec<String>> = HashMap::new();
    for (rowid, raw, key) in archive_rows {
        match made_absolute(launch_dir, &raw) {
            Some(value) => {
                tally.count(&value);
                let new_key = archives::path_key(Path::new(&value));
                final_keys
                    .entry(new_key.clone())
                    .or_default()
                    .push(raw.clone());
                changes.push(Change {
                    table: "archive",
                    column: "path",
                    rowid,
                    value,
                    key: Some(new_key),
                });
            }
            None => final_keys.entry(key).or_default().push(raw),
        }
    }
    let registers = register_rewrites(data_root, launch_dir, &mut tally);

    // Wrong launch folder: relative paths only mean something from the folder
    // the app always ran in. If fewer than half of them exist once resolved
    // here, this is not that folder: write nothing (not even a marker), say it
    // once in the journal, and try again at the next start.
    if !tally.launch_folder_fits() {
        let already_logged: i64 = core.db.query_row(
            "SELECT COUNT(*) FROM event WHERE kind = ?1",
            [UNVERIFIED],
            |row| row.get(0),
        )?;
        if already_logged == 0 {
            let payload = serde_json::json!({
                "launchDir": launch_dir.display().to_string(),
                "relativePaths": tally.total,
                "found": tally.found,
            });
            core.log_event(UNVERIFIED, &payload.to_string())?;
        }
        return Ok(PathRepair {
            unverified: true,
            ..PathRepair::default()
        });
    }

    let mut collisions: Vec<String> = final_keys
        .into_iter()
        .filter(|(_, paths)| paths.len() > 1)
        .map(|(key, paths)| format!("{key} <- {}", paths.join(" + ")))
        .collect();
    collisions.sort();
    if !collisions.is_empty() {
        let already_logged: i64 = core.db.query_row(
            "SELECT COUNT(*) FROM event WHERE kind = ?1",
            [BLOCKED],
            |row| row.get(0),
        )?;
        if already_logged == 0 {
            let payload = serde_json::json!({ "collisions": collisions });
            core.log_event(BLOCKED, &payload.to_string())?;
        }
        return Ok(PathRepair {
            collisions,
            ..PathRepair::default()
        });
    }

    let register_lines: usize = registers.iter().map(|register| register.changed).sum();

    if !changes.is_empty() || !registers.is_empty() {
        if let Some(db_path) = core.db.path().filter(|path| !path.is_empty()) {
            crate::db_backup::copy_once(&core.db, Path::new(db_path), BACKUP_SUFFIX)?;
        }
        // Registers first: a crash after this point and before the commit is
        // harmless, the next start finds them complete and redoes only the rows.
        for register in &registers {
            let mut backup = register.file.as_os_str().to_os_string();
            backup.push(BACKUP_SUFFIX);
            let backup = PathBuf::from(backup);
            if !backup.exists() {
                fs::copy(&register.file, &backup)?;
            }
            let mut tmp = register.file.as_os_str().to_os_string();
            tmp.push(".tmp");
            let tmp = PathBuf::from(tmp);
            fs::write(&tmp, &register.body)?;
            fs::rename(&tmp, &register.file)?;
        }
    }

    core.atomically(|| {
        for change in &changes {
            let sql = match change.key {
                Some(_) => format!(
                    "UPDATE {} SET {} = ?1, path_key = ?2 WHERE rowid = ?3",
                    change.table, change.column
                ),
                None => format!(
                    "UPDATE {} SET {} = ?1 WHERE rowid = ?2",
                    change.table, change.column
                ),
            };
            match &change.key {
                Some(key) => core.db.execute(&sql, (&change.value, key, change.rowid))?,
                None => core.db.execute(&sql, (&change.value, change.rowid))?,
            };
        }
        let payload = serde_json::json!({
            "rewritten": changes.len(),
            "registerLines": register_lines,
        });
        core.log_event(MARKER, &payload.to_string())?;
        Ok(())
    })?;

    Ok(PathRepair {
        already_done: false,
        rewritten: changes.len(),
        register_lines,
        collisions: Vec::new(),
        unverified: false,
    })
}

fn is_relative(raw: &str) -> bool {
    !raw.trim().is_empty() && !Path::new(raw.trim()).is_absolute()
}

/// The move of a folder (an instance, the data root) rewrites only complete
/// paths, so it must not start while a relative one is left. `Some(French
/// sentence)` when this database has not been repaired yet ([`MARKER`] absent)
/// or when a path column, or a `placed/` register, still holds a relative path.
pub fn incomplete_paths_refusal(core: &Core, data_root: &Path) -> Result<Option<String>> {
    let done: i64 = core.db.query_row(
        "SELECT COUNT(*) FROM event WHERE kind = ?1",
        [MARKER],
        |row| row.get(0),
    )?;
    if done == 0 {
        return Ok(Some(INCOMPLETE_PATHS.to_string()));
    }
    for &(table, column) in PATH_COLUMNS
        .iter()
        .chain(std::iter::once(&("archive", "path")))
    {
        let mut stmt = core.db.prepare(&format!(
            "SELECT {column} FROM {table} WHERE {column} IS NOT NULL"
        ))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if rows.iter().any(|raw| is_relative(raw)) {
            return Ok(Some(INCOMPLETE_PATHS.to_string()));
        }
    }
    if let Ok(entries) = fs::read_dir(data_root.join("placed")) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !(name.starts_with("mod-") && name.ends_with(".txt")) {
                continue;
            }
            // An unreadable register cannot be checked: refuse rather than guess.
            match fs::read_to_string(entry.path()) {
                Ok(text) if text.lines().any(is_relative) => {
                    return Ok(Some(INCOMPLETE_PATHS.to_string()));
                }
                Ok(_) => {}
                Err(_) => return Ok(Some(INCOMPLETE_PATHS.to_string())),
            }
        }
    }
    Ok(None)
}

/// One register to rewrite.
struct RegisterRewrite {
    file: PathBuf,
    body: String,
    changed: usize,
}

/// The line text of `segment` and its terminator (`\r\n`, `\n` or nothing).
fn split_terminator(segment: &str) -> (&str, &str) {
    if let Some(body) = segment.strip_suffix("\r\n") {
        (body, "\r\n")
    } else if let Some(body) = segment.strip_suffix('\n') {
        (body, "\n")
    } else {
        (segment, "")
    }
}

/// The new text of a register: only the relative lines change. Every line
/// keeps its own terminator (CRLF or LF) and a missing final newline stays
/// missing. `None` when no line is relative.
fn rewrite_register(text: &str, launch_dir: &Path, tally: &mut Tally) -> Option<(String, usize)> {
    let mut changed = 0usize;
    let mut body = String::with_capacity(text.len() + 64);
    for segment in text.split_inclusive('\n') {
        let (line, terminator) = split_terminator(segment);
        match made_absolute(launch_dir, line.trim()) {
            Some(full) => {
                changed += 1;
                tally.count(&full);
                body.push_str(&full);
            }
            None => body.push_str(line),
        }
        body.push_str(terminator);
    }
    (changed > 0).then_some((body, changed))
}

/// The registers under `data_root/placed` that hold a relative line.
fn register_rewrites(
    data_root: &Path,
    launch_dir: &Path,
    tally: &mut Tally,
) -> Vec<RegisterRewrite> {
    let Ok(entries) = fs::read_dir(data_root.join("placed")) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let file = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !(name.starts_with("mod-") && name.ends_with(".txt")) {
            continue;
        }
        let Ok(text) = fs::read_to_string(&file) else {
            continue;
        };
        if let Some((body, changed)) = rewrite_register(&text, launch_dir, tally) {
            out.push(RegisterRewrite {
                file,
                body,
                changed,
            });
        }
    }
    out
}

/// How many of the relative paths, resolved against the launch folder, point
/// at something that exists. The guard against a wrong launch folder.
#[derive(Default)]
struct Tally {
    total: usize,
    found: usize,
}

impl Tally {
    fn count(&mut self, resolved: &str) {
        self.total += 1;
        if fs::symlink_metadata(resolved).is_ok() {
            self.found += 1;
        }
    }

    /// True when the launch folder looks right: nothing relative to check, or
    /// at least half of the relative paths exist once resolved.
    fn launch_folder_fits(&self) -> bool {
        self.total == 0 || self.found * 2 >= self.total
    }
}

#[cfg(test)]
#[path = "path_repair_tests.rs"]
mod tests;
