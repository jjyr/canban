use crate::{AppServer, strp};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use canban_context::{FsDurability, digest};
use canban_types::{
    WorkspaceDirEntry, WorkspaceDirList, WorkspaceFile, WorkspaceFileChunk, WorkspaceFileMatch,
    WorkspaceFileSave, WorkspaceFileSaveAs,
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    time::UNIX_EPOCH,
};

const MAX_FILE_BYTES: usize = 1024 * 1024;
const DEFAULT_READ_CHUNK_BYTES: usize = 512 * 1024;
const MAX_READ_CHUNK_BYTES: usize = 1024 * 1024;
const MAX_SEARCH_ENTRIES: usize = 24_000;
const MAX_RESULTS: usize = 40;
const MAX_LIST_ENTRIES: usize = 1000;

fn file_version_token(metadata: &fs::Metadata) -> String {
    let (secs, nanos) = metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos()))
        .unwrap_or((0, 0));
    format!("{}:{secs}:{nanos}", metadata.len())
}

fn read_chunk(path: &Path, offset: u64, max_bytes: usize) -> Result<WorkspaceFileChunk> {
    let mut file = File::open(path)?;
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file(),
        "The path does not identify a regular file"
    );
    ensure!(max_bytes > 0, "Chunk size must be positive");
    let total_size = metadata.len();
    let version = file_version_token(&metadata);
    ensure!(offset <= total_size, "Read offset exceeds file size");
    let target_len = (total_size - offset).min(max_bytes.min(MAX_READ_CHUNK_BYTES) as u64) as usize;
    let mut buf = Vec::with_capacity(target_len);
    if target_len > 0 {
        if offset > 0 {
            file.seek(SeekFrom::Start(offset))?;
        }
        buf.resize(target_len, 0);
        let mut filled = 0;
        while filled < target_len {
            let n = file.read(&mut buf[filled..])?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        buf.truncate(filled);
        if buf.len() < target_len {
            bail!("File changed during download");
        }
    }
    let after = file.metadata()?;
    if after.len() != total_size || file_version_token(&after) != version {
        bail!("File changed during download");
    }
    let next_offset = offset + buf.len() as u64;
    let eof = next_offset >= total_size;
    let path = path
        .to_str()
        .context("The file path is not UTF-8")?
        .to_owned();
    Ok(WorkspaceFileChunk {
        path,
        offset,
        next_offset,
        total_size,
        version,
        data_base64: B64.encode(&buf),
        eof,
    })
}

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

/// Caller authorization boundary for single-file read/download operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FileAccessAuth<'a> {
    /// Authenticated host user (`app.sock` / paired Noise_XX): OS-permission-bound;
    /// absolute paths, relative `../` sibling links, and symlinks are all permitted.
    User,
    /// Sandboxed agent caller: target must resolve strictly inside `workspace_root`.
    #[allow(dead_code)]
    Agent { workspace_root: &'a Path },
}

