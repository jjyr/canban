//! Unified local Download flow for both local and remote workspace files.
use super::*;
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use canban_types::WorkspaceFileChunk;
use std::{
    fs::{self, File, OpenOptions},
    future::Future,
    io::{self, Write},
    path::{Component, Path, PathBuf},
    pin::Pin,
    rc::Rc,
    sync::{Arc, Mutex},
};

const DOWNLOAD_CHUNK_BYTES: u64 = 512 * 1024;

pub type DownloadFuture<T> = Pin<Box<dyn Future<Output = Result<T>>>>;

/// Streaming destination writer used by the Download flow.
pub trait LocalDownloadWriter {
    fn write_chunk(&self, bytes: Vec<u8>) -> DownloadFuture<()>;
    fn commit(self: Box<Self>) -> DownloadFuture<()>;
    fn abort(self: Box<Self>) -> DownloadFuture<()>;
}

/// Local filesystem seam for saving downloaded files (overridden in DST).
pub trait LocalDownloadFs {
    fn default_download_dir(&self) -> Option<PathBuf>;
    fn begin_write(
        &self,
        target: PathBuf,
        temp_id: String,
    ) -> DownloadFuture<Box<dyn LocalDownloadWriter>>;
    fn copy_local(&self, source: PathBuf, target: PathBuf, temp_id: String) -> DownloadFuture<()>;
}

struct ResolvedTarget {
    final_path: PathBuf,
    temp_path: PathBuf,
    existing_perms: Option<fs::Permissions>,
}

fn resolve_target(target: &Path, temp_id: &str) -> Result<ResolvedTarget> {
    ensure!(
        !target.as_os_str().is_empty(),
        "A destination file path is required"
    );
    ensure!(
        matches!(target.components().next_back(), Some(Component::Normal(_))),
        "A regular destination file path is required"
    );
    let file_name = target
        .file_name()
        .context("A regular destination file path is required")?;
    let parent = target
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .context("The destination file has no parent directory")?;
    let canonical_parent = parent
        .canonicalize()
        .with_context(|| format!("Parent directory does not exist: {}", parent.display()))?;
    ensure!(
        canonical_parent.is_dir(),
        "Parent path is not a directory: {}",
        canonical_parent.display()
    );
    let resolved = canonical_parent.join(file_name);
    let existing_meta = match fs::symlink_metadata(&resolved) {
        Ok(_) => {
            let followed = resolved
                .metadata()
                .with_context(|| format!("Cannot inspect destination {}", resolved.display()))?;
            ensure!(
                followed.is_file(),
                "The destination path does not identify a regular file"
            );
            Some(followed)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let final_path = if existing_meta.is_some() {
        resolved.canonicalize()?
    } else {
        resolved
    };
    let publish_parent = final_path
        .parent()
        .context("The destination file has no parent directory")?;
    let temp_path = publish_parent.join(format!(".canban-download-{temp_id}"));
    Ok(ResolvedTarget {
        final_path,
        temp_path,
        existing_perms: existing_meta.map(|m| m.permissions()),
    })
}

/// Atomically staged local file that removes its temp file if dropped before commit.
pub struct StagedLocalFile {
    file: Option<File>,
    temp_path: PathBuf,
    target_path: PathBuf,
    committed: bool,
}

impl StagedLocalFile {
    pub fn open(target: &Path, temp_id: &str) -> Result<Self> {
        let resolved = resolve_target(target, temp_id)?;
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&resolved.temp_path)?;
        if let Some(perms) = resolved.existing_perms {
            file.set_permissions(perms)?;
        }
        Ok(Self {
            file: Some(file),
            temp_path: resolved.temp_path,
            target_path: resolved.final_path,
            committed: false,
        })
    }

    pub fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        let file = self
            .file
            .as_mut()
            .context("Download staging file is already closed")?;
        file.write_all(bytes)?;
        Ok(())
    }

    pub fn commit(mut self) -> Result<()> {
        let mut file = self
            .file
            .take()
            .context("Download staging file is already closed")?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        fs::rename(&self.temp_path, &self.target_path)?;
        if let Some(parent) = self.target_path.parent()
            && let Ok(dir) = File::open(parent)
        {
            let _ = dir.sync_all();
        }
        self.committed = true;
        Ok(())
    }

    pub fn abort(mut self) -> Result<()> {
        self.file.take();
        self.committed = true;
        if self.temp_path.exists() {
            fs::remove_file(&self.temp_path)?;
        }
        Ok(())
    }
}

impl Drop for StagedLocalFile {
    fn drop(&mut self) {
        self.file.take();
        if !self.committed {
            let _ = fs::remove_file(&self.temp_path);
        }
    }
}

