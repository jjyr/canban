use super::mobile_ui::Mounted;
use anyhow::{Context, Result, ensure};
use canban_types::{Snapshot, WorkspaceFile};
use canban_ui::{files, presenter::Ui};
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
    Ok(())
}
