//! The safe-move engine: carry a folder to another place, then say so in the
//! database. It knows no game and no particular folder, so it serves the move
//! of one instance folder (`instance_move`) and, later, the move of a whole
//! data root.
//!
//! Two independent halves, so a caller can run the slow one without holding
//! the database:
//!
//! 1. [`transfer_tree`]: the folder moves. On the same disk it is a plain
//!    rename (hard links survive). On another disk it is a copy into a
//!    staging folder next to the destination, then a check of every file
//!    (size and BLAKE3), then one rename of the staging folder into place.
//!    The source is never touched by a copy. A copy that fails is sent to the
//!    internal trash of its own disk, never deleted.
//! 2. [`plan_rewrite`] / [`apply_rewrite`]: every stored path that starts with
//!    the old folder is written again under the new one, in ONE SQL
//!    transaction together with the journal entry, after a safety copy of the
//!    database. The journal itself is never rewritten.
//!
//! Everything the OS answers (rename, copy, hash, disk, link count) goes
//! through [`TransferOps`], so a test can stand in for another disk or fail
//! any step.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::archives;
use crate::path_repair::PATH_COLUMNS;
use crate::progress::{ProgressFn, Tally};
use crate::{files, store, Core, CoreError, Result};

fn say(text: impl Into<String>) -> CoreError {
    CoreError::Message(text.into())
}

/// Everything the engine asks of the operating system.
#[allow(clippy::type_complexity)]
pub struct TransferOps<'a> {
    /// Rename a folder. An error of kind `CrossesDevices` means another disk.
    pub rename: Box<dyn Fn(&Path, &Path) -> io::Result<()> + 'a>,
    /// Copy one file, reporting each chunk.
    pub copy_file: Box<dyn Fn(&Path, &Path, &mut dyn FnMut(u64)) -> io::Result<u64> + 'a>,
    /// BLAKE3 of a file, hex.
    pub hash_file: Box<dyn Fn(&Path) -> io::Result<String> + 'a>,
    /// Do these two paths sit on the same disk? (dry run only)
    pub same_volume: Box<dyn Fn(&Path, &Path) -> bool + 'a>,
    /// How many names a file has (`None` when unknown). A file with more than
    /// one name is a hard link, shared with another file.
    pub link_count: Box<dyn Fn(&Path) -> Option<u64> + 'a>,
    /// Free bytes on the disk of this path (`None` when unknown).
    pub free_bytes: Box<dyn Fn(&Path) -> Option<u64> + 'a>,
    /// Which file this is, whatever its name: two paths with the same answer
    /// are one file with two names (hard links). `None` when unknown, and the
    /// links are then simply copied. Only asked of files that have more than
    /// one name.
    pub file_identity: Box<dyn Fn(&Path) -> Option<(u64, u64)> + 'a>,
    /// Make `link` another name of `original` (a hard link). Used to give a
    /// copy the same links the source had; when it fails the file is copied.
    pub hard_link: Box<dyn Fn(&Path, &Path) -> io::Result<()> + 'a>,
    /// Called inside the database transaction, after the rows are written and
    /// before it commits. An error rolls everything back. Tests make it fail.
    pub before_commit: Box<dyn Fn() -> Result<()> + 'a>,
}

impl TransferOps<'_> {
    /// The real thing. `link_count` is only known on Unix here; the host gives
    /// the Windows answer by replacing the field. `free_bytes` is the host's.
    #[must_use]
    pub fn system() -> Self {
        Self {
            rename: Box::new(|from, to| fs::rename(from, to)),
            copy_file: Box::new(files::copy_file_with_progress),
            hash_file: Box::new(store::hash_file),
            same_volume: Box::new(files::same_volume),
            link_count: Box::new(unix_link_count),
            free_bytes: Box::new(|_| None),
            file_identity: Box::new(unix_file_identity),
            hard_link: Box::new(|original, link| fs::hard_link(original, link)),
            before_commit: Box::new(|| Ok(())),
        }
    }
}

#[cfg(unix)]
fn unix_link_count(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).ok().map(|meta| meta.nlink())
}

