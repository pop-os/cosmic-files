// SPDX-License-Identifier: GPL-3.0-only

use std::collections::HashSet;
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaseMode {
    Lower,
    Upper,
    Title,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BulkRenameRule {
    FindReplace {
        find: String,
        replace: String,
        use_regex: bool,
    },
    Numbering {
        prefix: String,
        start: usize,
        step: usize,
        pad: usize,
    },
    Case(CaseMode),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BulkRenamePreview {
    pub original: PathBuf,
    pub target: PathBuf,
    pub conflict: bool,
}

pub fn preview_renames(paths: &[PathBuf], rule: &BulkRenameRule) -> Vec<BulkRenamePreview> {
    let regex_opt = match rule {
        BulkRenameRule::FindReplace {
            find,
            use_regex: true,
            ..
        } if !find.is_empty() => regex::Regex::new(find).ok(),
        _ => None,
    };

    let mut targets: Vec<PathBuf> = Vec::with_capacity(paths.len());
    for (idx, path) in paths.iter().enumerate() {
        let parent = path.parent();
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();

        let new_name = match rule {
            BulkRenameRule::FindReplace {
                find,
                replace,
                use_regex,
            } => {
                if *use_regex {
                    if let Some(re) = &regex_opt {
                        re.replace_all(file_name, replace.as_str()).into_owned()
                    } else {
                        file_name.to_string()
                    }
                } else if find.is_empty() {
                    file_name.to_string()
                } else {
                    file_name.replace(find.as_str(), replace.as_str())
                }
            }
            BulkRenameRule::Numbering {
                prefix,
                start,
                step,
                pad,
            } => {
                let num = start.saturating_add(idx.saturating_mul(*step));
                let ext = path.extension().and_then(|e| e.to_str());
                match ext {
                    Some(e) if !e.is_empty() => format!("{prefix}{num:0>pad$}.{e}"),
                    _ => format!("{prefix}{num:0>pad$}"),
                }
            }
            BulkRenameRule::Case(mode) => transform_case(file_name, *mode),
        };

        let target = match parent {
            Some(p) => p.join(new_name),
            None => PathBuf::from(new_name),
        };
        targets.push(target);
    }

    let mut seen = HashSet::with_capacity(targets.len());
    let mut duplicates = HashSet::new();
    for t in &targets {
        if !seen.insert(t) {
            duplicates.insert(t.clone());
        }
    }

    paths
        .iter()
        .zip(targets)
        .map(|(original, target)| {
            let conflict = duplicates.contains(&target) || (&target != original && target.exists());
            BulkRenamePreview {
                original: original.clone(),
                target,
                conflict,
            }
        })
        .collect()
}

fn transform_case(name: &str, mode: CaseMode) -> String {
    match mode {
        CaseMode::Lower => name.to_lowercase(),
        CaseMode::Upper => name.to_uppercase(),
        CaseMode::Title => {
            let mut out = String::with_capacity(name.len());
            let mut cap_next = true;
            for ch in name.chars() {
                if ch.is_alphanumeric() {
                    if cap_next {
                        out.extend(ch.to_uppercase());
                        cap_next = false;
                    } else {
                        out.extend(ch.to_lowercase());
                    }
                } else {
                    cap_next = true;
                    out.push(ch);
                }
            }
            out
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbering_preserves_extension_and_detects_no_conflict() {
        let paths = vec![
            PathBuf::from("/tmp/nonexistent_dir_a/img1.jpg"),
            PathBuf::from("/tmp/nonexistent_dir_a/img2.jpg"),
        ];
        let previews = preview_renames(
            &paths,
            &BulkRenameRule::Numbering {
                prefix: "photo_".into(),
                start: 1,
                step: 1,
                pad: 3,
            },
        );
        assert_eq!(
            previews[0].target,
            PathBuf::from("/tmp/nonexistent_dir_a/photo_001.jpg")
        );
        assert_eq!(
            previews[1].target,
            PathBuf::from("/tmp/nonexistent_dir_a/photo_002.jpg")
        );
        assert!(!previews[0].conflict);
        assert!(!previews[1].conflict);
    }

    #[test]
    fn duplicate_targets_are_flagged_as_conflicts() {
        let paths = vec![
            PathBuf::from("/tmp/nonexistent_dir_b/a.txt"),
            PathBuf::from("/tmp/nonexistent_dir_b/b.txt"),
        ];
        let previews = preview_renames(
            &paths,
            &BulkRenameRule::FindReplace {
                find: "a".into(),
                replace: "b".into(),
                use_regex: false,
            },
        );
        assert!(previews[0].conflict);
        assert!(previews[1].conflict);
    }
}
