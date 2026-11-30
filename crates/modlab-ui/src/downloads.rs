//! Download capture for the embedded browser.
//!
//! The rule this module exists to enforce: ModLab never *initiates* a
//! download. It observes the ones the human started by clicking a link in the
//! browser tab — with their own session — and gives them a place to land plus
//! a row in the Core. Nothing here scripts, scrapes or batches anything, per
//! `CLAUDE.md`'s standing Nexus constraint.
//!
//! Captured files land in `<data root>/downloads/`, never in the OS Downloads
//! folder: the point of the feature is that a file is tracked from the moment
//! the human's click starts it, and a file in a shared folder with everything
//! else is not.

use modlab_core::archives::{self, TrashOutcome, Verdict};
use modlab_core::{download, Core};
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Emitter, Manager, Webview};

use crate::AppState;

/// How far a finish hook is allowed to go when nothing is still in flight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FinishMode {
    /// Tauri's `DownloadEvent::Finished`: file an unfiled capture when needed.
    Full,
    /// WebView2 `StateChanged` backup: only promote a row that is still
    /// `downloading`. Skips capture so a second finish cannot duplicate.
    TrackedOnly,
}

/// What [`finalize_by_id`] did — the shell uses this when progress hit 100 %
/// but `download://captured` never arrived.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum FinalizeOutcome {
    /// Mod promoted (or was already archived); `download://captured` emitted.
    Completed,
    /// Still `downloading` and the file is not on disk yet.
    NotReady,
    /// Unknown id, or the row is no longer downloading and needs no event.
    AlreadyDone,
    /// File missing after the shell asked to give up; row abandoned + failed event.
    Abandoned,
}

// The downloads root and per-game folder live in the Core (`download_dirs`);
// re-exported so the capture code keeps its paths.
pub use modlab_core::download_dirs::{
    default_downloads_root, downloads_dir, resolve_downloads_root, DOWNLOADS_DIR_SLOT,
    SETTINGS_SCOPE,
};

/// Emitted the moment a transfer is filed into a loadout, before the file
/// has arrived. The Mods table listens and refreshes.
#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DownloadStarted {
    pub download_id: i64,
    pub mod_id: i64,
    pub loadout_id: i64,
    pub file_name: String,
    pub display_name: String,
    /// Mod / listing page the browser was on when the click started — the
    /// shell restores it so the human is not left on a CDN blank.
    pub page_url: Option<String>,
}

/// Emitted when a transfer fails or is cancelled. The in-progress mod row,
/// if one was filed, has already been hidden.
#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DownloadFailed {
    pub file_name: String,
    pub loadout_id: Option<i64>,
    /// French sentence the shell can show; empty when the browser cancelled.
    pub message: String,
}

/// Emitted the moment a capture lands, so the shell can put the mod in the
/// table without waiting for anything. Carries the Core's own row id — the
/// download exists in the Core whether or not the UI was listening.
///
/// `already_filed` means `begin` already put a row in the loadout and
/// `complete` just promoted it. The shell refreshes; it must not attach again.
#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CapturedDownload {
    pub download_id: i64,
    pub file_name: String,
    pub url: String,
    pub path: String,
    pub already_filed: bool,
    pub loadout_id: Option<i64>,
    pub display_name: String,
    /// Set when `begin` already filed a mod — shell can flip État to Archive
    /// without waiting for a full snapshot.
    pub mod_id: Option<i64>,
}

/// Emitted once the content hash of a finished download is known and any
/// duplicate has been dealt with, so the Mods table can leave « Vérification ».
/// `outcome` is `registered` (first file with this content), `merged` (an
/// identical archive was already on file: this copy went to the internal
/// trash and the mod now uses that archive), `replaced` (the known archive had
/// lost its file and this one took its place) or `unverified` (no hash; the
/// row is usable).
#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DownloadVerified {
    pub download_id: i64,
    pub mod_id: i64,
    pub loadout_id: Option<i64>,
    pub file_name: String,
    pub outcome: String,
    /// The archive file the mod uses now.
    pub path: String,
    /// Set when this transfer's line was a second line for a mod the instance
    /// already had: the line was hidden (recoverable) and the existing one is
    /// untouched. The sentence the shell shows.
    pub message: Option<String>,
}

/// Page and host captured when a transfer starts. The finish event uses
/// this when the download was not filed into a loadout at the start.
#[derive(Clone)]
pub struct PendingOrigin {
    pub file_url: String,
    pub source_host: String,
    pub page_url: Option<String>,
    /// The id of the exact file, when the page the browser was on carried it.
    pub file_id: Option<String>,
}

/// One transfer `begin` filed, remembered so the finish event can find it
/// even when the path string the browser reports doesn't match byte for byte.
#[derive(Clone)]
pub struct InFlight {
    pub download_id: i64,
    pub loadout_id: i64,
    pub file_name: String,
    pub url: String,
    pub path: PathBuf,
    /// Full size WebView2 announced (Content-Length), once known. A file
    /// shorter than this is a transfer still running or cut short, never done.
    pub expected_size: Option<u64>,
}

