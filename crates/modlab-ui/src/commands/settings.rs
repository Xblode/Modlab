#[allow(unused_imports)]
use crate::*;
#[allow(unused_imports)]
use modlab_ai::{diagnose, llm_phrase, rules_answer, LoadoutFacts, ModFact};
#[allow(unused_imports)]
use modlab_core::game_adapter::{fuse_path, GameAdapter, PathKind};
#[allow(unused_imports)]
use modlab_core::{conflicts, download, loadout, transaction, Core};
#[allow(unused_imports)]
use modlab_game_minecraft::MinecraftAdapter;
#[allow(unused_imports)]
use modlab_game_skyrim::fomod;
#[allow(unused_imports)]
use modlab_game_skyrim::installer::ArchiveShape;
#[allow(unused_imports)]
use modlab_game_skyrim::plugins;
#[allow(unused_imports)]
use modlab_game_skyrim::vanilla;
#[allow(unused_imports)]
use modlab_game_skyrim::SkyrimAdapter;
#[allow(unused_imports)]
use serde::Serialize;
#[allow(unused_imports)]
use std::path::{Component, Path, PathBuf};
#[allow(unused_imports)]
use std::sync::atomic::{AtomicBool, Ordering};
#[allow(unused_imports)]
use std::sync::Mutex;
#[allow(unused_imports)]
#[cfg(windows)]
use std::time::{Duration, SystemTime};
#[allow(unused_imports)]
use tauri::{Emitter, Manager, State};

use modlab_core::download_dirs::{self, DownloadsDirSetting};

/// Read-only (Lecture tier, §7.2): what Réglages → Général shows.
#[tauri::command]
pub(crate) fn downloads_dir_setting(state: State<AppState>) -> Result<DownloadsDirSetting, String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    download_dirs::downloads_dir_setting(&core, &state.data_root).map_err(|e| e.to_string())
}

/// Point the downloads folder at a location the human chose — Mutation
/// réversible tier (§7.2): nothing already on disk moves, this only changes
/// where the *next* capture lands, and clearing it undoes it instantly.
#[tauri::command]
pub(crate) fn set_downloads_dir_override(
    state: State<AppState>,
    path: String,
) -> Result<DownloadsDirSetting, String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    let path = modlab_core::game_paths::clean_path(&path).map_err(|e| e.to_string())?;
    crate::ipc_paths::validate_chosen_folder(std::path::Path::new(path))?;
    download_dirs::set_downloads_dir(&core, path).map_err(|e| e.to_string())?;
    download_dirs::downloads_dir_setting(&core, &state.data_root).map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn clear_downloads_dir_override(
    state: State<AppState>,
) -> Result<DownloadsDirSetting, String> {
    let core = state.core.lock().map_err(|e| e.to_string())?;
    download_dirs::clear_downloads_dir(&core).map_err(|e| e.to_string())?;
    download_dirs::downloads_dir_setting(&core, &state.data_root).map_err(|e| e.to_string())
}
