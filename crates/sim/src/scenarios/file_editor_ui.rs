use super::ui_harness::{MountedProbeSession, ProbeInitialPump, ProbeMountOptions};
use crate::ui_probe::{SimMountedTree, SimPropHandle};
use anyhow::{Context, Result, ensure};
use canban_types::{
    AcpSessionRecord, AcpSessionState, Bot, BotScope, ChatContentPart, ChatMessage,
    ChatMessageStatus, ChatSenderKind, ChatThreadSummary, HostConnectionState, HostSummary,
    MAIN_BOT_ID, MAIN_THREAD_ID, Project, RichEmbed, Snapshot, TerminalContext, TerminalEntry,
    TerminalRuntime, ThreadOwner, WorkspaceDirList, WorkspaceFile, WorkspaceFileChunk,
    qualify_host_id,
};
use canban_ui::{
    chats::state::{AcpRuntimesState, ThreadMessagesState},
    files::{self, sidebar::WorkbenchTab},
    links::{self, ChatLinkTarget},
    mobile::{self, MobileState},
    presenter::Ui,
};
use nsh_base::editor::{EditorPosition, EditorRange, EditorSelection};
use nsh_core::{
    ApproxTextEngine, Core, EventKind, EventPayload, ROOT_ID, element::Root,
    file_dialog::FileRequest, prelude::*, time::Clock,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf};
use tokio::sync::oneshot;

const APPLY: &str = "Apply snapshot";
const READ: &str = "Observe file";
const EDIT: &str = "Type and select";
const OPEN_A: &str = "Open first file";
const OPEN_B: &str = "Open second file";
const OPEN_BIN: &str = "Open binary file";
const OPEN_OUTSIDE_BIN: &str = "Open outside binary file";
const JUMP: &str = "Open first file at line 42";
const TOGGLE: &str = "Toggle file sidebar";
const RUN_CMD: &str = "Run editor command";
const TYPE_TEXT: &str = "Insert text";

#[derive(Clone, PartialEq, Debug)]
struct Reading {
    text: String,
    selection: Vec<EditorSelection>,
    visible: EditorRange,
    offset: f32,
}

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub(super) fn b64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(B64_TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub(super) fn b64_decode(input: &str) -> Result<Vec<u8>> {
    fn val(b: u8) -> Result<u32> {
        match b {
            b'A'..=b'Z' => Ok((b - b'A') as u32),
            b'a'..=b'z' => Ok((b - b'a' + 26) as u32),
            b'0'..=b'9' => Ok((b - b'0' + 52) as u32),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(anyhow::anyhow!("invalid base64 byte: {b}")),
        }
    }
    let bytes = input.as_bytes();
    ensure!(bytes.len().is_multiple_of(4), "invalid base64 length");
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for quad in bytes.as_chunks::<4>().0 {
        let a = val(quad[0])?;
        let b = val(quad[1])?;
        let pad_c = quad[2] == b'=';
        let pad_d = quad[3] == b'=';
        let c = if pad_c { 0 } else { val(quad[2])? };
        let d = if pad_d { 0 } else { val(quad[3])? };
        let triple = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((triple >> 16) & 0xFF) as u8);
        if !pad_c {
            out.push(((triple >> 8) & 0xFF) as u8);
        }
        if !pad_d {
            out.push((triple & 0xFF) as u8);
        }
    }
    Ok(out)
}

#[derive(Clone, Copy)]
enum ReadChunkFault {
    VersionMismatch,
    StalledOffset,
    InvalidBase64,
    MisalignedOffset,
    NextOffsetMismatch,
    TruncatedEof,
}

#[derive(Default)]
struct Input {
    snapshot: Option<Snapshot>,
    reading: Option<Reading>,
    files: BTreeMap<String, WorkspaceFile>,
    binary_files: BTreeMap<String, Vec<u8>>,
    saved: Option<String>,
    save_as_calls: Vec<(String, String, String, bool)>,
    read_chunk_calls: Vec<(String, String, u64)>,
    read_chunk_count: usize,
    chunk_size_override: Option<usize>,
    fail_read_chunk_at: Option<usize>,
    read_chunk_fault_at: Option<(usize, ReadChunkFault)>,
    legacy_no_read_chunk: bool,
    default_download_dir: Option<PathBuf>,
    last_save_dialog: Option<nsh_core::file_dialog::SaveDialog>,
    downloaded_files: BTreeMap<PathBuf, Vec<u8>>,
    copied_files: Vec<(PathBuf, PathBuf)>,
    aborted_downloads: Vec<PathBuf>,
    last_op_error: String,
    save_seq: u64,
    line: u32,
    insert_text: String,
    command: String,
    hold: bool,
    release: Option<oneshot::Sender<()>>,
}

struct SimDownloadWriter {
    driver: Driver,
    target: PathBuf,
    buf: std::sync::Mutex<Vec<u8>>,
}

impl files::LocalDownloadWriter for SimDownloadWriter {
    fn write_chunk(&self, bytes: Vec<u8>) -> files::DownloadFuture<()> {
        self.buf.lock().unwrap().extend_from_slice(&bytes);
        Box::pin(async { Ok(()) })
    }

    fn commit(self: Box<Self>) -> files::DownloadFuture<()> {
        let bytes = std::mem::take(&mut *self.buf.lock().unwrap());
        self.driver
            .0
            .lock()
            .unwrap()
            .downloaded_files
            .insert(self.target, bytes);
        Box::pin(async { Ok(()) })
    }

    fn abort(self: Box<Self>) -> files::DownloadFuture<()> {
        self.driver
            .0
            .lock()
            .unwrap()
            .aborted_downloads
            .push(self.target);
        Box::pin(async { Ok(()) })
    }
}

struct SimLocalDownloadFs {
    driver: Driver,
}

impl files::LocalDownloadFs for SimLocalDownloadFs {
    fn default_download_dir(&self) -> Option<PathBuf> {
        self.driver.0.lock().unwrap().default_download_dir.clone()
    }

    fn begin_write(
        &self,
        target: PathBuf,
        _temp_id: String,
    ) -> files::DownloadFuture<Box<dyn files::LocalDownloadWriter>> {
        let driver = self.driver.clone();
        Box::pin(async move {
            Ok(Box::new(SimDownloadWriter {
                driver,
                target,
                buf: std::sync::Mutex::new(Vec::new()),
            }) as Box<dyn files::LocalDownloadWriter>)
        })
    }

    fn copy_local(
        &self,
        source: PathBuf,
        target: PathBuf,
        _temp_id: String,
    ) -> files::DownloadFuture<()> {
        let mut input = self.driver.0.lock().unwrap();
        input.copied_files.push((source.clone(), target.clone()));
        let key = source.to_string_lossy().into_owned();
        let bytes = input
            .binary_files
            .get(&key)
            .cloned()
            .or_else(|| input.files.get(&key).map(|f| f.text.as_bytes().to_vec()));
        if let Some(bytes) = bytes {
            input.downloaded_files.insert(target, bytes);
            Box::pin(async { Ok(()) })
        } else {
            Box::pin(async { Err(anyhow::anyhow!("missing local source fixture")) })
        }
    }
}

type Driver = SimPropHandle<Input>;

#[derive(Clone, PartialEq, Props)]
struct FileProbeProps {
    #[prop(default)]
    file: Prop<Value>,
    #[prop(default)]
    host_id: Prop<String>,
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    seed: Prop<u64>,
    #[prop(default)]
    driver: Prop<Driver>,
}

#[component]
fn FileProbe(props: FileProbeProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now = props.now_ms.get_untracked();
    let ui = Ui::with_clock(move || now);
    let file: WorkspaceFile =
        serde_json::from_value(props.file.get_untracked()).expect("file fixture");
    let expected_host = props.host_id.get_untracked();
    let driver = props.driver.get_untracked();
    let path = file.path.clone();
    let other = format!("{}.other", path);
    let bin_path = "/sim/archive.bin".to_owned();
    let outside_bin_path = "/tmp/terminal-artifact.bin".to_owned();
    let bin_bytes: Vec<u8> = (0..20usize)
        .map(|i| match i % 4 {
            0 => 0x00,
            1 => 0xFF,
            2 => 0xFE,
            _ => (0x80 + i) as u8,
        })
        .collect();
    let outside_bin_bytes: Vec<u8> = b"\x00terminal-outside-root-bin".to_vec();
    {
        let mut input = driver.0.lock().unwrap();
        input.default_download_dir = Some(PathBuf::from("/sim-downloads"));
        input.files.insert(path.clone(), file.clone());
        input.files.insert(
            other.clone(),
            WorkspaceFile {
                path: other.clone(),
                text: "Second file".into(),
                revision: file.revision.clone(),
            },
        );
        input.binary_files.insert(bin_path.clone(), bin_bytes);
        input
            .binary_files
            .insert(outside_bin_path.clone(), outside_bin_bytes);
    }
    files::set_local_download_fs(
        ui,
        std::rc::Rc::new(SimLocalDownloadFs {
            driver: driver.clone(),
        }),
    );
    let err_driver = driver.clone();
    effect(move || {
        let err = ui.operation_error.get();
        if !err.is_empty() {
            err_driver.0.lock().unwrap().last_op_error = err;
        }
    });
    let rpc = driver.clone();
    let rpc_host = expected_host.clone();
    ui.set_rpc_dispatcher(
        canban_types::deterministic_id_gen(props.seed.get_untracked()),
        move |method, params, _| {
            let mut input = rpc.0.lock().unwrap();
            let host_ok = params["host_id"] == rpc_host;
            let req_path = params["path"].as_str().unwrap_or_default().to_owned();
            let immediate = if method == "workspace.file.save" {
                let text = params["text"].as_str().map(str::to_owned);
                let revision = params["revision"].as_str().map(str::to_owned);
                let current = input.files.get(&req_path).cloned();
                Some(match (host_ok, current, text, revision) {
                    (true, Some(mut cur), Some(text), Some(rev)) if cur.revision == rev => {
                        input.save_seq += 1;
                        let new_rev = format!("rev-saved-{}", input.save_seq);
                        input.saved = Some(text.clone());
                        cur.text = text;
                        cur.revision = new_rev.clone();
                        input.files.insert(req_path.clone(), cur);
                        Ok(json!({"state":"saved","revision": new_rev}))
                    }
                    (true, Some(cur), Some(_), Some(_)) => {
                        Ok(json!({"state":"changed","file": cur}))
                    }
                    _ => Err(anyhow::anyhow!("unexpected workspace.file.save")),
                })
            } else if method == "workspace.file.save_as" {
                let text = params["text"].as_str().unwrap_or_default().to_owned();
                let overwrite = params["overwrite"].as_bool().unwrap_or(false);
                input.save_as_calls.push((
                    params["host_id"].as_str().unwrap_or_default().to_owned(),
                    req_path.clone(),
                    text.clone(),
                    overwrite,
                ));
                Some(if !host_ok {
                    Err(anyhow::anyhow!("unexpected host for save_as"))
                } else if req_path.contains("/missing/") {
                    Err(anyhow::anyhow!("Parent directory does not exist: /missing"))
                } else if input.files.contains_key(&req_path) && !overwrite {
                    Ok(json!({"state":"exists","path": req_path}))
                } else {
                    input.save_seq += 1;
                    let new_rev = format!("rev-save-as-{}", input.save_seq);
                    let saved = WorkspaceFile {
                        path: req_path.clone(),
                        text,
                        revision: new_rev,
                    };
                    input.files.insert(req_path.clone(), saved.clone());
                    Ok(json!({"state":"saved","file": saved}))
                })
            } else if method == "workspace.file.read_chunk" {
                let req_host = params["host_id"].as_str().unwrap_or_default().to_owned();
                let offset = params["offset"].as_u64().unwrap_or(0);
                let requested_max = params["max_bytes"].as_u64().unwrap_or(512 * 1024) as usize;
                let max_bytes = input
                    .chunk_size_override
                    .map(|cap| requested_max.min(cap))
                    .unwrap_or(requested_max);
                input
                    .read_chunk_calls
                    .push((req_host, req_path.clone(), offset));
                input.read_chunk_count += 1;
                Some(if !host_ok {
                    Err(anyhow::anyhow!("unexpected host for read_chunk"))
                } else if input.legacy_no_read_chunk {
                    Err(anyhow::anyhow!(
                        "Unknown operation: workspace.file.read_chunk"
                    ))
                } else if input.fail_read_chunk_at == Some(input.read_chunk_count) {
                    input.fail_read_chunk_at = None;
                    Err(anyhow::anyhow!("injected read_chunk failure"))
                } else {
                    let raw = input.binary_files.get(&req_path).cloned().or_else(|| {
                        input
                            .files
                            .get(&req_path)
                            .map(|f| f.text.as_bytes().to_vec())
                    });
                    match raw {
                        Some(bytes) => {
                            let total_size = bytes.len() as u64;
                            if offset > total_size {
                                Err(anyhow::anyhow!("Read offset exceeds file size"))
                            } else {
                                let start = offset as usize;
                                let end = start.saturating_add(max_bytes).min(bytes.len());
                                let slice = &bytes[start..end];
                                let mut next_offset = end as u64;
                                let mut total_size_out = total_size;
                                let mut offset_out = offset;
                                let mut version = input
                                    .files
                                    .get(&req_path)
                                    .map(|f| format!("{total_size}:{}", f.revision))
                                    .unwrap_or_else(|| format!("{total_size}:bin"));
                                let mut data_base64 = b64_encode(slice);
                                let mut eof = next_offset >= total_size;
                                if let Some((fault_at, fault_kind)) = input.read_chunk_fault_at
                                    && fault_at == input.read_chunk_count
                                {
                                    input.read_chunk_fault_at = None;
                                    match fault_kind {
                                        ReadChunkFault::VersionMismatch => {
                                            total_size_out = total_size + 4;
                                            version = format!("{version}-mutated");
                                        }
                                        ReadChunkFault::StalledOffset => {
                                            data_base64.clear();
                                            next_offset = offset;
                                            eof = false;
                                        }
                                        ReadChunkFault::InvalidBase64 => {
                                            data_base64 = "!!!invalid-base64!!!".to_owned();
                                        }
                                        ReadChunkFault::MisalignedOffset => {
                                            offset_out = offset.saturating_add(1);
                                        }
                                        ReadChunkFault::NextOffsetMismatch => {
                                            next_offset = offset.saturating_add(1);
                                        }
                                        ReadChunkFault::TruncatedEof => {
                                            eof = true;
                                        }
                                    }
                                }
                                Ok(serde_json::to_value(WorkspaceFileChunk {
                                    path: req_path.clone(),
                                    offset: offset_out,
                                    next_offset,
                                    total_size: total_size_out,
                                    version,
                                    data_base64,
                                    eof,
                                })
                                .unwrap())
                            }
                        }
                        None => Err(anyhow::anyhow!("Cannot open {req_path}")),
                    }
                })
            } else {
                None
            };
            let is_binary_read = immediate.is_none() && input.binary_files.contains_key(&req_path);
            let file_result = (immediate.is_none() && !is_binary_read)
                .then(|| input.files.get(&req_path).cloned())
                .flatten();
            let delayed = (immediate.is_none()
                && !is_binary_read
                && std::mem::take(&mut input.hold))
            .then(|| {
                let (send, recv) = oneshot::channel();
                input.release = Some(send);
                recv
            });
            async move {
                if let Some(resp) = immediate {
                    return resp;
                }
                ensure!(method == "workspace.file.read" && host_ok);
                if is_binary_read {
                    anyhow::bail!("The file contains binary data");
                }
                let result = file_result.context("missing file fixture")?;
                if let Some(wait) = delayed {
                    wait.await?;
                }
                Ok(serde_json::to_value(result)?)
            }
        },
    );
    let jump_path = path.clone();
    let scope_host = expected_host;
    let open = move |path, position| {
        files::open(
            ui,
            files::Scope {
                host: scope_host.clone(),
                ..Default::default()
            },
            path,
            position,
        )
    };
    open(path.clone(), None);
    let open_a = open.clone();
    let open_b = open.clone();
    let open_bin = open.clone();
    let open_outside_bin = open.clone();
    let update = driver.clone();
    let observe = driver.clone();
    let cmd_driver = driver.clone();
    let type_driver = driver.clone();
    view()
        .size_full()
        .child(view().label(APPLY).on_press(move |_: &()| {
            let snapshot = update
                .0
                .lock()
                .unwrap()
                .snapshot
                .take()
                .expect("snapshot delivery");
            ui.snapshot.set(snapshot);
        }))
        .child(
            view()
                .label(OPEN_A)
                .on_press(move |_: &()| open_a(path.clone(), None)),
        )
        .child(
            view()
                .label(OPEN_B)
                .on_press(move |_: &()| open_b(other.clone(), None)),
        )
        .child(
            view()
                .label(OPEN_BIN)
                .on_press(move |_: &()| open_bin(bin_path.clone(), None)),
        )
        .child(
            view()
                .label(OPEN_OUTSIDE_BIN)
                .on_press(move |_: &()| open_outside_bin(outside_bin_path.clone(), None)),
        )
        .child(
            view()
                .label(JUMP)
                .on_press(move |_: &()| open(jump_path.clone(), Some((41, 0)))),
        )
        .child(
            view()
                .label(TOGGLE)
                .on_press(move |_: &()| canban_ui::commands::execute(ui, "open-editor")),
        )
        .child(view().label(RUN_CMD).on_press(move |_: &()| {
            let cmd = std::mem::take(&mut cmd_driver.0.lock().unwrap().command);
            canban_ui::commands::execute(ui, &cmd);
        }))
        .child(view().label(TYPE_TEXT).on_press(move |_: &()| {
            let text = std::mem::take(&mut type_driver.0.lock().unwrap().insert_text);
            let api = files::active_editor(ui).expect("mounted editor");
            api.insert(text);
        }))
        .child(view().label(EDIT).on_press(move |_: &()| {
            let line = driver.0.lock().unwrap().line;
            let api = files::active_editor(ui).expect("mounted editor");
            api.set_selections(vec![EditorSelection::caret(EditorPosition::new(line, 0))]);
            api.insert("draft ".into());
            api.set_selections(vec![EditorSelection::new(
                EditorPosition::new(line, 0),
                EditorPosition::new(line, 5),
            )]);
            api.set_scroll_offset(Point::new(px(0.), px(line as f32 * 16.)));
        }))
        .child(view().label(READ).on_press(move |_: &()| {
            let api = files::active_editor(ui).expect("mounted editor");
            observe.0.lock().unwrap().reading = Some(Reading {
                text: api.value(),
                selection: api.selections(),
                visible: api.visible_range(),
                offset: api.scroll_offset().y.0,
            });
        }))
        .child(view().label("Undo document edit").on_press(move |_: &()| {
            files::active_editor(ui)
                .unwrap()
                .run(nsh_base::editor::EditorCommand::Undo);
        }))
        .child(files::screen(ui))
}