/// Pick the name the file gets on disk, avoiding collisions by suffixing
/// rather than overwriting — a re-download of the same mod must never
/// silently replace the archive an existing entry still points at.
fn unique_destination(dir: &Path, file_name: &str) -> PathBuf {
    let candidate = dir.join(file_name);
    if !candidate.exists() {
        return candidate;
    }
    let stem = Path::new(file_name)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| file_name.to_string());
    let ext = Path::new(file_name)
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy()))
        .unwrap_or_default();
    for n in 2..10_000 {
        let candidate = dir.join(format!("{stem} ({n}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(file_name)
}

/// Redirect the browser's own download into ModLab's downloads folder, and
/// when an instance is on screen file a `downloading` mod into it immediately.
///
/// `false`: the download is refused (a move of folders is running) and the
/// caller must cancel it; the shell is told why.
pub fn on_requested(webview: &Webview, url: &str, destination: &mut PathBuf) -> bool {
    let Some(state) = webview.try_state::<AppState>() else {
        return true;
    };
    if let Err(message) = state.refuse_if_moving() {
        let file_name = destination
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "telechargement".to_string());
        eprintln!("[dl] téléchargement refusé pendant un déplacement : {url}");
        let _ = webview.app_handle().emit(
            "download://failed",
            DownloadFailed {
                file_name,
                loadout_id: None,
                message,
            },
        );
        return false;
    }
    forget_cancelled(url);
    // Same URL already in flight (double DownloadStarting / redirect echo):
    // reuse that row and path — a second `begin` would leave a stuck twin.
    if let Some(existing) = peek_in_flight_by_url(&state, url) {
        *destination = existing.path;
        return true;
    }
    let Ok(core) = state.core.lock() else {
        return true;
    };
    let root = resolve_downloads_root(&core, &state.data_root);
    drop(core);
    let game_id = state.active_game.lock().ok().and_then(|g| g.clone());
    let loadout_id = state.active_loadout.lock().ok().and_then(|id| *id);
    let dir = downloads_dir(&root, game_id.as_deref());
    if std::fs::create_dir_all(&dir).is_err() {
        // Leave the browser's own destination alone rather than pointing it
        // at a folder that could not be created.
        return true;
    }
    let file_name = destination
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .or_else(|| {
            url.rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| "telechargement".to_string());

    *destination = unique_destination(&dir, &file_name);
    let final_name = destination
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or(file_name);
    // Same file name already downloading in this loadout: do not insert again,
    // but keep an in-flight handle so finish/progress can still find the row
    // when the CDN URL no longer matches the first begin.
    if let Some(loadout_id) = loadout_id {
        let Ok(core) = state.core.lock() else {
            return true;
        };
        if let Ok(Some((download_id, path))) =
            download::in_progress_named_in_loadout(&core, &final_name, loadout_id)
        {
            *destination = path.clone();
            drop(core);
            remember_in_flight(
                &state,
                InFlight {
                    download_id,
                    loadout_id,
                    file_name: final_name,
                    url: url.to_string(),
                    path,
                    expected_size: None,
                },
            );
            return true;
        }
        drop(core);
    }
    let page = state
        .browser_page
        .lock()
        .ok()
        .and_then(|guard| guard.clone());
    let parsed = crate::source_page::capture_origin(page.as_deref(), url);
    let origin = download::DownloadOrigin {
        source_host: parsed.source_host.to_string(),
        page_url: parsed.page_url.clone(),
        file_id: parsed.file_id.clone(),
    };
    remember_pending(
        &state,
        PendingOrigin {
            file_url: url.to_string(),
            source_host: origin.source_host.clone(),
            page_url: origin.page_url.clone(),
            file_id: origin.file_id.clone(),
        },
    );
    let Some(loadout_id) = loadout_id else {
        // No instance on screen: the file still lands in the downloads
        // folder, and `on_finished` files an unfiled capture as before.
        // The page snapshot stays in `pending_origins` until then.
        return true;
    };
    let started = {
        let Ok(core) = state.core.lock() else {
            return true;
        };
        download::begin_with_origin(&core, url, &final_name, destination, loadout_id, &origin)
    };
    match started {
        Ok(started) => {
            remember_in_flight(
                &state,
                InFlight {
                    download_id: started.download_id,
                    loadout_id: started.loadout_id,
                    file_name: started.file_name.clone(),
                    url: url.to_string(),
                    path: destination.clone(),
                    expected_size: None,
                },
            );
            let _ = webview.app_handle().emit(
                "download://started",
                DownloadStarted {
                    download_id: started.download_id,
                    mod_id: started.mod_id,
                    loadout_id: started.loadout_id,
                    file_name: started.file_name,
                    display_name: started.name,
                    page_url: origin.page_url.clone(),
                },
            );
        }
        Err(e) => {
            // The browser download still proceeds. `on_finished` will file
            // an unfiled capture, which the shell attaches the old way.
            eprintln!("[dl] pas de ligne au démarrage de {url} : {e}");
        }
    }
    true
}

/// Emitted when a download the human clicked was cancelled before any byte
/// arrived because the library already holds that file. The placeholder row
/// `download://started` announced is gone; the shell forgets the transfer and
/// says `message`.
#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DownloadSkipped {
    pub download_id: i64,
    /// The line created in this instance on the existing archive, for `reused`.
    pub mod_id: Option<i64>,
    pub loadout_id: i64,
    pub file_name: String,
    /// `already_in_instance` (nothing added) or `reused` (a line was added).
    pub kind: String,
    /// French sentence for the shell.
    pub message: String,
}

/// URLs whose transfer this module cancelled, with the moment. WebView2 may
/// still report such a transfer as ended; that report must not turn into a
/// « téléchargement interrompu » toast or abandon an unrelated row.
static CANCELLED_URLS: std::sync::Mutex<Vec<(String, std::time::Instant)>> =
    std::sync::Mutex::new(Vec::new());

/// How long a cancelled URL is remembered.
const CANCELLED_MEMORY: std::time::Duration = std::time::Duration::from_secs(30);

fn remember_cancelled(url: &str) {
    if let Ok(mut guard) = CANCELLED_URLS.lock() {
        guard.retain(|(_, at)| at.elapsed() < CANCELLED_MEMORY);
        guard.push((url.to_string(), std::time::Instant::now()));
    }
}

/// A new transfer of this URL is starting: the old cancellation is over.
fn forget_cancelled(url: &str) {
    if let Ok(mut guard) = CANCELLED_URLS.lock() {
        guard.retain(|(known, _)| !urls_match(known, url));
    }
}

/// True (once) when the end report is that of a transfer this module cancelled.
fn consume_cancelled(url: &str) -> bool {
    let Ok(mut guard) = CANCELLED_URLS.lock() else {
        return false;
    };
    guard.retain(|(_, at)| at.elapsed() < CANCELLED_MEMORY);
    match guard.iter().position(|(known, _)| urls_match(known, url)) {
        Some(idx) => {
            guard.remove(idx);
            true
        }
        None => false,
    }
}

/// WebView2 has announced the transfer (`DownloadStarting`, after `on_requested`
/// filed its row): the size is known now. Ask the Core whether the library
/// already holds this file (same name without ` (n)`, same size). If so, the
/// Core adds the line this instance lacks, the placeholder row is dropped, and
/// `true` tells the caller to cancel the transfer: nothing is downloaded, which
/// is the human's own click answered from what is already on disk. Without an
/// announced size, a reliable name, or a file at that size, or on any error,
/// the answer is `false` and the download goes on (the content hash after the
/// transfer is the safety net).
pub fn on_starting(app: &AppHandle, url: &str, announced: Option<u64>) -> bool {
    use modlab_core::archives::PreDownload;
    let Some(announced) = announced else {
        return false;
    };
    let Some(state) = app.try_state::<AppState>() else {
        return false;
    };
    let Some(item) = peek_in_flight_by_url(&state, url) else {
        return false;
    };
    // Read, not taken: if the download goes on after all, the finish hook
    // still finds its snapshot.
    let origin = state.pending_origins.lock().ok().and_then(|guard| {
        guard
            .iter()
            .find(|pending| urls_match(&pending.file_url, url))
            .map(|pending| download::DownloadOrigin {
                source_host: pending.source_host.clone(),
                page_url: pending.page_url.clone(),
                file_id: pending.file_id.clone(),
            })
    });
    let recognized = modlab_game_skyrim::tool_archive::recognize(&item.file_name, url);
    let (known, added) = {
        let Ok(core) = state.core.lock() else {
            return false;
        };
        let decision = match archives::decide_before_download(
            &core,
            item.loadout_id,
            &item.file_name,
            Some(announced),
        ) {
            Ok(decision) => decision,
            Err(e) => {
                eprintln!("[dl] décision avant téléchargement impossible : {e}");
                return false;
            }
        };
        let (known, added) = match decision {
            PreDownload::NoMatch => return false,
            PreDownload::AlreadyInInstance { known, mod_name } => (known, Err(mod_name)),
            PreDownload::Reuse(known) => {
                let added = download::reuse_known(
                    &core,
                    item.loadout_id,
                    &known,
                    url,
                    &item.file_name,
                    origin.as_ref(),
                    recognized
                        .as_ref()
                        .map(|tool| (tool.display_name, tool.version.as_deref())),
                );
                match added {
                    Ok(mod_id) => (known, Ok(mod_id)),
                    Err(e) => {
                        eprintln!("[dl] archive connue non réutilisée : {e}");
                        return false;
                    }
                }
            }
        };
        // The placeholder is dropped only once the answer is in place.
        match download::skip_started(&core, item.download_id, &known.file_name) {
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => {
                eprintln!("[dl] ligne de départ introuvable : le téléchargement continue");
                return false;
            }
        }
        (known, added)
    };
    let _ = take_in_flight_by_id(&state, item.download_id);
    let _ = take_pending(&state, url);
    remember_cancelled(url);
    eprintln!(
        "[dl] {} déjà connu ({}, {} octets) : transfert annulé, rien n'est téléchargé",
        item.file_name,
        known.path.display(),
        known.size
    );
    let shown = modlab_core::filename_meta::parse_file_name(&item.file_name).name;
    let (kind, mod_id, message) = match added {
        Ok(mod_id) => (
            "reused",
            Some(mod_id),
            format!("« {shown} » était déjà dans ta bibliothèque : archive réutilisée."),
        ),
        Err(mod_name) => (
            "already_in_instance",
            None,
            format!("« {mod_name} » est déjà dans cette instance."),
        ),
    };
    let _ = app.emit(
        "download://skipped",
        DownloadSkipped {
            download_id: item.download_id,
            mod_id,
            loadout_id: item.loadout_id,
            file_name: item.file_name.clone(),
            kind: kind.to_string(),
            message,
        },
    );
    if let Some(mod_id) = mod_id {
        let app = app.clone();
        let loadout_id = item.loadout_id;
        std::thread::spawn(move || {
            let Some(state) = app.try_state::<AppState>() else {
                return;
            };
            let Ok(core) = state.core.lock() else {
                return;
            };
            if let Err(err) = crate::enrich_mod_file(&core, loadout_id, mod_id) {
                eprintln!("[dl] métadonnées non lues : {err}");
            }
            drop(core);
            // The archive was already known: its line in this instance is
            // sorted (and a pack installed) exactly like a fresh download.
            crate::pack_install::settle(&app, &state, mod_id, loadout_id);
        });
    }
    sweep_cancelled_file(app, item.path);
    true
}

/// A cancelled transfer should leave no file. If one shows up at the path the
/// transfer was going to write (a stub), it goes to the internal trash, never
/// `remove_file`, and only while nothing else uses that path.
fn sweep_cancelled_file(app: &AppHandle, path: PathBuf) {
    let app = app.clone();
    std::thread::spawn(move || {
        for pause in [0_u64, 1_500, 5_000] {
            std::thread::sleep(std::time::Duration::from_millis(pause));
            if !path.is_file() {
                continue;
            }
            let Some(state) = app.try_state::<AppState>() else {
                return;
            };
            if in_flight_at(&state, &path) {
                return;
            }
            let Ok(core) = state.core.lock() else {
                return;
            };
            if download::ledger_has_path(&core, &path).unwrap_or(true) {
                return;
            }
            match modlab_core::files::move_to_trash(&state.data_root, &path) {
                Ok(to) => eprintln!(
                    "[dl] reste d'un transfert annulé mis à la corbeille : {}",
                    to.display()
                ),
                Err(e) => eprintln!("[dl] reste d'un transfert annulé laissé en place : {e}"),
            }
            return;
        }
    });
}

fn in_flight_at(state: &AppState, path: &Path) -> bool {
    state
        .in_flight
        .lock()
        .map(|guard| guard.iter().any(|item| same_file(&item.path, path)))
        .unwrap_or(true)
}

/// Record the finished file in the Core and tell the shell about it.
///
/// A transfer that was filed at start is promoted in place (archived, and
/// renamed when the Skyrim adapter recognises it). Anything else — no
/// instance was on screen when it started — stays the unfiled capture the
/// shell attaches itself.
///
/// Matching is deliberately loose: CDN redirects and WebView2 path spelling
/// often mean the finish URL/path differ from `begin`. Falling through to a
/// fresh `capture` while a `downloading` row still exists is what produced
/// duplicates and rows stuck on « téléchargement ».
///
/// Byte counts are not part of this hook. `download_progress` emits
/// `download://progress` from WebView2 while the transfer is in flight.
pub fn on_finished(webview: &Webview, url: &str, path: Option<PathBuf>, success: bool) {
    // WebView2 download callbacks run on the UI thread. Promote/SQLite must
    // not block it — that froze the shell for the whole of `complete`.
    let app = webview.app_handle().clone();
    let url = url.to_string();
    std::thread::spawn(move || {
        finish(&app, &url, path, success, FinishMode::Full);
    });
}

/// WebView2 `StateChanged` reached a terminal state. Same promote path as
/// Tauri's Finished, but never files a fresh capture — safe when both hooks
/// fire for one transfer (progress already showed 100 %).
pub fn on_operation_terminal(app: &AppHandle, url: &str, path: Option<PathBuf>, success: bool) {
    let app = app.clone();
    let url = url.to_string();
    std::thread::spawn(move || {
        finish(&app, &url, path, success, FinishMode::TrackedOnly);
    });
}

/// Shell safety net when WebView2 never emits Finished / `download://captured`
/// (Mouse Tweaks / Modrinth CDN typical). Reconciles disk → Core `complete`
/// (archived); on `give_up` with no file → Core `abandon` (failed) + FR toast.
///
/// Browser-first: never starts a second HTTP download — only observes the
/// file WebView2 was told to write.
pub fn finalize_by_id(app: &AppHandle, download_id: i64, give_up: bool) -> FinalizeOutcome {
    let Some(state) = app.try_state::<AppState>() else {
        return FinalizeOutcome::AlreadyDone;
    };

    let Ok(core) = state.core.lock() else {
        return FinalizeOutcome::NotReady;
    };
    let Some(row) = download::progress_row(&core, download_id).ok().flatten() else {
        drop(core);
        let _ = take_in_flight_by_id(&state, download_id);
        return FinalizeOutcome::AlreadyDone;
    };
    if row.status != modlab_core::loadout::STATUS_DOWNLOADING {
        drop(core);
        let _ = take_in_flight_by_id(&state, download_id);
        return FinalizeOutcome::AlreadyDone;
    }
    let path = row.path;
    let file_name = row.file_name;
    let loadout_id = row.loadout_id;
    let url = row.url;
    drop(core);

    let expected = expected_size_by_id(&state, download_id);
    if !file_ready(&path, expected) {
        let partial = file_len(&path).is_some_and(|len| len > 0);
        if !give_up {
            // Keep in-flight so a late Tauri Finished / StateChanged can still match.
            eprintln!(
                "[dl] finalize #{download_id} : fichier pas prêt ({})",
                path.display()
            );
            return FinalizeOutcome::NotReady;
        }
        eprintln!(
            "[dl] abandon #{download_id} : fichier introuvable ou incomplet ({})",
            path.display()
        );
        let message = if partial {
            "Téléchargement interrompu : le fichier est incomplet."
        } else {
            "Téléchargement abandonné : le fichier n’est jamais arrivé."
        };
        let _ = take_in_flight_by_id(&state, download_id);
        let abandoned =
            abandon_in_progress(&state, None, Some(path.as_path()), Some(file_name.as_str()));
        let _ = app.emit(
            "download://failed",
            DownloadFailed {
                file_name,
                loadout_id: abandoned.or(loadout_id),
                message: message.into(),
            },
        );
        return FinalizeOutcome::Abandoned;
    }

    // Completing: drop in-flight so a duplicate Finished is a no-op.
    let _ = take_in_flight_by_id(&state, download_id);
    eprintln!("[dl] reconcile disque #{download_id} → {}", path.display());
    match promote_tracked(app, &state, download_id, &url, &path, &file_name, None) {
        PromoteResult::Emitted => FinalizeOutcome::Completed,
        PromoteResult::Failed => FinalizeOutcome::Abandoned,
    }
}

fn file_len(path: &Path) -> Option<u64> {
    std::fs::metadata(path)
        .ok()
        .filter(|meta| meta.is_file())
        .map(|meta| meta.len())
}

/// Non-empty file on disk — WebView2 may create a 0-byte stub before writing.
/// When the full size is known, the file must have reached it: a partial
/// file of a big transfer is not a finished download. Without a known size
/// (no Content-Length) any non-empty file counts, as before.
fn file_ready(path: &Path, expected: Option<u64>) -> bool {
    match file_len(path) {
        Some(len) if len > 0 => expected.is_none_or(|total| len >= total),
        _ => false,
    }
}

/// Remember the full size WebView2 reported for a transfer `begin` filed.
pub fn note_expected_size(state: &AppState, download_id: i64, total: u64) {
    if total == 0 {
        return;
    }
    if let Ok(mut guard) = state.in_flight.lock() {
        if let Some(item) = guard
            .iter_mut()
            .find(|item| item.download_id == download_id)
        {
            item.expected_size = Some(total);
        }
    }
}

fn expected_size_by_id(state: &AppState, download_id: i64) -> Option<u64> {
    let guard = state.in_flight.lock().ok()?;
    guard
        .iter()
        .find(|item| item.download_id == download_id)
        .and_then(|item| item.expected_size)
}

fn finish(app: &AppHandle, url: &str, path: Option<PathBuf>, success: bool, mode: FinishMode) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    // A transfer this module cancelled (file already in the library): its end
    // report is not a failure, and it has no row to promote or abandon.
    if consume_cancelled(url) {
        eprintln!("[dl] fin d'un transfert annulé ignorée : {url}");
        return;
    }
    // While a move carries the folders (or the database), nothing is filed: the
    // file stays in the downloads folder, as downloaded.
    if let Err(message) = state.refuse_if_moving() {
        eprintln!("[dl] rangement refusé pendant un déplacement : {url}");
        let _ = app.emit(
            "download://failed",
            DownloadFailed {
                file_name: event_file_name(path.as_deref(), None, url),
                loadout_id: None,
                message,
            },
        );
        return;
    }
    let pending = match mode {
        FinishMode::Full => take_pending(&state, url),
        FinishMode::TrackedOnly => None,
    };
    let file_hint = path
        .as_ref()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
    let tracked = take_in_flight(&state, path.as_deref(), url, file_hint.as_deref());

    if !success {
        // Worth a line: a silent failure here looks exactly like "the site
        // never started a download", and the two need different fixes.
        eprintln!("[dl] échec du téléchargement de {url}");
        let file_name = event_file_name(path.as_deref(), tracked.as_ref(), url);
        let loadout_id = abandon_in_progress(
            &state,
            tracked.as_ref(),
            path.as_deref(),
            Some(file_name.as_str()),
        );
        let _ = app.emit(
            "download://failed",
            DownloadFailed {
                file_name,
                loadout_id,
                message: "Téléchargement interrompu ou annulé.".into(),
            },
        );
        return;
    }

    let Some(path) = path.or_else(|| tracked.as_ref().map(|item| item.path.clone())) else {
        if tracked.is_some() {
            eprintln!("[dl] fin sans chemin pour {url}");
            let file_name = event_file_name(None, tracked.as_ref(), url);
            let loadout_id = abandon_in_progress(&state, tracked.as_ref(), None, Some(&file_name));
            let _ = app.emit(
                "download://failed",
                DownloadFailed {
                    file_name,
                    loadout_id,
                    message: "Téléchargement terminé sans fichier.".into(),
                },
            );
        }
        return;
    };
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "telechargement".to_string());

    let Ok(core) = state.core.lock() else { return };
    let in_progress = tracked
        .as_ref()
        .map(|item| item.download_id)
        .or_else(|| download::in_progress_at(&core, &path).ok().flatten())
        .or_else(|| {
            download::in_progress_named(&core, &file_name)
                .ok()
                .flatten()
        });

    if let Some(download_id) = in_progress {
        drop(core);
        let _ = promote_tracked(
            app,
            &state,
            download_id,
            url,
            &path,
            &file_name,
            tracked.as_ref(),
        );
        return;
    }

    if mode == FinishMode::TrackedOnly {
        // Tauri Finished already promoted, or this was never begun.
        return;
    }

    // Already archived at this path (second finish after a successful first).
    if download_already_filed(&core, &path, &file_name) {
        return;
    }

    let size = std::fs::metadata(&path).map(|m| m.len() as i64).ok();
    let filed_origin = pending.map(|item| download::DownloadOrigin {
        source_host: item.source_host,
        page_url: item.page_url,
        file_id: item.file_id,
    });
    let Ok(outcome) =
        download::capture_with_origin(&core, url, &file_name, &path, size, filed_origin.as_ref())
    else {
        eprintln!("[dl] capture impossible pour {url}");
        return;
    };
    drop(core);

    // A dedup means a capture with the same name and size is on file. That
    // is a hint, not a proof: the new file goes to the internal trash only
    // when its bytes are the same too (same hash), and the shell then shows
    // the existing entry. A file with other bytes is filed as its own capture.
    // Nothing here deletes a file for good.
    let (download_id, reported_path) = match outcome {
        download::CaptureOutcome::New(id) => (id, path),
        download::CaptureOutcome::Deduped {
            existing_id,
            existing_path,
        } => match archives::trash_duplicate_file(&state.data_root, &path, &existing_path) {
            Ok(TrashOutcome::Trashed(to)) => {
                eprintln!(
                    "[dl] doublon de {} mis à la corbeille : {}",
                    existing_path.display(),
                    to.display()
                );
                (existing_id, existing_path)
            }
            Ok(TrashOutcome::Different) => {
                eprintln!(
                    "[dl] même nom et même taille que {} mais pas le même contenu : classé à part",
                    existing_path.display()
                );
                let Ok(core) = state.core.lock() else { return };
                let Ok(own) = download::capture_unmerged_with_origin(
                    &core,
                    url,
                    &file_name,
                    &path,
                    size,
                    filed_origin.as_ref(),
                ) else {
                    eprintln!("[dl] capture impossible pour {url}");
                    return;
                };
                drop(core);
                (own.id(), path)
            }
            Ok(TrashOutcome::Kept(reason)) => {
                eprintln!("[dl] doublon laissé en place ({reason})");
                (existing_id, existing_path)
            }
            Err(e) => {
                eprintln!("[dl] doublon laissé en place, non vérifié : {e}");
                (existing_id, existing_path)
            }
        },
    };

    let _ = app.emit(
        "download://captured",
        CapturedDownload {
            download_id,
            file_name: file_name.clone(),
            url: url.to_string(),
            path: reported_path.display().to_string(),
            already_filed: false,
            loadout_id: None,
            display_name: file_name,
            mod_id: None,
        },
    );
}

