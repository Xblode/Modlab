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

/// What the AI layer is allowed to know about a loadout — the same facts the
/// conflict scan and the entry table already carry, reshaped for
/// `modlab_ai`. Read-only; recomputed per call like the conflict scan.
fn loadout_facts(core: &Core, loadout_id: i64) -> Result<LoadoutFacts, String> {
    let scan = conflicts::scan_loadout(core, registry(), loadout_id).map_err(|e| e.to_string())?;
    Ok(LoadoutFacts {
        game_id: scan.game_id,
        loadout_name: scan.loadout_name,
        mods: scan
            .mods
            .into_iter()
            .map(|m| ModFact {
                name: m.name,
                enabled: m.enabled,
                wins: m.wins,
                loses: m.loses,
            })
            .collect(),
        unreadable: scan.unreadable,
    })
}

/// Where a local GGUF lives, if one does: `MODLAB_LLM_MODEL` wins, else the
/// first `.gguf` under `<data root>/models`. No discovery beyond that —
/// model management is a later, explicit feature.
fn find_llm_model(data_root: &Path) -> Option<PathBuf> {
    if let Some(from_env) = std::env::var_os("MODLAB_LLM_MODEL") {
        let p = PathBuf::from(from_env);
        if p.is_file() {
            return Some(p);
        }
    }
    let mut entries: Vec<PathBuf> = std::fs::read_dir(models_dir(data_root))
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("gguf"))
        .collect();
    entries.sort();
    entries.into_iter().next()
}

fn models_dir(data_root: &Path) -> PathBuf {
    data_root.join("models")
}

/// What the AI panel shows: the text plus *who* produced it — the rules
/// engine alone, or the local LLM phrasing the rules engine's facts (§6).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AiAnswerDto {
    pub text: String,
    /// `"rules"` or `"local-llm"` — the chat renders it as a source badge.
    pub source: String,
    pub model: Option<String>,
}

