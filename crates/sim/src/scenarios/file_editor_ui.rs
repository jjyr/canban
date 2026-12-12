use super::mobile_ui::Mounted;
use anyhow::{Context, Result, ensure};
use canban_types::{Snapshot, TerminalContext, TerminalEntry, TerminalRuntime, WorkspaceFile};
use canban_ui::{
    files::{self, sidebar::WorkbenchTab},
    presenter::Ui,
};
use nsh_base::editor::{EditorPosition, EditorRange, EditorSelection};
use nsh_core::{
    ApproxTextEngine, Core, EventKind, EventPayload, ROOT_ID,
    element::{JsHost, JsIn, JsOwned, JsValue, Local, PropError, Root, TsTypes},
    file_dialog::FileRequest,
    geometry::size,
    prelude::*,
    time::Clock,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, UNIX_EPOCH},
};
use tokio::sync::oneshot;

const APPLY: &str = "Apply snapshot";
const READ: &str = "Observe file";
const EDIT: &str = "Type and select";
const OPEN_A: &str = "Open first file";
const OPEN_B: &str = "Open second file";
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

#[derive(Default)]
struct Input {
    snapshot: Option<Snapshot>,
    reading: Option<Reading>,
    files: BTreeMap<String, WorkspaceFile>,
    saved: Option<String>,
    save_as_calls: Vec<(String, String, String, bool)>,
    save_seq: u64,
    line: u32,
    insert_text: String,
    command: String,
    hold: bool,
    release: Option<oneshot::Sender<()>>,
}