/// Shared path resolver for single-file reads (`workspace.file.read` and
/// `workspace.file.read_chunk`), enforcing containment strictly according to `auth`.
fn resolve_readable_file(
    auth: FileAccessAuth<'_>,
    directory: &str,
    raw_path: &str,
) -> Result<PathBuf> {
    match auth {
        FileAccessAuth::User => absolute_target(directory, raw_path)?
            .canonicalize()
            .with_context(|| format!("Cannot open {raw_path}")),
        FileAccessAuth::Agent { workspace_root } => {
            ensure!(
                workspace_root.is_absolute(),
                "An absolute workspace directory is required"
            );
            let canonical_root = workspace_root.canonicalize().with_context(|| {
                format!(
                    "Workspace directory is unavailable: {}",
                    workspace_root.display()
                )
            })?;
            ensure!(
                canonical_root.is_dir(),
                "Workspace directory is unavailable"
            );
            let root_str = workspace_root
                .to_str()
                .context("Workspace directory is not UTF-8")?;
            let canonical = absolute_target(root_str, raw_path)?
                .canonicalize()
                .with_context(|| format!("Cannot open {raw_path}"))?;
            ensure!(
                canonical.starts_with(&canonical_root),
                "File path escapes the workspace root"
            );
            Ok(canonical)
        }
    }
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
                || name.starts_with(".canban-download-")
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

fn list_dir(directory: &str, raw_path: &str, include_hidden: bool) -> Result<WorkspaceDirList> {
    let root = Path::new(directory);
    ensure!(
        root.is_absolute(),
        "An absolute workspace directory is required"
    );
    let canonical_root = root
        .canonicalize()
        .with_context(|| format!("Workspace directory is unavailable: {directory}"))?;
    ensure!(
        canonical_root.is_dir(),
        "Workspace directory is unavailable"
    );

    let canonical_target = if raw_path.is_empty() {
        canonical_root.clone()
    } else {
        let target = absolute_target(directory, raw_path)?;
        let resolved = target
            .canonicalize()
            .with_context(|| format!("Cannot open directory {raw_path}"))?;
        ensure!(resolved.is_dir(), "The path does not identify a directory");
        ensure!(
            resolved.starts_with(&canonical_root),
            "Directory path escapes the workspace root"
        );
        resolved
    };

    let reader = fs::read_dir(&canonical_target)
        .with_context(|| format!("Cannot read directory {}", canonical_target.display()))?;
    let mut ordered: BTreeMap<(bool, String, String), WorkspaceDirEntry> = BTreeMap::new();
    let mut truncated = false;
    for entry in reader {
        let Ok(entry) = entry else { continue };
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.starts_with(".canban-save-") || name.starts_with(".canban-download-") {
            continue;
        }
        if !include_hidden
            && matches!(
                name.as_str(),
                ".git" | ".canban" | ".local" | "target" | "node_modules" | ".DS_Store"
            )
        {
            continue;
        }
        let entry_path = canonical_target.join(&name);
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let (is_dir, size) = if kind.is_dir() {
            (true, 0)
        } else if kind.is_file() {
            (false, entry.metadata().map(|m| m.len()).unwrap_or(0))
        } else if kind.is_symlink() {
            let Ok(canonical_entry) = entry_path.canonicalize() else {
                continue;
            };
            if !canonical_entry.starts_with(&canonical_root) {
                continue;
            }
            let Ok(meta) = fs::metadata(&canonical_entry) else {
                continue;
            };
            if meta.is_dir() {
                (true, 0)
            } else if meta.is_file() {
                (false, meta.len())
            } else {
                continue;
            }
        } else {
            continue;
        };
        let Some(path_str) = entry_path.to_str().map(str::to_owned) else {
            continue;
        };
        let Some(rel_path) = entry_path
            .strip_prefix(&canonical_root)
            .unwrap_or(&entry_path)
            .to_str()
            .map(str::to_owned)
        else {
            continue;
        };
        let key = (!is_dir, name.to_ascii_lowercase(), name.clone());
        ordered.insert(
            key,
            WorkspaceDirEntry {
                name,
                path: path_str,
                rel_path,
                is_dir,
                size,
            },
        );
        if ordered.len() > MAX_LIST_ENTRIES {
            truncated = true;
            ordered.pop_last();
        }
    }

    let directory = canonical_target
        .to_str()
        .context("The directory path is not UTF-8")?
        .to_owned();
    Ok(WorkspaceDirList {
        directory,
        entries: ordered.into_values().collect(),
        truncated,
    })
}

impl AppServer {
    pub(super) fn workspace_file_list(&self, p: Value) -> Result<Value> {
        self.check_failpoint("workspace.files.list")?;
        let directory = strp(&p, "directory")?;
        let path = p["path"].as_str().unwrap_or_default();
        let include_hidden = p["include_hidden"].as_bool().unwrap_or(false);
        Ok(serde_json::to_value(list_dir(
            directory,
            path,
            include_hidden,
        )?)?)
    }

    pub(super) fn workspace_file_search(&self, p: Value) -> Result<Value> {
        self.check_failpoint("workspace.files.search")?;
        let directory = strp(&p, "directory")?;
        let query = p["query"].as_str().unwrap_or_default();
        Ok(serde_json::to_value(search(directory, query)?)?)
    }

    pub(super) fn workspace_file_read(&self, auth: FileAccessAuth<'_>, p: Value) -> Result<Value> {
        self.check_failpoint("workspace.files.read")?;
        let path = strp(&p, "path")?;
        let directory = p["directory"].as_str().unwrap_or_default();
        let canonical = resolve_readable_file(auth, directory, path)?;
        Ok(serde_json::to_value(read_text(&canonical)?)?)
    }

    pub(super) fn workspace_file_read_chunk(
        &self,
        auth: FileAccessAuth<'_>,
        p: Value,
    ) -> Result<Value> {
        self.check_failpoint("workspace.files.read_chunk")?;
        let path = strp(&p, "path")?;
        let directory = p["directory"].as_str().unwrap_or_default();
        let offset = match p.get("offset") {
            None | Some(Value::Null) => 0,
            Some(v) => v.as_u64().context("Invalid read offset")?,
        };
        let max_bytes = if p.get("max_bytes").is_some_and(|v| !v.is_null()) {
            let raw = p["max_bytes"]
                .as_u64()
                .context("max_bytes must be a positive integer")?;
            ensure!(raw > 0, "Chunk size must be positive");
            usize::try_from(raw).unwrap_or(MAX_READ_CHUNK_BYTES)
        } else {
            DEFAULT_READ_CHUNK_BYTES
        };
        let canonical = resolve_readable_file(auth, directory, path)?;
        Ok(serde_json::to_value(read_chunk(
            &canonical, offset, max_bytes,
        )?)?)
    }

    pub(super) fn workspace_file_save(&self, p: Value) -> Result<Value> {
        let path = absolute_target("", strp(&p, "path")?)?.canonicalize()?;
        let expected = strp(&p, "revision")?;
        let text = p["text"].as_str().context("Missing file text")?;
        ensure!(text.len() <= MAX_FILE_BYTES, "File exceeds 1 MiB");
        ensure!(!text.contains('\0'), "The file contains binary data");

        let _write = self.gates.workspace_file_writes.lock().unwrap();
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
                if self.platform.fs_durability == FsDurability::Full {
                    output.sync_all()?;
                }
                drop(output);
                self.check_failpoint("workspace.files.before_replace")?;
                let latest = read_text(&path)?;
                if latest.revision != expected {
                    return Ok(WorkspaceFileSave::Changed { file: latest });
                }
                fs::rename(&staged, &path)?;
                if self.platform.fs_durability == FsDurability::Full {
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

    pub(super) fn workspace_file_save_as(&self, p: Value) -> Result<Value> {
        let raw_path = strp(&p, "path")?;
        let directory = p["directory"].as_str().unwrap_or_default();
        let text = p["text"].as_str().context("Missing file text")?;
        let overwrite = p["overwrite"].as_bool().unwrap_or(false);
        ensure!(text.len() <= MAX_FILE_BYTES, "File exceeds 1 MiB");
        ensure!(!text.contains('\0'), "The file contains binary data");
        ensure!(
            !raw_path.ends_with('/') && !raw_path.ends_with('\\'),
            "A regular file path is required"
        );

        let target = absolute_target(directory, raw_path)?;
        ensure!(
            matches!(target.components().next_back(), Some(Component::Normal(_))),
            "A regular file path is required"
        );
        let file_name = target
            .file_name()
            .context("A regular file path is required")?;
        let parent = target
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .context("The file has no parent directory")?;
        let canonical_parent = parent
            .canonicalize()
            .with_context(|| format!("Parent directory does not exist: {}", parent.display()))?;
        ensure!(
            canonical_parent.is_dir(),
            "Parent path is not a directory: {}",
            canonical_parent.display()
        );
        let resolved = canonical_parent.join(file_name);

        let _write = self.gates.workspace_file_writes.lock().unwrap();
        let existing_meta = match fs::symlink_metadata(&resolved) {
            Ok(_) => {
                let followed = resolved
                    .metadata()
                    .with_context(|| format!("Cannot inspect target {}", resolved.display()))?;
                ensure!(
                    followed.is_file(),
                    "The target path does not identify a regular file"
                );
                Some(followed)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let final_path = if existing_meta.is_some() {
            resolved.canonicalize()?
        } else {
            resolved
        };
        let final_path_str = final_path
            .to_str()
            .context("The file path is not UTF-8")?
            .to_owned();
        if existing_meta.is_some() && !overwrite {
            return Ok(serde_json::to_value(WorkspaceFileSaveAs::Exists {
                path: final_path_str,
            })?);
        }

        let publish_parent = final_path
            .parent()
            .context("The file has no parent directory")?;
        let staged = publish_parent.join(format!(".canban-save-{}", self.next_id()));
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)?;
        let revision = digest(text.as_bytes());
        let publish = (|| -> Result<WorkspaceFileSaveAs> {
            if let Some(meta) = &existing_meta {
                output.set_permissions(meta.permissions())?;
            }
            output.write_all(text.as_bytes())?;
            if self.platform.fs_durability == FsDurability::Full {
                output.sync_all()?;
            }
            drop(output);
            self.check_failpoint("workspace.files.before_replace")?;
            if !overwrite && final_path.try_exists()? {
                return Ok(WorkspaceFileSaveAs::Exists {
                    path: final_path_str.clone(),
                });
            }
            fs::rename(&staged, &final_path)?;
            if self.platform.fs_durability == FsDurability::Full {
                File::open(publish_parent)?.sync_all()?;
            }
            Ok(WorkspaceFileSaveAs::Saved {
                file: WorkspaceFile {
                    path: final_path_str,
                    text: text.to_owned(),
                    revision,
                },
            })
        })();
        if !matches!(publish, Ok(WorkspaceFileSaveAs::Saved { .. })) {
            let _ = fs::remove_file(&staged);
        }
        Ok(serde_json::to_value(publish?)?)
    }
}