/// Answer a question about the active loadout. §6 in practice: the rules
/// engine diagnoses from Core facts; the local LLM (feature `local-llm`,
/// model found via `MODLAB_LLM_MODEL` or `<data root>/models/*.gguf`) only
/// rephrases those facts and is refused outright while a game runs.
#[tauri::command]
pub(crate) fn ai_ask(
    state: State<AppState>,
    loadout_id: i64,
    question: String,
) -> Result<AiAnswerDto, String> {
    let question = question.trim();
    if question.is_empty() {
        return Err("Pose ta question d'abord.".into());
    }
    if question.chars().count() > 2000 {
        return Err("La question dépasse 2000 caractères.".into());
    }
    if state.game_running.load(Ordering::SeqCst) {
        return Err(
            "Un jeu tourne : l'inférence locale est suspendue pendant la \
             session (§6). Relance ta demande une fois la partie terminée."
                .into(),
        );
    }
    let facts = {
        let core = state.core.lock().map_err(|e| e.to_string())?;
        loadout_facts(&core, loadout_id)?
    };
    let diags = diagnose(&facts);
    let rules = rules_answer(question, &facts, &diags);

    let answer = match find_llm_model(&state.data_root) {
        Some(path) => match llm_phrase(&path, question, &facts, &diags, 256) {
            Ok(text) => AiAnswerDto {
                text,
                source: "local-llm".into(),
                model: Some(path.display().to_string()),
            },
            Err(reason) => AiAnswerDto {
                text: format!("{rules}\n\n(Note : l'inférence locale n'a pas tourné — {reason}.)"),
                source: "rules".into(),
                model: None,
            },
        },
        None => AiAnswerDto {
            text: format!(
                "{rules}\n\n(Note : aucun modèle local — dépose un .gguf dans \
                 {} ou définis MODLAB_LLM_MODEL. Le moteur de règles a répondu \
                 seul.)",
                models_dir(&state.data_root).display()
            ),
            source: "rules".into(),
            model: None,
        },
    };
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use modlab_core::loadout::ImportEntry;
    use std::fs;

    /// This crate has no `tempfile` dependency, and adding one just for a test
    /// would be a `Cargo.toml` change nobody asked for — so the scratch folder
    /// is made by hand and removed by the test that made it.
    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("modlab-ui-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `ai_ask` is built on these facts; they must say about the install
    /// exactly what the conflict scan says, or the AI panel and the Mods
    /// table tell two different stories.
    #[test]
    fn ai_facts_match_the_conflict_scan() {
        let core = Core::open_in_memory().unwrap();
        let lo = loadout::create(&core, "skyrimse", "Test").unwrap();

        let dir_a = scratch("ai-a");
        let dir_b = scratch("ai-b");
        fs::write(dir_a.join("config.txt"), b"a").unwrap();
        fs::write(dir_b.join("config.txt"), b"b").unwrap();

        loadout::import_mods(
            &core,
            lo.id,
            &[
                ImportEntry {
                    name: "Mod A".into(),
                    source_path: dir_a.clone(),
                    enabled: true,
                    version: None,
                },
                ImportEntry {
                    name: "Mod B".into(),
                    source_path: dir_b.clone(),
                    enabled: true,
                    version: None,
                },
                ImportEntry {
                    name: "Mod Off".into(),
                    source_path: dir_a.join("nope").join("deeper"),
                    enabled: false,
                    version: None,
                },
            ],
        )
        .unwrap();

        let facts = loadout_facts(&core, lo.id).unwrap();

        assert_eq!(facts.loadout_name, "main");
        assert_eq!(facts.game_id, "skyrimse");
        assert_eq!(facts.total(), 3);
        assert_eq!(facts.enabled_count(), 2);

        let a = facts.mods.iter().find(|m| m.name == "Mod A").unwrap();
        let b = facts.mods.iter().find(|m| m.name == "Mod B").unwrap();
        // B comes after A in the order, so B is the last link: it wins, A loses.
        assert_eq!(
            (a.wins, a.loses),
            (0, 1),
            "A is overridden: {:?}",
            (a.wins, a.loses)
        );
        assert_eq!((b.wins, b.loses), (1, 0), "B wins: {:?}", (b.wins, b.loses));

        // The disabled mod's missing folder must not leak into `unreadable`:
        // the scan never walks disabled mods.
        assert!(facts.unreadable.is_empty());

        let diags = modlab_ai::diagnose(&facts);
        assert!(
            diags.iter().any(|d| d.title.contains("Mod A")),
            "the loser shows up in the diagnosis: {diags:?}"
        );

        for dir in [dir_a, dir_b] {
            let _ = fs::remove_dir_all(dir);
        }
    }

    /// The engine mod is listed (stored rows) but its facts are counted on
    /// the part the game really layers (`Data\`): its file loses to a later
    /// mod only if the virtual rule was applied.
    #[test]
    fn ai_facts_list_the_engine_mod_but_count_conflicts_on_its_data_part() {
        let core = Core::open_in_memory().unwrap();
        let lo = loadout::create(&core, "skyrimse", "Test").unwrap();
        let skse = scratch("ai-skse");
        fs::write(skse.join("skse64_loader.exe"), b"loader").unwrap();
        fs::write(skse.join("skse64_1_7_104.dll"), b"runtime").unwrap();
        fs::create_dir_all(skse.join("Data/Scripts")).unwrap();
        fs::write(skse.join("Data/Scripts/Actor.pex"), b"a").unwrap();
        let other = scratch("ai-skse-other");
        fs::create_dir_all(other.join("Scripts")).unwrap();
        fs::write(other.join("Scripts/Actor.pex"), b"b").unwrap();
        let entry = |name: &str, path: &PathBuf| ImportEntry {
            name: name.into(),
            source_path: path.clone(),
            enabled: true,
            version: None,
        };
        loadout::import_mods(
            &core,
            lo.id,
            &[entry("SKSE64", &skse), entry("Other", &other)],
        )
        .unwrap();

        let facts = loadout_facts(&core, lo.id).unwrap();

        assert_eq!(facts.total(), 2, "the engine row stays in the list");
        let engine = facts.mods.iter().find(|m| m.name == "SKSE64").unwrap();
        let later = facts.mods.iter().find(|m| m.name == "Other").unwrap();
        assert_eq!((engine.wins, engine.loses), (0, 1));
        assert_eq!((later.wins, later.loses), (1, 0));
        for dir in [skse, other] {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn ai_facts_of_an_unknown_branch_are_empty_placeholders() {
        let core = Core::open_in_memory().unwrap();

        let facts = loadout_facts(&core, 9999).unwrap();

        assert_eq!(
            (facts.game_id.as_str(), facts.loadout_name.as_str()),
            ("?", "?")
        );
        assert!(facts.mods.is_empty());
        assert!(facts.unreadable.is_empty());
    }

    #[test]
    fn ai_facts_of_a_minecraft_branch_use_the_rows_as_stored() {
        let core = Core::open_in_memory().unwrap();
        let lo = loadout::create(&core, "minecraft", "Pack").unwrap();
        let dir = scratch("ai-mc");
        fs::write(dir.join("config.txt"), b"a").unwrap();
        let other = scratch("ai-mc-other");
        fs::write(other.join("config.txt"), b"b").unwrap();
        let entry = |name: &str, path: &PathBuf| ImportEntry {
            name: name.into(),
            source_path: path.clone(),
            enabled: true,
            version: None,
        };
        loadout::import_mods(&core, lo.id, &[entry("A", &dir), entry("B", &other)]).unwrap();

        let facts = loadout_facts(&core, lo.id).unwrap();

        assert_eq!(facts.game_id, "minecraft");
        let a = facts.mods.iter().find(|m| m.name == "A").unwrap();
        assert_eq!((a.wins, a.loses), (0, 1), "rows counted as stored");
        for d in [dir, other] {
            let _ = fs::remove_dir_all(d);
        }
    }
}