enum PromoteResult {
    Emitted,
    Failed,
}

fn promote_tracked(
    app: &AppHandle,
    state: &AppState,
    download_id: i64,
    url: &str,
    path: &Path,
    file_name: &str,
    tracked: Option<&InFlight>,
) -> PromoteResult {
    let size = std::fs::metadata(path).map(|m| m.len() as i64).ok();
    let Ok(core) = state.core.lock() else {
        return PromoteResult::Failed;
    };
    if let Err(err) = download::retarget_path(&core, download_id, path) {
        eprintln!("[dl] chemin non mis à jour ({url}) : {err}");
    }
    let recognized = modlab_game_skyrim::tool_archive::recognize(file_name, url);
    let version = recognized.as_ref().and_then(|tool| tool.version.clone());
    let name = recognized.as_ref().map(|tool| tool.display_name);
    match download::complete(&core, download_id, size, name, version.as_deref()) {
        Ok(finished) => {
            let loadout_id = finished.loadout_id;
            let mod_id = finished.mod_id;
            drop(core);
            // Emit before the hash and the metadata reads so the UI leaves
            // « téléchargement » even when they are slow (Minecraft freeze).
            let _ = app.emit(
                "download://captured",
                CapturedDownload {
                    download_id: finished.download_id,
                    file_name: finished.file_name.clone(),
                    url: url.to_string(),
                    path: finished.archive_path.display().to_string(),
                    already_filed: true,
                    loadout_id,
                    display_name: finished.display_name,
                    mod_id: Some(mod_id),
                },
            );
            // The slow work (the content hash, then the metadata) runs off the
            // lock, on its own thread, in that order: the metadata is read from
            // the file that is kept, not from a duplicate about to be trashed.
            let after = AfterFinish {
                download_id: finished.download_id,
                mod_id,
                loadout_id,
                file_name: finished.file_name,
                archive_to_verify: finished.archive_to_verify,
            };
            let app = app.clone();
            std::thread::spawn(move || after_finish(&app, &after));
            PromoteResult::Emitted
        }
        Err(e) => {
            eprintln!("[dl] fin du téléchargement non enregistrée ({url}) : {e}");
            let loadout_id = tracked.map(|item| item.loadout_id);
            drop(core);
            let abandoned = abandon_in_progress(state, tracked, Some(path), Some(file_name));
            let _ = app.emit(
                "download://failed",
                DownloadFailed {
                    file_name: file_name.to_string(),
                    loadout_id: abandoned.or(loadout_id),
                    message: format!("Le téléchargement n’a pas pu être enregistré : {e}"),
                },
            );
            PromoteResult::Failed
        }
    }
}

