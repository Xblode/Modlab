//! Reversible directory changes. Nothing a mod owns is deleted: it is
//! renamed into `<data root>/trash`, or, when the item sits on another disk,
//! into the `ModLab-trash` folder at the root of THAT disk. A replacement is
//! prepared in a sibling directory and renamed into place, so a failure
//! halfway through never leaves a partial tree at the destination.
//!
//! The temporary directory is a sibling of the destination on purpose.
//! `rename` is atomic only when both paths are on the same volume; a temp
//! directory on another drive would turn the "commit" into a copy.
//!
//! Why one trash per disk: a rename never crosses disks, and ModLab never
//! copies a mod to its trash (a copy of gigabytes) nor deletes it. An
//! instance on another disk than the data folder therefore gets its own
//! trash on its own disk, remembered in `<data root>/trash-volumes.json` so
//! the trash list, the emptying and the safeguards find it again.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{CoreError, Result};

/// `<data root>/trash`. Created on the first move.
#[must_use]
pub fn trash_dir(data_root: &Path) -> PathBuf {
    data_root.join("trash")
}

/// Name of the trash folder ModLab makes at the root of another disk. The
/// name is part of the safeguards: no other folder is taken for a trash.
pub const VOLUME_TRASH_NAME: &str = "ModLab-trash";

/// File of the data root that lists the trash folders of other disks.
const VOLUME_TRASH_REGISTRY: &str = "trash-volumes.json";

/// The root of the disk `path` sits on (`D:\`, `\\server\share\`), where the
/// trash of that disk lives. `None` for a relative path.
fn volume_root(path: &Path) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        // One root for the whole tree: the disk is the highest folder that
        // still has the device of `path`.
        use std::os::unix::fs::MetadataExt;
        if !path.is_absolute() {
            return None;
        }
        let dev = fs::metadata(path).ok()?.dev();
        let mut top = path.to_path_buf();
        while let Some(parent) = top.parent() {
            if fs::metadata(parent).ok().map(|meta| meta.dev()) != Some(dev) {
                break;
            }
            top = parent.to_path_buf();
        }
        Some(top)
    }
    #[cfg(not(unix))]
    {
        use std::path::Component;
        let mut root = PathBuf::new();
        for part in path.components() {
            match part {
                Component::Prefix(_) | Component::RootDir => root.push(part.as_os_str()),
                _ => break,
            }
        }
        (root.has_root() && root.is_absolute()).then_some(root)
    }
}

/// True when both paths sit on the same disk (a rename between them never
/// copies). A path that does not exist yet is judged by its nearest existing
/// parent. Judged from the path alone: the rename itself has the last word.
#[must_use]
pub fn same_volume(a: &Path, b: &Path) -> bool {
    fn existing(path: &Path) -> PathBuf {
        let mut probe = path.to_path_buf();
        while !probe.exists() {
            match probe.parent() {
                Some(parent) => probe = parent.to_path_buf(),
                None => break,
            }
        }
        probe
    }
    match (volume_root(&existing(a)), volume_root(&existing(b))) {
        (Some(x), Some(y)) => {
            if cfg!(windows) {
                x.to_string_lossy()
                    .eq_ignore_ascii_case(&y.to_string_lossy())
            } else {
                x == y
            }
        }
        _ => false,
    }
}

/// Where the trash of `path`'s own disk is: `<disk root>/ModLab-trash`.
fn volume_trash_of(path: &Path) -> Option<PathBuf> {
    volume_root(path).map(|root| root.join(VOLUME_TRASH_NAME))
}

/// What `trash-volumes.json` holds.
enum Registry {
    /// No file: nothing registered yet.
    Missing,
    /// A readable list.
    Valid(Vec<PathBuf>),
    /// The file exists but is not a list (cut, damaged, unreadable). `salvaged`
    /// are the `ModLab-trash` paths still legible in its text.
    Broken { salvaged: Vec<PathBuf> },
}

/// A path without the verbatim prefix Windows sometimes gives it, so that
/// `\\?\D:\ModLab-trash` and `D:\ModLab-trash` are one folder.
fn normalized(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    let plain = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        if rest.as_bytes().get(1) == Some(&b':') {
            rest.to_string()
        } else {
            text.to_string()
        }
    } else {
        text.to_string()
    };
    let trimmed = plain.trim_end_matches(['\\', '/']);
    PathBuf::from(if trimmed.is_empty() { &plain } else { trimmed })
}

/// Two spellings of one folder compare equal (case does not matter on Windows).
fn same_path(a: &Path, b: &Path) -> bool {
    let key = |path: &Path| {
        let key = normalized(path)
            .components()
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("\u{1}");
        if cfg!(windows) {
            key.to_lowercase()
        } else {
            key
        }
    };
    key(a) == key(b)
}