pub(super) struct EditorSession {
    core: Core<ApproxTextEngine>,
    mounted: SimMountedTree,
    clock: Clock,
    runtime: tokio::runtime::Runtime,
    driver: Driver,
}

impl EditorSession {
    pub(super) fn new(now: u64, seed: u64, file: Value) -> Result<Self> {
        Self::on_platform(now, seed, file, nsh_core::platform::Os::MacOs)
    }

    fn on_platform(now: u64, seed: u64, file: Value, os: nsh_core::platform::Os) -> Result<Self> {
        Self::with_host(now, seed, file, os, "remote-a")
    }

    fn with_host(
        now: u64,
        seed: u64,
        file: Value,
        os: nsh_core::platform::Os,
        host_id: &str,
    ) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let driver = Driver::default();
        let capture = driver.clone();
        let host = host_id.to_owned();
        let (core, mounted, clock) = {
            let _rt = runtime.enter();
            MountedProbeSession::mount_with_options(
                700.,
                500.,
                now,
                ProbeMountOptions {
                    env: Some(nsh_core::element::Environment {
                        os,
                        file_requests: true,
                        ..Default::default()
                    }),
                    initial_pump: ProbeInitialPump::Standard,
                    ..Default::default()
                },
                &Root::new::<FileProbe>(move || FileProbeProps {
                    file: file.clone().into(),
                    host_id: host.clone().into(),
                    now_ms: now.into(),
                    seed: seed.into(),
                    driver: capture.clone().into(),
                }),
                "initial mount of FileProbe",
            )?
            .into_parts()
        };
        let session = Self {
            core,
            mounted,
            clock,
            runtime,
            driver,
        };
        ensure!(
            session.mounted.node("Edit source file").is_none(),
            "source editor must be directly editable without an Edit gate"
        );
        ensure!(
            session.mounted.node("Save file").is_some()
                && session.mounted.node("Editor Actions").is_some(),
            "source editor header must mount Save and Editor Actions controls"
        );
        Ok(session)
    }

    fn press(&mut self, label: &str) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        self.mounted.press(&mut self.core, &self.clock, label)
    }

    fn command(&mut self, id: &str) -> Result<()> {
        self.driver.0.lock().unwrap().command = id.to_owned();
        self.press(RUN_CMD)
    }

    fn insert(&mut self, text: &str) -> Result<()> {
        self.driver.0.lock().unwrap().insert_text = text.to_owned();
        self.press(TYPE_TEXT)
    }

    fn read(&mut self) -> Result<Reading> {
        self.press(READ)?;
        self.driver
            .0
            .lock()
            .unwrap()
            .reading
            .take()
            .context("missing editor reading")
    }

    pub(super) fn edit(&mut self, line: u32) -> Result<()> {
        let before = self.read()?;
        self.driver.0.lock().unwrap().line = line;
        self.press(EDIT)?;
        let after = self.read()?;
        ensure!(
            after.text.len() == before.text.len() + 6
                && after
                    .text
                    .lines()
                    .nth(line as usize)
                    .is_some_and(|text| text.starts_with("draft ")),
            "typing did not update the active draft"
        );
        ensure!(
            after.selection
                == [EditorSelection::new(
                    EditorPosition::new(line, 0),
                    EditorPosition::new(line, 5)
                )]
                && after.offset > 0.,
            "selection or scroll did not take effect: {:?}, {}",
            after.selection,
            after.offset
        );
        Ok(())
    }

    pub(super) fn refresh(&mut self, snapshot: Snapshot) -> Result<()> {
        let before = self.read()?;
        let node = self
            .mounted
            .node("Source file")
            .context("missing source editor")?;
        let focus = self.mounted.focus_changes();
        self.driver.0.lock().unwrap().snapshot = Some(snapshot);
        self.press(APPLY)?;
        ensure!(
            self.mounted.node("Source file") == Some(node),
            "snapshot remounted source editor"
        );
        ensure!(
            self.read()? == before && self.mounted.focus_changes() == focus,
            "snapshot moved reading position, selection, focus or draft"
        );
        Ok(())
    }

    fn delay_read(&mut self, path_action: &str) -> Result<oneshot::Sender<()>> {
        self.driver.0.lock().unwrap().hold = true;
        self.press(path_action)?;
        self.driver
            .0
            .lock()
            .unwrap()
            .release
            .take()
            .context("delayed read did not start")
    }

    fn key(&mut self, chord: &str) -> Result<()> {
        use nsh_core::{
            EventKind, EventPayload, PayloadValue, ROOT_ID,
            keymap::{KeyMatch, Keystroke},
        };
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        let stroke = Keystroke::parse_with(chord, false).expect("valid key");
        let KeyMatch::Fire(id) = self.mounted.keymap.find(stroke, true, false) else {
            anyhow::bail!("missing editor shortcut {chord}")
        };
        ensure!(self.core.component_event(
            ROOT_ID,
            EventKind::KeyCommand,
            &EventPayload::Value(PayloadValue::Number(id as f64))
        ));
        self.mounted.pump(&mut self.core, &self.clock);
        Ok(())
    }

    fn input_event(&mut self, field: &str, kind: nsh_core::EventKind, text: &str) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        let node = self
            .mounted
            .node(field)
            .with_context(|| format!("missing {field}"))?;
        ensure!(self.core.component_event(
            node,
            kind,
            &nsh_core::EventPayload::Text {
                text: text.into(),
                count: 1
            }
        ));
        self.mounted.pump(&mut self.core, &self.clock);
        Ok(())
    }

    fn answer_save_dialog(&mut self, chosen: PathBuf) -> Result<nsh_core::file_dialog::SaveDialog> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        let (req, dialog) = self
            .mounted
            .file_requests
            .iter()
            .rev()
            .find_map(|(id, req)| match req {
                FileRequest::SaveDialog(d) => Some((*id, d.clone())),
                _ => None,
            })
            .context("missing SaveDialog file request")?;
        self.mounted.file_requests.clear();
        self.driver.0.lock().unwrap().last_save_dialog = Some(dialog.clone());
        ensure!(self.core.component_event(
            ROOT_ID,
            EventKind::FileRequest,
            &EventPayload::file_answer(req, vec![chosen])
        ));
        self.mounted.pump(&mut self.core, &self.clock);
        Ok(dialog)
    }

    fn cancel_save_dialog(&mut self) -> Result<nsh_core::file_dialog::SaveDialog> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        let (req, dialog) = self
            .mounted
            .file_requests
            .iter()
            .rev()
            .find_map(|(id, req)| match req {
                FileRequest::SaveDialog(d) => Some((*id, d.clone())),
                _ => None,
            })
            .context("missing SaveDialog file request")?;
        self.mounted.file_requests.clear();
        self.driver.0.lock().unwrap().last_save_dialog = Some(dialog.clone());
        ensure!(self.core.component_event(
            ROOT_ID,
            EventKind::FileRequest,
            &EventPayload::file_answer(req, Vec::new())
        ));
        self.mounted.pump(&mut self.core, &self.clock);
        Ok(dialog)
    }

    pub(super) fn download_current(&mut self, tag: u32) -> Result<()> {
        let before = self.read()?;
        self.key("meta+shift+s")?;
        let dest = PathBuf::from(format!("/sim-downloads/chaos-{tag}.txt"));
        self.answer_save_dialog(dest.clone())?;
        let downloaded = self
            .driver
            .0
            .lock()
            .unwrap()
            .downloaded_files
            .get(&dest)
            .cloned()
            .context("chaos download did not commit bytes")?;
        ensure!(
            downloaded == before.text.as_bytes(),
            "chaos download content mismatch"
        );
        ensure!(
            self.read()? == before,
            "chaos download must not retarget or alter the active editor buffer"
        );
        Ok(())
    }

    fn verify_replace(&mut self, apple: bool) -> Result<()> {
        use nsh_core::EventKind::{ChangeText, SubmitEditing};
        let before = self.read()?.text;
        self.key(if apple { "meta+alt+f" } else { "ctrl+h" })?;
        self.input_event("Find in file", ChangeText, "reading line 03")?;
        self.input_event("Replace with", ChangeText, "match")?;
        let field = self
            .mounted
            .node("Replace with")
            .context("missing replacement field")?;
        self.core
            .set_states(field, nsh_core::tailwind::state::FOCUSED);
        self.input_event("Replace with", ChangeText, "wrong replacement")?;
        self.key(if apple { "meta+z" } else { "ctrl+z" })?;
        ensure!(
            self.read()?.text == before,
            "field undo changed the document"
        );
        let enter = |s: &mut Self| s.input_event("Replace with", SubmitEditing, "match");
        let focus = self.mounted.focus_changes();
        enter(self)?;
        let preview = self.read()?;
        ensure!(
            preview.text == before && preview.selection[0].head.line == 30,
            "first replacement must preview the first match"
        );
        enter(self)?;
        let one = before.replacen("Reading line 03", "match", 1);
        ensure!(
            self.read()?.text == one,
            "replace must change only the current match"
        );
        enter(self)?;
        ensure!(self.read()?.text == before.replacen("Reading line 03", "match", 2));
        ensure!(
            self.mounted.focus_changes() == focus,
            "replace Enter moved focus"
        );
        self.press("Undo document edit")?;
        ensure!(
            self.read()?.text == one,
            "one undo must restore only the last replacement"
        );
        self.input_event("Replace with", ChangeText, "")?;
        self.press("Replace All")?;
        ensure!(
            self.read()?.text == one.replace("Reading line 03", ""),
            "empty replacement must delete all remaining matches"
        );
        self.key("escape")?;
        self.press("Undo document edit")?;
        ensure!(
            self.read()?.text == one,
            "Replace All must be one undo step"
        );
        self.press("Undo document edit")?;
        ensure!(self.read()?.text == before);
        Ok(())
    }

    fn verify_shortcuts(&mut self, apple: bool) -> Result<()> {
        self.edit(50)?;
        let draft = self.read()?.text;
        self.key(if apple { "meta+f" } else { "ctrl+f" })?;
        {
            let _time = self.clock.enter();
            let _rt = self.runtime.enter();
            let input = self
                .mounted
                .node("Find in file")
                .context("missing search input")?;
            ensure!(self.core.component_event(
                input,
                nsh_core::EventKind::ChangeText,
                &nsh_core::EventPayload::Text {
                    text: "Reading line 07".into(),
                    count: 1
                }
            ));
            self.mounted.pump(&mut self.core, &self.clock);
        }
        let input = self
            .mounted
            .node("Find in file")
            .context("missing search input")?;
        ensure!(
            self.mounted
                .input_config(input)
                .is_some_and(|c| c.submit() == nsh_core::SubmitBehavior::Submit),
            "Enter must submit without blurring the search input"
        );
        let focus = self.mounted.focus_changes();
        for line in [70, 71] {
            let _time = self.clock.enter();
            let _rt = self.runtime.enter();
            ensure!(self.core.component_event(
                input,
                nsh_core::EventKind::SubmitEditing,
                &nsh_core::EventPayload::Text {
                    text: "Reading line 07".into(),
                    count: 1
                }
            ));
            self.mounted.pump(&mut self.core, &self.clock);
            drop(_rt);
            ensure!(
                self.read()?.selection
                    == [EditorSelection::new(
                        EditorPosition::new(line, 0),
                        EditorPosition::new(line, 15)
                    )]
            );
            ensure!(
                self.mounted.node("Find in file") == Some(input)
                    && self.mounted.focus_changes() == focus,
                "finding the next match moved focus or replaced the input"
            );
        }
        self.key("escape")?;
        ensure!(self.mounted.node("Close Find").is_none());
        self.key(if apple { "meta+s" } else { "ctrl+s" })?;
        ensure!(
            self.driver.0.lock().unwrap().saved.as_ref() == Some(&draft),
            "shortcut did not save the draft"
        );
        self.verify_replace(apple)
    }

    fn verify_editor_operations(&mut self, main_path: &str, other_path: &str) -> Result<()> {
        // Read-only toggle blocks Replace and shows unlock action.
        self.command("editor-toggle-read-only")?;
        ensure!(
            self.mounted.node("Disable read-only mode").is_some(),
            "toggling read-only did not expose unlock control"
        );
        ensure!(
            self.key("meta+alt+f").is_err(),
            "replace shortcut must not bind while read-only"
        );
        self.press("Disable read-only mode")?;
        ensure!(
            self.mounted.node("Disable read-only mode").is_none(),
            "unlock control did not return to writable mode"
        );

        // Revert and Reload from Disk (both clean reload and dirty conflict).
        let saved_baseline = self.read()?.text;
        self.edit(10)?;
        self.command("editor-revert")?;
        ensure!(
            self.read()?.text == saved_baseline,
            "revert did not restore the saved baseline"
        );
        {
            let mut input = self.driver.0.lock().unwrap();
            let entry = input.files.get_mut(main_path).context("main file entry")?;
            entry.text = "Disk updated v1\n".into();
            entry.revision = "rev-disk-1".into();
        }
        self.command("editor-reload")?;
        ensure!(
            self.read()?.text == "Disk updated v1\n",
            "reload did not update clean document from disk"
        );
        self.insert("draft ")?;
        {
            let mut input = self.driver.0.lock().unwrap();
            let entry = input.files.get_mut(main_path).context("main file entry")?;
            entry.text = "Disk updated v2\n".into();
            entry.revision = "rev-disk-2".into();
        }
        self.command("editor-reload")?;
        ensure!(
            self.mounted.node("Reload from Disk").is_some() && self.read()?.text.contains("draft "),
            "reload on dirty document must preserve draft and expose conflict bar"
        );
        self.press("Reload from Disk")?;
        ensure!(
            self.read()?.text == "Disk updated v2\n",
            "Reload from Disk action did not apply disk version"
        );

        // New File -> Save opens remote Save As dialog -> error -> overwrite prompt -> retarget without duplicates.
        self.command("editor-new-file")?;
        ensure!(
            self.read()?.text.is_empty(),
            "New File must open an empty untitled document"
        );
        self.insert("hello new file\n")?;
        self.press("Save file")?;
        ensure!(
            self.mounted.node("Save As path").is_some()
                && self.mounted.node("Confirm Save As").is_some(),
            "saving an untitled remote buffer must open the Save As dialog"
        );
        self.input_event(
            "Save As path",
            EventKind::ChangeText,
            "/missing/dir/note.txt",
        )?;
        self.press("Confirm Save As")?;
        ensure!(
            self.mounted.node("Save As path").is_some(),
            "missing parent error must keep Save As dialog open"
        );
        self.input_event("Save As path", EventKind::ChangeText, other_path)?;
        self.press("Confirm Save As")?;
        ensure!(
            self.mounted.node("Save As path").is_some()
                && self
                    .driver
                    .0
                    .lock()
                    .unwrap()
                    .save_as_calls
                    .last()
                    .is_some_and(|(_, p, _, ov)| p == other_path && !ov),
            "existing target must request overwrite confirmation"
        );
        self.press("Confirm Save As")?;
        ensure!(
            self.mounted.node("Save As path").is_none()
                && self.read()?.text == "hello new file\n"
                && self
                    .driver
                    .0
                    .lock()
                    .unwrap()
                    .save_as_calls
                    .last()
                    .is_some_and(|(_, p, _, ov)| p == other_path && *ov),
            "confirming overwrite must save as and close the Save As dialog"
        );

        self.verify_remote_download(other_path)?;

        // Dirty-tab Close Confirmation: Cancel -> Discard -> Save & Close.
        self.insert("unsaved ")?;
        let expected_unsaved = self.read()?.text;
        self.key("meta+w")?;
        ensure!(
            self.mounted.node("Save and close tab").is_some()
                && self.mounted.node("Discard changes and close tab").is_some()
                && self.mounted.node("Cancel closing tab").is_some(),
            "closing a dirty tab must open Save / Discard / Cancel confirmation"
        );
        self.press("Cancel closing tab")?;
        ensure!(
            self.mounted.node("Save and close tab").is_none()
                && self.read()?.text == expected_unsaved,
            "canceling close must preserve the dirty tab"
        );
        self.key("meta+w")?;
        self.press("Discard changes and close tab")?;
        ensure!(
            self.mounted.node("Save and close tab").is_none()
                && self.read()?.text == "Disk updated v2\n",
            "discarding changes must close the dirty tab and reveal the previous tab"
        );
        self.insert("saved on close\n")?;
        let expected_on_close = self.read()?.text;
        self.key("meta+w")?;
        self.press("Save and close tab")?;
        ensure!(
            self.driver.0.lock().unwrap().saved.as_ref() == Some(&expected_on_close)
                && self.mounted.node("Source file").is_none()
                && self.mounted.node("New File").is_some(),
            "Save and close must save the dirty file and close the final tab"
        );
        Ok(())
    }

    #[inline(never)]
    fn verify_remote_download(&mut self, other_path: &str) -> Result<()> {
        // 1. Clean remote file Download via mod+shift+s: native SaveDialog, multi-chunk
        //    workspace.file.read_chunk, no remote Save As dialog, no tab retargeting.
        let save_as_before = {
            let mut input = self.driver.0.lock().unwrap();
            input.chunk_size_override = Some(6);
            input.read_chunk_calls.clear();
            input.read_chunk_count = 0;
            input.last_op_error.clear();
            input.save_as_calls.len()
        };
        self.key("meta+shift+s")?;
        ensure!(
            self.mounted.node("Save As path").is_none(),
            "Download shortcut must open native SaveDialog rather than remote Save As dialog"
        );
        let dl_dest = PathBuf::from("/sim-downloads/downloaded.txt");
        let dialog = self.answer_save_dialog(dl_dest.clone())?;
        ensure!(
            dialog.directory == Some(PathBuf::from("/sim-downloads"))
                && dialog.button_label.as_deref() == Some("Download"),
            "remote Download dialog must use local default_download_dir: {dialog:?}"
        );
        {
            let input = self.driver.0.lock().unwrap();
            ensure!(
                input.downloaded_files.get(&dl_dest).map(Vec::as_slice)
                    == Some(b"hello new file\n".as_slice())
                    && input.read_chunk_calls
                        == vec![
                            ("remote-a".into(), other_path.into(), 0),
                            ("remote-a".into(), other_path.into(), 6),
                            ("remote-a".into(), other_path.into(), 12),
                        ]
                    && input.save_as_calls.len() == save_as_before,
                "remote clean Download must stream chunks and not call save_as: calls={:?}",
                input.read_chunk_calls
            );
        }
        ensure!(
            self.read()?.text == "hello new file\n",
            "Download must not retarget or alter the open tab"
        );

        // 2. Cancelled SaveDialog performs zero RPCs and writes nothing.
        {
            let mut input = self.driver.0.lock().unwrap();
            input.read_chunk_calls.clear();
            input.downloaded_files.clear();
        }
        self.command("editor-download")?;
        self.cancel_save_dialog()?;
        {
            let input = self.driver.0.lock().unwrap();
            ensure!(
                input.read_chunk_calls.is_empty() && input.downloaded_files.is_empty(),
                "cancelling Download must not invoke read_chunk or write files"
            );
        }

        // 3. Dirty remote buffer Download writes live editor text without calling read_chunk.
        self.insert("dirty ")?;
        let expected_dirty = self.read()?.text;
        ensure!(
            expected_dirty.contains("dirty ") && expected_dirty != "hello new file\n",
            "expected editor insert to dirty buffer, got {expected_dirty:?}"
        );
        self.command("editor-download")?;
        let dirty_dest = PathBuf::from("/sim-downloads/dirty.txt");
        self.answer_save_dialog(dirty_dest.clone())?;
        {
            let input = self.driver.0.lock().unwrap();
            let actual_bytes = input.downloaded_files.get(&dirty_dest).cloned();
            ensure!(
                input.read_chunk_calls.is_empty()
                    && actual_bytes.as_deref() == Some(expected_dirty.as_bytes())
                    && input.save_as_calls.len() == save_as_before,
                "dirty remote Download must write the in-memory buffer: expected={expected_dirty:?}, actual={:?}, read_chunk_calls={:?}, save_as_len={} (before={save_as_before}), last_op_error={:?}",
                actual_bytes.as_deref().map(String::from_utf8_lossy),
                input.read_chunk_calls,
                input.save_as_calls.len(),
                input.last_op_error,
            );
        }
        ensure!(
            self.read()?.text == expected_dirty,
            "dirty remote Download must keep the buffer intact"
        );
        self.command("editor-revert")?;

        // 4. Mid-download read_chunk failure aborts staging and surfaces an error.
        {
            let mut input = self.driver.0.lock().unwrap();
            input.chunk_size_override = Some(6);
            input.read_chunk_count = 0;
            input.fail_read_chunk_at = Some(2);
            input.aborted_downloads.clear();
            input.last_op_error.clear();
        }
        self.key("meta+shift+s")?;
        let failed_dest = PathBuf::from("/sim-downloads/failed.txt");
        self.answer_save_dialog(failed_dest.clone())?;
        {
            let input = self.driver.0.lock().unwrap();
            ensure!(
                input.aborted_downloads.contains(&failed_dest)
                    && !input.downloaded_files.contains_key(&failed_dest)
                    && !input.last_op_error.is_empty(),
                "failed chunk download must abort staged file and record error"
            );
        }

        // 4b. Mid-download adversarial chunk faults: version/size change, stalled offset,
        //     and invalid base64 must each abort staging (leaving any existing target untouched)
        //     and surface a clear user-visible error.
        for (label, fault, dest_name, expected_err) in [
            (
                "version/size change",
                ReadChunkFault::VersionMismatch,
                "/sim-downloads/version-changed.txt",
                "File changed on remote host",
            ),
            (
                "stalled chunk",
                ReadChunkFault::StalledOffset,
                "/sim-downloads/stalled.txt",
                "Remote file download stalled",
            ),
            (
                "invalid base64",
                ReadChunkFault::InvalidBase64,
                "/sim-downloads/bad-b64.txt",
                "Invalid download chunk encoding",
            ),
            (
                "misaligned offset",
                ReadChunkFault::MisalignedOffset,
                "/sim-downloads/misaligned.txt",
                "Remote file download offset mismatch",
            ),
            (
                "chunk length mismatch",
                ReadChunkFault::NextOffsetMismatch,
                "/sim-downloads/length-mismatch.txt",
                "Remote file download chunk length mismatch",
            ),
            (
                "truncated eof",
                ReadChunkFault::TruncatedEof,
                "/sim-downloads/truncated-eof.txt",
                "Incomplete remote download",
            ),
        ] {
            let dest = PathBuf::from(dest_name);
            let sentinel = b"existing-target-untouched".to_vec();
            {
                let mut input = self.driver.0.lock().unwrap();
                input.chunk_size_override = Some(6);
                input.read_chunk_count = 0;
                input.read_chunk_fault_at = Some((2, fault));
                input.aborted_downloads.clear();
                input.last_op_error.clear();
                input
                    .downloaded_files
                    .insert(dest.clone(), sentinel.clone());
            }
            self.key("meta+shift+s")?;
            self.answer_save_dialog(dest.clone())?;
            {
                let input = self.driver.0.lock().unwrap();
                ensure!(
                    input.aborted_downloads.contains(&dest)
                        && input.downloaded_files.get(&dest) == Some(&sentinel)
                        && input.last_op_error.contains(expected_err),
                    "mid-download {label} must abort staged file, leave target untouched, and surface '{expected_err}': aborted={:?}, err={:?}",
                    input.aborted_downloads,
                    input.last_op_error
                );
            }
        }

        // 5. Legacy remote daemon fallback (no workspace.file.read_chunk) writes open buffer text.
        {
            let mut input = self.driver.0.lock().unwrap();
            input.legacy_no_read_chunk = true;
            input.last_op_error.clear();
        }
        self.command("editor-download")?;
        let legacy_dest = PathBuf::from("/sim-downloads/legacy.txt");
        self.answer_save_dialog(legacy_dest.clone())?;
        {
            let mut input = self.driver.0.lock().unwrap();
            input.legacy_no_read_chunk = false;
            ensure!(
                input.downloaded_files.get(&legacy_dest).map(Vec::as_slice)
                    == Some(b"hello new file\n".as_slice())
                    && input.last_op_error.is_empty(),
                "legacy remote daemon without read_chunk must fall back to open text buffer"
            );
        }

        // 6. Remote uneditable binary file Download from placeholder.
        let expected_bin = {
            let mut input = self.driver.0.lock().unwrap();
            input.chunk_size_override = Some(7);
            input.read_chunk_calls.clear();
            input.read_chunk_count = 0;
            input.last_op_error.clear();
            input
                .binary_files
                .get("/sim/archive.bin")
                .cloned()
                .context("binary fixture")?
        };
        self.press(OPEN_BIN)?;
        ensure!(
            self.mounted.node("Download file").is_some(),
            "remote uneditable binary placeholder must expose Download button"
        );
        self.press("Download file")?;
        let bin_dest = PathBuf::from("/sim-downloads/archive.bin");
        self.answer_save_dialog(bin_dest.clone())?;
        {
            let input = self.driver.0.lock().unwrap();
            ensure!(
                input.downloaded_files.get(&bin_dest) == Some(&expected_bin)
                    && input.read_chunk_calls.len() == 3
                    && input.read_chunk_calls[0].0 == "remote-a"
                    && input.read_chunk_calls[0].1 == "/sim/archive.bin",
                "remote binary download must transfer exact raw bytes across chunks"
            );
        }
        self.key("meta+w")?;
        ensure!(
            self.mounted.node("Download file").is_none(),
            "closing clean binary tab must return to previous editable tab"
        );

        // 7. Remote binary file outside the workspace root (e.g. opened from Terminal link):
        //    must still expose Download and stream exact bytes via workspace.file.read_chunk.
        let expected_outside = {
            let mut input = self.driver.0.lock().unwrap();
            input.chunk_size_override = Some(10);
            input.read_chunk_calls.clear();
            input.read_chunk_count = 0;
            input.last_op_error.clear();
            input
                .binary_files
                .get("/tmp/terminal-artifact.bin")
                .cloned()
                .context("outside binary fixture")?
        };
        self.press(OPEN_OUTSIDE_BIN)?;
        ensure!(
            self.mounted.node("Download file").is_some(),
            "outside-workspace binary placeholder must expose Download button"
        );
        self.press("Download file")?;
        let outside_dest = PathBuf::from("/sim-downloads/terminal-artifact.bin");
        self.answer_save_dialog(outside_dest.clone())?;
        {
            let input = self.driver.0.lock().unwrap();
            ensure!(
                input.downloaded_files.get(&outside_dest) == Some(&expected_outside)
                    && input.read_chunk_calls.len() == 3
                    && input.read_chunk_calls[0].0 == "remote-a"
                    && input.read_chunk_calls[0].1 == "/tmp/terminal-artifact.bin",
                "outside-workspace remote binary download must transfer exact raw bytes: calls={:?}",
                input.read_chunk_calls
            );
        }
        self.key("meta+w")?;
        ensure!(
            self.mounted.node("Download file").is_none(),
            "closing outside binary tab must return to previous editable tab"
        );
        Ok(())
    }

    #[inline(never)]
    fn verify_local_download(&mut self, main_path: &str) -> Result<()> {
        let before = self.read()?;
        let expected_dir = PathBuf::from(main_path)
            .parent()
            .map(PathBuf::from)
            .context("local file parent")?;

        // Clean local file Download via mod+shift+s copies source directly without save_as.
        self.key("meta+shift+s")?;
        let clean_dest = PathBuf::from("/local/downloaded_clean.rs");
        let dialog = self.answer_save_dialog(clean_dest.clone())?;
        ensure!(
            dialog.directory == Some(expected_dir)
                && dialog.button_label.as_deref() == Some("Download"),
            "local Download dialog must start in local parent dir: {dialog:?}"
        );
        {
            let input = self.driver.0.lock().unwrap();
            ensure!(
                input.copied_files == vec![(PathBuf::from(main_path), clean_dest.clone())]
                    && input.downloaded_files.get(&clean_dest).map(Vec::as_slice)
                        == Some(before.text.as_bytes())
                    && input.save_as_calls.is_empty(),
                "clean local Download must use copy_local without save_as"
            );
        }
        ensure!(
            self.read()? == before,
            "local clean Download must not retarget the active tab"
        );

        // Dirty local file Download writes the in-memory buffer without copy_local or save_as.
        self.insert("local copy ")?;
        let expected_dirty = self.read()?.text;
        self.key("meta+shift+s")?;
        let dirty_dest = PathBuf::from("/local/downloaded_dirty.rs");
        self.answer_save_dialog(dirty_dest.clone())?;
        {
            let input = self.driver.0.lock().unwrap();
            ensure!(
                input.copied_files.len() == 1
                    && input.downloaded_files.get(&dirty_dest).map(Vec::as_slice)
                        == Some(expected_dirty.as_bytes())
                    && input.save_as_calls.is_empty(),
                "dirty local Download must write the in-memory buffer without copy_local or save_as"
            );
        }

        // Local Untitled -> Save still routes through SaveDialog + workspace.file.save_as.
        self.command("editor-new-file")?;
        self.insert("local untitled\n")?;
        self.press("Save file")?;
        let untitled_target = PathBuf::from("/local/saved_untitled.rs");
        self.answer_save_dialog(untitled_target)?;
        let driver = self.driver.0.lock().unwrap();
        ensure!(
            driver.save_as_calls.last()
                == Some(&(
                    "local".into(),
                    "/local/saved_untitled.rs".into(),
                    "local untitled\n".into(),
                    true,
                )),
            "local untitled Save did not invoke workspace.file.save_as with overwrite=true"
        );
        Ok(())
    }

    fn jump_and_close(&mut self) -> Result<()> {
        self.press(JUMP)?;
        let target = [EditorSelection::caret(EditorPosition::new(41, 0))];
        let mut jumped = self.read()?;
        for _ in 0..8 {
            if jumped.selection == target {
                break;
            }
            jumped = self.read()?;
        }
        ensure!(
            jumped.selection == target,
            "file link did not reveal its requested line: {:?}",
            jumped.selection
        );
        let release = self.delay_read(OPEN_B)?;
        self.press(TOGGLE)?;
        release
            .send(())
            .map_err(|_| anyhow::anyhow!("pending read was dropped"))?;
        self.press(READ)?;
        self.press(TOGGLE)?;
        ensure!(
            self.read()?.text == jumped.text,
            "a closed sidebar accepted a stale file read"
        );
        Ok(())
    }

    pub(super) fn late_read(&mut self, snapshot: Snapshot) -> Result<()> {
        let draft = self.read()?.text;
        let release = self.delay_read(OPEN_A)?;
        self.press(OPEN_B)?;
        ensure!(
            self.read()?.text == "Second file",
            "explicit navigation did not open B"
        );
        let node = self.mounted.node("Source file");
        self.refresh(snapshot)?;
        release
            .send(())
            .map_err(|_| anyhow::anyhow!("old read was dropped"))?;
        self.press(READ)?;
        ensure!(
            self.read()?.text == "Second file" && self.mounted.node("Source file") == node,
            "late read stole the active file"
        );
        self.press(OPEN_A)?;
        ensure!(self.read()?.text == draft, "switching back lost the draft");
        Ok(())
    }
}