/// What the thread started after a finished download needs.
struct AfterFinish {
    download_id: i64,
    mod_id: i64,
    loadout_id: Option<i64>,
    file_name: String,
    archive_to_verify: Option<i64>,
}

/// After a finished download, off the UI thread: the content hash (and the
/// duplicate it may reveal), then the metadata read from the file that is kept.
fn after_finish(app: &AppHandle, after: &AfterFinish) {
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    if let Some(archive_id) = after.archive_to_verify {
        verify_archive(app, &state, after, archive_id);
    }
    if let Some(loadout_id) = after.loadout_id {
        let Ok(core) = state.core.lock() else {
            return;
        };
        if let Err(err) = crate::enrich_mod_file(&core, loadout_id, after.mod_id) {
            eprintln!("[dl] métadonnées non lues : {err}");
        }
        drop(core);
        // Last: the file is verified and its facts are read. The game says
        // which page it belongs to; a pack is installed by itself.
        crate::pack_install::settle(app, &state, after.mod_id, loadout_id);
    }
}

/// Plan under the lock, read the file with the lock free, apply under the
/// lock: a multi-gigabyte archive must not stop the database while it is read.
fn verify_archive(app: &AppHandle, state: &AppState, after: &AfterFinish, archive_id: i64) {
    let job = {
        let Ok(core) = state.core.lock() else {
            return;
        };
        match archives::plan_verification(&core, archive_id) {
            Ok(Some(job)) => job,
            Ok(None) => return,
            Err(e) => {
                eprintln!("[dl] vérification impossible à préparer : {e}");
                return;
            }
        }
    };
    let hashed = archives::compute_hash(&job);
    if let Err(e) = &hashed {
        eprintln!("[dl] empreinte non calculée : {e}");
    }
    let verdict = {
        let Ok(core) = state.core.lock() else {
            return;
        };
        archives::finish_verification(&core, &state.data_root, &job, hashed)
    };
    let mut message = None;
    let path = match &verdict {
        Verdict::Merged {
            kept_path,
            discarded_path,
            trashed_to,
            retired,
            ..
        } => {
            if let Some(line) = retired.first() {
                message = Some(format!("« {} » est déjà dans cette instance.", line.name));
            }
            eprintln!(
                "[dl] {} est identique à {} : doublon mis à la corbeille ({})",
                discarded_path.display(),
                kept_path.display(),
                trashed_to.display()
            );
            kept_path.clone()
        }
        Verdict::Stale => return,
        Verdict::Unverified { reason } => {
            eprintln!(
                "[dl] {} laissé sans empreinte : {reason}",
                job.path.display()
            );
            message = second_line_message(state, archive_id, after.mod_id);
            job.path.clone()
        }
        Verdict::Replaced { retired, .. } => {
            if let Some(line) = retired.first() {
                message = Some(format!("« {} » est déjà dans cette instance.", line.name));
            }
            job.path.clone()
        }
        Verdict::Registered => {
            // The file may have landed on the path of an archive the library
            // already had a row (and a line) for (« Retélécharger »).
            message = second_line_message(state, archive_id, after.mod_id);
            job.path.clone()
        }
    };
    let _ = app.emit(
        "download://verified",
        DownloadVerified {
            download_id: after.download_id,
            mod_id: after.mod_id,
            loadout_id: after.loadout_id,
            file_name: after.file_name.clone(),
            outcome: verdict.kind().to_string(),
            path: path.display().to_string(),
            message,
        },
    );
}