#[cfg(unix)]
fn unix_file_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).ok().map(|meta| (meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn unix_file_identity(_path: &Path) -> Option<(u64, u64)> {
    None
}

#[cfg(not(unix))]
fn unix_link_count(_path: &Path) -> Option<u64> {
    None
}

/// What is in a folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeStats {
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
    /// Files that have another name elsewhere (hard links): after a copy to
    /// another disk each becomes a file of its own.
    pub linked_files: u64,
    pub linked_bytes: u64,
    /// Of those, the extra names whose other name is also in this folder and
    /// whose identity is known: a copy recreates them as hard links, so they
    /// take no room. Always 0 for [`list_tree`].
    pub relinked_files: u64,
    pub relinked_bytes: u64,
    /// The names those extra names point to (the file that is really copied).
    pub link_primaries: u64,
    pub link_primary_bytes: u64,
}

/// One entry of a listed folder, relative to its root.
#[derive(Debug, Clone)]
pub struct TreeEntry {
    pub rel: PathBuf,
    pub is_dir: bool,
    pub bytes: u64,
    /// Another name of the same file, earlier in the folder (relative path):
    /// a copy makes this entry a hard link to that one instead of a 2nd copy.
    pub link_to: Option<PathBuf>,
}

/// The listing and the totals of a folder. Reads only.
#[derive(Debug, Clone, Default)]
pub struct TreeListing {
    pub entries: Vec<TreeEntry>,
    pub stats: TreeStats,
}

/// Walk `root`. A link (symbolic link) inside is refused: a copy would either
/// follow it or break it, and neither is safe to do on someone's files.
pub fn list_tree(root: &Path, link_count: &dyn Fn(&Path) -> Option<u64>) -> Result<TreeListing> {
    list_tree_linked(root, link_count, &|_| None)
}

/// [`list_tree`] that also pairs the names of one file found inside the
/// folder (same `identity`), so a copy can keep them as hard links.
pub fn list_tree_linked(
    root: &Path,
    link_count: &dyn Fn(&Path) -> Option<u64>,
    identity: &dyn Fn(&Path) -> Option<(u64, u64)>,
) -> Result<TreeListing> {
    fn walk(
        base: &Path,
        dir: &Path,
        link_count: &dyn Fn(&Path) -> Option<u64>,
        out: &mut TreeListing,
    ) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            let rel = path.strip_prefix(base).unwrap_or(&path).to_path_buf();
            if meta.file_type().is_symlink() {
                return Err(say(format!(
                    "Le dossier contient un lien symbolique ({}) : ModLab ne déplace pas ce genre de dossier. Rien n'a été modifié.",
                    path.display()
                )));
            }
            if meta.is_dir() {
                out.stats.dirs += 1;
                out.entries.push(TreeEntry {
                    rel,
                    is_dir: true,
                    bytes: 0,
                    link_to: None,
                });
                walk(base, &path, link_count, out)?;
            } else {
                out.stats.files += 1;
                out.stats.bytes += meta.len();
                if link_count(&path).is_some_and(|n| n > 1) {
                    out.stats.linked_files += 1;
                    out.stats.linked_bytes += meta.len();
                }
                out.entries.push(TreeEntry {
                    rel,
                    is_dir: false,
                    bytes: meta.len(),
                    link_to: None,
                });
            }
        }
        Ok(())
    }
    let mut out = TreeListing::default();
    walk(root, root, link_count, &mut out)?;
    // Names of one file inside the folder: the first stays a file, the others
    // become links to it. Entries are sorted so the choice is the same twice.
    out.entries.sort_by(|a, b| a.rel.cmp(&b.rel));
    let mut first: std::collections::HashMap<(u64, u64), (PathBuf, u64, bool)> =
        std::collections::HashMap::new();
    for entry in out.entries.iter_mut().filter(|entry| !entry.is_dir) {
        if !link_count(&root.join(&entry.rel)).is_some_and(|n| n > 1) {
            continue;
        }
        let Some(id) = identity(&root.join(&entry.rel)) else {
            continue;
        };
        match first.get_mut(&id) {
            Some((primary, bytes, counted)) => {
                entry.link_to = Some(primary.clone());
                out.stats.relinked_files += 1;
                out.stats.relinked_bytes += entry.bytes;
                if !*counted {
                    *counted = true;
                    out.stats.link_primaries += 1;
                    out.stats.link_primary_bytes += *bytes;
                }
            }
            None => {
                first.insert(id, (entry.rel.clone(), entry.bytes, false));
            }
        }
    }
    Ok(out)
}

