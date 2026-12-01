//! Minecraft's side of the launch contract (`GameAdapter::prepare_launch` ...
//! `finish_launch`). The host owns the session, the thread, the window events
//! and the Microsoft account; everything about a JVM lives here.
//!
//! - `prepare`: the part that needs the Core (branch checks, branch file sync,
//!   instance folder). Short, so the host can hold the database lock for it.
//! - `start`: the part that may take long (vanilla, assets, natives,
//!   classpath, the JVM spawn). It needs no Core, so the lock is already free.
//! - `follow`: wait for the JVM (cancellable) and stream its output; a « test
//!   launch » (option `test`) is the same path with a 1x1 window, a success
//!   on menu markers, an automatic stop and a 120 s limit.
//! - `finish`: the report, with `explain_minecraft_exit` for a failed exit.

use crate::launch::{self, LaunchCommand, LaunchRequest, LogChannel, SmokeKind};
use crate::msa::OnlineAuth;
use crate::MinecraftAdapter;
use modlab_core::adapter_registry::AdapterRegistry;
use modlab_core::game_adapter::{
    GameAdapter, LaunchContext, LaunchOutcome, LogChunk, PreparedLaunch, RunningGame,
};
use modlab_core::session::SessionReport;
use modlab_core::{branch_sync, instance_root, loadout};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::Child;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

const POLL: Duration = Duration::from_millis(500);

/// The `options` of a Minecraft [`LaunchContext`]: the offline pseudo, the
/// Microsoft session when the host has a valid one (the account stays in the
/// host), and whether this is a « Tester le lancement ».
pub fn launch_options(player_name: Option<&str>, online: Option<&OnlineAuth>, test: bool) -> Value {
    let mut options = json!({ "test": test });
    if let Some(name) = player_name {
        options["player_name"] = json!(name);
    }
    if let Some(auth) = online {
        options["online_auth"] = json!({
            "player_name": auth.player_name,
            "uuid": auth.uuid,
            "access_token": auth.access_token,
        });
    }
    options
}

fn read_online_auth(options: &Value) -> Option<OnlineAuth> {
    let auth = options.get("online_auth")?;
    let text = |key: &str| auth.get(key)?.as_str().map(str::to_string);
    Some(OnlineAuth {
        player_name: text("player_name")?,
        uuid: text("uuid")?,
        access_token: text("access_token")?,
    })
}

/// A launch made ready: what the Core knew is read, the files are in line
/// with the branch. Nothing was changed that a drop would have to undo.
pub struct PreparedMinecraft {
    instance_root: PathBuf,
    data_root: PathBuf,
    loadout_id: i64,
    loader: String,
    mc: String,
    loader_ver: Option<String>,
    player_name: String,
    online_auth: Option<OnlineAuth>,
    test: bool,
}

impl PreparedLaunch for PreparedMinecraft {
    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

/// What the followed JVM left, kept for the report.
enum Followed {
    Played {
        success: bool,
        stdout: String,
        stderr: String,
    },
    Smoke(launch::SmokeOutcome),
}

pub struct RunningMinecraft {
    child: Child,
    cmd: LaunchCommand,
    test: bool,
    followed: Option<Followed>,
}

impl RunningGame for RunningMinecraft {
    fn pids(&self) -> Vec<u32> {
        launch::child_pid(&self.child).into_iter().collect()
    }
    fn notice(&self) -> Option<String> {
        self.cmd.notice.clone()
    }
    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
}

/// Only Minecraft branches are ever synced from here.
fn own_registry() -> &'static AdapterRegistry {
    static REGISTRY: OnceLock<AdapterRegistry> = OnceLock::new();
    REGISTRY.get_or_init(|| AdapterRegistry::new(vec![&MinecraftAdapter]))
}