fn push_unique(list: &mut Vec<PathBuf>, path: PathBuf) {
    if !list.iter().any(|known| same_path(known, &path)) {
        list.push(path);
    }
}

fn is_volume_trash_name(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == VOLUME_TRASH_NAME)
}

/// Every string of `text` that is an absolute path named `ModLab-trash`, even
/// when the rest of the text is not valid JSON (a file cut in half).
fn salvage(text: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '"' {
            continue;
        }
        let mut raw = String::new();
        let mut closed = false;
        while let Some(c) = chars.next() {
            match c {
                '\\' => {
                    raw.push(c);
                    if let Some(next) = chars.next() {
                        raw.push(next);
                    }
                }
                '"' => {
                    closed = true;
                    break;
                }
                _ => raw.push(c),
            }
        }
        if !closed {
            break;
        }
        if let Ok(value) = serde_json::from_str::<String>(&format!("\"{raw}\"")) {
            let path = normalized(Path::new(&value));
            if path.is_absolute() && is_volume_trash_name(&path) {
                push_unique(&mut found, path);
            }
        }
    }
    found
}

fn read_registry(data_root: &Path) -> Registry {
    let bytes = match fs::read(data_root.join(VOLUME_TRASH_REGISTRY)) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Registry::Missing,
        Err(_) => {
            return Registry::Broken {
                salvaged: Vec::new(),
            }
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    match serde_json::from_str::<Vec<String>>(&text) {
        Ok(list) => {
            let mut out = Vec::new();
            for entry in list {
                push_unique(&mut out, normalized(Path::new(&entry)));
            }
            Registry::Valid(out)
        }
        Err(_) => Registry::Broken {
            salvaged: salvage(&text),
        },
    }
}

/// The trash folders of other disks written in the registry, each spelled one
/// way (no `\\?\` duplicates). A damaged registry still yields the folders
/// that can be read in it: they are not forgotten.
fn registered_volume_trashes(data_root: &Path) -> Vec<PathBuf> {
    match read_registry(data_root) {
        Registry::Missing => Vec::new(),
        Registry::Valid(list) | Registry::Broken { salvaged: list } => list,
    }
}

/// A French warning when the registry is damaged, `None` otherwise.
#[must_use]
pub fn registry_warning(data_root: &Path) -> Option<String> {
    matches!(read_registry(data_root), Registry::Broken { .. }).then(|| {
        format!(
            "Le fichier {VOLUME_TRASH_REGISTRY} (les corbeilles des autres disques) est abîmé : \
             seules les corbeilles encore lisibles dedans sont listées. Une copie de sécurité \
             en sera gardée avant sa réécriture."
        )
    })
}

/// Copy a damaged registry to `trash-volumes.json.broken-<timestamp>` before
/// anything rewrites it.
fn keep_broken_registry(target: &Path) -> Result<()> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut copy = target.as_os_str().to_os_string();
    copy.push(format!(".broken-{stamp}"));
    fs::copy(target, PathBuf::from(&copy)).map_err(|err| {
        CoreError::Message(format!(
            "Le fichier {VOLUME_TRASH_REGISTRY} (les corbeilles des autres disques) est abîmé \
             et n'a pas pu être mis de côté ({err}). Rien n'a été déplacé."
        ))
    })?;
    Ok(())
}

/// Write the folder in the registry (once). Atomic: a temporary file, then a
/// rename, so the registry is never half written. A damaged registry is copied
/// aside first and rebuilt from what is still legible in it; when it cannot
/// be copied aside, nothing is written and the move is refused.
fn register_volume_trash(data_root: &Path, trash: &Path) -> Result<()> {
    let target = data_root.join(VOLUME_TRASH_REGISTRY);
    let (mut known, valid) = match read_registry(data_root) {
        Registry::Missing => (Vec::new(), false),
        Registry::Valid(list) => (list, true),
        Registry::Broken { salvaged } => {
            keep_broken_registry(&target)?;
            (salvaged, false)
        }
    };
    let before = known.len();
    push_unique(&mut known, normalized(trash));
    if valid && known.len() == before {
        return Ok(());
    }
    let list: Vec<String> = known
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    let body =
        serde_json::to_string_pretty(&list).map_err(|err| CoreError::Message(err.to_string()))?;
    fs::create_dir_all(data_root)?;
    let staged = unique_in(data_root, std::ffi::OsStr::new("trash-volumes.tmp"));
    fs::write(&staged, body)?;
    if let Err(err) = fs::rename(&staged, &target) {
        let _ = fs::remove_file(&staged);
        return Err(CoreError::Io(err));
    }
    Ok(())
}

