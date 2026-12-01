//! A minimal `SkyrimPrefs.ini` editor for the dashboard's "Graphismes" quick
//! action — just the handful of `[Display]` keys that action exposes, not a
//! general-purpose INI parser. `write` only ever changes the lines for those
//! known keys (or appends them to `[Display]` if the file never had them);
//! every other line, section and key — including ones this module doesn't
//! understand — passes through byte-for-byte untouched.
//!
//! Before any write, callers should [`backup_aside`] under ModLab's data root
//! so the previous file can be restored by hand if needed.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const SECTION: &str = "[Display]";
const KEYS: [&str; 6] = [
    "iSize W",
    "iSize H",
    "bFull Screen",
    "iPresentInterval",
    "iMultiSample",
    "bFXAAEnabled",
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GraphicsSettings {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fullscreen: Option<bool>,
    pub vsync: Option<bool>,
    /// `iMultiSample` — 0, 2, 4 or 8 in practice, stored as whatever the
    /// file actually has rather than validated against that list.
    pub antialiasing: Option<u32>,
    pub fxaa: Option<bool>,
}

fn parse_bool(v: &str) -> Option<bool> {
    match v.trim() {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

fn render_bool(v: bool) -> &'static str {
    if v {
        "1"
    } else {
        "0"
    }
}

/// Read the `[Display]` keys this module knows about. A missing file, or a
/// file with no `[Display]` section (or an individual key missing from it),
/// just leaves the corresponding field `None` — never an error, since "not
/// configured yet" is a normal state for a fresh install.
pub fn read(path: &Path) -> io::Result<GraphicsSettings> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(GraphicsSettings::default()),
        Err(e) => return Err(e),
    };
    let mut settings = GraphicsSettings::default();
    let mut in_display = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_display = trimmed.eq_ignore_ascii_case(SECTION);
            continue;
        }
        if !in_display {
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "iSize W" => settings.width = value.parse().ok(),
            "iSize H" => settings.height = value.parse().ok(),
            "bFull Screen" => settings.fullscreen = parse_bool(value),
            "iPresentInterval" => settings.vsync = parse_bool(value),
            "iMultiSample" => settings.antialiasing = value.parse().ok(),
            "bFXAAEnabled" => settings.fxaa = parse_bool(value),
            _ => {}
        }
    }
    Ok(settings)
}

fn render_key(key: &str, s: &GraphicsSettings) -> Option<String> {
    match key {
        "iSize W" => s.width.map(|v| format!("iSize W={v}")),
        "iSize H" => s.height.map(|v| format!("iSize H={v}")),
        "bFull Screen" => s
            .fullscreen
            .map(|v| format!("bFull Screen={}", render_bool(v))),
        "iPresentInterval" => s
            .vsync
            .map(|v| format!("iPresentInterval={}", render_bool(v))),
        "iMultiSample" => s.antialiasing.map(|v| format!("iMultiSample={v}")),
        "bFXAAEnabled" => s.fxaa.map(|v| format!("bFXAAEnabled={}", render_bool(v))),
        _ => None,
    }
}

/// Copy `prefs` aside under `<data_root>/backup/prefs/` before a write.
/// Returns `Ok(None)` when the file does not exist yet (nothing to keep).
/// The backup name is timestamped so successive writes never overwrite each
/// other; a numbered suffix is added if that second collides.
pub fn backup_aside(data_root: &Path, prefs: &Path) -> io::Result<Option<PathBuf>> {
    if !prefs.is_file() {
        return Ok(None);
    }
    let dir = data_root.join("backup").join("prefs");
    fs::create_dir_all(&dir)?;
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let base = format!("SkyrimPrefs.ini.{secs}");
    let mut dest = dir.join(&base);
    if dest.exists() {
        for n in 1u32.. {
            dest = dir.join(format!("{base}.{n}"));
            if !dest.exists() {
                break;
            }
        }
    }
    fs::copy(prefs, &dest)?;
    Ok(Some(dest))
}

/// Write `new`'s fields into `[Display]`, creating the file (and the
/// section, and any of these keys it doesn't already have) if needed. A
/// field left `None` leaves that key's existing line untouched rather than
/// removing it — this is a partial update, not a replace.
///
/// The write is atomic: the new text goes to a temporary file next to the
/// target, which then replaces it by a rename. If anything fails, the old
/// file is untouched and the temporary file (made by ModLab) is removed.
pub fn write(path: &Path, new: &GraphicsSettings) -> io::Result<()> {
    write_with(path, new, &|from, to| fs::rename(from, to))
}

