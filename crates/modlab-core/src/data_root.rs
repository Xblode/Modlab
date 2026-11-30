//! The one data root shared by every client (UI, CLI, and later MCP).
//!
//! Nothing is guessed and nothing is hard-coded here. The root is, in order:
//!
//! 1. `MODLAB_DATA_ROOT` (development and tests);
//! 2. the folder the person chose at the first launch, kept in
//!    `%LOCALAPPDATA%\ModLab\settings.json` (field `dataRoot`).
//!
//! When neither exists the host asks the person ([`propose`] only *suggests*
//! a folder; the setting is written by [`write_setting`] once they confirm).
//! The CLI never reads the setting: it takes `--data-root` or the variable.
//!
//! A root is always a full (absolute) path: every value is passed through
//! [`absolute`] before use, so the answer never depends on the folder the
//! program was launched from.

use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use crate::{Core, CoreError, Result};

/// Field of `settings.json` that holds the data folder.
const SETTING_FIELD: &str = "dataRoot";

/// Make `path` a full path against the current folder, without touching the
/// disk. An already absolute path comes back exactly as it was (not even
/// `..` is folded).
pub fn absolute(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    std::path::absolute(path).map_err(|e| {
        CoreError::Message(format!(
            "Impossible de rendre le chemin « {} » complet : {e}",
            path.display()
        ))
    })
}

/// `MODLAB_DATA_ROOT` from the process environment, as a full path. An empty
/// value counts as not set.
pub fn data_root_from_env() -> Result<Option<PathBuf>> {
    root_from_env(std::env::var_os("MODLAB_DATA_ROOT"))
}

fn root_from_env(value: Option<impl AsRef<OsStr>>) -> Result<Option<PathBuf>> {
    match value {
        Some(value) if !value.as_ref().is_empty() => Ok(Some(absolute(Path::new(value.as_ref()))?)),
        _ => Ok(None),
    }
}

/// `%LOCALAPPDATA%\ModLab\settings.json`, from the process environment.
/// `None` when the variable is missing (not Windows, or a stripped session).
#[must_use]
pub fn settings_file() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(|dir| settings_file_in(Path::new(&dir)))
}

/// The settings file under a given `%LOCALAPPDATA%` (tests pass their own).
#[must_use]
pub fn settings_file_in(local_app_data: &Path) -> PathBuf {
    local_app_data.join("ModLab").join("settings.json")
}

/// The data folder kept in `settings_file`, as a full path. A missing file, an
/// unreadable one, or one without that field all read as "not chosen yet":
/// the person is asked again rather than the app failing to start.
#[must_use]
pub fn read_setting(settings_file: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(settings_file).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let raw = value.get(SETTING_FIELD)?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    absolute(Path::new(raw)).ok()
}

/// Keep `root` (made absolute) as the data folder. Other fields of the file
/// are preserved. The file is written whole then renamed, and a file that
/// cannot be parsed is first copied to `settings.json.broken`. Returns the
/// stored root.
pub fn write_setting(settings_file: &Path, root: &Path) -> Result<PathBuf> {
    let root = absolute(root)?;
    let text = root
        .to_str()
        .ok_or_else(|| CoreError::Message("Le chemin choisi n'est pas du texte valide.".into()))?
        .to_string();
    let mut object = match fs::read_to_string(settings_file) {
        Ok(existing) => match serde_json::from_str::<serde_json::Value>(&existing) {
            Ok(serde_json::Value::Object(map)) => map,
            _ => {
                let mut broken = settings_file.as_os_str().to_os_string();
                broken.push(".broken");
                let _ = fs::copy(settings_file, PathBuf::from(broken));
                serde_json::Map::new()
            }
        },
        Err(_) => serde_json::Map::new(),
    };
    object.insert(SETTING_FIELD.to_string(), serde_json::Value::String(text));
    if let Some(parent) = settings_file.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut tmp = settings_file.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    fs::write(
        &tmp,
        serde_json::to_string_pretty(&serde_json::Value::Object(object))
            .map_err(|e| CoreError::Message(e.to_string()))?,
    )?;
    fs::rename(&tmp, settings_file)?;
    Ok(root)
}