/// A transfer whose file took the place of an archive the person already had a
/// line for leaves two lines of one instance on one archive: the transfer's own
/// line is hidden (the existing one stays). Returns the sentence the shell shows.
fn second_line_message(state: &AppState, archive_id: i64, mod_id: i64) -> Option<String> {
    let core = state.core.lock().ok()?;
    match archives::retire_second_line(&core, archive_id, mod_id) {
        Ok(Some(line)) => Some(format!(
            "L'archive de « {} » est de retour : la ligne existante est gardée.",
            line.name
        )),
        Ok(None) => None,
        Err(e) => {
            eprintln!("[dl] ligne en double non retirée : {e}");
            None
        }
    }
}

fn download_already_filed(core: &Core, path: &Path, file_name: &str) -> bool {
    if download::in_progress_at(core, path)
        .ok()
        .flatten()
        .is_some()
    {
        return false;
    }
    if download::in_progress_named(core, file_name)
        .ok()
        .flatten()
        .is_some()
    {
        return false;
    }
    // A ledger row at this path means a prior finish already won — do not
    // capture again (second Finished after WebView2 backup, etc.).
    download::ledger_has_path(core, path).unwrap_or(false)
}

/// Record the page the embedded browser just finished loading, or the
/// address the shell asked it to open. `about:blank` is ignored.
pub fn remember_browser_page(state: &AppState, url: &str) {
    let url = url.trim();
    if url.is_empty() || url.eq_ignore_ascii_case("about:blank") {
        return;
    }
    if let Ok(mut guard) = state.browser_page.lock() {
        *guard = Some(url.to_string());
    }
}