/// Name of the temporary file written next to `path` before the rename.
fn temp_sibling(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".modlab-tmp");
    path.with_file_name(name)
}

/// [`write`] with the final rename given, so a test can make it fail.
fn write_with(
    path: &Path,
    new: &GraphicsSettings,
    rename: &dyn Fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let existing = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };

    let mut out: Vec<String> = Vec::new();
    let mut written = [false; KEYS.len()];
    let mut in_display = false;
    let mut saw_display_section = false;

    let append_missing = |out: &mut Vec<String>, written: &mut [bool; KEYS.len()]| {
        for (i, key) in KEYS.iter().enumerate() {
            if !written[i] {
                if let Some(rendered) = render_key(key, new) {
                    out.push(rendered);
                }
                written[i] = true;
            }
        }
    };

    for line in existing.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if in_display {
                append_missing(&mut out, &mut written);
            }
            in_display = trimmed.eq_ignore_ascii_case(SECTION);
            if in_display {
                saw_display_section = true;
            }
            out.push(line.to_string());
            continue;
        }
        if in_display {
            if let Some((key, _)) = trimmed.split_once('=') {
                if let Some(i) = KEYS.iter().position(|k| *k == key.trim()) {
                    if let Some(rendered) = render_key(KEYS[i], new) {
                        written[i] = true;
                        out.push(rendered);
                        continue;
                    }
                }
            }
        }
        out.push(line.to_string());
    }
    if in_display {
        append_missing(&mut out, &mut written);
    }
    if !saw_display_section {
        out.push(SECTION.to_string());
        append_missing(&mut out, &mut written);
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = temp_sibling(path);
    let result = fs::File::create(&tmp)
        .and_then(|mut file| {
            file.write_all((out.join("\r\n") + "\r\n").as_bytes())?;
            file.sync_all()
        })
        .and_then(|()| rename(&tmp, path));
    if result.is_err() {
        // The temporary file is ModLab's own: the only thing it removes.
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn bad_key(key: &str) -> String {
    format!("Réglage graphique inconnu : {key}")
}

/// Generic map (camelCase keys, `null` or absent = leave as is) to the typed
/// settings. An unknown key or a value of the wrong type is refused.
fn from_map(map: &modlab_core::game_adapter::GraphicsSettings) -> Result<GraphicsSettings, String> {
    let mut s = GraphicsSettings::default();
    for (key, value) in map {
        if value.is_null() {
            continue;
        }
        let number = || {
            value
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| format!("Valeur invalide pour {key}"))
        };
        let boolean = || {
            value
                .as_bool()
                .ok_or_else(|| format!("Valeur invalide pour {key}"))
        };
        match key.as_str() {
            "width" => s.width = Some(number()?),
            "height" => s.height = Some(number()?),
            "fullscreen" => s.fullscreen = Some(boolean()?),
            "vsync" => s.vsync = Some(boolean()?),
            "antialiasing" => s.antialiasing = Some(number()?),
            "fxaa" => s.fxaa = Some(boolean()?),
            other => return Err(bad_key(other)),
        }
    }
    Ok(s)
}

/// Typed settings to the generic map: every key present, `null` when unset.
fn to_map(s: &GraphicsSettings) -> modlab_core::game_adapter::GraphicsSettings {
    use serde_json::{json, Value};
    let opt = |v: Option<Value>| v.unwrap_or(Value::Null);
    [
        ("width", opt(s.width.map(|v| json!(v)))),
        ("height", opt(s.height.map(|v| json!(v)))),
        ("fullscreen", opt(s.fullscreen.map(|v| json!(v)))),
        ("vsync", opt(s.vsync.map(|v| json!(v)))),
        ("antialiasing", opt(s.antialiasing.map(|v| json!(v)))),
        ("fxaa", opt(s.fxaa.map(|v| json!(v)))),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

const NO_FILE: &str = "SkyrimPrefs.ini introuvable — lance le jeu au moins une fois pour qu'il \
                       le crée, ou renseigne son chemin dans Réglages → Jeux";

/// The contract's read: the file's settings as a generic map.
pub fn read_map(
    ctx: &modlab_core::game_adapter::GraphicsContext<'_>,
) -> Result<modlab_core::game_adapter::GraphicsSettings, String> {
    let path = ctx.file.ok_or_else(|| NO_FILE.to_string())?;
    read(path).map(|s| to_map(&s)).map_err(|e| e.to_string())
}

/// The contract's write: the previous file is set aside under the data root,
/// then written atomically; returns what the file now says.
pub fn write_map(
    ctx: &modlab_core::game_adapter::GraphicsContext<'_>,
    settings: &modlab_core::game_adapter::GraphicsSettings,
) -> Result<modlab_core::game_adapter::GraphicsSettings, String> {
    let path = ctx.file.ok_or_else(|| NO_FILE.to_string())?;
    let typed = from_map(settings)?;
    backup_aside(ctx.data_root, path)
        .map_err(|e| format!("Impossible de sauvegarder SkyrimPrefs.ini : {e}"))?;
    write(path, &typed).map_err(|e| e.to_string())?;
    read_map(ctx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_known_display_keys_and_ignores_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("SkyrimPrefs.ini");
        fs::write(
            &path,
            "[General]\r\nsLanguage=fr\r\n\r\n[Display]\r\niSize W=2560\r\niSize H=1440\r\nbFull Screen=0\r\niPresentInterval=1\r\niMultiSample=4\r\nbFXAAEnabled=1\r\nfSomeUnknownKnob=0.5\r\n\r\n[Audio]\r\nfMasterVolume=1\r\n",
        )
        .unwrap();

        let s = read(&path).unwrap();
        assert_eq!(s.width, Some(2560));
        assert_eq!(s.height, Some(1440));
        assert_eq!(s.fullscreen, Some(false));
        assert_eq!(s.vsync, Some(true));
        assert_eq!(s.antialiasing, Some(4));
        assert_eq!(s.fxaa, Some(true));
    }

    #[test]
    fn missing_file_reads_as_all_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("SkyrimPrefs.ini");
        assert_eq!(read(&path).unwrap(), GraphicsSettings::default());
    }

    #[test]
    fn write_updates_only_the_targeted_keys_and_preserves_everything_else() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("SkyrimPrefs.ini");
        fs::write(
            &path,
            "[General]\r\nsLanguage=fr\r\n\r\n[Display]\r\niSize W=1920\r\niSize H=1080\r\nbFull Screen=1\r\nfSomeUnknownKnob=0.5\r\n\r\n[Audio]\r\nfMasterVolume=1\r\n",
        )
        .unwrap();

        write(
            &path,
            &GraphicsSettings {
                width: Some(2560),
                height: Some(1440),
                fullscreen: None,
                vsync: Some(true),
                antialiasing: Some(8),
                fxaa: Some(false),
            },
        )
        .unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("sLanguage=fr"), "{text}");
        assert!(text.contains("iSize W=2560"), "{text}");
        assert!(text.contains("iSize H=1440"), "{text}");
        assert!(text.contains("bFull Screen=1"), "left untouched: {text}");
        assert!(text.contains("fSomeUnknownKnob=0.5"), "{text}");
        assert!(text.contains("fMasterVolume=1"), "{text}");
        assert!(text.contains("iPresentInterval=1"), "{text}");
        assert!(text.contains("iMultiSample=8"), "{text}");
        assert!(text.contains("bFXAAEnabled=0"), "{text}");

        let read_back = read(&path).unwrap();
        assert_eq!(read_back.width, Some(2560));
        assert_eq!(
            read_back.fullscreen,
            Some(true),
            "untouched value read back correctly"
        );
    }

    #[test]
    fn write_creates_the_file_and_section_when_neither_exists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("SkyrimPrefs.ini");

        write(
            &path,
            &GraphicsSettings {
                width: Some(1920),
                height: Some(1080),
                fullscreen: Some(true),
                vsync: Some(false),
                antialiasing: Some(0),
                fxaa: Some(false),
            },
        )
        .unwrap();

        let s = read(&path).unwrap();
        assert_eq!(
            s,
            GraphicsSettings {
                width: Some(1920),
                height: Some(1080),
                fullscreen: Some(true),
                vsync: Some(false),
                antialiasing: Some(0),
                fxaa: Some(false),
            }
        );
    }

    #[test]
    fn backup_aside_copies_existing_prefs_under_data_root() {
        let data = tempfile::tempdir().unwrap();
        let prefs_dir = tempfile::tempdir().unwrap();
        let prefs = prefs_dir.path().join("SkyrimPrefs.ini");
        fs::write(&prefs, b"[Display]\r\niSize W=1920\r\n").unwrap();

        let dest = backup_aside(data.path(), &prefs).unwrap().unwrap();

        assert!(dest.starts_with(data.path().join("backup").join("prefs")));
        assert_eq!(fs::read(&dest).unwrap(), b"[Display]\r\niSize W=1920\r\n");
        assert!(
            backup_aside(data.path(), &prefs_dir.path().join("missing.ini"))
                .unwrap()
                .is_none()
        );
    }

    // ---- Lot E-0 characterization. ----

    fn some_settings() -> GraphicsSettings {
        GraphicsSettings {
            width: Some(2560),
            ..GraphicsSettings::default()
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn write_goes_through_a_temporary_that_replaces_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("SkyrimPrefs.ini");
        fs::write(&path, "[Display]\r\niSize W=1920\r\n").unwrap();
        let seen = std::cell::RefCell::new(Vec::new());

        write_with(&path, &some_settings(), &|from, to| {
            // At rename time the temporary holds the new text, the target
            // still holds the old one.
            seen.borrow_mut().push((
                from.to_path_buf(),
                fs::read_to_string(from).unwrap(),
                fs::read_to_string(to).unwrap(),
            ));
            fs::rename(from, to)
        })
        .unwrap();

        let seen = seen.into_inner();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, dir.path().join("SkyrimPrefs.ini.modlab-tmp"));
        assert!(seen[0].1.contains("iSize W=2560"));
        assert!(seen[0].2.contains("iSize W=1920"));
        assert_eq!(names(dir.path()), ["SkyrimPrefs.ini"]);
        assert!(fs::read_to_string(&path).unwrap().contains("iSize W=2560"));
    }

    #[test]
    fn a_failing_rename_leaves_the_old_file_and_no_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("SkyrimPrefs.ini");
        let original = b"[Display]\r\niSize W=1920\r\n";
        fs::write(&path, original).unwrap();

        let result = write_with(&path, &some_settings(), &|_, _| {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "refused"))
        });

        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(names(dir.path()), ["SkyrimPrefs.ini"]);
    }

    #[cfg(windows)]
    #[test]
    fn a_write_refused_by_the_file_system_leaves_the_old_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("SkyrimPrefs.ini");
        let original = b"[Display]\r\niSize W=1920\r\n";
        fs::write(&path, original).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&path, perms.clone()).unwrap();

        // Windows refuses to replace a read-only file by a rename.
        let result = write(&path, &some_settings());

        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        fs::set_permissions(&path, perms).unwrap();
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(names(dir.path()), ["SkyrimPrefs.ini"]);
    }

    #[test]
    fn the_map_round_trips_and_refuses_what_it_does_not_know() {
        use modlab_core::game_adapter::GraphicsContext;
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let path = dir.path().join("SkyrimPrefs.ini");
        fs::write(&path, "[Display]\r\nbFull Screen=1\r\n").unwrap();
        let ctx = GraphicsContext {
            file: Some(&path),
            data_root: data.path(),
        };

        let before = read_map(&ctx).unwrap();
        assert_eq!(before["fullscreen"], json!(true));
        assert_eq!(before["width"], serde_json::Value::Null);

        let mut change = modlab_core::game_adapter::GraphicsSettings::new();
        change.insert("width".into(), json!(2560));
        change.insert("fxaa".into(), serde_json::Value::Null);
        let after = write_map(&ctx, &change).unwrap();
        assert_eq!(after["width"], json!(2560));
        assert_eq!(after["fullscreen"], json!(true), "untouched");
        assert!(data.path().join("backup").join("prefs").is_dir());

        for (key, value) in [("nope", json!(1)), ("width", json!("wide"))] {
            let mut bad = modlab_core::game_adapter::GraphicsSettings::new();
            bad.insert(key.into(), value);
            assert!(write_map(&ctx, &bad).is_err(), "{key}");
        }
        let none = GraphicsContext {
            file: None,
            data_root: data.path(),
        };
        assert!(read_map(&none).unwrap_err().contains("introuvable"));
    }
}