/// The root to use: the variable, else the setting. `None` means the person
/// has never chosen (first launch): the host must ask. Both inputs are passed
/// in so tests never depend on this machine's environment.
#[must_use]
pub fn resolve_data_root_from(
    from_env: Option<impl AsRef<OsStr>>,
    settings_file: Option<&Path>,
) -> Option<PathBuf> {
    if let Ok(Some(root)) = root_from_env(from_env) {
        return Some(root);
    }
    settings_file.and_then(read_setting)
}

/// [`resolve_data_root_from`] with the process environment.
#[must_use]
pub fn resolve_data_root() -> Option<PathBuf> {
    resolve_data_root_from(
        std::env::var_os("MODLAB_DATA_ROOT"),
        settings_file().as_deref(),
    )
}

/// The root to use, and where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub root: PathBuf,
    /// True for `MODLAB_DATA_ROOT` (development, tests): such a root may be
    /// created on the spot. A remembered one (the setting) never is.
    pub from_env: bool,
}

/// [`resolve_data_root_from`] that also says where the root came from.
#[must_use]
pub fn resolve_with_source_from(
    from_env: Option<impl AsRef<OsStr>>,
    settings_file: Option<&Path>,
) -> Option<Resolved> {
    if let Ok(Some(root)) = root_from_env(from_env) {
        return Some(Resolved {
            root,
            from_env: true,
        });
    }
    settings_file.and_then(read_setting).map(|root| Resolved {
        root,
        from_env: false,
    })
}

/// [`resolve_with_source_from`] with the process environment.
#[must_use]
pub fn resolve_with_source() -> Option<Resolved> {
    resolve_with_source_from(
        std::env::var_os("MODLAB_DATA_ROOT"),
        settings_file().as_deref(),
    )
}

/// Why a remembered root must not be opened as it is, in French: the folder is
/// gone, or it holds no database. Opening it would silently start an empty app
/// (a moved folder, a renamed one), so the person is asked instead.
#[must_use]
pub fn remembered_root_problem(root: &Path) -> Option<String> {
    (!database_present(root)).then(|| {
        format!(
            "Le dossier de données « {} » est introuvable.",
            root.display()
        )
    })
}

/// A local disk and the room left on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drive {
    /// Root of the disk, e.g. `D:\`.
    pub root: PathBuf,
    pub free_bytes: u64,
}

/// A folder suggested at the first launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    pub path: PathBuf,
    /// True when ModLab data is already there (the person's current data).
    pub existing_data: bool,
}

/// Where data from before the setting existed may sit: the old real folder
/// and the old development sandbox (the latter relative to the launch
/// folder, as the app always resolved it). Only ever *looked at* for the
/// first-launch suggestion; nothing resolves to them any more.
#[must_use]
pub fn legacy_candidates(launch_dir: &Path) -> Vec<PathBuf> {
    vec![PathBuf::from(r"F:\ModLab"), launch_dir.join(".modlab-dev")]
}

/// What to suggest when nothing was chosen yet: the first of `legacy` that
/// holds a database (so a person with data never lands on an empty app),
/// otherwise `ModLab` at the root of the local disk with the most free space.
/// `None` only when there is no data and no disk to suggest.
#[must_use]
pub fn propose(legacy: &[PathBuf], drives: &[Drive]) -> Option<Proposal> {
    if let Some(found) = legacy.iter().find(|dir| database_present(dir)) {
        return Some(Proposal {
            path: found.clone(),
            existing_data: true,
        });
    }
    let best = drives.iter().max_by_key(|drive| drive.free_bytes)?;
    Some(Proposal {
        path: best.root.join("ModLab"),
        existing_data: false,
    })
}

/// True when `root` already holds an engine database.
#[must_use]
pub fn database_present(root: &Path) -> bool {
    root.join("db").join("modlab.db").is_file() || root.join("modlab.db").is_file()
}