pub(super) fn fixture() -> String {
    (0..180).map(|i| format!("Reading line {i:03}\n")).collect()
}

pub(super) fn verify(now: u64, seed: u64, snapshot: &Snapshot, file: Value) -> Result<()> {
    let main_path = file["path"].as_str().context("file path")?.to_owned();
    let other_path = format!("{main_path}.other");
    let mut editor = EditorSession::new(now, seed, file.clone())?;
    editor.edit(48)?;
    for i in 0..3 {
        let mut update = snapshot.clone();
        update
            .client
            .host_summaries
            .get_mut("remote-a")
            .context("remote file host")?
            .reconnect_count += i;
        editor.refresh(update)?;
    }
    editor.late_read(snapshot.clone())?;
    editor.jump_and_close()?;
    editor.press("Find in File")?;
    editor.key("escape")?;
    editor.verify_shortcuts(true)?;
    editor.verify_editor_operations(&main_path, &other_path)?;
    EditorSession::on_platform(now, seed, file.clone(), nsh_core::platform::Os::Linux)?
        .verify_shortcuts(false)?;
    EditorSession::with_host(
        now,
        seed,
        file.clone(),
        nsh_core::platform::Os::MacOs,
        "local",
    )?
    .verify_local_download(&main_path)?;
    let mut large_file = file;
    let original = "Aa\n".repeat(10_001);
    large_file["text"] = Value::String(original.clone());
    let mut large = EditorSession::new(now, seed, large_file)?;
    large.key("meta+alt+f")?;
    large.input_event("Find in file", nsh_core::EventKind::ChangeText, "aa")?;
    large.input_event("Replace with", nsh_core::EventKind::ChangeText, "$1aa")?;
    large.press("Replace All")?;
    ensure!(
        large.read()?.text == "$1aa\n".repeat(10_001),
        "replace all truncated at the editor highlight limit"
    );
    large.press("Undo document edit")?;
    ensure!(large.read()?.text == original);
    verify_workbench(now, seed)?;
    verify_chat_links(now, seed)?;
    Ok(())
}