/// Copies a local regular file atomically via a `.canban-download-*` sibling staging file.
pub fn copy_local_atomic(source: &Path, target: &Path, temp_id: &str) -> Result<()> {
    let canonical_source = source
        .canonicalize()
        .with_context(|| format!("Cannot open {}", source.display()))?;
    let source_meta = canonical_source.metadata()?;
    ensure!(
        source_meta.is_file(),
        "The source path does not identify a regular file"
    );
    let resolved = resolve_target(target, temp_id)?;
    if resolved.final_path == canonical_source {
        return Ok(());
    }
    let mut staged = StagedLocalFile::open(&resolved.final_path, temp_id)?;
    let mut src = File::open(&canonical_source)?;
    let out = staged
        .file
        .as_mut()
        .context("Download staging file is already closed")?;
    io::copy(&mut src, out)?;
    staged.commit()
}

struct OsDownloadWriter {
    staged: Arc<Mutex<Option<StagedLocalFile>>>,
}

impl LocalDownloadWriter for OsDownloadWriter {
    fn write_chunk(&self, bytes: Vec<u8>) -> DownloadFuture<()> {
        let staged = Arc::clone(&self.staged);
        Box::pin(async move {
            blocking(move || {
                let mut guard = staged
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Download writer lock poisoned"))?;
                let file = guard
                    .as_mut()
                    .context("Download staging file is already closed")?;
                file.write_all(&bytes)
            })
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?
        })
    }

    fn commit(self: Box<Self>) -> DownloadFuture<()> {
        let staged = Arc::clone(&self.staged);
        Box::pin(async move {
            blocking(move || {
                let file = staged
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Download writer lock poisoned"))?
                    .take()
                    .context("Download staging file is already closed")?;
                file.commit()
            })
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?
        })
    }

    fn abort(self: Box<Self>) -> DownloadFuture<()> {
        let staged = Arc::clone(&self.staged);
        Box::pin(async move {
            blocking(move || {
                let file = staged
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Download writer lock poisoned"))?
                    .take();
                if let Some(file) = file {
                    file.abort()?;
                }
                Ok(())
            })
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?
        })
    }
}

/// Real OS filesystem implementation of [`LocalDownloadFs`].
pub struct OsLocalDownloadFs;

impl LocalDownloadFs for OsLocalDownloadFs {
    fn default_download_dir(&self) -> Option<PathBuf> {
        let home = std::env::var_os("HOME")?;
        let downloads = PathBuf::from(home).join("Downloads");
        downloads.is_dir().then_some(downloads)
    }

    fn begin_write(
        &self,
        target: PathBuf,
        temp_id: String,
    ) -> DownloadFuture<Box<dyn LocalDownloadWriter>> {
        Box::pin(async move {
            let staged = blocking(move || StagedLocalFile::open(&target, &temp_id))
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))??;
            Ok(Box::new(OsDownloadWriter {
                staged: Arc::new(Mutex::new(Some(staged))),
            }) as Box<dyn LocalDownloadWriter>)
        })
    }

    fn copy_local(&self, source: PathBuf, target: PathBuf, temp_id: String) -> DownloadFuture<()> {
        Box::pin(async move {
            blocking(move || copy_local_atomic(&source, &target, &temp_id))
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?
        })
    }
}

enum DownloadSource {
    Buffer {
        text: String,
        initial_dir: Option<PathBuf>,
    },
    HostFile {
        host: String,
        directory: String,
        path: String,
        fallback_text: Option<String>,
    },
}