/// Total size in bytes of the files under `dir` (links are not followed).
/// Unreadable entries count for nothing. `0` for a missing folder.
#[must_use]
pub fn folder_size(dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() {
                total += entry.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    total
}

/// Open the engine database under `data_root` (made absolute), creating the
/// directory when needed. An existing `db/modlab.db` wins; a flat
/// `modlab.db` left by an older CLI is still opened; a brand-new root gets
/// `db/modlab.db`.
pub fn open_at(data_root: &Path) -> Result<Core> {
    let data_root = &absolute(data_root)?;
    fs::create_dir_all(data_root)?;
    let nested = data_root.join("db").join("modlab.db");
    let flat = data_root.join("modlab.db");
    let db_path = if nested.is_file() {
        nested
    } else if flat.is_file() {
        flat
    } else {
        fs::create_dir_all(data_root.join("db"))?;
        nested
    };
    Core::open(db_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "modlab-root-{tag}-{}-{}",
            std::process::id(),
            unique()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn unique() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(1);
        N.fetch_add(1, Ordering::Relaxed)
    }

    #[test]
    fn env_wins_over_the_setting() {
        let local = scratch("env-local");
        let file = settings_file_in(&local);
        write_setting(&file, &local.join("chosen")).unwrap();
        let chosen = resolve_data_root_from(Some(local.join("env")), Some(&file));
        assert_eq!(chosen, Some(local.join("env")));
        let _ = fs::remove_dir_all(local);
    }

    #[test]
    fn a_stored_setting_is_used_when_there_is_no_env() {
        let local = scratch("setting");
        let file = settings_file_in(&local);
        let root = local.join("data");
        write_setting(&file, &root).unwrap();
        assert_eq!(
            resolve_data_root_from(None::<&str>, Some(&file)),
            Some(root)
        );
        let _ = fs::remove_dir_all(local);
    }

    #[test]
    fn nothing_chosen_means_none_and_never_a_guess() {
        let local = scratch("nothing");
        let file = settings_file_in(&local);
        assert_eq!(resolve_data_root_from(None::<&str>, Some(&file)), None);
        assert_eq!(resolve_data_root_from(None::<&str>, None), None);
        // An empty variable is "not set".
        assert_eq!(resolve_data_root_from(Some(""), Some(&file)), None);
        let _ = fs::remove_dir_all(local);
    }

    #[test]
    fn a_broken_or_empty_setting_reads_as_not_chosen_and_is_kept_aside() {
        let local = scratch("broken");
        let file = settings_file_in(&local);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "{ not json").unwrap();
        assert_eq!(read_setting(&file), None);
        fs::write(&file, r#"{"dataRoot": "  "}"#).unwrap();
        assert_eq!(read_setting(&file), None);
        fs::write(&file, "{ not json").unwrap();
        write_setting(&file, &local.join("data")).unwrap();
        let mut broken = file.as_os_str().to_os_string();
        broken.push(".broken");
        assert_eq!(fs::read_to_string(broken).unwrap(), "{ not json");
        assert_eq!(read_setting(&file), Some(local.join("data")));
        let _ = fs::remove_dir_all(local);
    }

    #[test]
    fn writing_the_setting_keeps_the_other_fields() {
        let local = scratch("keep");
        let file = settings_file_in(&local);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, r#"{"other": 3}"#).unwrap();
        write_setting(&file, &local.join("data")).unwrap();
        let value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(value["other"], 3);
        assert!(value["dataRoot"].as_str().unwrap().ends_with("data"));
        let _ = fs::remove_dir_all(local);
    }

    #[test]
    fn the_source_of_the_root_is_known_and_a_remembered_empty_folder_is_a_problem() {
        let local = scratch("source");
        let file = settings_file_in(&local);
        let data = local.join("data");
        write_setting(&file, &data).unwrap();
        let from_setting = resolve_with_source_from(None::<&str>, Some(&file)).unwrap();
        assert_eq!(from_setting.root, data);
        assert!(!from_setting.from_env);
        let from_env = resolve_with_source_from(Some(local.join("env")), Some(&file)).unwrap();
        assert!(from_env.from_env);
        assert!(resolve_with_source_from(None::<&str>, None).is_none());

        // The remembered folder is not there, or has no database: a problem.
        let problem = remembered_root_problem(&data).unwrap();
        assert_eq!(
            problem,
            format!(
                "Le dossier de données « {} » est introuvable.",
                data.display()
            )
        );
        fs::create_dir_all(&data).unwrap();
        assert!(remembered_root_problem(&data).is_some(), "empty folder");
        fs::create_dir_all(data.join("db")).unwrap();
        fs::write(data.join("db").join("modlab.db"), b"x").unwrap();
        assert!(remembered_root_problem(&data).is_none());
        let _ = fs::remove_dir_all(local);
    }

    #[test]
    fn a_relative_value_is_made_absolute() {
        let from_env = resolve_data_root_from(Some("data"), None).unwrap();
        assert!(from_env.is_absolute(), "{from_env:?}");
        assert!(from_env.ends_with("data"));
        let local = scratch("relative");
        let file = settings_file_in(&local);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, r#"{"dataRoot": "rel/dir"}"#).unwrap();
        assert!(read_setting(&file).unwrap().is_absolute());
        let stored = write_setting(&file, Path::new("other/dir")).unwrap();
        assert!(stored.is_absolute());
        assert!(read_setting(&file).unwrap().is_absolute());
        let _ = fs::remove_dir_all(local);
    }

    #[test]
    fn existing_data_is_proposed_before_any_disk() {
        let old = scratch("legacy-with-db");
        fs::create_dir_all(old.join("db")).unwrap();
        fs::write(old.join("db").join("modlab.db"), b"x").unwrap();
        let empty = scratch("legacy-empty");
        let drives = [Drive {
            root: PathBuf::from(r"D:\"),
            free_bytes: 10,
        }];
        let proposal = propose(&[empty.clone(), old.clone()], &drives).unwrap();
        assert_eq!(proposal.path, old);
        assert!(proposal.existing_data);
        // A flat database counts too.
        let flat = scratch("legacy-flat");
        fs::write(flat.join("modlab.db"), b"x").unwrap();
        assert_eq!(
            propose(std::slice::from_ref(&flat), &drives).unwrap().path,
            flat
        );
        for dir in [old, empty, flat] {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn with_no_data_the_disk_with_the_most_room_is_proposed() {
        let empty = scratch("no-data");
        let drive = |root: &str, free_bytes| Drive {
            root: PathBuf::from(root),
            free_bytes,
        };
        let drives = [drive(r"C:\", 50), drive(r"E:\", 900), drive(r"D:\", 300)];
        let proposal = propose(std::slice::from_ref(&empty), &drives).unwrap();
        assert_eq!(proposal.path, PathBuf::from(r"E:\").join("ModLab"));
        assert!(!proposal.existing_data);
        assert!(propose(std::slice::from_ref(&empty), &[]).is_none());
        let _ = fs::remove_dir_all(empty);
    }

    #[test]
    fn legacy_candidates_are_the_old_real_folder_and_the_sandbox_under_the_launch_dir() {
        let launch = PathBuf::from(r"C:\somewhere");
        let found = legacy_candidates(&launch);
        assert_eq!(found[0], PathBuf::from(r"F:\ModLab"));
        assert_eq!(found[1], launch.join(".modlab-dev"));
    }

    #[test]
    fn folder_size_adds_up_the_files() {
        let dir = scratch("size");
        fs::create_dir_all(dir.join("a")).unwrap();
        fs::write(dir.join("a").join("one"), vec![0u8; 10]).unwrap();
        fs::write(dir.join("two"), vec![0u8; 5]).unwrap();
        assert_eq!(folder_size(&dir), 15);
        assert_eq!(folder_size(&dir.join("absent")), 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn open_at_creates_the_nested_database_and_reopens_a_flat_one() {
        let root = scratch("open");
        let core = open_at(&root).unwrap();
        drop(core);
        assert!(root.join("db").join("modlab.db").is_file());

        let flat_root = scratch("flat");
        fs::write(flat_root.join("modlab.db"), b"").unwrap();
        // An empty file is not a database; open_at must still *choose* it
        // rather than create a second one beside it. Opening may fail.
        let chosen_flat = flat_root.join("modlab.db").is_file()
            && !flat_root.join("db").join("modlab.db").is_file();
        assert!(chosen_flat);
        let _ = open_at(&flat_root);
        assert!(
            !flat_root.join("db").join("modlab.db").is_file(),
            "a pre-existing flat database stays the one that is opened"
        );
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(flat_root);
    }
}