const WB_CMD: &str = "Workbench execute command";
const WB_OPEN_TAB: &str = "Workbench open tab";
const WB_CLOSE: &str = "Workbench close";
const WB_OPEN_BOARD: &str = "Workbench open board";
const WB_SET_CARD_TERM: &str = "Workbench set card terminal";
const WB_OPEN_CARD_QUICK: &str = "Workbench open card quick";
const WB_CREATE_IN_CARD: &str = "Workbench create in card";
const WB_OBSERVE: &str = "Workbench observe";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct WbObservation {
    page: String,
    card: String,
    card_tab: String,
    card_terminal_focused: bool,
    terminal_selection: String,
}

#[derive(Default)]
struct WbInput {
    command: String,
    tab: WorkbenchTab,
    card_id: String,
    project_id: String,
    card_tab: String,
    agent: bool,
    obs: Option<WbObservation>,
    interrupted_terminals: Vec<String>,
    created_shells: Vec<String>,
    shell_seq: u64,
}

type WbDriver = SimPropHandle<WbInput>;

#[derive(Clone, PartialEq, Props)]
struct WorkbenchProbeProps {
    #[prop(default)]
    snapshot: Prop<Value>,
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    seed: Prop<u64>,
    #[prop(default)]
    driver: Prop<WbDriver>,
}

fn make_live_shell_entry(
    id: &str,
    number: u64,
    name: &str,
    origin_card_id: Option<&str>,
    now: u64,
) -> TerminalEntry {
    TerminalEntry {
        id: id.to_owned(),
        conversation_id: None,
        number,
        name: Some(name.to_owned()),
        origin_card_id: origin_card_id.map(str::to_owned),
        agent_engine: None,
        runtime: Some(TerminalRuntime {
            core_id: Some("sim-core".into()),
            terminal: Some(format!("pty-{id}")),
            state: "running".into(),
            connection: "connected".into(),
            error: None,
            agent_status: None,
            agent_turn: None,
            observed_agent: None,
            waiting: None,
            command: None,
        }),
        agent: None,
        created_at: now,
    }
}

fn make_shell_context(
    id: &str,
    project_id: &str,
    cwd: &str,
    card_id: Option<&str>,
) -> TerminalContext {
    TerminalContext {
        terminal_id: id.to_owned(),
        core_id: "sim-core".into(),
        terminal: format!("pty-{id}"),
        cwd: Some(cwd.to_owned()),
        directory_root: Some(cwd.to_owned()),
        project_id: Some(project_id.to_owned()),
        card_id: card_id.map(str::to_owned),
        branch: Some("main".into()),
        ..Default::default()
    }
}

#[component]
fn WorkbenchProbe(props: WorkbenchProbeProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now = props.now_ms.get_untracked();
    let ui = Ui::with_clock(move || now);
    let snapshot: Snapshot =
        serde_json::from_value(props.snapshot.get_untracked()).expect("workbench snapshot");
    let driver = props.driver.get_untracked();

    ui.project.set("proj-wb".into());
    ui.page.set("board".into());
    ui.snapshot.set(snapshot);
    ui.snapshot_ready.set(true);

    let rpc = driver.clone();
    ui.set_rpc_dispatcher(
        canban_types::deterministic_id_gen(props.seed.get_untracked()),
        move |method, params, _| {
            let response = match method {
                "terminal.interrupt" => {
                    if let Some(tid) = params["terminal_id"].as_str() {
                        rpc.0
                            .lock()
                            .unwrap()
                            .interrupted_terminals
                            .push(tid.to_owned());
                    }
                    Ok(json!({ "ok": true }))
                }
                "terminal.create" => {
                    let (seq, id) = {
                        let mut input = rpc.0.lock().unwrap();
                        input.shell_seq += 1;
                        let seq = input.shell_seq;
                        let id = format!("sim-aux-shell-{seq}");
                        input.created_shells.push(id.clone());
                        (seq, id)
                    };
                    let project_id = params["project_id"]
                        .as_str()
                        .unwrap_or("proj-wb")
                        .to_owned();
                    let cwd = params["cwd"].as_str().unwrap_or("/sim/wb").to_owned();
                    let card_id = params["card_id"].as_str().map(str::to_owned);
                    let entry = make_live_shell_entry(
                        &id,
                        100 + seq,
                        &format!("Aux Shell {seq}"),
                        card_id.as_deref(),
                        now,
                    );
                    let ctx = make_shell_context(&id, &project_id, &cwd, card_id.as_deref());
                    ui.snapshot.update(|s| {
                        s.client.entity_hosts.insert(id.clone(), "local".into());
                        s.terminals.push(entry);
                        s.terminal_contexts.push(ctx);
                    });
                    Ok(json!({ "id": id }))
                }
                _ => Ok(json!({})),
            };
            async move { response }
        },
    );

    let cmd_driver = driver.clone();
    let tab_driver = driver.clone();
    let card_term_driver = driver.clone();
    let quick_driver = driver.clone();
    let create_driver = driver.clone();
    let obs_driver = driver.clone();

    view()
        .size_full()
        .child(view().label(WB_CMD).on_press(move |_: &()| {
            let cmd = std::mem::take(&mut cmd_driver.0.lock().unwrap().command);
            canban_ui::commands::execute(ui, &cmd);
        }))
        .child(view().label(WB_OPEN_TAB).on_press(move |_: &()| {
            let tab = tab_driver.0.lock().unwrap().tab;
            files::sidebar::open_tab(ui, tab);
        }))
        .child(view().label(WB_CLOSE).on_press(move |_: &()| {
            files::sidebar::close(ui);
        }))
        .child(view().label(WB_OPEN_BOARD).on_press(move |_: &()| {
            ui.open_board();
        }))
        .child(view().label(WB_SET_CARD_TERM).on_press(move |_: &()| {
            let (cid, ctab) = {
                let d = card_term_driver.0.lock().unwrap();
                (d.card_id.clone(), d.card_tab.clone())
            };
            ui.open_card(cid);
            ui.card_tab.set(ctab);
        }))
        .child(view().label(WB_OPEN_CARD_QUICK).on_press(move |_: &()| {
            let cid = quick_driver.0.lock().unwrap().card_id.clone();
            canban_ui::terminals::open_card_quick(ui, &cid);
        }))
        .child(view().label(WB_CREATE_IN_CARD).on_press(move |_: &()| {
            let (pid, cid, agent) = {
                let d = create_driver.0.lock().unwrap();
                (d.project_id.clone(), d.card_id.clone(), d.agent)
            };
            canban_ui::terminals::create_in_card(ui, pid, cid, agent);
        }))
        .child(view().label(WB_OBSERVE).on_press(move |_: &()| {
            obs_driver.0.lock().unwrap().obs = Some(WbObservation {
                page: ui.page.get_untracked(),
                card: ui.card.get_untracked(),
                card_tab: ui.card_tab.get_untracked(),
                card_terminal_focused: ui.card_terminal_focused.get_untracked(),
                terminal_selection: ui.terminal_selection.get_untracked(),
            });
        }))
        .child(canban_ui::frame::screen(ui))
}

struct WorkbenchSession {
    core: Core<ApproxTextEngine>,
    mounted: SimMountedTree,
    clock: Clock,
    runtime: tokio::runtime::Runtime,
    driver: WbDriver,
}

impl WorkbenchSession {
    fn new(now: u64, seed: u64) -> Result<Self> {
        let proj: canban_types::Project = serde_json::from_value(json!({
            "id": "proj-wb",
            "name": "Workbench Proj",
            "directory": "/sim/wb",
            "workflow": canban_types::Workflow::default(),
            "target_branch": "main",
            "created_at": now,
        }))?;
        let make_card = |id: &str, number: u64, title: &str| -> Result<canban_types::Card> {
            Ok(serde_json::from_value(json!({
                "id": id,
                "project_id": "proj-wb",
                "number": number,
                "title": title,
                "body": "",
                "stage": "todo",
                "revision": 1,
                "attention": null,
                "archived_at": null,
                "archive": null,
                "archive_error": null,
                "worktree": null,
                "created_at": now,
            }))?)
        };
        let card_with_shell = make_card("card-with-shell", 1, "Card With Shell")?;
        let card_empty = make_card("card-empty", 2, "Card Empty")?;

        let mut wb_snapshot = Snapshot::default();
        wb_snapshot.projects.push(proj);
        wb_snapshot.cards.push(card_with_shell);
        wb_snapshot.cards.push(card_empty);
        wb_snapshot
            .terminals
            .push(make_live_shell_entry("shell-a", 1, "Shell A", None, now));
        wb_snapshot
            .terminals
            .push(make_live_shell_entry("shell-b", 2, "Shell B", None, now));
        wb_snapshot.terminals.push(make_live_shell_entry(
            "shell-card-1",
            3,
            "Card Shell 1",
            Some("card-with-shell"),
            now,
        ));
        wb_snapshot
            .terminal_contexts
            .push(make_shell_context("shell-a", "proj-wb", "/sim/wb", None));
        wb_snapshot
            .terminal_contexts
            .push(make_shell_context("shell-b", "proj-wb", "/sim/wb", None));
        wb_snapshot.terminal_contexts.push(make_shell_context(
            "shell-card-1",
            "proj-wb",
            "/sim/wb",
            Some("card-with-shell"),
        ));
        for id in [
            "proj-wb",
            "card-with-shell",
            "card-empty",
            "shell-a",
            "shell-b",
            "shell-card-1",
        ] {
            wb_snapshot
                .client
                .entity_hosts
                .insert(id.into(), "local".into());
        }

        let snapshot_val = serde_json::to_value(&wb_snapshot)?;
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let driver = WbDriver::default();
        let capture = driver.clone();
        let (core, mounted, clock) = {
            let _rt = runtime.enter();
            MountedProbeSession::mount_with_options(
                1280.,
                1400.,
                now,
                ProbeMountOptions {
                    content_culling: Some(false),
                    env: Some(nsh_core::element::Environment {
                        os: nsh_core::platform::Os::MacOs,
                        ..Default::default()
                    }),
                    initial_pump: ProbeInitialPump::Short,
                    ..Default::default()
                },
                &Root::new::<WorkbenchProbe>(move || WorkbenchProbeProps {
                    snapshot: snapshot_val.clone().into(),
                    now_ms: now.into(),
                    seed: seed.into(),
                    driver: capture.clone().into(),
                }),
                "initial mount of WorkbenchProbe",
            )?
            .into_parts()
        };
        Ok(Self {
            core,
            mounted,
            clock,
            runtime,
            driver,
        })
    }

    fn press(&mut self, label: &str) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        self.mounted.press_short(&mut self.core, &self.clock, label)
    }

    fn command(&mut self, id: &str) -> Result<()> {
        self.driver.0.lock().unwrap().command = id.to_owned();
        self.press(WB_CMD)
    }

    fn open_tab(&mut self, tab: WorkbenchTab) -> Result<()> {
        self.driver.0.lock().unwrap().tab = tab;
        self.press(WB_OPEN_TAB)
    }

    fn close_workbench(&mut self) -> Result<()> {
        self.press(WB_CLOSE)
    }

    fn open_board(&mut self) -> Result<()> {
        self.press(WB_OPEN_BOARD)
    }

    fn set_card_terminal(&mut self, card_id: &str, card_tab: &str) -> Result<()> {
        {
            let mut d = self.driver.0.lock().unwrap();
            d.card_id = card_id.to_owned();
            d.card_tab = card_tab.to_owned();
        }
        self.press(WB_SET_CARD_TERM)
    }

    fn open_card_quick(&mut self, card_id: &str) -> Result<()> {
        self.driver.0.lock().unwrap().card_id = card_id.to_owned();
        self.press(WB_OPEN_CARD_QUICK)
    }

    fn create_in_card(&mut self, project_id: &str, card_id: &str, agent: bool) -> Result<()> {
        {
            let mut d = self.driver.0.lock().unwrap();
            d.project_id = project_id.to_owned();
            d.card_id = card_id.to_owned();
            d.agent = agent;
        }
        self.press(WB_CREATE_IN_CARD)
    }

    fn observe(&mut self) -> Result<WbObservation> {
        self.press(WB_OBSERVE)?;
        self.driver
            .0
            .lock()
            .unwrap()
            .obs
            .take()
            .context("missing workbench observation")
    }

    /// Dispatches `interrupt-terminal`, which targets `ui.files.shell_terminal_id`, and returns
    /// the exact terminal ID that received the interrupt RPC.
    fn active_shell_terminal_id(&mut self) -> Result<String> {
        let before = self.driver.0.lock().unwrap().interrupted_terminals.len();
        self.command("interrupt-terminal")?;
        let d = self.driver.0.lock().unwrap();
        ensure!(
            d.interrupted_terminals.len() == before + 1,
            "interrupt-terminal did not dispatch for an active shell"
        );
        Ok(d.interrupted_terminals.last().unwrap().clone())
    }
}

