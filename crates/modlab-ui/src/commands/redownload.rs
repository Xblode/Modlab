//! « Retélécharger » (first column of the Mods table).
//!
//! A thin wrapper around `modlab_core::redownload`: the Core brings the archive
//! back from the internal trash when it is still there, or says what the
//! person has to do. This file adds the mod's busy claim, the thread, and the
//! one thing only the host knows: the link to open, built from the page and the
//! file id the first download recorded (`source_page::version_page`).
//!
//! ModLab never downloads from the source: when the file is not in the trash,
//! the answer is a page for the interface to open in a NEW tab of the embedded
//! browser, where the person clicks « Download » themselves. The file that
//! arrives is recognised by the usual download checks and attached to the line
//! they already have.

use crate::source_page::{self, VersionPage};
use crate::{entries_dto, off_ui, AppState, ModRowDto};
use modlab_core::redownload::{self, Redownload};
use serde::Serialize;
use tauri::{AppHandle, Manager};

/// What the click did. `kind`:
/// - `restored`: the archive is back (from the trash, or its file was found
///   again); `entries` are the refreshed rows.
/// - `already_there`: nothing to get.
/// - `open_page`: open `url` in a new tab; `exact` says whether it aims at the
///   exact file (the files tab with its id) or only at the page of the mod.
/// - `unknown_link`: no page is known for this line.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RedownloadDto {
    pub kind: &'static str,
    pub url: Option<String>,
    pub exact: bool,
    /// The sentence the interface shows.
    pub message: String,
    pub entries: Vec<ModRowDto>,
}

#[tauri::command]
pub(crate) async fn redownload_mod(
    app: AppHandle,
    mod_id: i64,
    loadout_id: i64,
) -> Result<RedownloadDto, String> {
    off_ui(move || {
        let state = app.state::<AppState>();
        run_redownload(&state, mod_id, loadout_id)
    })
    .await
}