/// How the folder got to its new place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transfer {
    /// A rename: nothing was copied, the old name is gone.
    Renamed,
    /// A verified copy: the source is still where it was.
    Copied,
}

fn is_cross_device(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::CrossesDevices
}

/// Carry `from` to `to`. `to` must not exist, or be an empty folder. On `Err`
/// the source is as it was and nothing of the attempt stays at `to`.
pub fn transfer_tree(
    data_root: &Path,
    from: &Path,
    to: &Path,
    listing: &TreeListing,
    ops: &TransferOps<'_>,
    progress: Option<&ProgressFn<'_>>,
) -> Result<Transfer> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    // An existing empty folder is replaced by the rename and filled by the
    // copy's final rename, so it is set aside first and put back on failure.
    let was_empty_dir = to.is_dir();
    if was_empty_dir {
        fs::remove_dir(to).map_err(|err| {
            say(format!(
                "Le dossier de destination ne peut pas être préparé : {err}. Rien n'a été modifié."
            ))
        })?;
    }
    let restore = |to: &Path| {
        if was_empty_dir {
            let _ = fs::create_dir(to);
        }
    };

    let unique = listing
        .stats
        .bytes
        .saturating_sub(listing.stats.relinked_bytes);
    let total = Tally::new(unique.saturating_mul(3), progress);
    match (ops.rename)(from, to) {
        Ok(()) => {
            total.finish();
            return Ok(Transfer::Renamed);
        }
        Err(err) if is_cross_device(&err) => {}
        Err(err) => {
            restore(to);
            return Err(say(format!(
                "Le dossier n'a pas pu être renommé ({err}). Un autre programme l'utilise peut-être. Rien n'a été modifié."
            )));
        }
    }

    // Another disk: copy into a staging folder beside the destination.
    let parent = to
        .parent()
        .ok_or_else(|| say("Destination sans dossier parent."))?;
    let name = to
        .file_name()
        .map_or_else(|| "move".into(), std::ffi::OsStr::to_os_string);
    let mut staging_name = std::ffi::OsString::from(".modlab-moving-");
    staging_name.push(&name);
    let staging = files::unique_in(parent, &staging_name);

    let built = copy_and_check(from, &staging, listing, ops, &total).and_then(|()| {
        (ops.rename)(&staging, to)
            .map_err(|err| say(format!("La copie n'a pas pu être mise en place ({err}).")))
    });
    match built {
        Ok(()) => {
            total.finish();
            Ok(Transfer::Copied)
        }
        Err(err) => {
            restore(to);
            Err(leave_partial(data_root, &staging, err))
        }
    }
}

/// A failed copy goes to the internal trash of its own disk. Never deleted.
fn leave_partial(data_root: &Path, staging: &Path, cause: CoreError) -> CoreError {
    if !staging.exists() {
        return cause;
    }
    match files::move_to_trash(data_root, staging) {
        Ok(kept) => say(format!(
            "{cause} La copie incomplète a été mise dans la corbeille de ModLab ({}). Le dossier d'origine n'a pas bougé.",
            kept.display()
        )),
        Err(err) => say(format!(
            "{cause} La copie incomplète est restée ici : {} ({err}). Le dossier d'origine n'a pas bougé.",
            staging.display()
        )),
    }
}

