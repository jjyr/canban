use crate::{AppServer, strp};
use anyhow::{Context, Result, ensure};
use canban_context::{FsDurability, digest};
use canban_types::{WorkspaceFile, WorkspaceFileMatch, WorkspaceFileSave};
use serde_json::Value;
use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

const MAX_FILE_BYTES: usize = 1024 * 1024;
const MAX_SEARCH_ENTRIES: usize = 24_000;
const MAX_RESULTS: usize = 40;

fn absolute_target(directory: &str, path: &str) -> Result<PathBuf> {
    let path = Path::new(path);
    if path.is_absolute() {
        return Ok(path.to_owned());
    }
    let directory = Path::new(directory);
    ensure!(
        directory.is_absolute(),
        "An absolute workspace directory is required"
    );
    Ok(directory.join(path))
}

fn read_text(path: &Path) -> Result<WorkspaceFile> {
    let metadata = path.metadata()?;
    ensure!(
        metadata.is_file(),
        "The path does not identify a regular file"
    );
    ensure!(
        metadata.len() <= MAX_FILE_BYTES as u64,
        "File exceeds 1 MiB"
    );
    let mut bytes = Vec::new();
    File::open(path)?
        .take((MAX_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_FILE_BYTES, "File exceeds 1 MiB");
    ensure!(!bytes.contains(&0), "The file contains binary data");
    let revision = digest(&bytes);
    let text = String::from_utf8(bytes).context("The file is not UTF-8 text")?;
    let path = path
        .to_str()
        .context("The file path is not UTF-8")?
        .to_owned();
    Ok(WorkspaceFile {
        path,
        text,
        revision,
    })
}

fn candidate(path: &Path, root: &Path) -> Option<WorkspaceFileMatch> {
    Some(WorkspaceFileMatch {
        path: path.to_str()?.to_owned(),
        label: path.strip_prefix(root).unwrap_or(path).to_str()?.to_owned(),
    })
}

fn search(directory: &str, query: &str) -> Result<Vec<WorkspaceFileMatch>> {
    let exact = absolute_target(directory, query)?;
    let root = Path::new(directory);
    if Path::new(query).is_absolute() {
        return Ok(if exact.is_file() {
            candidate(&exact, root).into_iter().collect()
        } else {
            Vec::new()
        });
    }
    ensure!(root.is_dir(), "Workspace directory is unavailable");
    let exact_match = (!query.is_empty() && exact.is_file())
        .then(|| candidate(&exact, root))
        .flatten();
    let query = query.to_lowercase();
    let mut pending = VecDeque::from([root.to_path_buf()]);
    let mut results = Vec::new();
    let mut remaining = MAX_SEARCH_ENTRIES;
    while let Some(dir) = pending.pop_front() {
        let reader = match fs::read_dir(&dir) {
            Ok(reader) => reader,
            Err(error) if dir == root => return Err(error.into()),
            Err(_) => continue,
        };
        // Truncate by name rather than by enumeration order so a bounded search
        // returns the same results on filesystems with different directory order.
        let mut entries = BTreeMap::new();
        for entry in reader.flatten() {
            entries.insert(entry.file_name(), entry);
            if entries.len() > remaining {
                entries.pop_last();
            }
        }
        remaining = remaining.saturating_sub(entries.len());
        for (name, entry) in entries {
            let Some(name) = name.to_str() else { continue };
            if matches!(
                name,
                ".git" | ".canban" | ".local" | "target" | "node_modules"
            ) || name.starts_with(".canban-save-")
            {
                continue;
            }
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                pending.push_back(path);
            } else if (kind.is_file() || kind.is_symlink() && path.is_file())
                && let Some(item) = candidate(&path, root)
            {
                let name = name.to_lowercase();
                let label = item.label.to_lowercase();
                let score = if label == query {
                    0
                } else if name == query {
                    1
                } else if name.starts_with(&query) {
                    2
                } else if label.contains(&query) {
                    3
                } else {
                    continue;
                };
                results.push((score, item));
            }
        }
        if remaining == 0 {
            break;
        }
    }
    if let Some(item) = exact_match
        && !results.iter().any(|(_, found)| found.path == item.path)
    {
        results.push((0, item));
    }
    results.sort_unstable_by(|a, b| (a.0, &a.1.label).cmp(&(b.0, &b.1.label)));
    Ok(results
        .into_iter()
        .take(MAX_RESULTS)
        .map(|(_, item)| item)
        .collect())
}

impl AppServer {
    pub(super) fn workspace_file_search(&self, p: Value) -> Result<Value> {
        self.check_failpoint("workspace.files.search")?;
        let directory = strp(&p, "directory")?;
        let query = p["query"].as_str().unwrap_or_default();
        Ok(serde_json::to_value(search(directory, query)?)?)
    }

    pub(super) fn workspace_file_read(&self, p: Value) -> Result<Value> {
        self.check_failpoint("workspace.files.read")?;
        let path = strp(&p, "path")?;
        let directory = p["directory"].as_str().unwrap_or_default();
        let canonical = absolute_target(directory, path)?
            .canonicalize()
            .with_context(|| format!("Cannot open {path}"))?;
        Ok(serde_json::to_value(read_text(&canonical)?)?)
    }

    pub(super) fn workspace_file_save(&self, p: Value) -> Result<Value> {
        let path = absolute_target("", strp(&p, "path")?)?.canonicalize()?;
        let expected = strp(&p, "revision")?;
        let text = p["text"].as_str().context("Missing file text")?;
        ensure!(text.len() <= MAX_FILE_BYTES, "File exceeds 1 MiB");
        ensure!(!text.contains('\0'), "The file contains binary data");

        let _write = self.workspace_file_writes.lock().unwrap();
        let current = read_text(&path)?;
        let revision = digest(text.as_bytes());
        let receipt = if current.revision == revision {
            WorkspaceFileSave::Saved { revision }
        } else if current.revision != expected {
            WorkspaceFileSave::Changed { file: current }
        } else {
            let parent = path.parent().context("The file has no parent directory")?;
            let staged = parent.join(format!(".canban-save-{}", self.next_id()));
            let mut output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&staged)?;
            let publish = (|| -> Result<WorkspaceFileSave> {
                let metadata = path.metadata()?;
                output.set_permissions(metadata.permissions())?;
                output.write_all(text.as_bytes())?;
                if self.fs_durability == FsDurability::Full {
                    output.sync_all()?;
                }
                drop(output);
                self.check_failpoint("workspace.files.before_replace")?;
                let latest = read_text(&path)?;
                if latest.revision != expected {
                    return Ok(WorkspaceFileSave::Changed { file: latest });
                }
                fs::rename(&staged, &path)?;
                if self.fs_durability == FsDurability::Full {
                    File::open(parent)?.sync_all()?;
                }
                Ok(WorkspaceFileSave::Saved { revision })
            })();
            if !matches!(publish, Ok(WorkspaceFileSave::Saved { .. })) {
                let _ = fs::remove_file(&staged);
            }
            publish?
        };
        Ok(serde_json::to_value(receipt)?)
    }
}