/// Every trash ModLab knows: `<data root>/trash` first, then the trash of each
/// other disk written in the registry. A registered folder counts only when
/// it is an absolute path named [`VOLUME_TRASH_NAME`], is a real folder (not a
/// link) and is not the main trash: a damaged or forged registry cannot make
/// ModLab list, empty or delete anything else. Folders that do not exist (a
/// disk that is unplugged) are skipped.
#[must_use]
pub fn trash_dirs(data_root: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![trash_dir(data_root)];
    for path in registered_volume_trashes(data_root) {
        let real_dir = fs::symlink_metadata(&path)
            .is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink());
        if path.is_absolute()
            && is_volume_trash_name(&path)
            && real_dir
            && !dirs.iter().any(|known| same_path(known, &path))
        {
            dirs.push(path);
        }
    }
    dirs
}

/// Move `path` into the internal trash. The returned path is where the
/// bytes now live. `path` itself is gone.
///
/// The move is a rename. On the volume of the data folder the item goes to
/// `<data root>/trash`; on another volume it goes to that volume's own
/// `ModLab-trash` (see the module documentation). Nothing is ever copied or
/// deleted: when no rename is possible, the error says so in plain French and
/// the file is still where it was.
pub fn move_to_trash(data_root: &Path, path: &Path) -> Result<PathBuf> {
    #[cfg(test)]
    if let Some(local) = simulated_volume::current() {
        let main = trash_dir(data_root);
        return move_to_trash_with(
            data_root,
            path,
            |from, to| {
                if to.starts_with(&main) {
                    Err(std::io::Error::from(std::io::ErrorKind::CrossesDevices))
                } else {
                    fs::rename(from, to)
                }
            },
            |_| Some(local),
        );
    }
    move_to_trash_with(
        data_root,
        path,
        |from, to| fs::rename(from, to),
        volume_trash_of,
    )
}

/// Tests of the Core only: make every [`move_to_trash`] of the current thread
/// behave as if the item sat on another disk whose trash is `trash`.
#[cfg(test)]
pub(crate) mod simulated_volume {
    use std::cell::RefCell;
    use std::path::PathBuf;

    thread_local! {
        static OTHER: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
    }

    pub(crate) struct Simulation;

    impl Drop for Simulation {
        fn drop(&mut self) {
            OTHER.with(|other| *other.borrow_mut() = None);
        }
    }

    /// Until the returned guard drops.
    pub(crate) fn begin(trash: PathBuf) -> Simulation {
        OTHER.with(|other| *other.borrow_mut() = Some(trash));
        Simulation
    }

    pub(super) fn current() -> Option<PathBuf> {
        OTHER.with(|other| other.borrow().clone())
    }
}

/// [`move_to_trash`] with the rename and the place of a disk's trash
/// injected, so a test can stand in for an item on another volume without
/// writing at the root of a real disk.
fn move_to_trash_with(
    data_root: &Path,
    path: &Path,
    mut rename: impl FnMut(&Path, &Path) -> std::io::Result<()>,
    volume_trash: impl FnOnce(&Path) -> Option<PathBuf>,
) -> Result<PathBuf> {
    if !path.exists() {
        return Err(CoreError::Message(format!(
            "rien à mettre à la corbeille : {}",
            path.display()
        )));
    }
    let trash = trash_dir(data_root);
    fs::create_dir_all(&trash)?;
    let name = path
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("item"));
    let dest = unique_in(&trash, name);
    let refused = |err: std::io::Error, trash: &Path| {
        if crosses_volumes(&err) {
            CoreError::Message(format!(
                "« {} » ne peut pas aller dans la corbeille de ModLab : elle est sur un autre disque ({}). Rien n'a été déplacé ni perdu.",
                path.display(),
                trash.display()
            ))
        } else if in_use(&err) {
            CoreError::Message(format!(
                "« {} » est en cours d'utilisation par un autre programme (ou par ModLab, \
                 pendant une vérification) : réessaie dans un instant. Rien n'a été déplacé ni perdu.",
                path.display()
            ))
        } else {
            CoreError::Io(err)
        }
    };
    match rename(path, &dest) {
        Ok(()) => Ok(dest),
        Err(err) if crosses_volumes(&err) => {
            // Another disk: its own trash, found again through the registry.
            let Some(local) = volume_trash(path) else {
                return Err(refused(err, &trash));
            };
            fs::create_dir_all(&local).map_err(volume_trash_creation_error)?;
            register_volume_trash(data_root, &local)?;
            let dest = unique_in(&local, name);
            rename(path, &dest).map_err(|err| refused(err, &local))?;
            Ok(dest)
        }
        Err(err) => Err(refused(err, &trash)),
    }
}

