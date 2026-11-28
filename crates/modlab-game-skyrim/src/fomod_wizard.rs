//! What the FOMOD wizard shows, settled against the branch it installs
//! into: plugin types, which steps are visible, which options are locked.
//!
//! The types serialize to exactly what the interface reads (`ui/src/api.ts`,
//! `FomodModule`). Reading the branch needs the database, so [`Branch::read`]
//! takes the `Core` while the caller holds its lock; showing the screen and
//! installing do not.

use std::path::Path;

use modlab_core::game_adapter::BranchFileState;
use modlab_core::game_paths::resolve_slot;
use modlab_core::install_flow::GuidedBranch;
use modlab_core::{loadout, Core};
use serde::Serialize;

use crate::fomod;
use crate::SkyrimAdapter;

/// One screen of the wizard, already settled against the branch.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FomodPluginDto {
    pub id: String,
    pub name: String,
    pub description: String,
    pub image: Option<String>,
    /// `"required"`, `"optional"`, `"recommended"`, `"not-usable"` or `"could-be-usable"`.
    pub type_name: String,
    pub selected: bool,
    pub locked: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FomodGroupDto {
    pub id: String,
    pub name: String,
    /// `"select-exactly-one"`, `"select-at-most-one"`, `"select-at-least-one"`,
    /// `"select-any"` or `"select-all"`.
    pub group_type: String,
    /// French sentence when the group is visible and its rule is not met.
    pub hint: Option<String>,
    pub plugins: Vec<FomodPluginDto>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FomodStepDto {
    pub id: String,
    pub name: String,
    pub visible: bool,
    pub groups: Vec<FomodGroupDto>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FomodImageDto {
    pub path: String,
    pub show: bool,
    pub height: Option<u32>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FomodModuleDto {
    pub name: String,
    pub image: Option<FomodImageDto>,
    pub steps: Vec<FomodStepDto>,
}

/// Enabled mods and the game `Data/` folder, plus the executable version
/// when it can be read.
pub struct Branch {
    snapshot: fomod::BranchSnapshot,
    version: Option<String>,
}

impl Branch {
    /// Read the branch. The caller holds the database lock. `exe` is the
    /// game executable, when the host knows where it is.
    pub fn read(core: &Core, loadout_id: i64, exe: Option<&Path>) -> Result<Self, String> {
        let rows = loadout::entries(core, loadout_id).map_err(|e| e.to_string())?;
        let mut enabled = Vec::new();
        let mut disabled = Vec::new();
        for row in rows {
            if row.status != loadout::STATUS_INSTALLED {
                continue;
            }
            if row.enabled {
                enabled.push(row.source_path);
            } else {
                disabled.push(row.source_path);
            }
        }
        let data_dir = resolve_slot(core, &SkyrimAdapter, "data_dir");
        let version = exe.and_then(crate::skse::read_exe_version).map(|version| {
            format!(
                "{}.{}.{}.{}",
                version.major, version.minor, version.build, version.revision
            )
        });
        Ok(Self {
            snapshot: fomod::BranchSnapshot::new(data_dir, enabled, disabled),
            version,
        })
    }

    /// The wizard screen for `content_root` (an extracted archive whose shape
    /// was reported as `"fomod"`) and the plugin ids checked so far.
    pub fn present(
        &self,
        content_root: &Path,
        picked: &[String],
        mode: fomod::SelectionMode,
    ) -> Result<FomodModuleDto, String> {
        let module = read_fomod_module(content_root)?;
        let env = fomod::FomodEnv {
            file_state: &|file| self.snapshot.state(file),
            game_version: self.version.as_deref(),
        };
        let view = fomod::evaluate(&module, picked, &env, mode);
        Ok(module_dto(&module, &view))
    }

    /// What the Core hands to the game's guided installer.
    #[must_use]
    pub fn into_guided(self) -> GuidedBranch {
        let Self { snapshot, version } = self;
        GuidedBranch::new(move |file| branch_file_state(&snapshot, file), version)
    }
}

fn read_fomod_module(content_root: &Path) -> Result<fomod::Module, String> {
    let config_path = fomod::find_module_config(content_root)
        .ok_or_else(|| "fomod/ModuleConfig.xml introuvable dans l'archive".to_string())?;
    fomod::read_module_config(&config_path)
}

fn group_type_id(t: fomod::GroupType) -> &'static str {
    match t {
        fomod::GroupType::SelectExactlyOne => "select-exactly-one",
        fomod::GroupType::SelectAtMostOne => "select-at-most-one",
        fomod::GroupType::SelectAtLeastOne => "select-at-least-one",
        fomod::GroupType::SelectAny => "select-any",
        fomod::GroupType::SelectAll => "select-all",
    }
}

fn branch_file_state(snapshot: &fomod::BranchSnapshot, file: &str) -> BranchFileState {
    match snapshot.state(file) {
        fomod::FileState::Active => BranchFileState::Active,
        fomod::FileState::Inactive => BranchFileState::Inactive,
        fomod::FileState::Missing => BranchFileState::Missing,
    }
}

fn module_dto(module: &fomod::Module, view: &fomod::View) -> FomodModuleDto {
    FomodModuleDto {
        name: module.name.clone(),
        image: module.image.as_ref().map(|image| FomodImageDto {
            path: image.path.clone(),
            show: image.show,
            height: image.height,
        }),
        steps: module
            .steps
            .iter()
            .map(|step| FomodStepDto {
                id: step.id.clone(),
                name: step.name.clone(),
                visible: view
                    .steps
                    .iter()
                    .find(|item| item.id == step.id)
                    .is_some_and(|item| item.visible),
                groups: step
                    .groups
                    .iter()
                    .map(|group| FomodGroupDto {
                        id: group.id.clone(),
                        name: group.name.clone(),
                        group_type: group_type_id(group.group_type).to_string(),
                        hint: view
                            .groups
                            .iter()
                            .find(|item| item.id == group.id)
                            .and_then(|item| item.hint.clone()),
                        plugins: group
                            .plugins
                            .iter()
                            .map(|plugin| {
                                let state = view.plugins.iter().find(|item| item.id == plugin.id);
                                FomodPluginDto {
                                    id: plugin.id.clone(),
                                    name: plugin.name.clone(),
                                    description: plugin.description.clone(),
                                    image: plugin.image.clone(),
                                    type_name: state
                                        .map(|item| item.type_name.as_str())
                                        .unwrap_or("optional")
                                        .to_string(),
                                    selected: state.is_some_and(|item| item.selected),
                                    locked: state.is_some_and(|item| item.locked),
                                    reason: state.and_then(|item| item.reason.clone()),
                                }
                            })
                            .collect(),
                    })
                    .collect(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const XML: &str = r#"<config>
      <moduleName>Lux</moduleName>
      <installSteps order="Explicit"><installStep name="S">
        <optionalFileGroups order="Explicit">
          <group name="G" type="SelectExactlyOne"><plugins order="Explicit">
            <plugin name="A"><description>d</description>
              <files><file source="a.txt" destination="a.txt"/></files>
              <typeDescriptor><type name="Optional"/></typeDescriptor></plugin>
            <plugin name="B"><files><file source="b.txt" destination="b.txt"/></files>
              <typeDescriptor><type name="Recommended"/></typeDescriptor></plugin>
          </plugins></group>
        </optionalFileGroups>
      </installStep></installSteps>
    </config>"#;

    fn branch() -> Branch {
        Branch {
            snapshot: fomod::BranchSnapshot::new(None, Vec::new(), Vec::new()),
            version: None,
        }
    }

    #[test]
    fn the_screen_serializes_the_way_the_interface_reads_it() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("fomod")).unwrap();
        fs::write(dir.path().join("fomod").join("ModuleConfig.xml"), XML).unwrap();

        let first = branch()
            .present(dir.path(), &[], fomod::SelectionMode::Defaults)
            .unwrap();
        let json = serde_json::to_value(&first).unwrap();

        assert_eq!(json["name"], "Lux");
        let group = &json["steps"][0]["groups"][0];
        assert_eq!(json["steps"][0]["visible"], true);
        assert_eq!(group["groupType"], "select-exactly-one");
        assert_eq!(group["plugins"][0]["typeName"], "optional");
        assert_eq!(group["plugins"][1]["typeName"], "recommended");
        assert_eq!(
            group["plugins"][1]["selected"], true,
            "recommended starts checked"
        );

        let strict = branch()
            .present(dir.path(), &[], fomod::SelectionMode::Strict)
            .unwrap();
        let json = serde_json::to_value(&strict).unwrap();
        let group = &json["steps"][0]["groups"][0];
        assert_eq!(group["plugins"][1]["selected"], false, "not put back");
        assert!(group["hint"].is_string(), "the rule is not met");
    }

    #[test]
    fn a_folder_without_a_module_config_is_a_french_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = branch()
            .present(dir.path(), &[], fomod::SelectionMode::Defaults)
            .unwrap_err();
        assert!(err.contains("ModuleConfig.xml introuvable"), "{err}");
    }
}