fn remember_pending(state: &AppState, item: PendingOrigin) {
    if let Ok(mut guard) = state.pending_origins.lock() {
        guard.push(item);
    }
}

fn take_pending(state: &AppState, url: &str) -> Option<PendingOrigin> {
    let mut guard = state.pending_origins.lock().ok()?;
    let idx = guard
        .iter()
        .position(|item| urls_match(&item.file_url, url))?;
    Some(guard.remove(idx))
}

fn remember_in_flight(state: &AppState, item: InFlight) {
    if let Ok(mut guard) = state.in_flight.lock() {
        guard.push(item);
    }
}

fn peek_in_flight_by_url(state: &AppState, url: &str) -> Option<InFlight> {
    let guard = state.in_flight.lock().ok()?;
    guard
        .iter()
        .rev()
        .find(|item| urls_match(&item.url, url))
        .cloned()
}

fn take_in_flight(
    state: &AppState,
    path: Option<&Path>,
    url: &str,
    file_name: Option<&str>,
) -> Option<InFlight> {
    let mut guard = state.in_flight.lock().ok()?;
    let by_path =
        path.and_then(|wanted| guard.iter().position(|item| same_file(&item.path, wanted)));
    let idx = by_path
        .or_else(|| {
            let matches: Vec<usize> = guard
                .iter()
                .enumerate()
                .filter(|(_, item)| urls_match(&item.url, url))
                .map(|(idx, _)| idx)
                .collect();
            if matches.len() == 1 {
                Some(matches[0])
            } else {
                matches.last().copied()
            }
        })
        .or_else(|| {
            let name = file_name?;
            let matches: Vec<usize> = guard
                .iter()
                .enumerate()
                .filter(|(_, item)| item.file_name.eq_ignore_ascii_case(name))
                .map(|(idx, _)| idx)
                .collect();
            if matches.len() == 1 {
                Some(matches[0])
            } else {
                matches.last().copied()
            }
        });
    idx.map(|idx| guard.remove(idx))
}