pub(crate) fn prepare(ctx: &LaunchContext<'_>) -> Result<PreparedMinecraft, String> {
    let loadout_id = ctx.loadout_id;
    let branch = loadout::list(ctx.core)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|b| b.id == loadout_id)
        .ok_or_else(|| format!("branche {loadout_id} introuvable"))?;
    if branch.game_id != MinecraftAdapter.id() {
        return Err("Cette branche n’est pas une instance Minecraft.".to_string());
    }
    // The folder shows the branch being launched, before anything else.
    let report =
        branch_sync::sync_branch_files(ctx.core, own_registry(), ctx.data_root, loadout_id)
            .map_err(|e| e.to_string())?;
    if !report.is_clean() {
        let files = report
            .failed
            .iter()
            .map(|f| format!("« {} » ({})", f.name, f.reason))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "Lancement annulé : {files} ne peut pas être remis en ordre pour cette branche. \
             Ferme ce qui utilise ces fichiers (une autre fenêtre du jeu, l'explorateur, \
             un antivirus), puis relance."
        ));
    }
    let mc = branch
        .mc_game_version
        .clone()
        .ok_or_else(|| "Choisissez une version Minecraft.".to_string())?;
    let instance_root =
        instance_root::install_target(ctx.core, own_registry(), ctx.data_root, loadout_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "Cette instance n'a pas de dossier dédié.".to_string())?
            .instance_root;

    let player_name = ctx
        .options
        .get("player_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Player")
        .to_string();
    Ok(PreparedMinecraft {
        instance_root,
        data_root: ctx.data_root.to_path_buf(),
        loadout_id,
        loader: branch.mc_loader.unwrap_or_else(|| "vanilla".to_string()),
        mc,
        loader_ver: branch.mc_loader_version,
        player_name,
        online_auth: read_online_auth(&ctx.options),
        test: ctx.options.get("test").and_then(Value::as_bool) == Some(true),
    })
}

pub(crate) fn start(prepared: Box<dyn PreparedLaunch>) -> Result<Box<dyn RunningGame>, String> {
    let p = prepared
        .into_any()
        .downcast::<PreparedMinecraft>()
        .map_err(|_| "Préparation Minecraft attendue.".to_string())?;
    let req = LaunchRequest {
        instance_root: &p.instance_root,
        data_root: &p.data_root,
        loadout_id: p.loadout_id,
        loader: &p.loader,
        mc: &p.mc,
        loader_ver: p.loader_ver.as_deref(),
        player_name: &p.player_name,
        online_auth: p.online_auth.as_ref(),
    };
    let mut cmd = launch::prepare_launch(&req)?;
    if cmd.notice.is_none() {
        if let Some(auth) = &p.online_auth {
            cmd.notice = Some(format!(
                "Session Microsoft : {} (en ligne).",
                auth.player_name
            ));
        }
    }
    if p.test {
        launch::apply_smoke_launch_tweaks(&mut cmd);
    }
    let child = launch::spawn_launch(&cmd)?;
    Ok(Box::new(RunningMinecraft {
        child,
        cmd,
        test: p.test,
        followed: None,
    }))
}

pub(crate) fn follow(
    running: &mut dyn RunningGame,
    stop: &AtomicBool,
    on_log: &mut dyn FnMut(&LogChunk),
) -> Result<LaunchOutcome, String> {
    let r = running
        .as_any_mut()
        .downcast_mut::<RunningMinecraft>()
        .ok_or_else(|| "Partie Minecraft attendue.".to_string())?;
    let mut forward = |channel: LogChannel, text: &str| {
        on_log(&LogChunk {
            stream: channel.as_str(),
            text: text.to_string(),
        })
    };
    if r.test {
        let smoke = launch::wait_smoke_launch(
            &mut r.child,
            Some(stop),
            POLL,
            launch::SMOKE_TIMEOUT,
            Some(&mut forward),
        );
        let outcome = LaunchOutcome {
            stopped: smoke.kind == SmokeKind::Stopped,
            exit_code: None,
            error: None,
        };
        r.followed = Some(Followed::Smoke(smoke));
        return Ok(outcome);
    }
    match launch::wait_launch_cancellable(&mut r.child, Some(stop), POLL, Some(&mut forward)) {
        Ok(out) => {
            let outcome = LaunchOutcome {
                stopped: false,
                exit_code: out.status.code(),
                error: None,
            };
            r.followed = Some(Followed::Played {
                success: out.status.success(),
                stdout: out.stdout,
                stderr: out.stderr,
            });
            Ok(outcome)
        }
        Err(e) => Ok(LaunchOutcome {
            stopped: stop.load(Ordering::SeqCst),
            exit_code: None,
            error: Some(e),
        }),
    }
}

