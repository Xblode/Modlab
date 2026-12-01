//! The dashboard's « Graphismes » quick action: read and write the game's
//! graphics settings through the `GameAdapter` contract (Skyrim's
//! `SkyrimPrefs.ini` today). The settings travel as the Core's generic map
//! (`GraphicsSettings`, camelCase keys, `null` = not set / leave as is): there
//! is no DTO of ModLab's own.
//!
//! The Core's lock is held only to resolve the file's path; the file access
//! happens after it is released.

use crate::AppState;
use modlab_core::game_adapter::{GameAdapter, GraphicsContext, GraphicsSettings, NO_GRAPHICS};
use modlab_core::game_paths::resolve_slot;
use modlab_core::session::Session;
use modlab_core::Core;
use modlab_game_skyrim::SkyrimAdapter;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tauri::State;

/// The adapter's settings file, resolved (override first) under the lock,
/// which is released on return.
fn settings_file(core: &Mutex<Core>, adapter: &dyn GameAdapter) -> Result<Option<PathBuf>, String> {
    let Some(slot) = adapter.prefs_file_slot() else {
        return Ok(None);
    };
    let core = core.lock().map_err(|e| e.to_string())?;
    Ok(resolve_slot(&core, adapter, slot))
}

/// Read the game's graphics settings. A game with none: « non pris en charge ».
pub(crate) fn read_settings(
    core: &Mutex<Core>,
    data_root: &Path,
    adapter: &dyn GameAdapter,
) -> Result<GraphicsSettings, String> {
    let file = settings_file(core, adapter)?;
    let ctx = GraphicsContext {
        file: file.as_deref(),
        data_root,
    };
    adapter
        .read_graphics(&ctx)?
        .ok_or_else(|| NO_GRAPHICS.to_string())
}

/// Write the given keys. Refused while a session of that game runs: the game
/// rewrites its own file when it quits and would undo the change.
pub(crate) fn write_settings(
    core: &Mutex<Core>,
    session: &Session,
    data_root: &Path,
    adapter: &dyn GameAdapter,
    settings: &GraphicsSettings,
) -> Result<GraphicsSettings, String> {
    session.refuse_if_game_running(
        adapter.id(),
        "les réglages graphiques seront modifiables après.",
    )?;
    let file = settings_file(core, adapter)?;
    let ctx = GraphicsContext {
        file: file.as_deref(),
        data_root,
    };
    adapter.write_graphics(&ctx, settings)
}

/// The dashboard's "Graphismes" quick action, read side (Lecture tier). A
/// `null` value means the file does not set that key yet — the dialog shows
/// the game's own default then, not a blank field.
#[tauri::command]
pub(crate) fn skyrim_graphics_settings(state: State<AppState>) -> Result<GraphicsSettings, String> {
    read_settings(&state.core, &state.data_root, &SkyrimAdapter)
}

/// Mutation réversible tier: only the keys the dialog exposes change, every
/// other line of the file is kept, the previous file is first set aside under
/// the data root (`backup/prefs/`), and the write is atomic (temporary file,
/// then rename). Refused during a Skyrim session.
#[tauri::command]
pub(crate) fn set_skyrim_graphics_settings(
    state: State<AppState>,
    settings: GraphicsSettings,
) -> Result<GraphicsSettings, String> {
    write_settings(
        &state.core,
        &state.session,
        &state.data_root,
        &SkyrimAdapter,
        &settings,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use modlab_game_minecraft::MinecraftAdapter;
    use serde_json::json;

    /// A core whose Skyrim prefs file is overridden to a file in a temporary
    /// folder: the real `SkyrimPrefs.ini` is never reached.
    fn world(dir: &Path) -> (Mutex<Core>, PathBuf) {
        let core = Core::open_in_memory().unwrap();
        let ini = dir.join("SkyrimPrefs.ini");
        std::fs::write(&ini, "[Display]\r\niSize W=1920\r\n").unwrap();
        core.set_game_path_override("skyrimse", "prefs_ini", &ini.to_string_lossy())
            .unwrap();
        (Mutex::new(core), ini)
    }

    fn width(w: u32) -> GraphicsSettings {
        [("width".to_string(), json!(w))].into_iter().collect()
    }

    #[test]
    fn skyrim_reads_and_writes_through_the_contract() {
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let (core, ini) = world(dir.path());
        let session = Session::new();

        assert_eq!(
            read_settings(&core, data.path(), &SkyrimAdapter).unwrap()["width"],
            json!(1920)
        );
        let after =
            write_settings(&core, &session, data.path(), &SkyrimAdapter, &width(2560)).unwrap();
        assert_eq!(after["width"], json!(2560));
        assert!(std::fs::read_to_string(&ini)
            .unwrap()
            .contains("iSize W=2560"));
    }

    #[test]
    fn a_write_during_a_skyrim_game_is_refused_and_touches_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let (core, ini) = world(dir.path());
        let session = Session::new();
        let guard = session.begin("skyrimse", 1, 1).unwrap();

        let err =
            write_settings(&core, &session, data.path(), &SkyrimAdapter, &width(2560)).unwrap_err();
        assert_eq!(
            err,
            "Une partie est en cours : les réglages graphiques seront modifiables après."
        );
        assert_eq!(
            std::fs::read_to_string(&ini).unwrap(),
            "[Display]\r\niSize W=1920\r\n"
        );
        assert!(!data.path().join("backup").exists(), "no backup either");
        // Reading stays allowed.
        assert!(read_settings(&core, data.path(), &SkyrimAdapter).is_ok());

        drop(guard);
        assert!(write_settings(&core, &session, data.path(), &SkyrimAdapter, &width(2560)).is_ok());
    }

    #[test]
    fn a_game_of_another_kind_does_not_block_the_write() {
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let (core, _) = world(dir.path());
        let session = Session::new();
        let _guard = session.begin("minecraft", 1, 1).unwrap();
        assert!(write_settings(&core, &session, data.path(), &SkyrimAdapter, &width(2560)).is_ok());
    }

    #[test]
    fn minecraft_graphics_are_not_supported() {
        let data = tempfile::tempdir().unwrap();
        let core = Mutex::new(Core::open_in_memory().unwrap());
        let session = Session::new();
        assert_eq!(
            read_settings(&core, data.path(), &MinecraftAdapter).unwrap_err(),
            NO_GRAPHICS
        );
        assert_eq!(
            write_settings(&core, &session, data.path(), &MinecraftAdapter, &width(1)).unwrap_err(),
            NO_GRAPHICS
        );
    }

    #[test]
    fn the_core_lock_is_free_during_the_file_access() {
        let dir = tempfile::tempdir().unwrap();
        let (core, _) = world(dir.path());
        // `settings_file` returns an owned path: the guard is gone.
        let file = settings_file(&core, &SkyrimAdapter).unwrap();
        assert!(file.is_some());
        assert!(core.try_lock().is_ok());
    }
}