fn verify_workbench(now: u64, seed: u64) -> Result<()> {
    let mut wb = WorkbenchSession::new(now, seed)?;

    // 1. Right Workbench [Board | Diff | Files | >_] tab switching & Cmd+J toggle preserves
    //    `shell_terminal_id` and single active PTY ownership.
    wb.command("toggle-workbench-shell")?;
    ensure!(
        wb.mounted.node("Close Workbench").is_some()
            && wb.mounted.node("New shell").is_some()
            && !wb.mounted.has_text("New Shell"),
        "opening Workbench Shell must mount live auxiliary shell without empty overlay"
    );

    // Select the second shell (`shell-b`) via terminal-tab-2 and confirm `shell_terminal_id`.
    wb.command("terminal-tab-2")?;
    ensure!(
        wb.active_shell_terminal_id()? == "shell-b",
        "terminal-tab-2 must select shell-b as active shell_terminal_id"
    );

    // Cycle across all four Workbench tabs [Board | Diff | Files | >_] and verify preservation.
    for tab in [
        WorkbenchTab::Board,
        WorkbenchTab::Diff,
        WorkbenchTab::Files,
        WorkbenchTab::Shell,
    ] {
        wb.open_tab(tab)?;
    }
    ensure!(
        !wb.mounted.has_text("New Shell") && wb.active_shell_terminal_id()? == "shell-b",
        "Workbench [Board | Diff | Files | >_] tab switching must preserve shell_terminal_id"
    );

    // `files::sidebar::toggle` ("open-editor") closes and reopens Workbench preserving `shell_terminal_id`.
    wb.command("open-editor")?;
    wb.command("open-editor")?;
    ensure!(
        !wb.mounted.has_text("New Shell") && wb.active_shell_terminal_id()? == "shell-b",
        "files::sidebar::toggle must preserve shell_terminal_id across close/reopen"
    );

    // `Cmd+J` (`toggle-workbench-shell`) closes when on Shell, reopens on Shell preserving `shell_terminal_id`.
    wb.command("toggle-workbench-shell")?;
    wb.command("toggle-workbench-shell")?;
    ensure!(
        !wb.mounted.has_text("New Shell") && wb.active_shell_terminal_id()? == "shell-b",
        "Cmd+J toggle-workbench-shell must preserve shell_terminal_id across close/reopen"
    );

    // When Workbench is open on Files, Cmd+J switches directly to Shell without closing.
    wb.open_tab(WorkbenchTab::Files)?;
    wb.command("toggle-workbench-shell")?;
    ensure!(
        !wb.mounted.has_text("New Shell") && wb.active_shell_terminal_id()? == "shell-b",
        "Cmd+J from Files tab must switch to Shell and preserve shell_terminal_id"
    );

    wb.open_board()?;

    // 2. `terminals::open_card_quick`, `terminals::create_in_card`, and `commands::execute(ui, "new-terminal")`
    //    delegate cleanly to Right Workbench Shell.

    // 2a. `open_card_quick` on a card with an existing live shell (`shell-card-1`).
    wb.set_card_terminal("card-with-shell", "shell-card-1")?;
    wb.close_workbench()?;
    wb.open_card_quick("card-with-shell")?;
    let obs = wb.observe()?;
    ensure!(
        !obs.card_terminal_focused
            && obs.card_tab == "shell-card-1"
            && !wb.mounted.has_text("New Shell")
            && wb.active_shell_terminal_id()? == "shell-card-1",
        "open_card_quick(card-with-shell) must delegate to Workbench Shell: {obs:?}"
    );

    // 2b. `open_card_quick` on a card with no live shell delegates to `create_in_card` -> Workbench Shell.
    wb.set_card_terminal("card-empty", "")?;
    wb.close_workbench()?;
    wb.open_card_quick("card-empty")?;
    let obs_empty = wb.observe()?;
    ensure!(
        obs_empty.page == "card"
            && obs_empty.card == "card-empty"
            && !obs_empty.card_terminal_focused
            && !obs_empty.card_tab.is_empty()
            && !wb.mounted.has_text("New Shell")
            && wb.active_shell_terminal_id()? == obs_empty.card_tab,
        "open_card_quick(card-empty) must create a shell in Workbench: {obs_empty:?}"
    );

    // 2c. `create_in_card` directly from a non-Shell Workbench tab delegates to Shell.
    wb.set_card_terminal("card-empty", &obs_empty.card_tab)?;
    wb.open_tab(WorkbenchTab::Files)?;
    wb.create_in_card("proj-wb", "card-empty", false)?;
    let obs_created = wb.observe()?;
    ensure!(
        !obs_created.card_terminal_focused
            && !obs_created.card_tab.is_empty()
            && obs_created.card_tab != obs_empty.card_tab
            && !wb.mounted.has_text("New Shell")
            && wb.active_shell_terminal_id()? == obs_created.card_tab,
        "create_in_card must delegate to Workbench Shell: {obs_created:?}"
    );

    // 2d. `commands::execute(ui, "new-terminal")` delegates to Right Workbench auxiliary shell.
    wb.close_workbench()?;
    wb.command("new-terminal")?;
    let obs_new = wb.observe()?;
    let aux_id = wb
        .driver
        .0
        .lock()
        .unwrap()
        .created_shells
        .last()
        .cloned()
        .context("new-terminal did not dispatch terminal.create")?;
    ensure!(
        !obs_new.card_terminal_focused
            && !wb.mounted.has_text("New Shell")
            && wb.active_shell_terminal_id()? == aux_id,
        "commands::execute(new-terminal) must delegate to Workbench Shell: {obs_new:?}"
    );

    Ok(())
}

const CL_SELECT_THREAD: &str = "ChatLinks select thread";
const CL_READ_EDITOR: &str = "ChatLinks read editor";
const CL_READ_TOAST: &str = "ChatLinks read toast";
const CL_DIRECT_OPEN: &str = "ChatLinks direct open";
const CL_DIRECT_MOBILE_OPEN: &str = "ChatLinks direct mobile open";
const CL_SET_DRAWER_AND_TAB: &str = "ChatLinks set drawer and tab";
const CL_OBSERVE_UI: &str = "ChatLinks observe ui";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ChatLinksUiState {
    drawer_open: bool,
    sidebar_open: bool,
    workbench_tab: WorkbenchTab,
}

#[derive(Default)]
struct ChatLinksInput {
    thread_id: String,
    direct_url: String,
    opened_urls: Vec<String>,
    file_reads: Vec<(String, String, String)>,
    files: BTreeMap<(String, String), WorkspaceFile>,
    editor_reading: Option<Reading>,
    toast: String,
    hold_read: bool,
    release_read: Option<oneshot::Sender<()>>,
    target_drawer_open: bool,
    target_workbench_tab: WorkbenchTab,
    ui_state: Option<ChatLinksUiState>,
}

type ChatLinksDriver = SimPropHandle<ChatLinksInput>;

#[derive(Clone, PartialEq, Props)]
struct DesktopChatLinksProbeProps {
    #[prop(default)]
    snapshot: Prop<Value>,
    #[prop(default)]
    messages_by_thread: Prop<Value>,
    #[prop(default)]
    initial_thread: Prop<String>,
    #[prop(default)]
    expanded_keys: Prop<Value>,
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    seed: Prop<u64>,
    #[prop(default)]
    driver: Prop<ChatLinksDriver>,
}

#[component]
fn DesktopChatLinksProbe(props: DesktopChatLinksProbeProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now = props.now_ms.get_untracked();
    let ui = Ui::with_clock(move || now);
    let snapshot: Snapshot =
        serde_json::from_value(props.snapshot.get_untracked()).expect("chat links snapshot");
    let hosts: Vec<HostSummary> = snapshot.client.host_summaries.values().cloned().collect();
    let messages_by_thread: BTreeMap<String, Vec<ChatMessage>> =
        serde_json::from_value(props.messages_by_thread.get_untracked())
            .expect("chat links messages");
    let expanded_keys: Vec<String> =
        serde_json::from_value(props.expanded_keys.get_untracked()).expect("expanded keys");
    let initial_thread = props.initial_thread.get_untracked();
    let driver = props.driver.get_untracked();

    let mut runtimes = AcpRuntimesState::fallback_preview();
    runtimes.loaded = true;
    batch(|| {
        ui.runtime_clock.set(now);
        ui.page.set("chats".into());
        ui.apply_hosts(hosts);
        ui.snapshot.set(snapshot);
        ui.snapshot_ready.set(true);
        ui.chats.acp_runtimes.set(runtimes);
        ui.chats.selected_thread.set(initial_thread);
        ui.chats.expanded_tools.update(|set| {
            for k in expanded_keys {
                set.insert(k);
            }
        });
        ui.chats.threads.update(|map| {
            for (tid, msgs) in messages_by_thread {
                let highwater = msgs.iter().map(|m| m.sequence).max().unwrap_or(0);
                map.insert(
                    tid,
                    ThreadMessagesState {
                        messages: msgs,
                        loading: false,
                        initialized: true,
                        highwater_sequence: highwater,
                        has_more_before: false,
                        loading_older: false,
                        history_expanded: false,
                        error: String::new(),
                    },
                );
            }
        });
    });

    ui.set_local_hostname_override(Some("dev-macbook.local".into()));

    let opener_driver = driver.clone();
    ui.set_external_url_opener(move |url| {
        opener_driver.0.lock().unwrap().opened_urls.push(url);
        true
    });

    let rpc_driver = driver.clone();
    ui.set_rpc_dispatcher(
        canban_types::deterministic_id_gen(props.seed.get_untracked()),
        move |method, params, _| {
            let (response, delayed) = if method == "workspace.file.read" {
                let host = params["host_id"].as_str().unwrap_or_default().to_owned();
                let dir = params["directory"].as_str().unwrap_or_default().to_owned();
                let req_path = params["path"].as_str().unwrap_or_default().to_owned();
                let mut input = rpc_driver.0.lock().unwrap();
                input
                    .file_reads
                    .push((host.clone(), dir.clone(), req_path.clone()));
                let resolved = if req_path.starts_with('/') {
                    req_path.clone()
                } else if !dir.is_empty() {
                    format!("{}/{}", dir.trim_end_matches('/'), req_path)
                } else {
                    req_path.clone()
                };
                let resp = match input.files.get(&(host, resolved)).cloned() {
                    Some(file) => serde_json::to_value(file).map_err(anyhow::Error::from),
                    None => Err(anyhow::anyhow!("Cannot open {req_path}")),
                };
                let wait = std::mem::take(&mut input.hold_read).then(|| {
                    let (tx, rx) = oneshot::channel();
                    input.release_read = Some(tx);
                    rx
                });
                (resp, wait)
            } else {
                (Ok(json!({})), None)
            };
            async move {
                if let Some(wait) = delayed {
                    let _ = wait.await;
                }
                response
            }
        },
    );

    let sel_driver = driver.clone();
    let read_driver = driver.clone();
    let toast_driver = driver.clone();
    let direct_driver = driver.clone();
    let prep_driver = driver.clone();
    let obs_driver = driver.clone();

    view()
        .size_full()
        .child(view().label(CL_SELECT_THREAD).on_press(move |_: &()| {
            let tid = sel_driver.0.lock().unwrap().thread_id.clone();
            ui.chats.selected_thread.set(tid);
        }))
        .child(view().label(CL_READ_EDITOR).on_press(move |_: &()| {
            let reading = files::active_editor(ui).map(|api| Reading {
                text: api.value(),
                selection: api.selections(),
                visible: api.visible_range(),
                offset: api.scroll_offset().y.0,
            });
            read_driver.0.lock().unwrap().editor_reading = reading;
        }))
        .child(view().label(CL_READ_TOAST).on_press(move |_: &()| {
            toast_driver.0.lock().unwrap().toast = ui.toast.get_untracked();
        }))
        .child(view().label(CL_DIRECT_OPEN).on_press(move |_: &()| {
            let (tid, url) = {
                let d = direct_driver.0.lock().unwrap();
                (d.thread_id.clone(), d.direct_url.clone())
            };
            links::open_chat_link(ui, &tid, &url);
        }))
        .child(view().label(CL_SET_DRAWER_AND_TAB).on_press(move |_: &()| {
            let (drawer_open, tab) = {
                let d = prep_driver.0.lock().unwrap();
                (d.target_drawer_open, d.target_workbench_tab)
            };
            files::sidebar::open_tab(ui, tab);
            ui.chats.drawer_open.set(drawer_open);
        }))
        .child(view().label(CL_OBSERVE_UI).on_press(move |_: &()| {
            obs_driver.0.lock().unwrap().ui_state = Some(ChatLinksUiState {
                drawer_open: ui.chats.drawer_open.get_untracked(),
                sidebar_open: files::sidebar::is_open(ui),
                workbench_tab: files::sidebar::active_tab(ui),
            });
        }))
        .child(canban_ui::frame::screen(ui))
}

#[derive(Clone, PartialEq, Props)]
struct MobileChatLinksProbeProps {
    #[prop(default)]
    snapshot: Prop<Value>,
    #[prop(default)]
    messages: Prop<Value>,
    #[prop(default)]
    thread_id: Prop<String>,
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    seed: Prop<u64>,
    #[prop(default)]
    driver: Prop<ChatLinksDriver>,
}

#[component]
fn MobileChatLinksProbe(props: MobileChatLinksProbeProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now = props.now_ms.get_untracked();
    let ui = Ui::with_clock(move || now);
    let state = MobileState::new();
    let snapshot: Snapshot =
        serde_json::from_value(props.snapshot.get_untracked()).expect("mobile links snapshot");
    let hosts: Vec<HostSummary> = snapshot.client.host_summaries.values().cloned().collect();
    let messages: Vec<ChatMessage> =
        serde_json::from_value(props.messages.get_untracked()).expect("mobile links messages");
    let thread_id = props.thread_id.get_untracked();
    let driver = props.driver.get_untracked();

    let mut runtimes = AcpRuntimesState::fallback_preview();
    runtimes.loaded = true;
    batch(|| {
        ui.runtime_clock.set(now);
        ui.apply_hosts(hosts);
        ui.snapshot.set(snapshot);
        ui.snapshot_ready.set(true);
        ui.chats.acp_runtimes.set(runtimes);
        let highwater = messages.iter().map(|m| m.sequence).max().unwrap_or(0);
        ui.chats.threads.update(|map| {
            map.insert(
                thread_id.clone(),
                ThreadMessagesState {
                    messages,
                    loading: false,
                    initialized: true,
                    highwater_sequence: highwater,
                    has_more_before: false,
                    loading_older: false,
                    history_expanded: false,
                    error: String::new(),
                },
            );
        });
    });

    let opener_driver = driver.clone();
    ui.set_external_url_opener(move |url| {
        opener_driver.0.lock().unwrap().opened_urls.push(url);
        true
    });

    let rpc_driver = driver.clone();
    ui.set_rpc_dispatcher(
        canban_types::deterministic_id_gen(props.seed.get_untracked()),
        move |method, params, _| {
            if method == "workspace.file.read" {
                rpc_driver.0.lock().unwrap().file_reads.push((
                    params["host_id"].as_str().unwrap_or_default().to_owned(),
                    params["directory"].as_str().unwrap_or_default().to_owned(),
                    params["path"].as_str().unwrap_or_default().to_owned(),
                ));
            }
            async move { Ok(json!({})) }
        },
    );

    state.push_chat(thread_id);
    let direct_driver = driver.clone();

    view()
        .size_full()
        .child(
            view()
                .absolute()
                .label(CL_DIRECT_MOBILE_OPEN)
                .on_press(move |_: &()| {
                    let url = direct_driver.0.lock().unwrap().direct_url.clone();
                    links::open_mobile_chat_link(ui, &url);
                }),
        )
        .child(mobile::screen(ui, state))
}

fn numbered_file(path: &str, tag: &str) -> WorkspaceFile {
    let text: String = (1..=30)
        .map(|i| format!("{tag} line {i:02} content abcdefgh\n"))
        .collect();
    WorkspaceFile {
        path: path.to_owned(),
        text,
        revision: format!("rev-{tag}"),
    }
}