fn copy_and_check(
    from: &Path,
    staging: &Path,
    listing: &TreeListing,
    ops: &TransferOps<'_>,
    tally: &Tally<'_>,
) -> Result<()> {
    fs::create_dir_all(staging)?;
    for entry in listing.entries.iter().filter(|entry| entry.is_dir) {
        fs::create_dir_all(staging.join(&entry.rel))?;
    }
    for entry in listing
        .entries
        .iter()
        .filter(|entry| !entry.is_dir && entry.link_to.is_none())
    {
        let source = from.join(&entry.rel);
        let target = staging.join(&entry.rel);
        if let Some(dir) = target.parent() {
            fs::create_dir_all(dir)?;
        }
        (ops.copy_file)(&source, &target, &mut |n| tally.add(n)).map_err(|err| {
            say(format!(
                "La copie de « {} » a échoué ({err}).",
                entry.rel.display()
            ))
        })?;
    }
    // Other names of a file already copied: hard links in the copy, so the
    // room taken stays what it was. A link the new disk refuses is a copy.
    let mut linked: std::collections::HashSet<&Path> = std::collections::HashSet::new();
    for entry in listing
        .entries
        .iter()
        .filter(|entry| !entry.is_dir && entry.link_to.is_some())
    {
        let Some(primary) = entry.link_to.as_deref() else {
            continue;
        };
        let target = staging.join(&entry.rel);
        if let Some(dir) = target.parent() {
            fs::create_dir_all(dir)?;
        }
        if (ops.hard_link)(&staging.join(primary), &target).is_ok() {
            linked.insert(&entry.rel);
            continue;
        }
        let _ = fs::remove_file(&target);
        (ops.copy_file)(&from.join(&entry.rel), &target, &mut |n| tally.add(n)).map_err(|err| {
            say(format!(
                "La copie de « {} » a échoué ({err}).",
                entry.rel.display()
            ))
        })?;
    }
    for rel in &linked {
        // Same file as its primary, which is hashed below: the size is enough.
        let size = fs::metadata(staging.join(rel)).map(|meta| meta.len());
        let want = listing
            .entries
            .iter()
            .find(|entry| entry.rel == *rel)
            .map(|entry| entry.bytes);
        if size.ok() != want {
            return Err(say(format!(
                "La vérification de « {} » a échoué : la taille ne correspond pas.",
                rel.display()
            )));
        }
    }
    for entry in listing
        .entries
        .iter()
        .filter(|entry| !entry.is_dir && !linked.contains(entry.rel.as_path()))
    {
        let source = from.join(&entry.rel);
        let target = staging.join(&entry.rel);
        let wrong = |what: &str| {
            say(format!(
                "La vérification de « {} » a échoué : {what}.",
                entry.rel.display()
            ))
        };
        let copied = fs::metadata(&target)
            .map_err(|err| wrong(&format!("la copie est illisible ({err})")))?
            .len();
        let original = fs::metadata(&source)
            .map_err(|err| wrong(&format!("l'original est illisible ({err})")))?
            .len();
        if copied != original || original != entry.bytes {
            return Err(wrong("la taille ne correspond pas"));
        }
        let a = (ops.hash_file)(&source)
            .map_err(|err| wrong(&format!("l'original est illisible ({err})")))?;
        tally.add(entry.bytes);
        let b = (ops.hash_file)(&target)
            .map_err(|err| wrong(&format!("la copie est illisible ({err})")))?;
        tally.add(entry.bytes);
        if a != b {
            return Err(wrong("l'empreinte ne correspond pas"));
        }
    }
    Ok(())
}

/// Put things back after a transfer whose database step failed: a rename is
/// renamed back, a copy goes to the internal trash (the source was kept).
pub fn undo_transfer(
    data_root: &Path,
    from: &Path,
    to: &Path,
    how: Transfer,
    ops: &TransferOps<'_>,
) -> Result<()> {
    match how {
        Transfer::Renamed => (ops.rename)(to, from).map_err(|err| {
            say(format!(
                "Le dossier n'a pas pu être remis à sa place ({err}). Il se trouve maintenant ici : {}.",
                to.display()
            ))
        }),
        Transfer::Copied => files::move_to_trash(data_root, to).map(|_| ()),
    }
}

// ---------------------------------------------------------------------------
// Paths in the database and in the registers
// ---------------------------------------------------------------------------

/// Separators unified, the Windows long-path prefix and trailing separators
/// dropped. Case is kept.
fn normalized(text: &str) -> String {
    let mut s = text.replace('\\', "/");
    if let Some(rest) = s.strip_prefix("//?/") {
        s = rest.to_string();
    }
    while s.len() > 1 && s.ends_with('/') {
        s.pop();
    }
    s
}

