//! ACP backend-driven project skill discovery (`SKILL.md`).
//!
//! Each ACP backend declares only the workspace-relative skill directories it
//! actually supports via [`AcpSkillDiscovery`], avoiding broad cross-tool
//! filesystem scans while providing instant, deterministic project skill
//! discovery for slash-command completion.

use std::{
    collections::BTreeSet,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

use crate::{launch::AcpBackendKind, protocol::AcpAvailableCommand};

/// Maximum number of project-scoped skills returned from a single workspace scan.
pub const MAX_PROJECT_SKILLS: usize = 200;

/// Maximum bytes read from a single `SKILL.md` file while extracting frontmatter.
const MAX_SKILL_FILE_BYTES: u64 = 64 * 1024;

/// Abstraction describing how an ACP backend recommends project-scoped skill
/// locations inside a workspace directory.
pub trait AcpSkillDiscovery {
    /// Ordered workspace-relative directories containing `<skill>/SKILL.md`
    /// entries for this ACP backend (highest priority first).
    fn project_skill_dirs(&self) -> &'static [&'static str];

    /// Resolves concrete candidate skill root directories under `workspace_dir`.
    fn project_skill_roots(&self, workspace_dir: &Path) -> Vec<PathBuf> {
        self.project_skill_dirs()
            .iter()
            .map(|rel| workspace_dir.join(rel))
            .collect()
    }
}

impl AcpSkillDiscovery for AcpBackendKind {
    fn project_skill_dirs(&self) -> &'static [&'static str] {
        match self {
            Self::Agy => &[".agents/skills", ".gemini/skills"],
            Self::Codex => &[".agents/skills", ".codex/skills"],
            Self::Pi => &[".pi/skills", ".agents/skills"],
        }
    }
}

/// Discovers project-scoped skills under `workspace_dir` using only the
/// directories recommended by `discovery`.
///
/// Results follow `discovery`'s directory precedence, are sorted
/// deterministically by skill folder name within each directory, deduplicated
/// case-insensitively (first match wins), and tagged with `kind = "skill"` and
/// `scope = "project"`.
pub fn discover_project_skills<D: AcpSkillDiscovery + ?Sized>(
    discovery: &D,
    workspace_dir: &Path,
) -> Vec<AcpAvailableCommand> {
    if !workspace_dir.is_dir() {
        return Vec::new();
    }

    let mut seen = BTreeSet::new();
    let mut skills = Vec::new();

    for root in discovery.project_skill_roots(workspace_dir) {
        if skills.len() >= MAX_PROJECT_SKILLS {
            break;
        }
        let Ok(read_dir) = std::fs::read_dir(&root) else {
            continue;
        };

        let mut entries: Vec<(String, PathBuf)> = read_dir
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().to_str()?.trim().to_owned();
                if name.is_empty() || name.starts_with('.') {
                    return None;
                }
                let path = entry.path();
                if !path.is_dir() {
                    return None;
                }
                Some((name, path))
            })
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        for (dir_name, dir_path) in entries {
            if skills.len() >= MAX_PROJECT_SKILLS {
                break;
            }
            let skill_file = dir_path.join("SKILL.md");
            let Some(raw) = read_skill_file_bounded(&skill_file) else {
                continue;
            };
            let parsed = parse_skill_frontmatter(&raw);
            let raw_name = parsed.name.as_deref().unwrap_or(dir_name.as_str());
            let name = raw_name.trim().trim_start_matches('/').trim();
            if name.is_empty() {
                continue;
            }
            if !seen.insert(name.to_ascii_lowercase()) {
                continue;
            }
            skills.push(AcpAvailableCommand {
                name: name.to_owned(),
                description: parsed.description,
                input_hint: None,
                kind: Some("skill".to_owned()),
                scope: Some("project".to_owned()),
            });
        }
    }

    skills
}

fn read_skill_file_bounded(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut buf = Vec::with_capacity(meta.len().min(MAX_SKILL_FILE_BYTES) as usize);
    file.take(MAX_SKILL_FILE_BYTES).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

#[derive(Default)]
struct SkillFrontmatter {
    name: Option<String>,
    description: String,
}

fn parse_skill_frontmatter(raw: &str) -> SkillFrontmatter {
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut lines = trimmed.lines();
    let Some(first) = lines.next() else {
        return SkillFrontmatter::default();
    };
    if first.trim() != "---" {
        return SkillFrontmatter::default();
    }

    let mut fm_lines = Vec::new();
    let mut closed = false;
    for line in lines {
        let t = line.trim();
        if t == "---" || t == "..." {
            closed = true;
            break;
        }
        fm_lines.push(line);
    }
    if !closed {
        return SkillFrontmatter::default();
    }

    let mut out = SkillFrontmatter::default();
    let mut idx = 0usize;
    while idx < fm_lines.len() {
        let line = fm_lines[idx];
        let trimmed_line = line.trim();
        if trimmed_line.is_empty()
            || trimmed_line.starts_with('#')
            || line.starts_with(' ')
            || line.starts_with('\t')
        {
            idx += 1;
            continue;
        }
        let Some((raw_key, raw_val)) = line.split_once(':') else {
            idx += 1;
            continue;
        };
        let key = raw_key.trim();
        let val = raw_val.trim();
        if key != "name" && key != "description" {
            idx += 1;
            continue;
        }

        let resolved = if is_yaml_block_scalar(val) {
            let mut block_parts = Vec::new();
            idx += 1;
            while idx < fm_lines.len() {
                let next = fm_lines[idx];
                if next.trim().is_empty() {
                    idx += 1;
                    continue;
                }
                if next.starts_with(' ') || next.starts_with('\t') {
                    block_parts.push(next.trim());
                    idx += 1;
                } else {
                    break;
                }
            }
            block_parts.join(" ")
        } else {
            idx += 1;
            unquote_yaml_scalar(val)
        };

        if key == "name" {
            if !resolved.is_empty() {
                out.name = Some(resolved);
            }
        } else if key == "description" {
            out.description = collapse_whitespace(&resolved);
        }
    }

    out
}

fn is_yaml_block_scalar(val: &str) -> bool {
    matches!(val, "|" | "|-" | "|+" | ">" | ">-" | ">+")
}

fn unquote_yaml_scalar(val: &str) -> String {
    let trimmed = val.trim();
    if trimmed.len() >= 2 {
        if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            return inner
                .replace("\\\"", "\"")
                .replace("\\\\", "\\")
                .trim()
                .to_owned();
        }
        if let Some(inner) = trimmed
            .strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
        {
            return inner.replace("''", "'").trim().to_owned();
        }
    }
    trimmed.to_owned()
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}