#[derive(Default, Clone)]
struct Driver(Arc<Mutex<Input>>);
impl PartialEq for Driver {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Local for Driver {}
impl JsValue for Driver {
    fn ts_type(_: &mut TsTypes) -> String {
        "never".into()
    }
    fn from_js(_: JsIn<'_>) -> std::result::Result<Self, PropError> {
        Err(PropError("Rust-only file probe".into()))
    }
    fn to_js<'a>(&self, _: &'a dyn JsHost) -> std::result::Result<JsOwned<'a>, PropError> {
        Err(PropError("Rust-only file probe".into()))
    }
}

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
    {
        let mut input = driver.0.lock().unwrap();
        input.files.insert(path.clone(), file.clone());
        input.files.insert(
            other.clone(),
            WorkspaceFile {
                path: other.clone(),
                text: "Second file".into(),
                revision: file.revision.clone(),
            },
        );
    }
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
            } else {
                None
            };
            let file_result = immediate
                .is_none()
                .then(|| input.files.get(&req_path).cloned())
                .flatten();
            let delayed = (immediate.is_none() && std::mem::take(&mut input.hold)).then(|| {
                let (send, recv) = oneshot::channel();
                input.release = Some(send);
                recv
            });
            async move {
                if let Some(resp) = immediate {
                    return resp;
                }
                ensure!(method == "workspace.file.read" && host_ok);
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
    mounted: Mounted,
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
        let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now));
        let _time = clock.enter();
        let _rt = runtime.enter();
        let mut core = Core::new(ApproxTextEngine, size(px(700.), px(500.)));
        core.set_environment(nsh_core::element::Environment {
            os,
            file_requests: true,
            ..Default::default()
        });
        core.set_components(nsh_base::registry());
        let driver = Driver::default();
        let capture = driver.clone();
        let host = host_id.to_owned();
        core.mount_root(&Root::new::<FileProbe>(move || FileProbeProps {
            file: file.clone().into(),
            host_id: host.clone().into(),
            now_ms: now.into(),
            seed: seed.into(),
            driver: capture.clone().into(),
        }));
        let mut mounted = Mounted::default();
        mounted.pump(&mut core, &clock);
        drop(_rt);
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

    fn answer_save_dialog(&mut self, chosen: PathBuf) -> Result<()> {
        let _time = self.clock.enter();
        let _rt = self.runtime.enter();
        let req = self
            .mounted
            .file_requests
            .iter()
            .rev()
            .find_map(|(id, req)| matches!(req, FileRequest::SaveDialog(_)).then_some(*id))
            .context("missing SaveDialog file request")?;
        self.mounted.file_requests.clear();
        ensure!(self.core.component_event(
            ROOT_ID,
            EventKind::FileRequest,
            &EventPayload::file_answer(req, vec![chosen])
        ));
        self.mounted.pump(&mut self.core, &self.clock);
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
            self.mounted.input_configs[&input].submit() == nsh_core::SubmitBehavior::Submit,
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

        // Save As onto a brand-new path via mod+shift+s shortcut.
        let copy_path = format!("{main_path}.copy");
        self.key("meta+shift+s")?;
        ensure!(self.mounted.node("Save As path").is_some());
        self.input_event("Save As path", EventKind::ChangeText, &copy_path)?;
        self.press("Confirm Save As")?;
        ensure!(
            self.mounted.node("Save As path").is_none()
                && self.driver.0.lock().unwrap().files.contains_key(&copy_path),
            "Save As shortcut did not write the new path"
        );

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

    fn verify_local_save_as(&mut self) -> Result<()> {
        self.insert("local copy ")?;
        let expected = self.read()?.text;
        self.key("meta+shift+s")?;
        let target = PathBuf::from("/local/saved_as.rs");
        self.answer_save_dialog(target)?;
        let driver = self.driver.0.lock().unwrap();
        ensure!(
            driver.save_as_calls.last()
                == Some(&("local".into(), "/local/saved_as.rs".into(), expected, true)),
            "local Save As dialog did not invoke workspace.file.save_as with overwrite=true"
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
    .verify_local_save_as()?;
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
    Ok(())
}

const WB_CMD: &str = "Workbench execute command";
const WB_OPEN_TAB: &str = "Workbench open tab";
const WB_CLOSE: &str = "Workbench close";
const WB_OPEN_TERMINAL: &str = "Workbench open terminal";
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
    card_terminal_open: bool,
    card_terminal_focused: bool,
    terminal_selection: String,
}

#[derive(Default)]
struct WbInput {
    command: String,
    tab: WorkbenchTab,
    terminal_id: String,
    card_id: String,
    project_id: String,
    card_tab: String,
    card_terminal_open: bool,
    agent: bool,
    obs: Option<WbObservation>,
    interrupted_terminals: Vec<String>,
    created_shells: Vec<String>,
    shell_seq: u64,
}

#[derive(Default, Clone)]
struct WbDriver(Arc<Mutex<WbInput>>);
impl PartialEq for WbDriver {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Local for WbDriver {}
impl JsValue for WbDriver {
    fn ts_type(_: &mut TsTypes) -> String {
        "never".into()
    }
    fn from_js(_: JsIn<'_>) -> std::result::Result<Self, PropError> {
        Err(PropError("Rust-only workbench probe".into()))
    }
    fn to_js<'a>(&self, _: &'a dyn JsHost) -> std::result::Result<JsOwned<'a>, PropError> {
        Err(PropError("Rust-only workbench probe".into()))
    }
}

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
                        s.entity_hosts.insert(id.clone(), "local".into());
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
    let term_driver = driver.clone();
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
        .child(view().label(WB_OPEN_TERMINAL).on_press(move |_: &()| {
            let tid = std::mem::take(&mut term_driver.0.lock().unwrap().terminal_id);
            ui.open_terminal(tid);
        }))
        .child(view().label(WB_OPEN_BOARD).on_press(move |_: &()| {
            ui.open_board();
        }))
        .child(view().label(WB_SET_CARD_TERM).on_press(move |_: &()| {
            let (cid, ctab, open) = {
                let d = card_term_driver.0.lock().unwrap();
                (d.card_id.clone(), d.card_tab.clone(), d.card_terminal_open)
            };
            ui.open_card(cid);
            ui.card_tab.set(ctab);
            ui.card_terminal_open.set(open);
            ui.card_terminal_focused.set(open);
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
                card_terminal_open: ui.card_terminal_open.get_untracked(),
                card_terminal_focused: ui.card_terminal_focused.get_untracked(),
                terminal_selection: ui.terminal_selection.get_untracked(),
            });
        }))
        .child(canban_ui::frame::screen(ui))
}