/// The body of `redownload_mod`, without the Tauri wrapper.
pub(crate) fn run_redownload(
    state: &AppState,
    mod_id: i64,
    loadout_id: i64,
) -> Result<RedownloadDto, String> {
    let _busy = state.claim_mod(mod_id)?;
    let core = state.core.lock().map_err(|e| e.to_string())?;
    let outcome = redownload::prepare(&core, &state.data_root, loadout_id, mod_id)
        .map_err(|e| e.to_string())?;
    let entries = entries_dto(&core, loadout_id)?;
    let say = |kind, message: String| RedownloadDto {
        kind,
        url: None,
        exact: false,
        message,
        entries: entries.clone(),
    };
    Ok(match outcome {
        Redownload::AlreadyThere => say("already_there", "L'archive est déjà là.".to_string()),
        Redownload::Restored {
            from_trash: true, ..
        } => say(
            "restored",
            "L'archive est revenue de la corbeille de ModLab : rien n'a été téléchargé."
                .to_string(),
        ),
        Redownload::Restored { .. } => say(
            "restored",
            "Le fichier de l'archive est de nouveau là.".to_string(),
        ),
        Redownload::Fetch(source) => {
            match source_page::version_page(source.page_url.as_deref(), source.file_id.as_deref()) {
                Some(page) => {
                    let exact = matches!(page, VersionPage::Exact(_));
                    let message = if exact {
                        format!(
                            "Clique sur « Download » pour « {} » : ModLab reconnaîtra le fichier et le remettra sur la ligne.",
                            source.mod_name
                        )
                    } else {
                        format!(
                            "Choisis le fichier « {} » sur la page du mod, puis clique sur « Download » : ModLab le reconnaîtra et le remettra sur la ligne.",
                            source.file_name
                        )
                    };
                    RedownloadDto {
                        kind: "open_page",
                        url: Some(page.url().to_string()),
                        exact,
                        message,
                        entries: entries.clone(),
                    }
                }
                None => say(
                    "unknown_link",
                    format!(
                        "Lien inconnu : ModLab ne sait pas où retrouver « {} ». Télécharge « {} » toi-même depuis sa page : il sera reconnu.",
                        source.mod_name, source.file_name
                    ),
                ),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use modlab_core::download::{attach_to_loadout, capture_unmerged_with_origin};
    use modlab_core::{download, install, loadout, Core};
    use std::collections::HashSet;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicBool;
    use std::sync::Mutex;

    fn state(data: &Path) -> AppState {
        AppState {
            core: Mutex::new(Core::open_in_memory().unwrap()),
            data_root: data.to_path_buf(),
            game_running: AtomicBool::new(false),
            session_stop: AtomicBool::new(false),
            minecraft_pid: Mutex::new(None),
            active_session_loadout: Mutex::new(None),
            active_game: Mutex::new(None),
            active_loadout: Mutex::new(None),
            in_flight: Mutex::new(Vec::new()),
            browser_page: Mutex::new(None),
            pending_origins: Mutex::new(Vec::new()),
            last_session: Mutex::new(None),
            busy_mods: Mutex::new(HashSet::new()),
            msa_pending: Mutex::new(None),
        }
    }

    /// A Skyrim line, installed, whose archive was freed, then uninstalled:
    /// what a click on « Retélécharger » starts from.
    fn freed_line(
        state: &AppState,
        page: Option<&str>,
        file_id: Option<&str>,
    ) -> (i64, i64, PathBuf) {
        let core = state.core.lock().unwrap();
        let lo = loadout::create(&core, "skyrimse", "Main").unwrap().id;
        let path = state
            .data_root
            .join("downloads")
            .join("lux-1-0-1700000000.rar");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"archive bytes").unwrap();
        let origin = download::DownloadOrigin {
            source_host: "nexus".to_string(),
            page_url: page.map(str::to_string),
            file_id: file_id.map(str::to_string),
        };
        let id = capture_unmerged_with_origin(
            &core,
            "https://x.test/a",
            "lux-1-0-1700000000.rar",
            &path,
            None,
            Some(&origin),
        )
        .unwrap()
        .id();
        let mod_id = attach_to_loadout(&core, id, lo, None).unwrap();
        let dir = install::mod_dir(&state.data_root, mod_id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.txt"), b"x").unwrap();
        download::mark_installed(&core, mod_id, &dir).unwrap();
        let archive = modlab_core::archives::for_mod(&core, mod_id)
            .unwrap()
            .unwrap()
            .id;
        let report =
            modlab_core::free_space::free(&core, &state.data_root, crate::registry(), &[archive])
                .unwrap();
        assert_eq!(report.freed.len(), 1);
        modlab_core::mod_lifecycle::uninstall(
            &core,
            crate::registry(),
            &state.data_root,
            lo,
            mod_id,
        )
        .unwrap();
        (lo, mod_id, path)
    }

    const PAGE: &str = "https://www.nexusmods.com/skyrimspecialedition/mods/1";

    #[test]
    fn the_archive_still_in_the_trash_comes_back_without_opening_any_page() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        let (lo, mod_id, path) = freed_line(&state, Some(PAGE), Some("99"));

        let dto = run_redownload(&state, mod_id, lo).unwrap();

        assert_eq!(dto.kind, "restored");
        assert!(dto.url.is_none());
        assert!(path.is_file());
        assert_eq!(dto.entries[0].archive_problem, None);
    }

    #[test]
    fn once_the_trash_is_emptied_the_exact_file_page_is_opened() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        let (lo, mod_id, path) = freed_line(&state, Some(PAGE), Some("99"));
        let core = state.core.lock().unwrap();
        let trashed = modlab_core::archives::for_mod(&core, mod_id)
            .unwrap()
            .unwrap()
            .trashed_to
            .unwrap();
        fs::remove_file(trashed).unwrap();
        drop(core);

        let dto = run_redownload(&state, mod_id, lo).unwrap();

        assert_eq!(dto.kind, "open_page");
        assert!(dto.exact);
        assert_eq!(
            dto.url.as_deref(),
            Some(&*format!("{PAGE}?tab=files&file_id=99"))
        );
        assert!(!path.exists());
        assert_eq!(dto.entries[0].archive_problem.as_deref(), Some("trashed"));
    }

    fn empty_the_trash_of(state: &AppState, mod_id: i64) {
        let core = state.core.lock().unwrap();
        let trashed = modlab_core::archives::for_mod(&core, mod_id)
            .unwrap()
            .unwrap()
            .trashed_to
            .unwrap();
        fs::remove_file(trashed).unwrap();
    }

    #[test]
    fn without_a_file_id_the_page_of_the_mod_is_opened() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        let (lo, mod_id, _) = freed_line(&state, Some(PAGE), None);
        empty_the_trash_of(&state, mod_id);

        let dto = run_redownload(&state, mod_id, lo).unwrap();

        assert_eq!(dto.kind, "open_page");
        assert!(!dto.exact);
        assert_eq!(dto.url.as_deref(), Some(PAGE));
    }

    #[test]
    fn without_any_page_the_link_is_unknown() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        let (lo, mod_id, _) = freed_line(&state, None, None);
        empty_the_trash_of(&state, mod_id);

        let dto = run_redownload(&state, mod_id, lo).unwrap();

        assert_eq!(dto.kind, "unknown_link");
        assert!(dto.url.is_none());
        assert!(dto.message.contains("Lien inconnu"));
    }

    #[test]
    fn a_mod_operation_on_the_same_line_refuses() {
        let data = tempfile::tempdir().unwrap();
        let state = state(data.path());
        let (lo, mod_id, path) = freed_line(&state, Some(PAGE), None);
        let _busy = state.claim_mod(mod_id).unwrap();

        assert!(run_redownload(&state, mod_id, lo).is_err());
        assert!(!path.exists(), "nothing moved");
    }
}