/// The error of making a disk's own trash: a root without write rights gets a
/// plain sentence instead of a raw system error.
fn volume_trash_creation_error(err: std::io::Error) -> CoreError {
    if err.kind() == std::io::ErrorKind::PermissionDenied {
        CoreError::Message(
            "Impossible de créer une corbeille sur ce disque (droits refusés). Rien n'a été déplacé."
                .to_string(),
        )
    } else {
        CoreError::Io(err)
    }
}

/// True when a rename failed because another process holds the file open.
fn in_use(err: &std::io::Error) -> bool {
    // ERROR_SHARING_VIOLATION and ERROR_LOCK_VIOLATION on Windows.
    err.kind() == std::io::ErrorKind::ResourceBusy
        || (cfg!(windows) && matches!(err.raw_os_error(), Some(32 | 33)))
}

/// True when a rename failed because source and destination are on two
/// different volumes.
fn crosses_volumes(err: &std::io::Error) -> bool {
    // ERROR_NOT_SAME_DEVICE on Windows, EXDEV on Unix.
    err.kind() == std::io::ErrorKind::CrossesDevices
        || err.raw_os_error() == Some(if cfg!(windows) { 17 } else { 18 })
}

/// A directory swap that puts the previous tree back unless [`DirSwap::commit`]
/// is called. Dropping it without committing is a rollback.
pub struct DirSwap {
    data_root: PathBuf,
    dest: PathBuf,
    /// Previous `dest`, already sitting in the trash. `None` when `dest`
    /// did not exist.
    backup: Option<PathBuf>,
    committed: bool,
    rolled_back: bool,
}

impl DirSwap {
    /// Build the new tree at a sibling of `dest` via `prepare`, then rename
    /// it onto `dest`. `prepare` must create `staged` itself and must not
    /// touch `dest`. If `prepare` fails, `dest` is unchanged and whatever
    /// `prepare` wrote is moved to the trash.
    pub fn replace_with(
        data_root: &Path,
        dest: &Path,
        prepare: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<Self> {
        let parent = dest
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .ok_or_else(|| {
                CoreError::Message(format!(
                    "dossier de destination sans parent : {}",
                    dest.display()
                ))
            })?;
        fs::create_dir_all(parent)?;
        let staged = unique_in(parent, std::ffi::OsStr::new(".modlab-new"));
        if let Err(err) = prepare(&staged) {
            if staged.exists() {
                let _ = move_to_trash(data_root, &staged);
            }
            return Err(err);
        }
        if !staged.exists() {
            return Err(CoreError::Message(
                "la préparation n'a rien écrit".to_string(),
            ));
        }

        let backup = if dest.exists() {
            match move_to_trash(data_root, dest) {
                Ok(path) => Some(path),
                Err(err) => {
                    let _ = move_to_trash(data_root, &staged);
                    return Err(err);
                }
            }
        } else {
            None
        };
        if let Err(err) = fs::rename(&staged, dest) {
            if let Some(backup) = &backup {
                let _ = fs::rename(backup, dest);
            }
            if staged.exists() {
                let _ = move_to_trash(data_root, &staged);
            }
            return Err(CoreError::Io(err));
        }
        Ok(Self {
            data_root: data_root.to_path_buf(),
            dest: dest.to_path_buf(),
            backup,
            committed: false,
            rolled_back: false,
        })
    }

    /// Keep the new tree. The previous one stays in the trash.
    pub fn commit(mut self) {
        self.committed = true;
    }

    /// Put the previous tree back at `dest`. The new tree goes to the trash.
    pub fn rollback(&mut self) -> Result<()> {
        if self.committed || self.rolled_back {
            return Ok(());
        }
        let aside = if self.dest.exists() {
            let aside = unique_in(
                self.dest.parent().unwrap_or(Path::new(".")),
                std::ffi::OsStr::new(".modlab-rollback"),
            );
            fs::rename(&self.dest, &aside)?;
            Some(aside)
        } else {
            None
        };
        if let Some(backup) = self.backup.clone() {
            if let Err(err) = fs::rename(&backup, &self.dest) {
                if let Some(aside) = &aside {
                    let _ = fs::rename(aside, &self.dest);
                }
                return Err(CoreError::Io(err));
            }
            self.backup = None;
        }
        if let Some(aside) = aside {
            let _ = move_to_trash(&self.data_root, &aside);
        }
        self.rolled_back = true;
        Ok(())
    }
}

impl Drop for DirSwap {
    fn drop(&mut self) {
        if !self.committed && !self.rolled_back {
            let _ = self.rollback();
        }
    }
}

/// Move `path` aside so a later failure can put it back. `None` when
/// `path` is already absent — there is nothing to restore.
pub fn trash_for_rollback(data_root: &Path, path: &Path) -> Result<Option<TrashGuard>> {
    if !path.exists() {
        return Ok(None);
    }
    let trashed = move_to_trash(data_root, path)?;
    Ok(Some(TrashGuard {
        original: path.to_path_buf(),
        trashed,
        committed: false,
    }))
}

/// Holds a mod directory that was moved to the trash until [`TrashGuard::commit`].
pub struct TrashGuard {
    original: PathBuf,
    trashed: PathBuf,
    committed: bool,
}

impl TrashGuard {
    /// Where the bytes sit in the trash. Valid until commit... and after,
    /// since commit leaves them there.
    #[must_use]
    pub fn trashed_path(&self) -> &Path {
        &self.trashed
    }