#[derive(Default)]
struct WbMounted {
    labels: std::collections::HashMap<nsh_core::NodeId, String>,
    texts: std::collections::HashMap<nsh_core::NodeId, String>,
}

impl WbMounted {
    fn pump(&mut self, core: &mut Core<ApproxTextEngine>, clock: &Clock) {
        for _ in 0..8 {
            clock.advance_to(clock.now() + Duration::from_millis(16));
            core.run_frame(clock.now());
            core.run_component_tasks();
            let Some(batch) = core.commit() else {
                return;
            };
            for item in batch.items {
                match item {
                    nsh_core::MountItem::Delete { id } => {
                        self.labels.remove(&id);
                        self.texts.remove(&id);
                    }
                    nsh_core::MountItem::ViewProps { id, props } => {
                        self.labels.remove(&id);
                        if let Some(label) = &props.accessibility.label {
                            self.labels.insert(id, label.to_string());
                        }
                    }
                    nsh_core::MountItem::AccessibilityLabel { id, label } => {
                        self.labels.remove(&id);
                        if let Some(label) = label {
                            self.labels.insert(id, label.to_string());
                        }
                    }
                    nsh_core::MountItem::Text { id, text, .. } => {
                        self.texts.insert(id, text.text.clone());
                    }
                    _ => {}
                }
            }
        }
    }

    fn node(&self, label: &str) -> Option<nsh_core::NodeId> {
        self.labels
            .iter()
            .find_map(|(id, found)| (found == label).then_some(*id))
    }

    fn has_text(&self, text: &str) -> bool {
        self.texts.values().any(|found| found == text)
    }

    fn press(
        &mut self,
        core: &mut Core<ApproxTextEngine>,
        clock: &Clock,
        label: &str,
    ) -> Result<()> {
        let node = self
            .node(label)
            .with_context(|| format!("missing {label}"))?;
        ensure!(
            core.component_event(node, EventKind::Press, &EventPayload::None),
            "no press handler for {label}"
        );
        self.pump(core, clock);
        Ok(())
    }
}