fn take_in_flight_by_id(state: &AppState, download_id: i64) -> Option<InFlight> {
    let mut guard = state.in_flight.lock().ok()?;
    let idx = guard
        .iter()
        .position(|item| item.download_id == download_id)?;
    Some(guard.remove(idx))
}

fn abandon_in_progress(
    state: &AppState,
    tracked: Option<&InFlight>,
    path: Option<&Path>,
    file_name: Option<&str>,
) -> Option<i64> {
    let Ok(core) = state.core.lock() else {
        return tracked.map(|item| item.loadout_id);
    };
    let id = tracked
        .map(|item| item.download_id)
        .or_else(|| path.and_then(|p| download::in_progress_at(&core, p).ok().flatten()))
        .or_else(|| {
            file_name.and_then(|name| download::in_progress_named(&core, name).ok().flatten())
        })?;
    match download::abandon(&core, id) {
        Ok(Some(loadout_id)) => Some(loadout_id),
        Ok(None) => tracked.map(|item| item.loadout_id),
        Err(e) => {
            eprintln!("[dl] abandon impossible : {e}");
            tracked.map(|item| item.loadout_id)
        }
    }
}

fn urls_match(stored: &str, reported: &str) -> bool {
    if stored == reported {
        return true;
    }
    match (url::Url::parse(stored), url::Url::parse(reported)) {
        (Ok(left), Ok(right)) => {
            // CDN finish URLs often rotate query tokens; path+host is enough.
            left.scheme() == right.scheme()
                && left.host_str() == right.host_str()
                && left.port_or_known_default() == right.port_or_known_default()
                && left.path() == right.path()
        }
        _ => false,
    }
}

