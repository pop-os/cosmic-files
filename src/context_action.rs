// SPDX-License-Identifier: GPL-3.0-only

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::mime_app;
use crate::spawn_detached::spawn_detached;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum ContextActionSelection {
    #[default]
    #[serde(alias = "any")]
    Any,
    #[serde(alias = "files")]
    Files,
    #[serde(alias = "folders")]
    Folders,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct ContextActionPreset {
    pub name: String,
    pub confirm: bool,
    pub selection: ContextActionSelection,
    pub steps: Vec<String>,
}

impl ContextActionPreset {
    pub fn matches_selection(&self, selected: usize, selected_dir: usize) -> bool {
        if selected == 0 {
            return false;
        }

        match self.selection {
            ContextActionSelection::Any => true,
            ContextActionSelection::Files => selected_dir == 0,
            ContextActionSelection::Folders => selected_dir == selected,
        }
    }

    pub fn run(&self, paths: &[PathBuf]) {
        if self.steps.is_empty() {
            log::warn!("context action {:?} has no steps", self.name);
            return;
        }

        for step in &self.steps {
            let Some(commands) = mime_app::exec_to_command(step, &self.name, None, paths) else {
                log::warn!(
                    "failed to parse context action {:?}: invalid Exec {:?}",
                    self.name,
                    step
                );
                return;
            };

            for mut command in commands {
                if let Err(err) = spawn_detached(&mut command) {
                    log::warn!(
                        "failed to run context action {:?} step {:?}: {}",
                        self.name,
                        step,
                        err
                    );
                    return;
                }
            }
        }
    }
}

pub fn run(actions: &[ContextActionPreset], action: usize, paths: &[PathBuf]) {
    if let Some(preset) = actions.get(action) {
        preset.run(paths);
    } else {
        log::warn!("invalid context action index `{action}`");
    }
}

/// Parse a `.nemo_action` INI file into a `ContextActionPreset`.
pub fn parse_nemo_action(contents: &str) -> Option<ContextActionPreset> {
    let mut in_section = false;
    let mut name: Option<String> = None;
    let mut exec: Option<String> = None;
    let mut selection = ContextActionSelection::Any;

    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_section = line == "[Nemo Action]";
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some((key, val)) = line.split_once('=') {
            let key = key.trim();
            let val = val.trim();
            match key {
                "Name" if name.is_none() => name = Some(val.to_string()),
                "Exec" => exec = Some(val.to_string()),
                "Selection" => {
                    selection = match val.to_ascii_lowercase().as_str() {
                        "s" | "m" | "any" => ContextActionSelection::Any,
                        "none" => ContextActionSelection::Any,
                        _ => ContextActionSelection::Any,
                    };
                }
                "Extensions"
                    if val.eq_ignore_ascii_case("dir;") || val.eq_ignore_ascii_case("dir") =>
                {
                    selection = ContextActionSelection::Folders;
                }
                _ => {}
            }
        }
    }

    Some(ContextActionPreset {
        name: name?,
        confirm: false,
        selection,
        steps: vec![exec?],
    })
}

/// Load `.nemo_action` files from user & system Nemo action directories.
pub fn load_nemo_actions() -> Vec<ContextActionPreset> {
    let mut dirs = Vec::new();
    if let Some(data_dir) = dirs::data_local_dir() {
        dirs.push(data_dir.join("nemo/actions"));
    }
    dirs.push(PathBuf::from("/usr/share/nemo/actions"));

    let mut presets = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("nemo_action")
                && let Ok(contents) = std::fs::read_to_string(&path)
                && let Some(preset) = parse_nemo_action(&contents)
            {
                presets.push(preset);
            }
        }
    }
    presets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nemo_action_file() {
        let sample = r#"
[Nemo Action]
Name=Open in VS Code
Exec=code %F
Selection=any
Extensions=dir;
"#;
        let preset = parse_nemo_action(sample).expect("should parse nemo_action");
        assert_eq!(preset.name, "Open in VS Code");
        assert_eq!(preset.steps, vec!["code %F".to_string()]);
        assert_eq!(preset.selection, ContextActionSelection::Folders);
    }
}