fn verify_chat_links(now: u64, seed: u64) -> Result<()> {
    // 0. Pure link parser checks for edge cases & unsafe schemes.
    ensure!(
        links::parse_chat_link("https://example.com/a?x=1#y")
            == ChatLinkTarget::Web("https://example.com/a?x=1#y".into())
            && links::parse_chat_link("http://localhost:3000/test")
                == ChatLinkTarget::Web("http://localhost:3000/test".into()),
        "http/https links must resolve to Web"
    );
    ensure!(
        links::parse_chat_link("file:///srv/my%20file.rs#L10C5")
            == ChatLinkTarget::File {
                authority: None,
                path: "/srv/my file.rs".into(),
                jump: Some((9, 4)),
            }
            && links::parse_chat_link("file://localhost/srv/a.rs#L10-L20")
                == ChatLinkTarget::File {
                    authority: None,
                    path: "/srv/a.rs".into(),
                    jump: Some((9, 0)),
                }
            && links::parse_chat_link("file://remote-box/srv/a.rs:12:3")
                == ChatLinkTarget::File {
                    authority: Some("remote-box".into()),
                    path: "/srv/a.rs".into(),
                    jump: Some((11, 2)),
                }
            && links::parse_chat_link("lib.rs:10:5")
                == ChatLinkTarget::File {
                    authority: None,
                    path: "lib.rs".into(),
                    jump: Some((9, 4)),
                }
            && links::parse_chat_link("README.md:12")
                == ChatLinkTarget::File {
                    authority: None,
                    path: "README.md".into(),
                    jump: Some((11, 0)),
                },
        "file:// and workspace path links must parse authority, decoded path, and 0-based jump"
    );
    for blocked in [
        "javascript:alert(1)",
        "javascript:1",
        "javascript:1/2",
        "data:text/html,<script>alert(1)</script>",
        "vbscript:msgbox(1)",
        "mailto:user@example.com",
        "tel:12345",
        "ftp://host/file.rs",
        "file:///tmp/bad%00path.rs",
        "file:///",
        "#section-heading",
        "//example.com/protocol-relative",
    ] {
        ensure!(
            links::parse_chat_link(blocked) == ChatLinkTarget::Ignore,
            "unsafe or non-file link `{blocked}` must be ignored"
        );
    }

    // 1. Build a multi-host Snapshot (local + remote-a + remote-b with IPv6 endpoint).
    let remote_general_tid = qualify_host_id("remote-a", MAIN_THREAD_ID);
    let remote_proj_id = qualify_host_id("remote-a", "proj-r");
    let remote_proj_bot_id = qualify_host_id("remote-a", "proj-bot");
    let remote_proj_tid = qualify_host_id("remote-a", "thread:bot:proj-bot");
    let remote_proj_b_id = qualify_host_id("remote-a", "proj-b");
    let remote_proj_b_bot_id = qualify_host_id("remote-a", "proj-b-bot");
    let remote_proj_b_tid = qualify_host_id("remote-a", "thread:bot:proj-b-bot");
    let remote_sub_tid = qualify_host_id("remote-a", "thread:bot:remote-sub");
    let local_general_tid = MAIN_THREAD_ID.to_owned();
    let local_only_tid = "thread:bot:local-only".to_owned();

    let mut snap = Snapshot::default();
    snap.client.host_summaries.insert(
        "local".into(),
        HostSummary {
            id: "local".into(),
            name: "This Mac".into(),
            is_local: true,
            transport_label: "Local".into(),
            endpoint_label: "local".into(),
            ssh_target: None,
            server_id: None,
            server_pubkey_fingerprint: None,
            connection: HostConnectionState::Connected {
                rtt_ms: 1,
                api_version: 1,
                version: "0.1.0".into(),
                platform: "macos".into(),
            },
            active_agents: 0,
            max_agents: 2,
            project_count: 0,
            reconnect_count: 0,
            last_synced_at: Some(now),
            pending_mutations: 0,
            sync_conflicts: 0,
            next_retry_at: None,
        },
    );
    snap.client.host_summaries.insert(
        "remote-a".into(),
        HostSummary {
            id: "remote-a".into(),
            name: "Remote Box".into(),
            is_local: false,
            transport_label: "SSH".into(),
            endpoint_label: "remote-box.ts.net:7443".into(),
            ssh_target: Some("dev@remote-box.local".into()),
            server_id: None,
            server_pubkey_fingerprint: None,
            connection: HostConnectionState::Connected {
                rtt_ms: 1,
                api_version: 1,
                version: "0.1.0".into(),
                platform: "macos".into(),
            },
            active_agents: 0,
            max_agents: 2,
            project_count: 2,
            reconnect_count: 0,
            last_synced_at: Some(now),
            pending_mutations: 0,
            sync_conflicts: 0,
            next_retry_at: None,
        },
    );
    snap.client.host_summaries.insert(
        "remote-b".into(),
        HostSummary {
            id: "remote-b".into(),
            name: "Other Box".into(),
            is_local: false,
            transport_label: "SSH".into(),
            endpoint_label: "http://[fd7a::2]:7443".into(),
            ssh_target: Some("dev@other-box".into()),
            server_id: None,
            server_pubkey_fingerprint: None,
            connection: HostConnectionState::Connected {
                rtt_ms: 1,
                api_version: 1,
                version: "0.1.0".into(),
                platform: "macos".into(),
            },
            active_agents: 0,
            max_agents: 2,
            project_count: 0,
            reconnect_count: 0,
            last_synced_at: Some(now),
            pending_mutations: 0,
            sync_conflicts: 0,
            next_retry_at: None,
        },
    );

    let remote_project: Project = serde_json::from_value(json!({
        "id": remote_proj_id,
        "name": "Remote Repo",
        "directory": "/srv/repo",
        "workflow": canban_types::Workflow::default(),
        "target_branch": "main",
        "created_at": now,
    }))?;
    let remote_project_b: Project = serde_json::from_value(json!({
        "id": remote_proj_b_id,
        "name": "Remote Repo B",
        "directory": "/srv/repo-b",
        "workflow": canban_types::Workflow::default(),
        "target_branch": "main",
        "created_at": now,
    }))?;
    snap.projects.push(remote_project);
    snap.projects.push(remote_project_b);
    snap.client
        .entity_hosts
        .insert(remote_proj_id.clone(), "remote-a".into());
    snap.client
        .entity_hosts
        .insert(remote_proj_b_id.clone(), "remote-a".into());

    let remote_main_bot = Bot {
        id: qualify_host_id("remote-a", MAIN_BOT_ID),
        slug: MAIN_BOT_ID.into(),
        name: "Remote Main".into(),
        scope: BotScope::Global,
        scope_id: None,
        builtin: true,
        enabled: true,
        profile_id: "codex".into(),
        acp_agent: "codex".into(),
        model: None,
        mode: None,
        reasoning_effort: None,
        orchestrator: None,
        role_instruction: String::new(),
        permission_policy: Default::default(),
        enabled_toolsets: Vec::new(),
        external_bindings: BTreeMap::new(),
        created_at: now,
        updated_at: now,
    };
    let remote_proj_bot = Bot {
        id: remote_proj_bot_id.clone(),
        slug: "proj-bot".into(),
        name: "Repo Bot".into(),
        scope: BotScope::Project,
        scope_id: Some(remote_proj_id.clone()),
        builtin: false,
        enabled: true,
        profile_id: "codex".into(),
        acp_agent: "codex".into(),
        model: None,
        mode: None,
        reasoning_effort: None,
        orchestrator: None,
        role_instruction: String::new(),
        permission_policy: Default::default(),
        enabled_toolsets: Vec::new(),
        external_bindings: BTreeMap::new(),
        created_at: now,
        updated_at: now,
    };
    let remote_proj_b_bot = Bot {
        id: remote_proj_b_bot_id.clone(),
        slug: "proj-b-bot".into(),
        name: "Repo B Bot".into(),
        scope: BotScope::Project,
        scope_id: Some(remote_proj_b_id.clone()),
        builtin: false,
        enabled: true,
        profile_id: "codex".into(),
        acp_agent: "codex".into(),
        model: None,
        mode: None,
        reasoning_effort: None,
        orchestrator: None,
        role_instruction: String::new(),
        permission_policy: Default::default(),
        enabled_toolsets: Vec::new(),
        external_bindings: BTreeMap::new(),
        created_at: now,
        updated_at: now,
    };
    let local_main_bot = Bot {
        id: MAIN_BOT_ID.into(),
        slug: MAIN_BOT_ID.into(),
        name: "Local Main".into(),
        scope: BotScope::Global,
        scope_id: None,
        builtin: true,
        enabled: true,
        profile_id: "codex".into(),
        acp_agent: "codex".into(),
        model: None,
        mode: None,
        reasoning_effort: None,
        orchestrator: None,
        role_instruction: String::new(),
        permission_policy: Default::default(),
        enabled_toolsets: Vec::new(),
        external_bindings: BTreeMap::new(),
        created_at: now,
        updated_at: now,
    };
    snap.bots.push(remote_main_bot.clone());
    snap.bots.push(remote_proj_bot.clone());
    snap.bots.push(remote_proj_b_bot.clone());
    snap.bots.push(local_main_bot.clone());
    snap.client
        .entity_hosts
        .insert(remote_main_bot.id.clone(), "remote-a".into());
    snap.client
        .entity_hosts
        .insert(remote_proj_bot.id.clone(), "remote-a".into());
    snap.client
        .entity_hosts
        .insert(remote_proj_b_bot.id.clone(), "remote-a".into());
    snap.client
        .entity_hosts
        .insert(local_main_bot.id.clone(), "local".into());

    let make_thread =
        |id: &str, bot_id: &str, scope_id: Option<String>, title: &str| ChatThreadSummary {
            id: id.to_owned(),
            owner: ThreadOwner::Bot {
                bot_id: bot_id.to_owned(),
            },
            scope_id,
            bot_id: Some(bot_id.to_owned()),
            title: title.to_owned(),
            acp_agent: Some("codex".into()),
            acp_model: None,
            reasoning_effort: None,
            orchestrator: None,
            pinned: false,
            last_message_at: now,
            last_sequence: 1,
            last_read_sequence: 1,
            unread_count: 0,
            has_unread_error: false,
            last_error: None,
            last_preview: None,
            active_acp_state: None,
            active_orchestration: None,
            archived: false,
            external_channel: None,
            selected_worktree_path: None,
            created_at: now,
        };
    snap.chat_threads.push(make_thread(
        &remote_general_tid,
        &remote_main_bot.id,
        None,
        "Remote Main",
    ));
    snap.chat_threads.push(make_thread(
        &remote_proj_tid,
        &remote_proj_bot.id,
        Some(remote_proj_id.clone()),
        "Repo Bot",
    ));
    snap.chat_threads.push(make_thread(
        &remote_proj_b_tid,
        &remote_proj_b_bot.id,
        Some(remote_proj_b_id.clone()),
        "Repo B Bot",
    ));
    snap.chat_threads.push(make_thread(
        &remote_sub_tid,
        &remote_main_bot.id,
        None,
        "Remote Subagent",
    ));
    snap.chat_threads.push(make_thread(
        &local_general_tid,
        &local_main_bot.id,
        None,
        "Local Main",
    ));
    snap.chat_threads.push(make_thread(
        &local_only_tid,
        &local_main_bot.id,
        None,
        "Local Only",
    ));
    snap.client
        .entity_hosts
        .insert(remote_general_tid.clone(), "remote-a".into());
    snap.client
        .entity_hosts
        .insert(remote_proj_tid.clone(), "remote-a".into());
    snap.client
        .entity_hosts
        .insert(remote_proj_b_tid.clone(), "remote-a".into());
    snap.client
        .entity_hosts
        .insert(remote_sub_tid.clone(), "remote-a".into());
    snap.client
        .entity_hosts
        .insert(local_general_tid.clone(), "local".into());
    snap.client
        .entity_hosts
        .insert(local_only_tid.clone(), "local".into());

    // Attach an ACP session with a custom worktree cwd to `remote_sub_tid`.
    let remote_sub_acp_id = qualify_host_id("remote-a", "acp-sub-1");
    snap.acp_sessions.push(AcpSessionRecord {
        id: remote_sub_acp_id.clone(),
        thread_id: remote_sub_tid.clone(),
        profile_id: "codex".into(),
        backend_kind: "acp".into(),
        provider_session_id: None,
        cwd: "/srv/sub-worktree".into(),
        state: AcpSessionState::Idle,
        owner: ThreadOwner::Bot {
            bot_id: remote_main_bot.id.clone(),
        },
        generation: 1,
        last_error: None,
        created_at: now,
        updated_at: now,
    });
    snap.client
        .entity_hosts
        .insert(remote_sub_acp_id, "remote-a".into());

    let remote_general_msg = ChatMessage {
        id: "msg-rg-1".into(),
        thread_id: remote_general_tid.clone(),
        sequence: 1,
        sender_kind: ChatSenderKind::Bot,
        sender_id: remote_main_bot.id.clone(),
        profile_id: None,
        external_sender: None,
        status: ChatMessageStatus::Completed,
        parts: vec![
            ChatContentPart::Text {
                text: [
                    "See [Remote Docs](https://example.com/docs?q=1#top),",
                    "[Percent Note](file:///srv/remote/my%20notes.rs#L10C5),",
                    "[Percent Note Again](file:///srv/remote/my%20notes.rs#L22C3),",
                    "[Remote Host File](file://remote-box/srv/remote/host.rs#L15-L20),",
                    "[Remote Internal Host](file://ubuntu-internal-01/srv/remote/internal.rs#L4),",
                    "[Localhost Alias](file://localhost/srv/remote/colon.rs:12:3),",
                    "[Wrong Host](file://other-box/srv/secret.rs),",
                    "[Wrong IPv6 Host](file://[fd7a::2]/srv/secret.rs),",
                    "[Local Hostname On Remote](file://dev-macbook/Users/a/local.rs),",
                    "[Local Anchor](#heading).",
                ]
                .join(" "),
            },
            ChatContentPart::RichEmbed(RichEmbed {
                kind: "task_outcome".into(),
                title: "Completed".into(),
                subtitle: None,
                status: None,
                resource_ref: None,
                fields: Vec::new(),
                payload: json!({
                    "outcome": "completed",
                    "summary": "Check [Outcome Web](https://example.com/outcome) and [Outcome File](file:///srv/remote/outcome.rs#L6).",
                }),
            }),
            ChatContentPart::Subagent {
                id: "sub-1".into(),
                role: "Investigator".into(),
                model: None,
                status: "done".into(),
                task: "Inspect remote files".into(),
                latest_activity: None,
                steps: Vec::new(),
                summary: Some("Found [Subagent File](file:///srv/remote/sub.rs#L7C2).".into()),
                error: None,
                started_at: Some(now.saturating_sub(1000)),
                finished_at: Some(now),
                target_thread_id: None,
                run_id: None,
                parent_run_id: None,
                depth: 1,
                nested_run_count: 0,
                swarm_id: None,
                child_session_id: None,
                step_count: 0,
                has_transcript: false,
                pending_action_id: None,
                visibility_tier: canban_types::SubagentVisibilityTier::Coarse,
            },
            ChatContentPart::Subagent {
                id: "sub-remote".into(),
                role: "Remote Worker".into(),
                model: None,
                status: "done".into(),
                task: "Inspect remote sub-worktree".into(),
                latest_activity: None,
                steps: Vec::new(),
                summary: Some("Check [Sub Relative](mod.rs#L5).".into()),
                error: None,
                started_at: Some(now.saturating_sub(1000)),
                finished_at: Some(now),
                // Unqualified remote subagent thread id: must qualify onto `remote-a`.
                target_thread_id: Some("thread:bot:remote-sub".into()),
                run_id: None,
                parent_run_id: None,
                depth: 1,
                nested_run_count: 0,
                swarm_id: None,
                child_session_id: None,
                step_count: 0,
                has_transcript: false,
                pending_action_id: None,
                visibility_tier: canban_types::SubagentVisibilityTier::Coarse,
            },
            ChatContentPart::Subagent {
                id: "sub-escape".into(),
                role: "Escape Attempt".into(),
                model: None,
                status: "done".into(),
                task: "Attempt cross-host local thread collision".into(),
                latest_activity: None,
                steps: Vec::new(),
                summary: Some("Read [Sub Escape](file:///etc/hosts#L2).".into()),
                error: None,
                started_at: Some(now.saturating_sub(1000)),
                finished_at: Some(now),
                // Collides with local thread `thread:bot:local-only`; MUST NOT escape to `"local"`.
                target_thread_id: Some(local_only_tid.clone()),
                run_id: None,
                parent_run_id: None,
                depth: 1,
                nested_run_count: 0,
                swarm_id: None,
                child_session_id: None,
                step_count: 0,
                has_transcript: false,
                pending_action_id: None,
                visibility_tier: canban_types::SubagentVisibilityTier::Coarse,
            },
            ChatContentPart::Subagent {
                id: "sub-local-prefix".into(),
                role: "Local Prefix Attempt".into(),
                model: None,
                status: "done".into(),
                task: "Attempt explicit local host prefix".into(),
                latest_activity: None,
                steps: Vec::new(),
                summary: Some("Read [Sub Explicit Local](file:///etc/hosts#L3).".into()),
                error: None,
                started_at: Some(now.saturating_sub(1000)),
                finished_at: Some(now),
                target_thread_id: Some(format!("local::{MAIN_THREAD_ID}")),
                run_id: None,
                parent_run_id: None,
                depth: 1,
                nested_run_count: 0,
                swarm_id: None,
                child_session_id: None,
                step_count: 0,
                has_transcript: false,
                pending_action_id: None,
                visibility_tier: canban_types::SubagentVisibilityTier::Coarse,
            },
        ],
        client_request_key: None,
        created_at: now,
        updated_at: now,
    };

    let remote_proj_msg = ChatMessage {
        id: "msg-rp-1".into(),
        thread_id: remote_proj_tid.clone(),
        sequence: 1,
        sender_kind: ChatSenderKind::Bot,
        sender_id: remote_proj_bot.id.clone(),
        profile_id: None,
        external_sender: None,
        status: ChatMessageStatus::Completed,
        parts: vec![ChatContentPart::Text {
            text: "Inspect [Workspace Relative](src/lib.rs#L8), [Outside Project](file:///tmp/outside.log#L4), and [Stale Delayed](file:///tmp/stale.log#L4)."
                .into(),
        }],
        client_request_key: None,
        created_at: now,
        updated_at: now,
    };

    let remote_proj_b_msg = ChatMessage {
        id: "msg-rpb-1".into(),
        thread_id: remote_proj_b_tid.clone(),
        sequence: 1,
        sender_kind: ChatSenderKind::Bot,
        sender_id: remote_proj_b_bot.id.clone(),
        profile_id: None,
        external_sender: None,
        status: ChatMessageStatus::Completed,
        parts: vec![ChatContentPart::Text {
            text: "Inspect [Repo B File](src/b.rs#L2).".into(),
        }],
        client_request_key: None,
        created_at: now,
        updated_at: now,
    };

    let local_general_msg = ChatMessage {
        id: "msg-lg-1".into(),
        thread_id: local_general_tid.clone(),
        sequence: 1,
        sender_kind: ChatSenderKind::Bot,
        sender_id: local_main_bot.id.clone(),
        profile_id: None,
        external_sender: None,
        status: ChatMessageStatus::Completed,
        parts: vec![ChatContentPart::Text {
            text: "Reject [Foreign Host On Local](file://unknown-foreign-host/etc/hosts), [Remote Known On Local](file://remote-box/srv/remote/host.rs), [Remote IPv6 On Local](file://[fd7a::2]/srv/secret.rs), and accept [Own Local Hostname](file://dev-macbook/Users/a/local.rs#L3)."
                .into(),
        }],
        client_request_key: None,
        created_at: now,
        updated_at: now,
    };

    let mut messages_by_thread = BTreeMap::new();
    messages_by_thread.insert(remote_general_tid.clone(), vec![remote_general_msg]);
    messages_by_thread.insert(remote_proj_tid.clone(), vec![remote_proj_msg]);
    messages_by_thread.insert(remote_proj_b_tid.clone(), vec![remote_proj_b_msg]);
    messages_by_thread.insert(local_general_tid.clone(), vec![local_general_msg]);

    let driver = ChatLinksDriver::default();
    {
        let mut d = driver.0.lock().unwrap();
        for (path, tag) in [
            ("/srv/remote/my notes.rs", "notes"),
            ("/srv/remote/host.rs", "host"),
            ("/srv/remote/internal.rs", "internal"),
            ("/srv/remote/colon.rs", "colon"),
            ("/srv/remote/outcome.rs", "outcome"),
            ("/srv/remote/sub.rs", "sub"),
            ("/srv/sub-worktree/mod.rs", "submod"),
            ("/etc/hosts", "remoteetc"),
            ("/srv/repo/src/lib.rs", "repolib"),
            ("/tmp/outside.log", "outside"),
            ("/tmp/stale.log", "stale"),
            ("/srv/repo-b/src/b.rs", "repob"),
        ] {
            d.files
                .insert(("remote-a".into(), path.into()), numbered_file(path, tag));
        }
        d.files.insert(
            ("local".into(), "/Users/a/local.rs".into()),
            numbered_file("/Users/a/local.rs", "localfile"),
        );
    }

    let expanded_keys = vec![
        "msg-rg-1:subagent:2:sub-1".to_owned(),
        "msg-rg-1:subagent:3:sub-remote".to_owned(),
        "msg-rg-1:subagent:4:sub-escape".to_owned(),
        "msg-rg-1:subagent:5:sub-local-prefix".to_owned(),
    ];
    let snapshot_val = serde_json::to_value(&snap)?;
    let messages_val = serde_json::to_value(&messages_by_thread)?;
    let expanded_val = serde_json::to_value(&expanded_keys)?;

    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    let (mut core, mut mounted, clock) = {
        let _rt = runtime.enter();
        let capture = driver.clone();
        let init_tid = remote_general_tid.clone();
        MountedProbeSession::mount_with_options(
            1280.,
            1400.,
            now,
            ProbeMountOptions {
                content_culling: Some(false),
                env: Some(nsh_core::element::Environment {
                    os: nsh_core::platform::Os::MacOs,
                    ..Default::default()
                }),
                initial_pump: ProbeInitialPump::Paced,
                ..Default::default()
            },
            &Root::new::<DesktopChatLinksProbe>(move || DesktopChatLinksProbeProps {
                snapshot: snapshot_val.clone().into(),
                messages_by_thread: messages_val.clone().into(),
                initial_thread: init_tid.clone().into(),
                expanded_keys: expanded_val.clone().into(),
                now_ms: now.into(),
                seed: seed.into(),
                driver: capture.clone().into(),
            }),
            "initial mount of DesktopChatLinksProbe",
        )?
        .into_parts()
    };

    let read_editor_until = |mounted: &mut SimMountedTree,
                             core: &mut Core<ApproxTextEngine>,
                             expected_tag: &str,
                             expected_pos: EditorPosition|
     -> Result<Reading> {
        let target = [EditorSelection::caret(expected_pos)];
        let mut last = None;
        for _ in 0..10 {
            {
                let _time = clock.enter();
                let _rt = runtime.enter();
                mounted.press_label_paced(core, &clock, CL_READ_EDITOR)?;
            }
            let reading = driver.0.lock().unwrap().editor_reading.take();
            if let Some(ref r) = reading
                && r.text.contains(expected_tag)
                && r.selection == target
            {
                return Ok(r.clone());
            }
            last = reading;
        }
        anyhow::bail!("editor did not display `{expected_tag}` at {expected_pos:?}; last={last:?}")
    };

    // 1a. Remote General thread: https:// opens browser without calling workspace.file.read.
    {
        let _time = clock.enter();
        let _rt = runtime.enter();
        mounted.press_link_text(&mut core, &clock, "Remote Docs")?;
    }
    {
        let d = driver.0.lock().unwrap();
        ensure!(
            d.opened_urls == ["https://example.com/docs?q=1#top"] && d.file_reads.is_empty(),
            "https:// link in Desktop Chat must invoke browser opener only: urls={:?}, reads={:?}",
            d.opened_urls,
            d.file_reads
        );
    }

    // 1b. Remote General thread (WorkbenchProjectContext::Unselected): file:// with %20 & #L10C5
    //     routes workspace.file.read to remote-a, displays the tab & editor (not Projects picker),
    //     and jumps to (9, 4).
    {
        let _time = clock.enter();
        let _rt = runtime.enter();
        mounted.press_link_text(&mut core, &clock, "Percent Note")?;
    }
    ensure!(
        mounted.node("Close Workbench").is_some()
            && mounted.node("Source file").is_some()
            && mounted.node("Close my notes.rs").is_some()
            && mounted.has_text("my notes.rs"),
        "clicking file:// in an unscoped General remote chat must show the opened file in Workbench Files (close_wb={}, source={}, close_tab={}, has_name={}, reads={:?}, all_texts={:?})",
        mounted.node("Close Workbench").is_some(),
        mounted.node("Source file").is_some(),
        mounted.node("Close my notes.rs").is_some(),
        mounted.has_text("my notes.rs"),
        driver.0.lock().unwrap().file_reads,
        mounted.all_texts()
    );
    read_editor_until(
        &mut mounted,
        &mut core,
        "notes line 10",
        EditorPosition::new(9, 4),
    )?;
    {
        let d = driver.0.lock().unwrap();
        ensure!(
            d.opened_urls.len() == 1
                && d.file_reads.last()
                    == Some(&(
                        "remote-a".into(),
                        String::new(),
                        "/srv/remote/my notes.rs".into()
                    )),
            "file:// link must route to remote-a with decoded path and never open browser: {:?}",
            d.file_reads
        );
    }

    // 1b-ii. Bot Drawer mutual exclusion, Workbench tab switching (Diff -> Files), and re-clicking
    //        an already-open file at a different line/column updates jump position cleanly.
    {
        {
            let mut d = driver.0.lock().unwrap();
            d.target_drawer_open = true;
            d.target_workbench_tab = WorkbenchTab::Diff;
        }
        let _time = clock.enter();
        let _rt = runtime.enter();
        mounted.press_label_paced(&mut core, &clock, CL_SET_DRAWER_AND_TAB)?;
        mounted.press_link_text(&mut core, &clock, "Percent Note Again")?;
        mounted.press_label_paced(&mut core, &clock, CL_OBSERVE_UI)?;
    }
    {
        let obs = driver
            .0
            .lock()
            .unwrap()
            .ui_state
            .take()
            .context("missing ui_state observation")?;
        ensure!(
            !obs.drawer_open && obs.sidebar_open && obs.workbench_tab == WorkbenchTab::Files,
            "clicking a file link must close Bot Drawer and switch Workbench from Diff to Files: {obs:?}"
        );
    }
    read_editor_until(
        &mut mounted,
        &mut core,
        "notes line 22",
        EditorPosition::new(21, 2),
    )?;

    // 1c. Remote host's own hostname (`file://remote-box/...#L15-L20`) is accepted.
    {
        let _time = clock.enter();
        let _rt = runtime.enter();
        mounted.press_link_text(&mut core, &clock, "Remote Host File")?;
    }
    read_editor_until(
        &mut mounted,
        &mut core,
        "host line 15",
        EditorPosition::new(14, 0),
    )?;
    ensure!(
        driver.0.lock().unwrap().file_reads.last()
            == Some(&(
                "remote-a".into(),
                String::new(),
                "/srv/remote/host.rs".into()
            )),
        "remote hostname authority must route to remote-a"
    );

    // 1d. Unrecognized internal hostname on a remote session is NOT spuriously rejected.
    {
        let _time = clock.enter();
        let _rt = runtime.enter();
        mounted.press_link_text(&mut core, &clock, "Remote Internal Host")?;
    }
    read_editor_until(
        &mut mounted,
        &mut core,
        "internal line 04",
        EditorPosition::new(3, 0),
    )?;

    // 1e. `file://localhost/...:12:3` on remote session resolves on remote-a with line/col jump.
    {
        let _time = clock.enter();
        let _rt = runtime.enter();
        mounted.press_link_text(&mut core, &clock, "Localhost Alias")?;
    }
    read_editor_until(
        &mut mounted,
        &mut core,
        "colon line 12",
        EditorPosition::new(11, 2),
    )?;

    // 1f. Authority pointing to another known host (`other-box` = `remote-b`), IPv6 endpoint
    //     (`[fd7a::2]` = `remote-b`), or the local machine's hostname (`dev-macbook`) is rejected.
    let reads_before = driver.0.lock().unwrap().file_reads.len();
    let urls_before = driver.0.lock().unwrap().opened_urls.len();
    for bad_remote_link in ["Wrong Host", "Wrong IPv6 Host", "Local Hostname On Remote"] {
        {
            let _time = clock.enter();
            let _rt = runtime.enter();
            mounted.press_link_text(&mut core, &clock, bad_remote_link)?;
            mounted.press_label_paced(&mut core, &clock, CL_READ_TOAST)?;
        }
        let d = driver.0.lock().unwrap();
        ensure!(
            d.file_reads.len() == reads_before
                && d.opened_urls.len() == urls_before
                && d.toast == "File link points to another machine",
            "remote session must reject `{bad_remote_link}` without RPC or browser open: toast={:?}",
            d.toast
        );
    }

    // 1g. Document anchor and unsafe schemes do nothing (no RPC, no browser open).
    {
        let _time = clock.enter();
        let _rt = runtime.enter();
        mounted.press_link_text(&mut core, &clock, "Local Anchor")?;
        for unsafe_url in ["javascript:alert(1)", "data:text/html,hi", "file:///"] {
            {
                let mut d = driver.0.lock().unwrap();
                d.thread_id = remote_general_tid.clone();
                d.direct_url = unsafe_url.into();
            }
            mounted.press_label_paced(&mut core, &clock, CL_DIRECT_OPEN)?;
        }
    }
    {
        let d = driver.0.lock().unwrap();
        ensure!(
            d.file_reads.len() == reads_before && d.opened_urls.len() == urls_before,
            "unsafe schemes and anchors must never trigger file read or browser open"
        );
    }

    // 1h. Outcome report summary & Subagent summary links (including host-affinity isolation).
    {
        let _time = clock.enter();
        let _rt = runtime.enter();
        mounted.press_link_text(&mut core, &clock, "Outcome Web")?;
    }
    ensure!(
        driver
            .0
            .lock()
            .unwrap()
            .opened_urls
            .last()
            .map(String::as_str)
            == Some("https://example.com/outcome"),
        "outcome report summary web link must open browser"
    );
    {
        let _time = clock.enter();
        let _rt = runtime.enter();
        mounted.press_link_text(&mut core, &clock, "Outcome File")?;
    }
    read_editor_until(
        &mut mounted,
        &mut core,
        "outcome line 06",
        EditorPosition::new(5, 0),
    )?;
    {
        let _time = clock.enter();
        let _rt = runtime.enter();
        mounted.press_link_text(&mut core, &clock, "Subagent File")?;
    }
    read_editor_until(
        &mut mounted,
        &mut core,
        "sub line 07",
        EditorPosition::new(6, 1),
    )?;

    // Unqualified remote `Subagent.target_thread_id` qualifies onto `remote-a` and uses its cwd.
    {
        let _time = clock.enter();
        let _rt = runtime.enter();
        mounted.press_link_text(&mut core, &clock, "Sub Relative")?;
    }
    read_editor_until(
        &mut mounted,
        &mut core,
        "submod line 05",
        EditorPosition::new(4, 0),
    )?;
    ensure!(
        driver.0.lock().unwrap().file_reads.last()
            == Some(&(
                "remote-a".into(),
                "/srv/sub-worktree".into(),
                "mod.rs".into()
            )),
        "remote subagent target_thread_id must qualify onto parent remote host and use its cwd"
    );

    // Colliding local `target_thread_id` and explicit `local::` prefix MUST stay on `remote-a`.
    for (link_label, expected_line) in [("Sub Escape", 1_u32), ("Sub Explicit Local", 2_u32)] {
        {
            let _time = clock.enter();
            let _rt = runtime.enter();
            mounted.press_link_text(&mut core, &clock, link_label)?;
        }
        read_editor_until(
            &mut mounted,
            &mut core,
            "remoteetc line",
            EditorPosition::new(expected_line, 0),
        )?;
        ensure!(
            driver.0.lock().unwrap().file_reads.last()
                == Some(&("remote-a".into(), String::new(), "/etc/hosts".into())),
            "remote subagent `{link_label}` must never escape to local host: {:?}",
            driver.0.lock().unwrap().file_reads.last()
        );
    }

    // 2. Remote Project-scoped thread: relative path uses project directory, and out-of-project
    //    `file:///tmp/outside.log` still displays its tab and editor in Workbench Files.
    {
        driver.0.lock().unwrap().thread_id = remote_proj_tid.clone();
        let _time = clock.enter();
        let _rt = runtime.enter();
        mounted.press_label_paced(&mut core, &clock, CL_SELECT_THREAD)?;
        mounted.press_link_text(&mut core, &clock, "Workspace Relative")?;
    }
    read_editor_until(
        &mut mounted,
        &mut core,
        "repolib line 08",
        EditorPosition::new(7, 0),
    )?;
    ensure!(
        driver.0.lock().unwrap().file_reads.last()
            == Some(&("remote-a".into(), "/srv/repo".into(), "src/lib.rs".into())),
        "relative markdown file link must pass thread project directory to workspace.file.read"
    );
    {
        let _time = clock.enter();
        let _rt = runtime.enter();
        mounted.press_link_text(&mut core, &clock, "Outside Project")?;
    }
    read_editor_until(
        &mut mounted,
        &mut core,
        "outside line 04",
        EditorPosition::new(3, 0),
    )?;
    ensure!(
        mounted.has_text("outside.log") && mounted.node("Source file").is_some(),
        "out-of-project file link must display its tab and editor in Workbench Files"
    );

    // 2b. Stale in-flight `workspace.file.read` interrupted by switching Chat threads must be
    //     dropped on completion without opening or pinning the stale file into the new project.
    {
        driver.0.lock().unwrap().hold_read = true;
        let _time = clock.enter();
        let _rt = runtime.enter();
        mounted.press_link_text(&mut core, &clock, "Stale Delayed")?;
    }
    let release_stale = driver
        .0
        .lock()
        .unwrap()
        .release_read
        .take()
        .context("delayed stale file read did not start")?;
    {
        driver.0.lock().unwrap().thread_id = remote_proj_b_tid.clone();
        let _time = clock.enter();
        let _rt = runtime.enter();
        mounted.press_label_paced(&mut core, &clock, CL_SELECT_THREAD)?;
        let _ = release_stale.send(());
        mounted.pump_paced(&mut core, &clock);
    }
    ensure!(
        mounted.node("Close stale.log").is_none() && !mounted.has_text("stale.log"),
        "stale in-flight file read from previous chat thread must not open or pin into new project"
    );
    // Open a legitimate file in Project B and confirm `stale.log` never leaked into its tabs.
    {
        let _time = clock.enter();
        let _rt = runtime.enter();
        mounted.press_link_text(&mut core, &clock, "Repo B File")?;
    }
    read_editor_until(
        &mut mounted,
        &mut core,
        "repob line 02",
        EditorPosition::new(1, 0),
    )?;
    ensure!(
        mounted.node("Close b.rs").is_some()
            && mounted.node("Close stale.log").is_none()
            && mounted.node("Close outside.log").is_none(),
        "Project B must show its own tab and never leak Project A or stale pinned tabs"
    );

    // 3. Local session rejects foreign host, remote known host, and remote IPv6 authorities,
    //    and accepts its own injected local hostname.
    {
        driver.0.lock().unwrap().thread_id = local_general_tid.clone();
        let _time = clock.enter();
        let _rt = runtime.enter();
        mounted.press_label_paced(&mut core, &clock, CL_SELECT_THREAD)?;
    }
    let reads_before_local = driver.0.lock().unwrap().file_reads.len();
    let urls_before_local = driver.0.lock().unwrap().opened_urls.len();
    for bad_local_link in [
        "Foreign Host On Local",
        "Remote Known On Local",
        "Remote IPv6 On Local",
    ] {
        {
            let _time = clock.enter();
            let _rt = runtime.enter();
            mounted.press_link_text(&mut core, &clock, bad_local_link)?;
            mounted.press_label_paced(&mut core, &clock, CL_READ_TOAST)?;
        }
        let d = driver.0.lock().unwrap();
        ensure!(
            d.file_reads.len() == reads_before_local
                && d.opened_urls.len() == urls_before_local
                && d.toast == "File link points to another machine",
            "local session must reject `{bad_local_link}` authority"
        );
    }
    {
        let _time = clock.enter();
        let _rt = runtime.enter();
        mounted.press_link_text(&mut core, &clock, "Own Local Hostname")?;
    }
    read_editor_until(
        &mut mounted,
        &mut core,
        "localfile line 03",
        EditorPosition::new(2, 0),
    )?;
    ensure!(
        driver.0.lock().unwrap().file_reads.last()
            == Some(&("local".into(), String::new(), "/Users/a/local.rs".into())),
        "local session must accept its own local hostname"
    );

    // 4. Mobile / WebUI Chat (`render_mobile_markdown`): https:// opens browser; file:// &
    //    unsafe schemes never invoke browser opener or workspace.file.read.
    let mobile_driver = ChatLinksDriver::default();
    let mobile_msg = ChatMessage {
        id: "msg-mob-1".into(),
        thread_id: remote_general_tid.clone(),
        sequence: 1,
        sender_kind: ChatSenderKind::Bot,
        sender_id: remote_main_bot.id,
        profile_id: None,
        external_sender: None,
        status: ChatMessageStatus::Completed,
        parts: vec![ChatContentPart::Text {
            text: "Tap [Mobile Web](https://example.com/mobile) or [Mobile File](file:///srv/remote/host.rs)."
                .into(),
        }],
        client_request_key: None,
        created_at: now,
        updated_at: now,
    };
    let mobile_snap_val = serde_json::to_value(&snap)?;
    let mobile_msgs_val = serde_json::to_value(vec![mobile_msg])?;
    let (mut mobile_core, mut mobile_mounted, mobile_clock) = {
        let _rt = runtime.enter();
        let capture = mobile_driver.clone();
        let tid = remote_general_tid;
        MountedProbeSession::mount_with_options(
            412.,
            844.,
            now,
            ProbeMountOptions {
                content_culling: Some(false),
                env: Some(nsh_core::element::Environment {
                    os: nsh_core::platform::Os::Ios,
                    ..Default::default()
                }),
                initial_pump: ProbeInitialPump::Paced,
                ..Default::default()
            },
            &Root::new::<MobileChatLinksProbe>(move || MobileChatLinksProbeProps {
                snapshot: mobile_snap_val.clone().into(),
                messages: mobile_msgs_val.clone().into(),
                thread_id: tid.clone().into(),
                now_ms: now.into(),
                seed: seed.into(),
                driver: capture.clone().into(),
            }),
            "initial mount of MobileChatLinksProbe",
        )?
        .into_parts()
    };
    {
        let _time = mobile_clock.enter();
        let _rt = runtime.enter();
        mobile_mounted.press_link_text(&mut mobile_core, &mobile_clock, "Mobile Web")?;
        mobile_mounted.press_link_text(&mut mobile_core, &mobile_clock, "Mobile File")?;
        for blocked in [
            "file:///srv/remote/host.rs",
            "javascript:alert(1)",
            "data:text/html,hi",
        ] {
            mobile_driver.0.lock().unwrap().direct_url = blocked.into();
            mobile_mounted.press_label_paced(
                &mut mobile_core,
                &mobile_clock,
                CL_DIRECT_MOBILE_OPEN,
            )?;
        }
    }
    {
        let d = mobile_driver.0.lock().unwrap();
        ensure!(
            d.opened_urls == ["https://example.com/mobile"]
                && d.file_reads
                    == [(
                        "remote-a".to_owned(),
                        "/srv/repo".to_owned(),
                        "/srv/remote/host.rs".to_owned()
                    )],
            "mobile chat markdown must open https:// in browser, preview file:// via workspace.file.read on thread host, and never pass file:// or unsafe schemes to browser opener: urls={:?}, reads={:?}",
            d.opened_urls,
            d.file_reads
        );
    }

    Ok(())
}