/// `raw` written again under `to` when it is `from` itself or something below
/// it (compared without case, `\` and `/` alike). `None` otherwise.
#[must_use]
pub fn rebase(raw: &str, from: &Path, to: &Path) -> Option<String> {
    let raw_n = normalized(raw.trim());
    let from_n = normalized(&from.to_string_lossy());
    if from_n.is_empty() || raw_n.len() < from_n.len() {
        return None;
    }
    // ASCII lower-casing keeps every byte offset.
    if !raw_n.is_char_boundary(from_n.len()) || !raw_n[..from_n.len()].eq_ignore_ascii_case(&from_n)
    {
        return None;
    }
    let rest = &raw_n[from_n.len()..];
    if !(rest.is_empty() || rest.starts_with('/')) {
        return None;
    }
    let mut out = to.to_path_buf();
    for part in rest.split('/').filter(|part| !part.is_empty()) {
        out.push(part);
    }
    Some(out.to_string_lossy().into_owned())
}

#[derive(Debug, Clone)]
struct Change {
    table: &'static str,
    column: &'static str,
    rowid: i64,
    value: String,
    /// For `archive.path` only: the new `path_key`.
    key: Option<String>,
}

/// What a move would write. Computed by reading only.
#[derive(Debug, Clone, Default)]
pub struct RewritePlan {
    changes: Vec<Change>,
    /// `(register file, new body, lines changed)`.
    registers: Vec<(PathBuf, String, usize)>,
    /// Archives whose new key would be another row's key. When not empty
    /// nothing may be moved. French sentences.
    pub collisions: Vec<String>,
}

impl RewritePlan {
    /// Database values that would be written.
    #[must_use]
    pub fn rows(&self) -> usize {
        self.changes.len()
    }

    /// Lines of `placed/mod-N.txt` registers that would be written.
    #[must_use]
    pub fn register_lines(&self) -> usize {
        self.registers.iter().map(|(_, _, lines)| *lines).sum()
    }
}

/// Which stored paths start with `from`, and what they would become under
/// `to`. Reads the database and the registers; writes nothing.
pub fn plan_rewrite(core: &Core, data_root: &Path, from: &Path, to: &Path) -> Result<RewritePlan> {
    let mut plan = RewritePlan::default();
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
            if let Some(value) = rebase(&raw, from, to) {
                plan.changes.push(Change {
                    table,
                    column,
                    rowid,
                    value,
                    key: None,
                });
            }
        }
    }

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
    let mut seen: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();
    for (rowid, raw, key) in archive_rows {
        match rebase(&raw, from, to) {
            Some(value) => {
                let new_key = archives::path_key(Path::new(&value));
                seen.entry(new_key.clone()).or_default().push(raw);
                plan.changes.push(Change {
                    table: "archive",
                    column: "path",
                    rowid,
                    value,
                    key: Some(new_key),
                });
            }
            None => seen.entry(key).or_default().push(raw),
        }
    }
    let mut collisions: Vec<String> = seen
        .into_iter()
        .filter(|(_, paths)| paths.len() > 1)
        .map(|(key, paths)| format!("{key} <- {}", paths.join(" + ")))
        .collect();
    collisions.sort();
    plan.collisions = collisions;

    plan.registers = register_rewrites(data_root, from, to, None);
    Ok(plan)
}

/// The `placed/mod-N.txt` registers that hold a line under `from`, with the
/// text they would have under `to`. `only`: just the registers of these mods.
pub(crate) fn register_rewrites(
    data_root: &Path,
    from: &Path,
    to: &Path,
    only: Option<&std::collections::HashSet<i64>>,
) -> Vec<(PathBuf, String, usize)> {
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
        if let Some(only) = only {
            let id = name
                .trim_start_matches("mod-")
                .trim_end_matches(".txt")
                .parse::<i64>();
            if !id.is_ok_and(|id| only.contains(&id)) {
                continue;
            }
        }
        let Ok(text) = fs::read_to_string(&file) else {
            continue;
        };
        let mut changed = 0usize;
        let lines: Vec<String> = text
            .lines()
            .map(|line| match rebase(line, from, to) {
                Some(value) => {
                    changed += 1;
                    value
                }
                None => line.to_string(),
            })
            .collect();
        if changed > 0 {
            out.push((file, lines.join("\n"), changed));
        }
    }
    out
}

/// A register's safety copy name: the first `<file>.before-<tag>[-n].bak`
/// that does not exist (an older copy is never overwritten).
fn free_backup(file: &Path, tag: &str) -> PathBuf {
    let mut n = 1u32;
    loop {
        let suffix = if n == 1 {
            format!(".before-{tag}.bak")
        } else {
            format!(".before-{tag}-{n}.bak")
        };
        let mut name = file.as_os_str().to_os_string();
        name.push(suffix);
        let candidate = PathBuf::from(name);
        if !candidate.exists() {
            return candidate;
        }
        n += 1;
    }
}