/// Close the JVMs ModLab started, with their children. Never by name.
pub(crate) fn stop(pids: &[u32]) -> Vec<String> {
    let mut problems = Vec::new();
    for &pid in pids {
        if !pid_alive(pid) {
            continue;
        }
        if let Err(e) = kill_tree(pid) {
            problems.push(e);
        }
    }
    problems
}

#[cfg(windows)]
fn kill_tree(pid: u32) -> Result<(), String> {
    let status = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .status()
        .map_err(|e| format!("taskkill : {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!(
            "Impossible de fermer le processus {pid} (déjà arrêté ou accès refusé)."
        ))
    }
}

#[cfg(not(windows))]
fn kill_tree(_pid: u32) -> Result<(), String> {
    Err("Arrêt forcé non pris en charge hors Windows.".to_string())
}

#[cfg(windows)]
fn pid_alive(pid: u32) -> bool {
    std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .split_whitespace()
                .any(|token| token == pid.to_string())
        })
        .unwrap_or(true)
}

#[cfg(not(windows))]
fn pid_alive(_pid: u32) -> bool {
    true
}

pub(crate) fn finish(
    running: Box<dyn RunningGame>,
    outcome: LaunchOutcome,
    loadout_id: i64,
) -> SessionReport {
    let Ok(r) = running.into_any().downcast::<RunningMinecraft>() else {
        return SessionReport::new(
            "minecraft",
            loadout_id,
            Some("Partie Minecraft attendue.".to_string()),
            Vec::new(),
        );
    };
    let mut notes: Vec<String> = r.cmd.notice.iter().cloned().collect();
    let mut details = json!({ "loaderLaunched": true });
    let (kind, error) = match r.followed {
        Some(Followed::Smoke(smoke)) => {
            notes.push(
                "Test de lancement : fenêtre 1×1 (pas de headless GLFW sous Windows).".to_string(),
            );
            notes.push(smoke.message_fr.clone());
            if let Some(m) = smoke.matched_marker {
                notes.push(format!("Marqueur : {m}"));
            }
            if !smoke.ok() {
                notes.push(launch::format_launch_debug(&r.cmd));
                notes.extend(launch::process_log_lines(&smoke.stderr, &smoke.stdout, 8));
            }
            let status = match smoke.kind {
                SmokeKind::MenuReached => "ok",
                SmokeKind::Timeout => "timeout",
                SmokeKind::Stopped => "stopped",
                SmokeKind::Crashed | SmokeKind::EarlyExit => "fail",
            };
            details["smoke"] = json!({
                "status": status,
                "message": smoke.message_fr,
                "matchedMarker": smoke.matched_marker,
            });
            let error =
                (!smoke.ok() && smoke.kind != SmokeKind::Stopped).then(|| smoke.message_fr.clone());
            ("minecraft-smoke", error)
        }
        Some(Followed::Played {
            success,
            stdout,
            stderr,
        }) => {
            let error = if success {
                None
            } else {
                notes.push(launch::format_launch_debug(&r.cmd));
                notes.extend(launch::process_log_lines(&stderr, &stdout, 8));
                let code = launch::format_exit_code(outcome.exit_code);
                Some(match launch::explain_minecraft_exit(&stderr, &stdout) {
                    Some(hint) => {
                        notes.insert(0, hint.clone());
                        format!("Minecraft s’est arrêté (code {code}). {hint}")
                    }
                    None => format!("Minecraft s’est arrêté (code {code})."),
                })
            };
            ("minecraft", error)
        }
        None => ("minecraft", outcome.error),
    };
    let mut report = SessionReport::new(kind, loadout_id, error, notes);
    report.details = details;
    report
}

#[cfg(test)]
#[path = "play_tests.rs"]
mod play_tests;