pub(super) fn verify_workspace_file_list(
    world: &mut crate::world::SimWorld,
    local: &std::path::Path,
    remote: &std::path::Path,
) -> Result<()> {
    let remote_root = remote.join("list-fixture");
    let local_root = local.join("list-fixture");
    std::fs::create_dir_all(remote_root.join("Alpha/nested_dir"))?;
    // macOS APFS is typically case-insensitive, where `Alpha`/`alpha` and `Alpha.txt`/`alpha.txt`
    // alias the same inode. Only create lowercase twin entries on case-sensitive filesystems.
    let case_sensitive_fs = !remote_root.join("alpha").exists();
    if case_sensitive_fs {
        std::fs::create_dir_all(remote_root.join("alpha"))?;
    }
    for dir in [
        "beta",
        ".github",
        ".git",
        ".canban",
        ".local",
        "target",
        "node_modules",
    ] {
        std::fs::create_dir_all(remote_root.join(dir))?;
    }
    std::fs::write(remote_root.join("Alpha/lib.rs"), "pub fn hi() {}\n")?;
    std::fs::write(remote_root.join("Alpha.txt"), "AA")?;
    if case_sensitive_fs {
        std::fs::write(remote_root.join("alpha.txt"), "aaaa")?;
    }
    std::fs::write(remote_root.join("beta.txt"), "b")?;
    std::fs::write(remote_root.join(".env"), "K=1\n")?;
    std::fs::write(remote_root.join(".gitignore"), "target/\n")?;
    std::fs::write(remote_root.join(".DS_Store"), "ds")?;
    std::fs::write(remote_root.join(".canban-save-1234"), "temp")?;
    std::fs::write(remote_root.join(".canban-download-5678"), "temp")?;

    std::fs::create_dir_all(&local_root)?;
    std::fs::write(local_root.join("local-only.txt"), "local\n")?;

    // 1. Default listing on remote-a: dirs-first, case-insensitive ASCII tie-broken by UTF-8,
    //    default noise filtered out, useful dotfiles retained, staging files always excluded.
    let listed: WorkspaceDirList = serde_json::from_value(world.client_call(
        "workspace.file.list",
        json!({"host_id": "remote-a", "directory": remote_root}),
        None,
    )?)?;
    let expected_root = remote_root.canonicalize()?;
    ensure!(
        listed.directory == expected_root.to_string_lossy() && !listed.truncated,
        "workspace.file.list must return canonical root path and truncated=false: {:?}",
        listed
    );
    let names: Vec<(&str, bool, u64)> = listed
        .entries
        .iter()
        .map(|e| (e.name.as_str(), e.is_dir, e.size))
        .collect();
    let expected_names: Vec<(&str, bool, u64)> = if case_sensitive_fs {
        vec![
            (".github", true, 0),
            ("Alpha", true, 0),
            ("alpha", true, 0),
            ("beta", true, 0),
            (".env", false, 4),
            (".gitignore", false, 8),
            ("Alpha.txt", false, 2),
            ("alpha.txt", false, 4),
            ("beta.txt", false, 1),
        ]
    } else {
        vec![
            (".github", true, 0),
            ("Alpha", true, 0),
            ("beta", true, 0),
            (".env", false, 4),
            (".gitignore", false, 8),
            ("Alpha.txt", false, 2),
            ("beta.txt", false, 1),
        ]
    };
    ensure!(
        names == expected_names,
        "workspace.file.list ordering/filtering mismatch: {:?}",
        names
    );
    ensure!(
        listed.entries.iter().all(
            |e| e.rel_path == e.name && e.path == expected_root.join(&e.name).to_string_lossy()
        ),
        "root entry paths and rel_paths must match canonical root"
    );

    // 2. include_hidden=true reveals hidden/noise entries while still skipping .canban-save-*.
    let hidden: WorkspaceDirList = serde_json::from_value(world.client_call(
        "workspace.file.list",
        json!({
            "host_id": "remote-a",
            "directory": remote_root,
            "include_hidden": true,
        }),
        None,
    )?)?;
    let hidden_names: Vec<&str> = hidden.entries.iter().map(|e| e.name.as_str()).collect();
    for expected in [
        ".git",
        ".canban",
        ".local",
        "target",
        "node_modules",
        ".DS_Store",
    ] {
        ensure!(
            hidden_names.contains(&expected),
            "include_hidden=true must include {expected}: {:?}",
            hidden_names
        );
    }
    ensure!(
        !hidden_names
            .iter()
            .any(|n| n.starts_with(".canban-save-") || n.starts_with(".canban-download-")),
        "workspace.file.list must always skip .canban-save-* and .canban-download-* temp files"
    );

    // 3. Subdirectory listing reports canonical subdir path and root-relative rel_path.
    let sub: WorkspaceDirList = serde_json::from_value(world.client_call(
        "workspace.file.list",
        json!({
            "host_id": "remote-a",
            "directory": remote_root,
            "path": "Alpha",
        }),
        None,
    )?)?;
    ensure!(
        sub.directory == expected_root.join("Alpha").to_string_lossy()
            && !sub.truncated
            && sub.entries.len() == 2
            && sub.entries[0].name == "nested_dir"
            && sub.entries[0].is_dir
            && sub.entries[0].size == 0
            && sub.entries[0].rel_path == "Alpha/nested_dir"
            && sub.entries[1].name == "lib.rs"
            && !sub.entries[1].is_dir
            && sub.entries[1].size == 15
            && sub.entries[1].rel_path == "Alpha/lib.rs",
        "subdirectory listing mismatch: {:?}",
        sub
    );

    // 4. Local host routing stays distinct from remote-a.
    let local_listed: WorkspaceDirList = serde_json::from_value(world.client_call(
        "workspace.file.list",
        json!({"host_id": "local", "directory": local_root}),
        None,
    )?)?;
    ensure!(
        local_listed.entries.len() == 1
            && local_listed.entries[0].name == "local-only.txt"
            && local_listed.entries[0].rel_path == "local-only.txt"
            && !local_listed.entries[0].is_dir
            && local_listed.entries[0].size == 6,
        "local host workspace.file.list mismatch: {:?}",
        local_listed
    );

    // 5. Rejects relative path traversal, regular files, and missing directories.
    for bad_path in ["..", "../src", "beta.txt", "missing-dir"] {
        ensure!(
            world
                .client_call(
                    "workspace.file.list",
                    json!({
                        "host_id": "remote-a",
                        "directory": remote_root,
                        "path": bad_path,
                    }),
                    None,
                )
                .is_err(),
            "workspace.file.list must reject invalid target path `{bad_path}`"
        );
    }

    // 6. Deterministic truncation cap at MAX_LIST_ENTRIES = 1000.
    let many_dir = remote_root.join("many");
    std::fs::create_dir_all(&many_dir)?;
    for idx in 0..1005 {
        std::fs::write(many_dir.join(format!("item-{idx:04}.txt")), "")?;
    }
    let capped: WorkspaceDirList = serde_json::from_value(world.client_call(
        "workspace.file.list",
        json!({
            "host_id": "remote-a",
            "directory": remote_root,
            "path": "many",
        }),
        None,
    )?)?;
    ensure!(
        capped.truncated
            && capped.entries.len() == 1000
            && capped.entries[0].name == "item-0000.txt"
            && capped.entries[0].rel_path == "many/item-0000.txt"
            && capped.entries[999].name == "item-0999.txt",
        "workspace.file.list truncation cap mismatch: truncated={}, len={}, first={:?}, last={:?}",
        capped.truncated,
        capped.entries.len(),
        capped.entries.first(),
        capped.entries.last()
    );

    // 7. Failpoint injection (`workspace.files.list`) fails once then recovers cleanly.
    world.failpoints("remote-a").arm(
        "workspace.files.list",
        canban_types::FailpointAction::FailOnce("list blocked".into()),
    );
    let err = world
        .client_call(
            "workspace.file.list",
            json!({"host_id": "remote-a", "directory": remote_root, "path": "Alpha"}),
            None,
        )
        .expect_err("armed workspace.files.list failpoint must fail");
    ensure!(
        err.to_string().contains("list blocked"),
        "unexpected workspace.files.list failpoint error: {err}"
    );
    let retried: WorkspaceDirList = serde_json::from_value(world.client_call(
        "workspace.file.list",
        json!({"host_id": "remote-a", "directory": remote_root, "path": "Alpha"}),
        None,
    )?)?;
    ensure!(
        retried == sub,
        "workspace.file.list retry after failpoint must match original listing"
    );

    world.hit("workspaces.files_list");
    Ok(())
}