fn event_file_name(path: Option<&Path>, tracked: Option<&InFlight>, url: &str) -> String {
    path.and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .or_else(|| tracked.map(|item| item.file_name.clone()))
        .or_else(|| {
            url.rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| "téléchargement".to_string())
}

fn same_file(a: &Path, b: &Path) -> bool {
    path_key(a) == path_key(b)
}

fn path_key(path: &Path) -> String {
    let mut s = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    // WebView2 sometimes reports `\\?\F:\...` while begin stored `F:\...`.
    if let Some(rest) = s.strip_prefix("//?/") {
        s = rest.to_string();
    }
    s
}

#[cfg(test)]
mod matching_tests {
    use super::{
        consume_cancelled, file_ready, forget_cancelled, path_key, remember_cancelled, same_file,
        urls_match,
    };
    use std::path::Path;

    #[test]
    fn a_cancelled_transfer_is_ignored_once_and_forgotten_when_the_url_starts_again() {
        let url = "https://cdn.example.test/cancel-test/a.7z?token=1";
        assert!(!consume_cancelled(url), "nothing cancelled yet");

        remember_cancelled(url);
        assert!(
            consume_cancelled("https://cdn.example.test/cancel-test/a.7z?token=2"),
            "the end report may carry another token"
        );
        assert!(!consume_cancelled(url), "only once");

        remember_cancelled(url);
        forget_cancelled(url);
        assert!(
            !consume_cancelled(url),
            "a new transfer of the same URL is a real one"
        );

        remember_cancelled(url);
        assert!(
            !consume_cancelled("https://cdn.example.test/cancel-test/other.7z"),
            "another URL is not affected"
        );
        assert!(consume_cancelled(url));
    }

    #[test]
    fn a_partial_file_is_not_ready_once_the_full_size_is_known() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.7z");
        std::fs::write(&path, vec![0_u8; 600]).unwrap();

        assert!(!file_ready(&path, Some(1000)), "600 of 1000 bytes");
        assert!(file_ready(&path, Some(600)));
        assert!(file_ready(&path, None), "no Content-Length: old behaviour");
        std::fs::write(&path, b"").unwrap();
        assert!(!file_ready(&path, None), "0-byte stub is never ready");
        assert!(!file_ready(&dir.path().join("missing.7z"), None));
    }

    #[test]
    fn same_file_ignores_slash_style_and_extended_prefix() {
        assert!(same_file(
            Path::new(r"F:\ModLab\downloads\minecraft\sodium.jar"),
            Path::new("F:/ModLab/downloads/minecraft/sodium.jar"),
        ));
        assert!(same_file(
            Path::new(r"\\?\F:\ModLab\downloads\minecraft\sodium.jar"),
            Path::new(r"F:\ModLab\downloads\minecraft\sodium.jar"),
        ));
        assert_eq!(
            path_key(Path::new(r"\\?\F:\a\b.jar")),
            path_key(Path::new(r"F:\a\b.jar"))
        );
    }

    #[test]
    fn urls_match_ignores_cdn_query_tokens() {
        let begin = "https://cdn.modrinth.com/data/AANobbMI/versions/x/sodium.jar";
        let finish = "https://cdn.modrinth.com/data/AANobbMI/versions/x/sodium.jar?token=abc";
        assert!(urls_match(begin, finish));
        assert!(!urls_match(
            begin,
            "https://cdn.modrinth.com/data/other/sodium.jar"
        ));
    }
}

#[cfg(test)]
mod destination_tests {
    use super::unique_destination;
    use modlab_core::archives::{self, Verdict};
    use modlab_core::{download, loadout, Core};

    #[test]
    fn a_name_collision_gets_a_numbered_suffix() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            unique_destination(dir.path(), "X.zip"),
            dir.path().join("X.zip"),
            "a free name is kept"
        );
        std::fs::write(dir.path().join("X.zip"), b"a").unwrap();
        assert_eq!(
            unique_destination(dir.path(), "X.zip"),
            dir.path().join("X (2).zip")
        );
        std::fs::write(dir.path().join("X (2).zip"), b"a").unwrap();
        assert_eq!(
            unique_destination(dir.path(), "X.zip"),
            dir.path().join("X (3).zip")
        );
        // No extension: the suffix goes after the whole name.
        std::fs::write(dir.path().join("README"), b"a").unwrap();
        assert_eq!(
            unique_destination(dir.path(), "README"),
            dir.path().join("README (2)")
        );
    }

    /// Was `identical_files_under_suffixed_names_stay_two_archives` (AP0): two
    /// byte-identical files, `X.zip` and `X (2).zip`, stayed two archives
    /// because the name-and-size dedup did not see them as the same. Now the
    /// suffix only protects the first file while the second transfers; once
    /// the content hash is known the copy goes to the trash and both mods use
    /// `X.zip`. A file of the same name with other bytes stays its own archive.
    #[test]
    fn identical_files_under_suffixed_names_become_one_archive_after_the_hash() {
        let core = Core::open_in_memory().unwrap();
        // Two instances, so each keeps its line (one instance would keep one).
        let lo = loadout::create(&core, "skyrimse", "Main").unwrap();
        let lo2 = loadout::create(&core, "skyrimse", "Other").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let name_of = |p: &std::path::Path| p.file_name().unwrap().to_string_lossy().into_owned();
        let land = |loadout_id: i64, url: &str, path: &std::path::Path, bytes: &[u8]| {
            let started = download::begin(&core, url, &name_of(path), path, loadout_id).unwrap();
            std::fs::write(path, bytes).unwrap();
            download::complete(
                &core,
                started.download_id,
                Some(bytes.len() as i64),
                None,
                None,
            )
            .unwrap()
        };

        let first = dir.path().join("X.zip");
        let one = land(lo.id, "https://example.test/x", &first, b"same-bytes");
        archives::verify(&core, data.path(), one.archive_to_verify.unwrap()).unwrap();
        let second = unique_destination(dir.path(), "X.zip");
        assert_eq!(second, dir.path().join("X (2).zip"));
        let two = land(lo2.id, "https://example.test/x", &second, b"same-bytes");
        let verdict = archives::verify(&core, data.path(), two.archive_to_verify.unwrap())
            .unwrap()
            .unwrap();
        assert!(matches!(verdict, Verdict::Merged { .. }), "{verdict:?}");

        // One file left in downloads, the copy in the trash.
        assert!(first.is_file());
        assert!(!second.exists());
        assert_eq!(
            std::fs::read_dir(modlab_core::files::trash_dir(data.path()))
                .unwrap()
                .count(),
            1
        );
        // Two ledger rows, both on the surviving file.
        let rows = download::list(&core).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.path == first));
        // Another version under the same name stays apart.
        let third = unique_destination(dir.path(), "X.zip");
        assert_eq!(
            third,
            dir.path().join("X (2).zip"),
            "the name is free again"
        );
        let other = land(lo.id, "https://example.test/x2", &third, b"other-bytes");
        archives::verify(&core, data.path(), other.archive_to_verify.unwrap()).unwrap();
        assert!(first.is_file() && third.is_file());
    }
}