    /// Leave the directory in the trash for good.
    pub fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for TrashGuard {
    fn drop(&mut self) {
        if self.committed || !self.trashed.exists() {
            return;
        }
        if let Some(parent) = self.original.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::rename(&self.trashed, &self.original);
    }
}

pub(crate) fn unique_in(dir: &Path, name: &std::ffi::OsStr) -> PathBuf {
    static N: AtomicU64 = AtomicU64::new(1);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    dir.join(format!(
        "{}-{millis}-{n}-{}",
        std::process::id(),
        name.to_string_lossy()
    ))
}

/// Copy one file in chunks, telling `on_bytes` how many bytes each chunk
/// carried. Same result as [`fs::copy`] (content and permissions), but a
/// multi-gigabyte file shows movement instead of one jump at the end.
pub fn copy_file_with_progress(
    from: &Path,
    to: &Path,
    on_bytes: &mut dyn FnMut(u64),
) -> std::io::Result<u64> {
    use std::io::{Read, Write};
    let mut reader = fs::File::open(from)?;
    let mut writer = fs::File::create(to)?;
    let mut buf = vec![0_u8; 256 * 1024];
    let mut copied = 0_u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n])?;
        copied += n as u64;
        on_bytes(n as u64);
    }
    writer.flush()?;
    fs::set_permissions(to, reader.metadata()?.permissions())?;
    Ok(copied)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix(&format!("modlab-files-{tag}-"))
            .tempdir()
            .unwrap()
    }

    fn tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
            let Ok(read) = fs::read_dir(dir) else {
                return;
            };
            let mut entries: Vec<_> = read.flatten().collect();
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                let path = entry.path();
                if path.is_dir() {
                    walk(base, &path, out);
                } else if path.is_file() {
                    let rel = path
                        .strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    out.push((rel, fs::read(&path).unwrap()));
                }
            }
        }
        walk(dir, dir, &mut out);
        out
    }

    fn trash_contains(data_root: &Path, name: &str, bytes: &[u8]) -> bool {
        fn walk(dir: &Path, name: &str, bytes: &[u8]) -> bool {
            let Ok(read) = fs::read_dir(dir) else {
                return false;
            };
            for entry in read.flatten() {
                let path = entry.path();
                if path.is_file()
                    && path.file_name().and_then(|n| n.to_str()) == Some(name)
                    && fs::read(&path).ok().as_deref() == Some(bytes)
                {
                    return true;
                }
                if path.is_dir() && walk(&path, name, bytes) {
                    return true;
                }
            }
            false
        }
        walk(&trash_dir(data_root), name, bytes)
    }

    #[test]
    fn a_failed_prepare_leaves_the_destination_and_the_game_tree_intact() {
        let root = scratch("fail");
        let game = root.path().join("Game").join("Data");
        fs::create_dir_all(&game).unwrap();
        fs::write(game.join("Skyrim.esm"), b"VANILLA").unwrap();
        let before = tree(&game);

        let dest = root.path().join("mods").join("7");
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("keep.txt"), b"original").unwrap();

        let err = DirSwap::replace_with(root.path(), &dest, |staged| {
            fs::create_dir_all(staged)?;
            fs::write(staged.join("partial.txt"), b"half")?;
            Err(CoreError::Message("extraction interrompue".into()))
        });

        assert!(err.is_err());
        assert_eq!(fs::read(dest.join("keep.txt")).unwrap(), b"original");
        assert!(!dest.join("partial.txt").exists());
        assert_eq!(tree(&game), before, "the game Data folder is untouched");
        assert!(
            trash_contains(root.path(), "partial.txt", b"half"),
            "the partial tree is in the trash, not deleted"
        );
    }

    #[test]
    fn dropping_a_swap_restores_the_previous_tree_including_a_game_folder() {
        let root = scratch("drop");
        let data = root.path().join("Game").join("Data");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("Skyrim.esm"), b"VANILLA").unwrap();
        let before = tree(&data);

        {
            let swap = DirSwap::replace_with(root.path(), &data, |staged| {
                fs::create_dir_all(staged)?;
                fs::write(staged.join("Skyrim.esm"), b"CHANGED")?;
                fs::write(staged.join("extra.esp"), b"mod")?;
                Ok(())
            })
            .unwrap();
            assert_eq!(fs::read(data.join("Skyrim.esm")).unwrap(), b"CHANGED");
            assert!(data.join("extra.esp").is_file());
            drop(swap);
        }

        assert_eq!(tree(&data), before, "rollback puts the game tree back");
        assert!(trash_contains(root.path(), "extra.esp", b"mod"));
    }

    #[test]
    fn commit_keeps_the_new_tree_and_the_old_one_in_the_trash() {
        let root = scratch("commit");
        let dest = root.path().join("mods").join("3");
        fs::create_dir_all(&dest).unwrap();
        fs::write(dest.join("old.txt"), b"old").unwrap();

        let swap = DirSwap::replace_with(root.path(), &dest, |staged| {
            fs::create_dir_all(staged)?;
            fs::write(staged.join("new.txt"), b"new")?;
            Ok(())
        })
        .unwrap();
        swap.commit();

        assert_eq!(fs::read(dest.join("new.txt")).unwrap(), b"new");
        assert!(!dest.join("old.txt").exists());
        assert!(trash_contains(root.path(), "old.txt", b"old"));
    }

    #[test]
    fn uninstall_moves_the_mod_folder_to_the_trash_and_can_restore_it() {
        let root = scratch("trash");
        let game = root.path().join("Game").join("Data");
        fs::create_dir_all(&game).unwrap();
        fs::write(game.join("Skyrim.esm"), b"VANILLA").unwrap();
        let before = tree(&game);

        let dest = root.path().join("mods").join("9");
        fs::create_dir_all(dest.join("meshes")).unwrap();
        fs::write(dest.join("meshes").join("a.nif"), b"mesh").unwrap();

        {
            let guard = trash_for_rollback(root.path(), &dest).unwrap().unwrap();
            assert!(!dest.exists());
            assert_eq!(
                fs::read(guard.trashed_path().join("meshes").join("a.nif")).unwrap(),
                b"mesh"
            );
            // Drop without commit: the folder comes back.
        }
        assert_eq!(
            fs::read(dest.join("meshes").join("a.nif")).unwrap(),
            b"mesh"
        );

        let guard = trash_for_rollback(root.path(), &dest).unwrap().unwrap();
        let trashed = guard.trashed_path().to_path_buf();
        guard.commit();
        assert!(!dest.exists());
        assert_eq!(
            fs::read(trashed.join("meshes").join("a.nif")).unwrap(),
            b"mesh"
        );
        assert_eq!(tree(&game), before);
    }

    /// The rename a move across two drives would fail with.
    fn other_drive(_: &Path, _: &Path) -> std::io::Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::CrossesDevices))
    }

    #[test]
    fn an_item_on_another_volume_goes_to_the_trash_of_its_own_volume() {
        let root = scratch("cross-volume");
        let disk = scratch("cross-volume-disk");
        let disk_trash = disk.path().join(VOLUME_TRASH_NAME);
        let file = root.path().join("mods").join("sodium.jar");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"jar").unwrap();
        let folder = root.path().join("mods").join("9");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("a.nif"), b"mesh").unwrap();

        // The data folder's trash refuses (another disk); the rename into the
        // disk's own trash works, as it would on that disk.
        let main = trash_dir(root.path());
        let rename = |from: &Path, to: &Path| {
            if to.starts_with(&main) {
                other_drive(from, to)
            } else {
                fs::rename(from, to)
            }
        };
        let mut moved = Vec::new();
        for path in [&file, &folder] {
            let trashed =
                move_to_trash_with(root.path(), path, rename, |_| Some(disk_trash.clone()))
                    .unwrap();
            assert!(trashed.starts_with(&disk_trash), "{}", trashed.display());
            assert!(!path.exists(), "moved, not copied");
            moved.push(trashed);
        }
        assert_eq!(fs::read(&moved[0]).unwrap(), b"jar");
        assert_eq!(fs::read(moved[1].join("a.nif")).unwrap(), b"mesh");
        assert!(
            fs::read_dir(trash_dir(root.path()))
                .unwrap()
                .next()
                .is_none(),
            "nothing reached the data folder's trash"
        );
        // The trash of the other disk is remembered and found again.
        assert_eq!(trash_dirs(root.path()), vec![main.clone(), disk_trash]);
        // A second move reuses it (registered once).
        assert_eq!(registered_volume_trashes(root.path()).len(), 1);
    }

    #[test]
    fn a_move_no_trash_can_take_fails_cleanly_and_loses_nothing() {
        let root = scratch("cross-volume-none");
        let file = root.path().join("mods").join("sodium.jar");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"jar").unwrap();
        let folder = root.path().join("mods").join("9");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("a.nif"), b"mesh").unwrap();

        // No trash can be made on the item's disk, or even that one refuses.
        for path in [&file, &folder] {
            for volume_trash in [None, Some(root.path().join(VOLUME_TRASH_NAME))] {
                let err =
                    move_to_trash_with(root.path(), path, other_drive, |_| volume_trash.clone())
                        .unwrap_err();
                let text = err.to_string();
                assert!(text.contains("un autre disque"), "{text}");
                assert!(text.contains("Rien n'a été déplacé ni perdu"), "{text}");
                assert!(path.exists(), "{} is still in place", path.display());
            }
        }
        assert_eq!(fs::read(&file).unwrap(), b"jar");
        assert_eq!(fs::read(folder.join("a.nif")).unwrap(), b"mesh");
        assert!(
            fs::read_dir(trash_dir(root.path()))
                .unwrap()
                .next()
                .is_none(),
            "nothing reached the trash"
        );
        // A file another process holds open: a clear message too.
        let busy = |_: &Path, _: &Path| Err(std::io::Error::from(std::io::ErrorKind::ResourceBusy));
        let err = move_to_trash_with(root.path(), &file, busy, |_| None).unwrap_err();
        assert!(
            err.to_string().contains("réessaie dans un instant"),
            "{err}"
        );
        assert!(file.exists(), "still in place");
        #[cfg(windows)]
        assert!(in_use(&std::io::Error::from_raw_os_error(32)));
        // The platform's own code for the same failure is recognised too.
        let raw = std::io::Error::from_raw_os_error(if cfg!(windows) { 17 } else { 18 });
        assert!(crosses_volumes(&raw));
        assert!(!crosses_volumes(&std::io::Error::from(
            std::io::ErrorKind::PermissionDenied
        )));
    }

    #[test]
    fn a_forged_registry_cannot_name_a_folder_that_is_not_a_volume_trash() {
        let root = scratch("forged-registry");
        let elsewhere = scratch("forged-registry-elsewhere");
        let real = elsewhere.path().join(VOLUME_TRASH_NAME);
        let other = elsewhere.path().join("Documents");
        fs::create_dir_all(&real).unwrap();
        fs::create_dir_all(&other).unwrap();
        let body = serde_json::to_string(&[
            other.display().to_string(),
            "ModLab-trash".to_string(),
            elsewhere
                .path()
                .join("missing")
                .join(VOLUME_TRASH_NAME)
                .display()
                .to_string(),
            real.display().to_string(),
        ])
        .unwrap();
        fs::write(root.path().join(VOLUME_TRASH_REGISTRY), body).unwrap();
        assert_eq!(
            trash_dirs(root.path()),
            vec![trash_dir(root.path()), real],
            "only a real folder named ModLab-trash counts"
        );
        // A registry that is not even JSON is an empty one.
        fs::write(root.path().join(VOLUME_TRASH_REGISTRY), "not json").unwrap();
        assert_eq!(trash_dirs(root.path()), vec![trash_dir(root.path())]);
    }

    fn broken_copies(data_root: &Path) -> Vec<PathBuf> {
        fs::read_dir(data_root)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("trash-volumes.json.broken-"))
            })
            .collect()
    }

    #[test]
    fn a_damaged_registry_is_copied_aside_and_the_other_trashes_are_not_forgotten() {
        let root = scratch("damaged-registry");
        let elsewhere = scratch("damaged-registry-disks");
        let first = elsewhere.path().join("E").join(VOLUME_TRASH_NAME);
        let second = elsewhere.path().join("F").join(VOLUME_TRASH_NAME);
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        // A registry cut in the middle of its second entry.
        let text = serde_json::to_string(&[first.display().to_string()]).unwrap();
        let cut = format!("{},\n  \"{}", text.trim_end_matches(']'), second.display());
        let registry = root.path().join(VOLUME_TRASH_REGISTRY);
        fs::write(&registry, &cut).unwrap();

        // Still listed while damaged: the readable part counts.
        assert_eq!(
            trash_dirs(root.path()),
            vec![trash_dir(root.path()), first.clone()]
        );
        assert!(registry_warning(root.path()).is_some());

        // A third disk is registered: the old text is kept, nothing is lost.
        let third = elsewhere.path().join("G").join(VOLUME_TRASH_NAME);
        fs::create_dir_all(&third).unwrap();
        register_volume_trash(root.path(), &third).unwrap();
        let copies = broken_copies(root.path());
        assert_eq!(copies.len(), 1);
        assert_eq!(fs::read_to_string(&copies[0]).unwrap(), cut);
        let after: Vec<String> =
            serde_json::from_str(&fs::read_to_string(&registry).unwrap()).unwrap();
        assert_eq!(
            after,
            vec![first.display().to_string(), third.display().to_string()],
            "the entry that could be read is kept, the new one is added"
        );
        assert!(registry_warning(root.path()).is_none());
    }

    #[test]
    fn a_registry_that_cannot_be_copied_aside_refuses_instead_of_overwriting() {
        let root = scratch("uncopyable-registry");
        // No file to copy: the safety copy fails, and says nothing was moved.
        let err = keep_broken_registry(&root.path().join("absent.json")).unwrap_err();
        assert!(err.to_string().contains("Rien n'a été déplacé"), "{err}");
        // A garbage file with nothing legible: copied aside, then rebuilt.
        fs::write(root.path().join(VOLUME_TRASH_REGISTRY), "{ not a list").unwrap();
        let disk = scratch("uncopyable-registry-disk");
        let local = disk.path().join(VOLUME_TRASH_NAME);
        fs::create_dir_all(&local).unwrap();
        register_volume_trash(root.path(), &local).unwrap();
        let copies = broken_copies(root.path());
        assert_eq!(copies.len(), 1);
        assert_eq!(fs::read_to_string(&copies[0]).unwrap(), "{ not a list");
    }

    #[test]
    fn two_spellings_of_one_trash_are_one_entry() {
        assert_eq!(
            normalized(Path::new(r"\\?\D:\ModLab-trash")),
            PathBuf::from(r"D:\ModLab-trash")
        );
        assert_eq!(
            normalized(Path::new(r"\\?\UNC\srv\share\ModLab-trash\")),
            PathBuf::from(r"\\srv\share\ModLab-trash")
        );
        assert!(same_path(
            Path::new(r"\\?\D:\ModLab-trash"),
            Path::new(r"D:\ModLab-trash")
        ));
        let root = scratch("spellings");
        let disk = scratch("spellings-disk");
        let local = disk.path().join(VOLUME_TRASH_NAME);
        fs::create_dir_all(&local).unwrap();
        // The same folder written twice in the file collapses on reading.
        let plain = local.display().to_string();
        let verbatim = format!(r"\\?\{plain}");
        fs::write(
            root.path().join(VOLUME_TRASH_REGISTRY),
            serde_json::to_string(&[&plain, &verbatim]).unwrap(),
        )
        .unwrap();
        assert_eq!(registered_volume_trashes(root.path()).len(), 1);
        // And registering the other spelling adds nothing.
        register_volume_trash(root.path(), &local).unwrap();
        assert_eq!(registered_volume_trashes(root.path()).len(), 1);
    }

    #[test]
    fn a_disk_root_without_rights_gets_a_french_message() {
        let err =
            volume_trash_creation_error(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        assert_eq!(
            err.to_string(),
            "Impossible de créer une corbeille sur ce disque (droits refusés). Rien n'a été déplacé."
        );
        assert!(matches!(
            volume_trash_creation_error(std::io::Error::from(std::io::ErrorKind::NotFound)),
            CoreError::Io(_)
        ));
    }

    #[test]
    fn copy_file_with_progress_copies_and_reports_every_byte() {
        let dir = scratch("copy-progress");
        let from = dir.path().join("a.bin");
        let to = dir.path().join("b.bin");
        let data: Vec<u8> = (0..600_000_u32).map(|n| (n % 251) as u8).collect();
        fs::write(&from, &data).unwrap();

        let mut chunks = Vec::new();
        let copied = copy_file_with_progress(&from, &to, &mut |n| chunks.push(n)).unwrap();

        assert_eq!(copied, 600_000);
        assert_eq!(fs::read(&to).unwrap(), data);
        assert!(chunks.len() > 1, "a 600 kB file is several chunks");
        assert_eq!(chunks.iter().sum::<u64>(), 600_000);
    }
}