fn path_display_name(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(str::to_owned)
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn is_unknown_rpc_error(message: &str) -> bool {
    message.contains("Unknown operation") || message.contains("Unknown method")
}

fn local_initial_dir(path: Option<&str>, directory: &str) -> Option<PathBuf> {
    path.and_then(|p| Path::new(p).parent())
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .or_else(|| (!directory.trim().is_empty()).then(|| PathBuf::from(directory)))
}

#[derive(Clone, Copy)]
struct DownloadProgress {
    seq: u64,
    active_seq: Signal<u64>,
    status: Signal<Option<String>>,
}

impl DownloadProgress {
    fn set(self, status: Option<String>) {
        if self.active_seq.try_get() == Some(self.seq) {
            let _ = self.status.try_set(status);
        }
    }
}

async fn write_buffer(
    fs: &Rc<dyn LocalDownloadFs>,
    dest: PathBuf,
    temp_id: String,
    bytes: Vec<u8>,
) -> Result<()> {
    let writer = fs.begin_write(dest, temp_id).await?;
    if !bytes.is_empty()
        && let Err(error) = writer.write_chunk(bytes).await
    {
        let _ = writer.abort().await;
        return Err(error);
    }
    writer.commit().await
}

struct RemoteDownloadRequest {
    host: String,
    directory: String,
    path: String,
    fallback_text: Option<String>,
}

async fn download_remote_file(
    ui: Ui,
    fs: &Rc<dyn LocalDownloadFs>,
    progress: DownloadProgress,
    dest: PathBuf,
    dest_name: &str,
    req: RemoteDownloadRequest,
) -> Result<()> {
    let RemoteDownloadRequest {
        host,
        directory,
        path,
        fallback_text,
    } = req;
    let mut offset: u64 = 0;
    let mut writer: Option<Box<dyn LocalDownloadWriter>> = None;
    let mut expected_size: u64 = 0;
    let mut expected_version = String::new();

    loop {
        let rpc = ui
            .call_pane_rpc(
                "workspace.file.read_chunk",
                json!({
                    "host_id": host,
                    "directory": directory,
                    "path": path,
                    "offset": offset,
                    "max_bytes": DOWNLOAD_CHUNK_BYTES,
                }),
            )
            .await;

        let value = match rpc {
            Ok(value) => value,
            Err(error) => {
                let message = error.to_string();
                if offset == 0 && is_unknown_rpc_error(&message) {
                    if let Some(text) = fallback_text {
                        return write_buffer(fs, dest, ui.next_id(), text.into_bytes()).await;
                    }
                    bail!(
                        "Remote host does not support file downloads yet; update the remote daemon."
                    );
                }
                if let Some(w) = writer.take() {
                    let _ = w.abort().await;
                }
                return Err(error);
            }
        };

        let chunk: WorkspaceFileChunk = match serde_json::from_value(value) {
            Ok(chunk) => chunk,
            Err(error) => {
                if let Some(w) = writer.take() {
                    let _ = w.abort().await;
                }
                return Err(error.into());
            }
        };

        if writer.is_none() {
            expected_size = chunk.total_size;
            expected_version = chunk.version;
            writer = Some(fs.begin_write(dest.clone(), ui.next_id()).await?);
        } else if chunk.total_size != expected_size || chunk.version != expected_version {
            if let Some(w) = writer.take() {
                let _ = w.abort().await;
            }
            bail!("File changed on remote host during download; retry.");
        }

        let decoded = match B64.decode(chunk.data_base64.as_bytes()) {
            Ok(bytes) => bytes,
            Err(error) => {
                if let Some(w) = writer.take() {
                    let _ = w.abort().await;
                }
                return Err(anyhow::anyhow!("Invalid download chunk encoding: {error}"));
            }
        };

        if chunk.offset != offset {
            if let Some(w) = writer.take() {
                let _ = w.abort().await;
            }
            bail!(
                "Remote file download offset mismatch (expected {offset}, got {})",
                chunk.offset
            );
        }

        let expected_next = offset.saturating_add(decoded.len() as u64);
        if chunk.next_offset != expected_next {
            if let Some(w) = writer.take() {
                let _ = w.abort().await;
            }
            bail!(
                "Remote file download chunk length mismatch (expected next offset {expected_next}, got {})",
                chunk.next_offset
            );
        }

        if !chunk.eof && chunk.next_offset <= offset {
            if let Some(w) = writer.take() {
                let _ = w.abort().await;
            }
            bail!("Remote file download stalled");
        }

        if !decoded.is_empty()
            && let Some(w) = writer.as_ref()
            && let Err(error) = w.write_chunk(decoded).await
        {
            if let Some(w) = writer.take() {
                let _ = w.abort().await;
            }
            return Err(error);
        }

        offset = chunk.next_offset;
        if chunk.eof {
            if offset != expected_size {
                if let Some(w) = writer.take() {
                    let _ = w.abort().await;
                }
                bail!("Incomplete remote download (received {offset} of {expected_size} bytes)");
            }
            if let Some(w) = writer.take() {
                w.commit().await?;
            }
            break;
        }
        if expected_size > 0 {
            let received_mb = offset as f64 / (1024.0 * 1024.0);
            let total_mb = expected_size as f64 / (1024.0 * 1024.0);
            progress.set(Some(format!(
                "Downloading {dest_name}… ({received_mb:.1} / {total_mb:.1} MB)"
            )));
        }
    }
    Ok(())
}

fn prompt_and_download(
    ui: Ui,
    file_name: String,
    source: DownloadSource,
    editor: Option<ComponentRef<Editor>>,
) {
    let fs: Rc<dyn LocalDownloadFs> = ui
        .files
        .download_fs()
        .with(|slot| slot.clone())
        .unwrap_or_else(|| Rc::new(OsLocalDownloadFs));
    let download_seq = ui.files.download_seq();
    let download_status = ui.files.download_status();

    let initial_dir = match &source {
        DownloadSource::Buffer { initial_dir, .. } => {
            initial_dir.clone().or_else(|| fs.default_download_dir())
        }
        DownloadSource::HostFile {
            host,
            directory,
            path,
            ..
        } => {
            if host == "local" {
                local_initial_dir(Some(path.as_str()), directory)
                    .or_else(|| fs.default_download_dir())
            } else {
                fs.default_download_dir()
            }
        }
    };

    struct DownloadTaskGuard {
        native_modal: Signal<bool>,
        modal_active: bool,
        progress: Option<DownloadProgress>,
    }

    impl DownloadTaskGuard {
        fn clear_modal(&mut self) {
            if self.modal_active {
                self.modal_active = false;
                let _ = self.native_modal.try_set(false);
            }
        }

        fn attach_progress(&mut self, progress: DownloadProgress) {
            self.progress = Some(progress);
        }

        fn clear_progress(&mut self) {
            if let Some(progress) = self.progress.take() {
                progress.set(None);
            }
        }
    }

    impl Drop for DownloadTaskGuard {
        fn drop(&mut self) {
            if !crate::presenter::reactive_runtime_entered() {
                return;
            }
            self.clear_modal();
            self.clear_progress();
        }
    }

    ui.overlays.native_modal.set(true);
    let mut task_guard = DownloadTaskGuard {
        native_modal: ui.overlays.native_modal,
        modal_active: true,
        progress: None,
    };
    if let Some(editor) = editor
        && let Some(api) = editor.api::<EditorApi>()
    {
        api.blur();
    }

    ui.spawn(async move {
        next_frame().await;
        let mut dialog = file_dialog()
            .title("Download")
            .button_label("Download")
            .file_name(file_name);
        if let Some(dir) = initial_dir {
            dialog = dialog.directory(dir);
        }
        let result = dialog.save_file().await;
        task_guard.clear_modal();
        let dest = match result {
            Ok(Some(path)) => path,
            Ok(None) => {
                if let Some(editor) = editor
                    && let Some(api) = editor.api::<EditorApi>()
                {
                    api.focus();
                }
                return;
            }
            Err(error) => {
                let _ = ui.operation_error.try_set(error);
                return;
            }
        };

        let Some(prev) = download_seq.try_get() else {
            return;
        };
        let seq = prev.wrapping_add(1);
        let _ = download_seq.try_set(seq);
        let progress = DownloadProgress {
            seq,
            active_seq: download_seq,
            status: download_status,
        };
        task_guard.attach_progress(progress);
        let dest_name = path_display_name(&dest);
        progress.set(Some(format!("Downloading {dest_name}…")));

        let outcome = match source {
            DownloadSource::Buffer { text, .. } => {
                write_buffer(&fs, dest.clone(), ui.next_id(), text.into_bytes()).await
            }
            DownloadSource::HostFile {
                host,
                directory,
                path,
                fallback_text,
            } => {
                if host == "local" {
                    let source_path = if Path::new(&path).is_absolute() || directory.is_empty() {
                        PathBuf::from(&path)
                    } else {
                        Path::new(&directory).join(&path)
                    };
                    fs.copy_local(source_path, dest.clone(), ui.next_id()).await
                } else {
                    download_remote_file(
                        ui,
                        &fs,
                        progress,
                        dest.clone(),
                        &dest_name,
                        RemoteDownloadRequest {
                            host,
                            directory,
                            path,
                            fallback_text,
                        },
                    )
                    .await
                }
            }
        };

        task_guard.clear_progress();
        match outcome {
            Ok(()) => ui.notify(format!("Downloaded {dest_name}")),
            Err(error) => {
                let _ = ui.operation_error.try_set(error.to_string());
            }
        }
    });
}

pub(super) fn download_document(ui: Ui, key: Key, doc: Document) {
    if doc.saving.get_untracked() {
        return;
    }
    let file_name = key.default_save_filename();
    let is_editable = doc.uneditable.with_untracked(Option::is_none);
    if key.is_untitled() || (is_editable && dirty_untracked(&doc)) {
        let initial_dir = if key.host == "local" {
            local_initial_dir(key.path(), &doc.scope.directory)
        } else {
            None
        };
        prompt_and_download(
            ui,
            file_name,
            DownloadSource::Buffer {
                text: doc.text.get_untracked(),
                initial_dir,
            },
            Some(doc.editor),
        );
        return;
    }
    let Some(path) = key.path().map(str::to_owned) else {
        return;
    };
    let fallback_text = is_editable.then(|| doc.text.get_untracked());
    prompt_and_download(
        ui,
        file_name,
        DownloadSource::HostFile {
            host: key.host,
            directory: doc.scope.directory,
            path,
            fallback_text,
        },
        Some(doc.editor),
    );
}

pub(super) fn download_path(ui: Ui, host: String, directory: String, path: String) {
    let file_name = filename(&path).to_owned();
    prompt_and_download(
        ui,
        file_name,
        DownloadSource::HostFile {
            host,
            directory,
            path,
            fallback_text: None,
        },
        None,
    );
}
