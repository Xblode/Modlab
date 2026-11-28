//! Where downloads land: the shared downloads root a human may force from
//! Réglages → Général, and the per-game sub-folder under it.
//!
//! The forced root is stored in the same table as the game path overrides,
//! under a pseudo game id that no adapter uses.

use std::path::{Path, PathBuf};

use crate::transaction::Transaction;
use crate::{Core, Result};

/// Not a real game id: the key the downloads-root override is filed under
/// in the `game_path_override` table (generic `(game_id, slot_id) -> path`,
/// reused rather than duplicated for one more setting).
pub const SETTINGS_SCOPE: &str = "_app";
pub const DOWNLOADS_DIR_SLOT: &str = "downloads_dir";

/// Where captures land absent any override.
#[must_use]
pub fn default_downloads_root(data_root: &Path) -> PathBuf {
    data_root.join("downloads")
}

/// The downloads root a human chose from Réglages, or the default.
pub fn resolve_downloads_root(core: &Core, data_root: &Path) -> PathBuf {
    core.game_path_override(SETTINGS_SCOPE, DOWNLOADS_DIR_SLOT)
        .ok()
        .flatten()
        .map(PathBuf::from)
        .unwrap_or_else(|| default_downloads_root(data_root))
}

/// Where one game's downloads go: `<root>/<game id>`, or `_non-classes`
/// when there is no game.
///
/// Absolute, with native separators, both non-negotiable: WebView2 refuses a
/// relative destination outright and is unhappy with the mixed `C:/a\b` form
/// that comes out of joining onto a forward-slash root. `resolve_data_root`
/// can legitimately return a relative `.modlab-dev`, so this cannot assume
/// it was handed an absolute path.
#[must_use]
pub fn downloads_dir(root: &Path, game_id: Option<&str>) -> PathBuf {
    let sub = game_id
        .filter(|game| !game.is_empty())
        .unwrap_or("_non-classes");
    absolute_native(&root.join(sub))
}

/// `path` made absolute against the current directory, with the separators
/// of the platform.
#[must_use]
pub fn absolute_native(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    native_separators(absolute)
}

#[cfg(windows)]
fn native_separators(path: PathBuf) -> PathBuf {
    PathBuf::from(path.to_string_lossy().replace('/', "\\"))
}

#[cfg(not(windows))]
fn native_separators(path: PathBuf) -> PathBuf {
    path
}

/// What Réglages → Général shows.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadsDirSetting {
    /// `<data root>/downloads`: where captures land absent any override.
    pub default_path: String,
    /// A human-set override, if any.
    pub override_path: Option<String>,
    /// `override_path` if set, `default_path` otherwise: the one value a
    /// client displays.
    pub effective: String,
}

pub fn downloads_dir_setting(core: &Core, data_root: &Path) -> Result<DownloadsDirSetting> {
    let default_path = default_downloads_root(data_root).display().to_string();
    let override_path = core.game_path_override(SETTINGS_SCOPE, DOWNLOADS_DIR_SLOT)?;
    let effective = override_path
        .clone()
        .unwrap_or_else(|| default_path.clone());
    Ok(DownloadsDirSetting {
        default_path,
        override_path,
        effective,
    })
}

/// Point downloads at a folder a human chose and journal it. Nothing
/// already on disk moves: only the next capture lands there. The path was
/// already checked by the host (`ipc_paths`).
pub fn set_downloads_dir(core: &Core, path: &str) -> Result<()> {
    let path = crate::game_paths::clean_path(path)?;
    core.set_game_path_override(SETTINGS_SCOPE, DOWNLOADS_DIR_SLOT, path)?;
    let mut tx = Transaction::new(core, "downloads.path");
    tx.step(format!("dossier de téléchargement : {path}"));
    tx.commit()?;
    Ok(())
}

pub fn clear_downloads_dir(core: &Core) -> Result<()> {
    core.clear_game_path_override(SETTINGS_SCOPE, DOWNLOADS_DIR_SLOT)?;
    let mut tx = Transaction::new(core, "downloads.path");
    tx.step("dossier de téléchargement rétabli");
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_forced_root_wins_and_clearing_goes_back_to_the_default() {
        let core = Core::open_in_memory().unwrap();
        let data = Path::new("/data");
        assert_eq!(resolve_downloads_root(&core, data), data.join("downloads"));
        let before = core.event_count().unwrap();

        set_downloads_dir(&core, " /elsewhere ").unwrap();

        assert_eq!(
            resolve_downloads_root(&core, data),
            PathBuf::from("/elsewhere")
        );
        let setting = downloads_dir_setting(&core, data).unwrap();
        assert_eq!(setting.override_path.as_deref(), Some("/elsewhere"));
        assert_eq!(setting.effective, "/elsewhere");
        let json = serde_json::to_value(&setting).unwrap();
        assert!(json["defaultPath"].is_string() && json["overridePath"].is_string());

        clear_downloads_dir(&core).unwrap();
        assert_eq!(core.event_count().unwrap(), before + 2);
        assert_eq!(resolve_downloads_root(&core, data), data.join("downloads"));
        assert!(set_downloads_dir(&core, "  ").is_err());
    }

    #[test]
    fn a_game_gets_its_own_sub_folder_and_no_game_gets_the_catch_all() {
        let root = std::env::temp_dir();
        assert!(downloads_dir(&root, Some("skyrimse")).ends_with("skyrimse"));
        assert!(downloads_dir(&root, Some("")).ends_with("_non-classes"));
        assert!(downloads_dir(&root, None).ends_with("_non-classes"));
        assert!(downloads_dir(Path::new("rel"), None).is_absolute());
    }
}