/// Take a safety copy of the database next to it, once per call: the name is
/// `<db file>.before-<tag>.bak`, or `…-2.bak`, … when that name is taken.
/// An in-memory database has no file and gets no copy. Returns the copy.
pub fn backup_database(core: &Core, tag: &str) -> Result<Option<PathBuf>> {
    let Some(db_path) = core.db.path().filter(|path| !path.is_empty()) else {
        return Ok(None);
    };
    let db_path = Path::new(db_path);
    let mut n = 1u32;
    loop {
        let suffix = if n == 1 {
            format!(".before-{tag}.bak")
        } else {
            format!(".before-{tag}-{n}.bak")
        };
        let backup = crate::db_backup::copy_once(&core.db, db_path, &suffix)?;
        if backup.created {
            return Ok(Some(backup.path));
        }
        n += 1;
    }
}

/// Write each register (copied to a `.bak` first, written whole then renamed).
/// Returns the registers that could not be written; the others are done.
pub(crate) fn write_registers(registers: &[(PathBuf, String, usize)], tag: &str) -> Vec<PathBuf> {
    let mut failed = Vec::new();
    for (file, body, _) in registers {
        let written = (|| -> io::Result<()> {
            let backup = free_backup(file, tag);
            fs::copy(file, &backup)?;
            let mut tmp = file.as_os_str().to_os_string();
            tmp.push(".tmp");
            let tmp = PathBuf::from(tmp);
            fs::write(&tmp, body)?;
            fs::rename(&tmp, file)
        })();
        if written.is_err() {
            failed.push(file.clone());
        }
    }
    failed
}

/// Write `plan` for real: one SQL transaction holds every row and the journal
/// entry `event_kind`. The `placed/` registers are written AFTER the commit
/// (each copied to a `.bak` first): the database is the truth, and a register
/// that is still old when the app stops in between is repaired at the next
/// start (`instance_move::repair_registers_after_moves`). A failure before the
/// commit leaves the database and the registers as they were. Returns the
/// registers that could not be written after the commit (the caller decides
/// whether that is an error).
pub fn apply_rewrite(
    core: &Core,
    plan: &RewritePlan,
    backup_tag: &str,
    event_kind: &str,
    payload: &serde_json::Value,
    ops: &TransferOps<'_>,
) -> Result<Vec<PathBuf>> {
    if !plan.collisions.is_empty() {
        return Err(say(format!(
            "Le déplacement est refusé : {} archive(s) apparaîtraient en double ({}). Rien n'a été modifié.",
            plan.collisions.len(),
            plan.collisions.join(" ; ")
        )));
    }
    core.atomically(|| {
        for change in &plan.changes {
            match &change.key {
                Some(key) => core.db.execute(
                    &format!(
                        "UPDATE {} SET {} = ?1, path_key = ?2 WHERE rowid = ?3",
                        change.table, change.column
                    ),
                    (&change.value, key, change.rowid),
                )?,
                None => core.db.execute(
                    &format!(
                        "UPDATE {} SET {} = ?1 WHERE rowid = ?2",
                        change.table, change.column
                    ),
                    (&change.value, change.rowid),
                )?,
            };
        }
        core.log_event(event_kind, &payload.to_string())?;
        (ops.before_commit)()
    })?;
    Ok(write_registers(&plan.registers, backup_tag))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebase_matches_the_folder_and_what_is_below_but_not_a_lookalike() {
        let from = Path::new(r"D:\Games\inst");
        let to = Path::new(r"E:\New\inst");
        assert_eq!(
            rebase(r"D:\Games\inst\mods\a.jar", from, to).unwrap(),
            Path::new(r"E:\New\inst")
                .join("mods")
                .join("a.jar")
                .to_string_lossy()
        );
        assert!(
            rebase("d:/games/INST", from, to).is_some(),
            "case and slashes"
        );
        assert!(rebase(r"D:\Games\inst2\mods\a.jar", from, to).is_none());
        assert!(rebase(r"D:\Games", from, to).is_none());
        assert!(rebase(r"\\?\D:\Games\inst\x", from, to).is_some());
    }
}