struct WorkbenchSession {
    core: Core<ApproxTextEngine>,
    mounted: WbMounted,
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
            wb_snapshot.entity_hosts.insert(id.into(), "local".into());
        }

        let snapshot_val = serde_json::to_value(&wb_snapshot)?;
        let runtime = tokio::runtime::Builder::new_current_thread().build()?;
        let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now));
        let _time = clock.enter();
        let _rt = runtime.enter();
        let mut core = Core::new(ApproxTextEngine, size(px(1280.), px(800.)));
        core.set_environment(nsh_core::element::Environment {
            os: nsh_core::platform::Os::MacOs,
            ..Default::default()
        });
        core.set_components(nsh_base::registry());
        let driver = WbDriver::default();
        let capture = driver.clone();
        core.mount_root(&Root::new::<WorkbenchProbe>(move || WorkbenchProbeProps {
            snapshot: snapshot_val.clone().into(),
            now_ms: now.into(),
            seed: seed.into(),
            driver: capture.clone().into(),
        }));
        let mut mounted = WbMounted::default();
        mounted.pump(&mut core, &clock);
        drop(_rt);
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
        self.mounted.press(&mut self.core, &self.clock, label)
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

    fn open_terminal_in_main(&mut self, id: &str) -> Result<()> {
        self.driver.0.lock().unwrap().terminal_id = id.to_owned();
        self.press(WB_OPEN_TERMINAL)
    }

    fn open_board(&mut self) -> Result<()> {
        self.press(WB_OPEN_BOARD)
    }

    fn set_card_terminal(&mut self, card_id: &str, card_tab: &str, open: bool) -> Result<()> {
        {
            let mut d = self.driver.0.lock().unwrap();
            d.card_id = card_id.to_owned();
            d.card_tab = card_tab.to_owned();
            d.card_terminal_open = open;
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
            && wb.mounted.has_text("+ Shell")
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

    // Single active PTY ownership: `Ui::terminal_visible_in_any_pane` must yield Workbench binding
    // when a main pane displays the same terminal (`shell-b`), and reclaim it when main pane
    // switches to another terminal (`shell-a`) or leaves the terminal view.
    wb.open_terminal_in_main("shell-b")?;
    ensure!(
        wb.mounted.has_text("New Shell"),
        "Workbench Shell must yield PTY ownership when main pane displays shell-b"
    );
    wb.open_terminal_in_main("shell-a")?;
    ensure!(
        !wb.mounted.has_text("New Shell"),
        "Workbench Shell must reclaim shell-b when main pane switches to shell-a"
    );
    wb.set_card_terminal("card-with-shell", "shell-b", true)?;
    ensure!(
        wb.mounted.has_text("New Shell"),
        "Workbench Shell must yield PTY ownership when card split displays shell-b"
    );
    wb.set_card_terminal("card-with-shell", "shell-b", false)?;
    ensure!(
        !wb.mounted.has_text("New Shell"),
        "Workbench Shell must reclaim shell-b once card_terminal_open is false"
    );
    wb.open_board()?;

    // 2. `terminals::open_card_quick`, `terminals::create_in_card`, and `commands::execute(ui, "new-terminal")`
    //    delegate cleanly to Right Workbench Shell without leaving `card_terminal_open == true`.

    // 2a. `open_card_quick` on a card with an existing live shell (`shell-card-1`).
    wb.set_card_terminal("card-with-shell", "shell-card-1", true)?;
    wb.close_workbench()?;
    wb.open_card_quick("card-with-shell")?;
    let obs = wb.observe()?;
    ensure!(
        !obs.card_terminal_open
            && !obs.card_terminal_focused
            && obs.card_tab == "shell-card-1"
            && !wb.mounted.has_text("New Shell")
            && wb.active_shell_terminal_id()? == "shell-card-1",
        "open_card_quick(card-with-shell) must delegate to Workbench Shell and clear card_terminal_open: {obs:?}"
    );

    // 2b. `open_card_quick` on a card with no live shell delegates to `create_in_card` -> Workbench Shell.
    wb.set_card_terminal("card-empty", "", true)?;
    wb.close_workbench()?;
    wb.open_card_quick("card-empty")?;
    let obs_empty = wb.observe()?;
    ensure!(
        obs_empty.page == "card"
            && obs_empty.card == "card-empty"
            && !obs_empty.card_terminal_open
            && !obs_empty.card_terminal_focused
            && !obs_empty.card_tab.is_empty()
            && !wb.mounted.has_text("New Shell")
            && wb.active_shell_terminal_id()? == obs_empty.card_tab,
        "open_card_quick(card-empty) must create a shell in Workbench and clear card_terminal_open: {obs_empty:?}"
    );

    // 2c. `create_in_card` directly from a non-Shell Workbench tab delegates to Shell and clears `card_terminal_open`.
    wb.set_card_terminal("card-empty", &obs_empty.card_tab, true)?;
    wb.open_tab(WorkbenchTab::Files)?;
    wb.create_in_card("proj-wb", "card-empty", false)?;
    let obs_created = wb.observe()?;
    ensure!(
        !obs_created.card_terminal_open
            && !obs_created.card_terminal_focused
            && !obs_created.card_tab.is_empty()
            && obs_created.card_tab != obs_empty.card_tab
            && !wb.mounted.has_text("New Shell")
            && wb.active_shell_terminal_id()? == obs_created.card_tab,
        "create_in_card must delegate to Workbench Shell without leaving card_terminal_open == true: {obs_created:?}"
    );

    // 2d. `commands::execute(ui, "new-terminal")` delegates to Right Workbench auxiliary shell
    //     without leaving `card_terminal_open == true`.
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
        !obs_new.card_terminal_open
            && !obs_new.card_terminal_focused
            && !wb.mounted.has_text("New Shell")
            && wb.active_shell_terminal_id()? == aux_id,
        "commands::execute(new-terminal) must delegate to Workbench Shell without setting card_terminal_open: {obs_new:?}"
    );

    Ok(())
}
