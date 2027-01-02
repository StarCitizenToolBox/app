//! The two modules as the plugin host sees them.

use crate::capture::Hardware;
use crate::editor::{DeviceName, Editor, LoadArgs};
use crate::recorder::{RecordError, Recorder};
use crate::stream::{self, Streams};
use crate::text::Names;
use sctoolbox_core::files::{system_error, write_all};
use sctoolbox_core::keybinding::{Aliases, Device, GameData, Put, Repository};
use sctoolbox_plugins::module::{
    Caller, Capability, ErrorKind, EventSource, HostError, InputEvent, Module, Op, Risk, Sink, Text, Value,
};
use sctoolbox_plugins::modules::{only_keys, strings};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value as Json;
use std::any::Any;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// What the modules need from the app. Plugins have no say in any of it.
pub trait App: Send + Sync {
    /// The chosen one: `..\StarCitizen\LIVE`.
    fn installation(&self) -> Option<PathBuf>;

    /// The app's folder for what it unpacks.
    fn cache(&self) -> PathBuf;

    /// The player's names for sticks.
    fn aliases(&self) -> Aliases;

    fn keep_aliases(&self, aliases: Aliases);

    /// Writes files of the game (by their path below it) once more as
    /// administrator, after the system refused with `refused`. `None`: that
    /// doesn't help, or isn't to be had.
    fn write_with_rights(
        &self,
        _game: &Path,
        _files: &[(String, String)],
        _refused: std::io::ErrorKind,
    ) -> Option<Result<(), HostError>> {
        None
    }

    /// What the game says about its actions, when it isn't to be read from the
    /// installation: for demos and tests.
    fn data(&self) -> Option<GameData> {
        None
    }
}

/// `keybindings`: reading and editing the game's bindings. Each page edits a
/// copy of its own; only `save` and `export` write, to the chosen installation
/// and those beside it.
pub struct Keybindings {
    app: Arc<dyn App>,
    hardware: Arc<dyn Hardware>,
    editors: Mutex<BTreeMap<u64, Arc<Mutex<Editor>>>>,
}

const READ: Option<&str> = Some("keybindings.read");
const WRITE: Option<&str> = Some("keybindings.write");

impl Keybindings {
    pub fn new(app: Arc<dyn App>, hardware: Arc<dyn Hardware>) -> Self {
        Self { app, hardware, editors: Mutex::default() }
    }

    fn installation(&self) -> Result<PathBuf, HostError> {
        let none = || HostError::new(ErrorKind::Unavailable, "no installation is chosen");
        self.app.installation().ok_or_else(none)
    }

    /// Starts over from the files.
    fn load(&self, names: Names, session: u64, unpacking: impl FnOnce()) -> Result<Arc<Mutex<Editor>>, HostError> {
        let repository = Repository::new(self.installation()?, self.app.cache());
        let data = match self.app.data() {
            Some(data) => data,
            None => repository.load(unpacking).map_err(|e| HostError::failed(format!("{e:#}")))?,
        };
        let editor = Editor::new(repository, data, names, &*self.hardware, &self.app.aliases())?;
        let editor = Arc::new(Mutex::new(editor));
        lock(&self.editors).insert(session, editor.clone());
        Ok(editor)
    }

    /// Which installation a file is in: the chosen one or one beside it, or the
    /// one in another library that was chosen before.
    fn installed_at(&self, file: &Path) -> Option<PathBuf> {
        let beside = || {
            let library = self.app.installation()?.parent()?.to_owned();
            let channel = file.strip_prefix(&library).ok()?.components().next()?;
            Some(library.join(channel))
        };
        let other = || file.ancestors().find(|folder| folder.join("Data.p4k").is_file()).map(Path::to_owned);
        beside().or_else(other)
    }

    /// What the system refuses, the player may allow as administrator. Saying
    /// no leaves the first error.
    fn put(&self, files: &[(PathBuf, Vec<u8>)], caller: &Caller) -> anyhow::Result<()> {
        let Err(error) = write_all(files) else { return Ok(()) };
        let again = || {
            let game = self.installed_at(&files.first()?.0)?;
            let own = |(path, content): &(PathBuf, Vec<u8>)| {
                let path = path.strip_prefix(&game).ok()?.to_str()?.replace('\\', "/");
                Some((path, String::from_utf8(content.clone()).ok()?))
            };
            let files: Vec<_> = files.iter().map(own).collect::<Option<_>>()?;
            self.app.write_with_rights(&game, &files, system_error(&error)?)
        };
        match caller.ask_rights(again) {
            Some(Ok(())) => Ok(()),
            Some(Err(failed)) if failed.kind != ErrorKind::Cancelled => Err(anyhow::anyhow!(failed.message)),
            _ => Err(error),
        }
    }

    fn run(&self, op: &str, args: &Json, session: u64, unpacking: &dyn Fn(), put: Put) -> Result<Json, HostError> {
        if op == "load" {
            let LoadArgs { names } = read(args)?;
            let editor = self.load(names, session, unpacking)?;
            return json(lock(&editor).loaded());
        }
        let editor = lock(&self.editors).get(&session).cloned();
        let editor = editor.ok_or_else(|| HostError::invalid("call keybindings.load first"))?;
        let mut editor = lock(&editor);
        let hardware = &*self.hardware;
        match op {
            "status" => json(editor.status()),
            "names" => {
                editor.rename(read(args)?);
                Ok(Json::Null)
            }
            "refresh" => {
                editor.refresh(hardware, &self.app.aliases());
                json(editor.status())
            }
            "list" => json(editor.list(read(args)?)),
            "detail" => json(editor.detail(&read(args)?)?),
            "recorded" => json(editor.recorded(read(args)?)?),
            "input" => json(editor.input(&read(args)?)?),
            "candidates" => json(editor.candidates(&read(args)?)?),
            "device" => json(editor.device(&read(args)?)),
            "presets" => json(editor.presets(unpacking)?),
            "backups" => json(editor.backups()?),
            "preview" => json(editor.preview(&read(args)?)?),
            "saveInfo" => json(editor.save_info(hardware)),
            "bind" => json(editor.bind(&read(args)?)?),
            "clear" => json(editor.clear(&read(args)?)?),
            "reset" => json(editor.reset(&read(args)?)?),
            "resetAll" => json(editor.reset_all()),
            "setMode" => json(editor.set_mode(read(args)?)?),
            "swap" => json(editor.swap(&read(args)?)?),
            "setAlias" => {
                let mut aliases = self.app.aliases();
                let status = editor.set_alias(&read(args)?, &mut aliases)?;
                self.app.keep_aliases(aliases);
                json(status)
            }
            "checkpoint" => {
                editor.checkpoint();
                Ok(Json::Null)
            }
            "rollback" => json(editor.rollback()),
            "discard" => json(editor.discard(hardware, &self.app.aliases())?),
            "import" => json(editor.import(&read(args)?, hardware, &self.app.aliases())?),
            "export" => json(editor.export(&read(args)?, put)?),
            "save" => json(editor.save(&read(args)?, hardware, put)?),
            _ => Err(HostError::invalid(format!("there is no keybindings.{op}"))),
        }
    }
}

impl Module for Keybindings {
    fn name(&self) -> &'static str {
        "keybindings"
    }

    fn capabilities(&self) -> Vec<Capability> {
        vec![
            Capability {
                name: "keybindings.read",
                describe: |params| {
                    only_keys(params, &[])?;
                    Ok(Text::new("keybindings_read"))
                },
                risk: |_| Risk::Low,
            },
            Capability {
                name: "keybindings.write",
                describe: |params| {
                    only_keys(params, &[])?;
                    Ok(Text::new("keybindings_write"))
                },
                risk: |_| Risk::High,
            },
        ]
    }

    fn ops(&self) -> &'static [Op] {
        const OPS: &[Op] = &[
            Op { name: "load", needs: READ },
            Op { name: "status", needs: READ },
            Op { name: "names", needs: READ },
            Op { name: "refresh", needs: READ },
            Op { name: "list", needs: READ },
            Op { name: "detail", needs: READ },
            Op { name: "recorded", needs: READ },
            Op { name: "input", needs: READ },
            Op { name: "candidates", needs: READ },
            Op { name: "device", needs: READ },
            Op { name: "presets", needs: READ },
            Op { name: "backups", needs: READ },
            Op { name: "preview", needs: READ },
            Op { name: "saveInfo", needs: READ },
            Op { name: "bind", needs: WRITE },
            Op { name: "clear", needs: WRITE },
            Op { name: "reset", needs: WRITE },
            Op { name: "resetAll", needs: WRITE },
            Op { name: "setMode", needs: WRITE },
            Op { name: "swap", needs: WRITE },
            Op { name: "setAlias", needs: WRITE },
            Op { name: "checkpoint", needs: WRITE },
            Op { name: "rollback", needs: WRITE },
            Op { name: "discard", needs: WRITE },
            Op { name: "import", needs: WRITE },
            Op { name: "export", needs: WRITE },
            Op { name: "save", needs: WRITE },
        ];
        OPS
    }

    fn call(&self, op: &str, args: &Json, caller: &Caller) -> Result<Json, HostError> {
        let progress = caller.progress();
        self.run(op, args, caller.session, &|| progress(Json::Null), &|files| self.put(files, caller))
    }

    fn close(&self, session: u64) {
        lock(&self.editors).remove(&session);
    }
}

/// `input`: recording one input at a time, started by the user, and following
/// all of them. Both only on the page that has the keyboard.
pub struct Input {
    recorder: Arc<Recorder>,
    streams: Arc<Streams>,
    hardware: Arc<dyn Hardware>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ListenArgs {
    devices: Vec<DeviceName>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CaptureArgs {
    devices: Vec<DeviceName>,
    /// Seconds.
    #[serde(default = "fifteen")]
    timeout: u64,
}

fn fifteen() -> u64 {
    15
}

impl Input {
    pub fn new(hardware: Arc<dyn Hardware>) -> Self {
        Self { recorder: Recorder::new(hardware.clone()), streams: Arc::default(), hardware }
    }

    fn capture(&self, args: &Json, session: u64, focused: bool, pressed: bool) -> Result<Json, HostError> {
        let args: CaptureArgs = read(args)?;
        if !focused || !pressed {
            return Err(HostError::denied("recording starts with a press on the page that has the keyboard"));
        }
        let devices: Vec<Device> = args.devices.into_iter().map(|d| d.0).collect();
        if devices.is_empty() {
            return Err(HostError::invalid("no devices"));
        }
        let timeout = Duration::from_secs(args.timeout.clamp(1, 60));
        json(self.recorder.record(session, devices, timeout).map_err(|error| match error {
            RecordError::Busy => HostError::new(ErrorKind::Limit, "another recording runs"),
            RecordError::Unavailable(error) => HostError::new(ErrorKind::Unavailable, format!("{error:#}")),
        })?)
    }
}

impl Input {
    /// Only to devices the manifest declares.
    fn listen(
        &self,
        params: &Json,
        grants: &[Json],
        session: u64,
        out: stream::Out,
    ) -> Result<stream::Running, HostError> {
        let wanted: Vec<Device> = read::<ListenArgs>(params)?.devices.into_iter().map(|d| d.0).collect();
        if wanted.is_empty() {
            return Err(HostError::invalid("no devices"));
        }
        let granted = |device: Device| {
            let lists = grants.iter().filter_map(|grant| grant["devices"].as_array());
            lists.flatten().any(|name| name == device.xml_name())
        };
        if let Some(device) = wanted.iter().find(|device| !granted(**device)) {
            return Err(HostError::denied(format!("the manifest doesn't declare the {}", device.xml_name())));
        }
        let running = self.streams.start(&*self.hardware, session, wanted, out);
        running.map_err(|error| HostError::new(ErrorKind::Unavailable, format!("{error:#}")))
    }
}

impl Module for Input {
    fn name(&self) -> &'static str {
        "input"
    }

    fn capabilities(&self) -> Vec<Capability> {
        vec![
            Capability {
                name: "input.capture",
                describe: |params| {
                    only_keys(params, &[])?;
                    Ok(Text::new("input_capture"))
                },
                risk: |_| Risk::High,
            },
            Capability {
                name: "input.listen",
                describe: |params| {
                    only_keys(params, &["devices"])?;
                    let devices = strings(params, "devices")?;
                    let devices = devices.into_iter().map(device_text).collect::<Result<_, _>>()?;
                    Ok(Text::new("input_listen").with("devices", Value::Texts(devices)))
                },
                risk: |_| Risk::High,
            },
        ]
    }

    fn ops(&self) -> &'static [Op] {
        const CAPTURE: Option<&str> = Some("input.capture");
        &[Op { name: "capture", needs: CAPTURE }, Op { name: "cancel", needs: CAPTURE }]
    }

    fn call(&self, op: &str, args: &Json, caller: &Caller) -> Result<Json, HostError> {
        match op {
            "capture" => self.capture(args, caller.session, caller.focused, caller.pressed),
            "cancel" => {
                self.recorder.cancel(caller.session);
                Ok(Json::Null)
            }
            _ => Err(HostError::invalid(format!("there is no input.{op}"))),
        }
    }

    fn events(&self) -> &'static [EventSource] {
        &[EventSource { name: "input", needs: Some("input.listen"), live: true }]
    }

    fn subscribe(
        &self,
        _name: &str,
        params: &Json,
        caller: &Caller,
        sink: Sink,
    ) -> Result<Box<dyn Any + Send>, HostError> {
        let out: stream::Out = Box::new(move |key, event| match key {
            Some(key) => sink.latest(key, event),
            None => sink.send(event),
        });
        Ok(Box::new(self.listen(params, &caller.grants, caller.session, out)?))
    }

    fn observes_input(&self, session: u64) -> bool {
        self.streams.observes(session)
    }

    fn close(&self, session: u64) {
        self.recorder.cancel(session);
    }

    fn blur(&self, session: u64) {
        self.recorder.cancel(session);
    }

    fn wants_input(&self, session: u64) -> bool {
        self.recorder.runs(session)
    }

    fn input(&self, session: u64, event: &InputEvent) {
        self.recorder.input(session, event);
        // Also while recording: a key held before may be let go of now.
        self.streams.input(session, event);
    }
}

fn device_text(name: &str) -> Result<Text, String> {
    match Device::from_xml_name(name) {
        Some(Device::Keyboard) => Ok(Text::new("device_keyboard")),
        Some(Device::Mouse) => Ok(Text::new("device_mouse")),
        Some(Device::Joystick) => Ok(Text::new("device_joystick")),
        Some(Device::Gamepad) => Ok(Text::new("device_gamepad")),
        None => Err(format!("no device {name:?}")),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// No arguments are the same as none given.
fn read<T: DeserializeOwned>(args: &Json) -> Result<T, HostError> {
    let args = if args.is_null() { Json::Object(Default::default()) } else { args.clone() };
    serde_json::from_value(args).map_err(|error| HostError::invalid(error.to_string()))
}

fn json(value: impl Serialize) -> Result<Json, HostError> {
    serde_json::to_value(value).map_err(HostError::failed)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::capture::{Capture, Listener};
    use crate::demo::{Demo, demo, names};
    use sctoolbox_core::keybinding::ConnectedDevice;
    use serde_json::json;
    use std::sync::atomic::Ordering;

    const PAGE: u64 = 1;
    const AFTERBURNER: &str = "spaceship_movement/v_afterburner";

    fn call(module: &Keybindings, op: &str, args: Json) -> Json {
        module.run(op, &args, PAGE, &|| {}, &write_all).unwrap_or_else(|error| panic!("{op}: {error}"))
    }

    fn refused(module: &Keybindings, op: &str, args: Json) -> ErrorKind {
        module.run(op, &args, PAGE, &|| {}, &write_all).unwrap_err().kind
    }

    /// The slot of `device` in an action's details.
    fn slot(module: &Keybindings, action: &str, device: &str) -> Json {
        let detail = call(module, "detail", json!({ "action": action }));
        let slots = detail["slots"].as_array().unwrap();
        slots.iter().find(|s| s["device"] == device).unwrap().clone()
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_of_the_administrators_is_asked_for() {
        use sctoolbox_plugins::modules::Modules;
        use sctoolbox_plugins::testing::{PLAIN, Page};
        use std::os::unix::fs::PermissionsExt;
        let (demo, module) = Demo::start();
        let profile = demo.dir.path().join("LIVE/user/client/0/Profiles/default");
        std::fs::set_permissions(&profile, PermissionsExt::from_mode(0o555)).unwrap();
        if std::fs::write(profile.join("probe"), "").is_ok() {
            return; // Root may write anyway.
        }
        let modules = Modules::default().with(module);
        let script = format!(
            "(() => {{ {PLAIN} const shown = []; return plain({{ start: () => sct.call('keybindings.load', {names}).then(() => shown.push('ready')),
                view: () => ({{ t: 'button', p: {{ label: shown.join(' '), key: 'save', onPress: async () => {{
                    shown.push((await sct.call('keybindings.save', {{ channels: ['LIVE'] }})).result) }} }}, c: [] }}) }}) }})()",
            names = names(),
        );
        let manifest = json!({
            "id": "test", "version": "1.0.0", "api": "1.0", "icon": "puzzle", "main": "main.js", "author": "test",
            "name": { "en": "Test" }, "description": { "en": "Test" },
            "capabilities": [{ "name": "keybindings.read" }, { "name": "keybindings.write" }],
        });
        let page = Page::script(&script, manifest, &modules).unwrap();
        page.wait(|node| node.text("label") == "ready").unwrap();
        page.press("save").unwrap();
        page.wait(|node| node.text("label") == "ready accessDenied").unwrap();
        demo.allows.store(true, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(5));
        page.press("save").unwrap();
        page.wait(|node| node.text("label") == "ready accessDenied saved").unwrap();
        // The copy and the profile, with one question.
        let written = demo.with_rights.lock().unwrap();
        let paths: Vec<&str> = written.iter().map(|(path, _)| path.as_str()).collect();
        assert!(paths[0].starts_with("user/client/0/Profiles/default/sctoolbox_backup/actionmaps_"), "{paths:?}");
        assert_eq!(paths[1..], ["user/client/0/Profiles/default/actionmaps.xml"]);
        std::fs::set_permissions(&profile, PermissionsExt::from_mode(0o755)).unwrap();
    }

    #[test]
    fn every_operation_exists() {
        let (_demo, module) = Demo::start();
        call(&module, "load", names());
        for op in module.ops() {
            if let Err(error) = module.run(op.name, &Json::Null, PAGE, &|| {}, &write_all) {
                assert!(!error.message.contains("there is no"), "{error}");
            }
        }
        assert_eq!(refused(&module, "format", Json::Null), ErrorKind::Invalid);
    }

    #[test]
    fn a_page_sees_what_the_old_one_showed() {
        let (_demo, module) = Demo::start();
        assert_eq!(refused(&module, "status", Json::Null), ErrorKind::Invalid);
        let loaded = call(&module, "load", names());
        assert_eq!((&loaded["version"], &loaded["channel"]), (&json!(1), &json!("LIVE")));
        // The numbers of docs/v4/baseline/keybinding.png.
        let status = &loaded["status"];
        assert_eq!(status["all"], json!({"actions": 45, "modified": 7, "conflict": true}));
        assert_eq!(
            (&status["modified"], &status["conflicts"], &status["dirty"]),
            (&json!(7), &json!(2), &json!(false))
        );
        let tree: Vec<_> =
            status["categories"].as_array().unwrap().iter().map(|c| (&c["label"], &c["actions"])).collect();
        assert_eq!(tree, [(&json!("载具"), &json!(18)), (&json!("航行"), &json!(16)), (&json!("步行"), &json!(11))]);
        // And of keybinding_devices.png.
        assert_eq!((&status["keyboardBound"], &status["gamepadBound"]), (&json!(44), &json!(14)));
        assert_eq!(status["joysticks"][0]["bound"], 15);
        assert_eq!(status["joysticks"][1]["usb"], "231D:0201");

        let rows = call(&module, "list", json!({}));
        assert_eq!(rows.as_array().unwrap().len(), 45);
        assert_eq!(rows[0]["label"], "紧急离开座位");
        let key = json!({"device": "keyboard", "input": "kb1_lshift+u", "text": "LShift + U", "look": "default"});
        assert_eq!(rows[0]["keys"], json!([key]));
        let conflicts = call(&module, "list", json!({"conflicts": true}));
        assert_eq!(conflicts.as_array().unwrap().len(), 2);
        assert_eq!(conflicts[0]["keys"][1]["look"], "conflict");
        let group = status["categories"][1]["groups"][0]["id"].clone();
        assert_eq!(call(&module, "list", json!({"group": group})).as_array().unwrap().len(), 14);

        let stick = slot(&module, AFTERBURNER, "joystick");
        assert_eq!((&stick["key"]["text"], &stick["default"]), (&json!("JS2 · 按钮 1"), &json!("JS1 · 按钮 4")));
        assert_eq!(slot(&module, AFTERBURNER, "keyboard")["activeMode"], "press");
        let long = loaded["modes"].as_array().unwrap().iter().find(|m| m["id"] == "delayed_press").unwrap();
        assert_eq!((&long["pressThreshold"], &long["multiTap"]), (&json!(0.25), &json!(1)));
        // Found by what it is called, after a change of the language too.
        let found = call(&module, "list", json!({"query": "帽键1 ←"}));
        let count = found.as_array().unwrap().len();
        assert!(count > 0);
        let mut german = names();
        german["names"]["hat"] = "Kreuz{number} {direction}".into();
        call(&module, "names", german);
        assert_eq!(call(&module, "list", json!({"query": "Kreuz1 ←"})).as_array().unwrap().len(), count);
        assert_eq!(call(&module, "list", json!({"query": "帽键1 ←"})), json!([]));
        call(&module, "names", names());

        let keys = call(&module, "device", json!({"devices": ["joystick"], "joystick": 1, "layer": "base"}));
        let first: Vec<_> = keys.as_array().unwrap().iter().map(|k| k["spot"].as_str().unwrap()).take(5).collect();
        assert_eq!(first, ["x", "y", "hat1_up", "hat1_left", "button1"]);
        assert_eq!(keys[3]["actions"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_recorded_input_gets_its_number_and_is_bound() {
        let (_demo, module) = Demo::start();
        call(&module, "load", names());
        let source = json!({"id": "dev-l", "name": "VKB-Sim Gladiator NXT L", "vendor": 0x231D, "product": 0x0201});
        let captured = json!({"device": "joystick", "body": "lalt+button7", "source": source});
        let recorded = call(&module, "recorded", json!({"action": AFTERBURNER, "captured": captured}));
        assert_eq!((&recorded["input"], &recorded["joystick"]), (&json!("js2_lalt+button7"), &json!(2)));
        assert_eq!(recorded["conflicts"], json!([]));

        let status = call(&module, "bind", json!({"action": AFTERBURNER, "input": recorded["input"]}));
        assert_eq!(status["dirty"], true);
        assert_eq!(slot(&module, AFTERBURNER, "joystick")["key"]["text"], "JS2 · LAlt + 按钮 7");
        // From the device's side, without the modifier.
        let input = call(&module, "input", json!({"input": "js2_lalt+button7"}));
        assert_eq!(input["actions"][0]["id"], AFTERBURNER);
        assert_eq!(
            (&input["modifiers"][0]["on"], &input["modifiers"][0]["input"]),
            (&json!(true), &json!("js2_button7"))
        );
        let found = call(&module, "candidates", json!({"input": "js2_button7", "query": "加力"}));
        assert_eq!(found[0]["id"], AFTERBURNER);

        assert_eq!(refused(&module, "bind", json!({"action": AFTERBURNER, "input": "nonsense"})), ErrorKind::Invalid);
        assert_eq!(refused(&module, "bind", json!({"action": "a/b", "input": "kb1_a"})), ErrorKind::Missing);
        assert_eq!(refused(&module, "bind", json!({"action": "a/b", "path": "/"})), ErrorKind::Invalid);
    }

    #[test]
    fn a_cancelled_dialog_leaves_nothing() {
        let (_demo, module) = Demo::start();
        call(&module, "load", names());
        call(&module, "checkpoint", Json::Null);
        call(&module, "clear", json!({"action": AFTERBURNER, "device": "keyboard"}));
        assert_eq!(slot(&module, AFTERBURNER, "keyboard")["key"]["look"], "cleared");
        assert_eq!(call(&module, "rollback", Json::Null)["dirty"], false);
        call(&module, "setMode", json!({"action": AFTERBURNER, "device": "keyboard", "mode": "double_tap"}));
        assert_eq!(slot(&module, AFTERBURNER, "keyboard")["mode"], "double_tap");
        let wrong = json!({"action": AFTERBURNER, "device": "keyboard", "mode": "shout"});
        assert_eq!(refused(&module, "setMode", wrong), ErrorKind::Invalid);
        assert_eq!(call(&module, "discard", Json::Null)["dirty"], false);
    }

    #[test]
    fn sticks_are_named_and_swapped() {
        let (demo, module) = Demo::start();
        call(&module, "load", names());
        call(&module, "setAlias", json!({"joystick": 2, "alias": "左手"}));
        assert!(demo.aliases().values().any(|name| name == "左手"));
        assert_eq!(slot(&module, AFTERBURNER, "joystick")["key"]["text"], "JS2 左手 · 按钮 1");
        let status = call(&module, "swap", json!({"a": 1, "b": 2}));
        assert_eq!(status["joysticks"][0]["alias"], "左手");
        assert_eq!(refused(&module, "swap", json!({"a": 1, "b": 9})), ErrorKind::Invalid);
    }

    #[test]
    fn saving_asks_before_it_overwrites() {
        let (demo, module) = Demo::start();
        let file = demo.dir.path().join("LIVE/user/client/0/Profiles/default/actionmaps.xml");
        call(&module, "load", names());
        call(&module, "bind", json!({"action": AFTERBURNER, "input": "kb1_f9"}));
        demo.running.store(true, Ordering::Relaxed);
        assert_eq!(call(&module, "save", json!({"channels": ["LIVE"]})), json!({"result": "gameRunning"}));
        demo.running.store(false, Ordering::Relaxed);
        std::fs::write(&file, demo_with_comment()).unwrap();
        assert_eq!(call(&module, "save", json!({"channels": ["LIVE"]})), json!({"result": "changedOnDisk"}));
        let saved = call(&module, "save", json!({"channels": ["LIVE"], "overwrite": true}));
        assert_eq!(saved["result"], "saved");
        assert!(std::fs::read_to_string(&file).unwrap().contains("kb1_f9"));
        assert_eq!(call(&module, "status", Json::Null)["dirty"], false);

        // Back to what was there.
        let backups = call(&module, "backups", Json::Null);
        assert_eq!(backups.as_array().unwrap().len(), 1);
        let from = json!({"from": {"type": "backup", "id": backups[0]["id"]}});
        assert_eq!(call(&module, "preview", from.clone())["changes"].as_array().unwrap().len(), 1);
        assert_eq!(call(&module, "import", from)["dirty"], true);
        let outside = json!({"from": {"type": "backup", "id": "../actionmaps.xml"}});
        assert_eq!(refused(&module, "preview", outside), ErrorKind::Missing);
    }

    #[test]
    fn saving_reaches_the_installations_beside_it() {
        let (demo, module) = Demo::start();
        let dir = demo.dir.path();
        for channel in ["PTU/user", "HOTFIX/user", "cache/other"] {
            std::fs::create_dir_all(dir.join(channel)).unwrap();
        }
        call(&module, "load", names());
        assert_eq!(call(&module, "saveInfo", Json::Null)["channels"], json!(["LIVE", "HOTFIX", "PTU"]));
        for wrong in [json!([]), json!(["cache"]), json!(["LIVE", "../LIVE"])] {
            assert_eq!(refused(&module, "save", json!({"channels": wrong})), ErrorKind::Invalid);
        }
        call(&module, "bind", json!({"action": AFTERBURNER, "input": "kb1_f9"}));
        let profile = |channel: &str| dir.join(channel).join("user/client/0/Profiles/default/actionmaps.xml");

        // Only the other one: this one's changes are still to be saved.
        let saved = call(&module, "save", json!({"channels": ["PTU"]}));
        assert_eq!(saved, json!({"result": "saved", "written": [{"channel": "PTU", "file": null}], "failed": []}));
        assert!(std::fs::read_to_string(profile("PTU")).unwrap().contains("kb1_f9"));
        assert_eq!(call(&module, "status", Json::Null)["dirty"], true);

        // One that can't be written doesn't keep the others from it.
        std::fs::remove_dir(dir.join("HOTFIX/user")).unwrap();
        std::fs::write(dir.join("HOTFIX/Data.p4k"), "").unwrap();
        std::fs::write(dir.join("HOTFIX/user"), "a file").unwrap();
        let saved = call(&module, "save", json!({"channels": ["PTU", "HOTFIX", "LIVE"]}));
        let channels = |list: &str| -> Vec<String> {
            saved[list].as_array().unwrap().iter().map(|w| w["channel"].as_str().unwrap().to_owned()).collect()
        };
        assert_eq!(
            (channels("written"), channels("failed")),
            (vec!["LIVE".into(), "PTU".into()], vec!["HOTFIX".into()])
        );
        assert!(
            saved["written"]
                .as_array()
                .unwrap()
                .iter()
                .all(|w| w["file"].as_str().unwrap().contains("sctoolbox_backup"))
        );
        assert_eq!(call(&module, "status", Json::Null)["dirty"], false);

        let layout = json!({"name": "mine", "channels": ["LIVE", "PTU"]});
        assert_eq!(call(&module, "export", layout.clone())["written"].as_array().unwrap().len(), 2);
        assert_eq!(call(&module, "export", layout)["files"].as_array().unwrap().len(), 2);
    }

    fn demo_with_comment() -> String {
        demo("actionmaps.xml") + "<!-- the game was here -->"
    }

    #[test]
    fn a_layout_goes_into_the_games_folder_only() {
        let (demo, module) = Demo::start();
        call(&module, "load", names());
        let export = |args: Json| call(&module, "export", args)["result"].clone();
        assert_eq!(export(json!({"name": "mine_1", "channels": ["LIVE"]})), "saved");
        assert_eq!(export(json!({"name": "mine_1", "channels": ["LIVE"]})), "exists");
        assert_eq!(export(json!({"name": "mine_1", "channels": ["LIVE"], "overwrite": true})), "saved");
        for name in ["", "../mine", "a/b", "C:mine", "a.b"] {
            assert_eq!(
                refused(&module, "export", json!({"name": name, "channels": ["LIVE"]})),
                ErrorKind::Invalid,
                "{name}"
            );
        }
        let layout = demo.dir.path().join("LIVE/user/client/0/Controls/Mappings/mine_1.xml");
        let text = std::fs::read_to_string(layout).unwrap();
        call(&module, "resetAll", Json::Null);
        let from = json!({"from": {"type": "text", "text": text}});
        assert_eq!(call(&module, "preview", from.clone())["changes"].as_array().unwrap().len(), 7);
        assert_eq!(call(&module, "import", from)["dirty"], false);
        let broken = json!({"from": {"type": "text", "text": "no xml"}});
        assert_eq!(refused(&module, "import", broken), ErrorKind::Invalid);
    }

    #[test]
    fn pages_edit_copies_of_their_own() {
        let (_demo, module) = Demo::start();
        call(&module, "load", names());
        module.run("load", &names(), 2, &|| {}, &write_all).unwrap();
        call(&module, "resetAll", Json::Null);
        assert_eq!(module.run("status", &Json::Null, 2, &|| {}, &write_all).unwrap()["modified"], 7);
        module.close(PAGE);
        assert_eq!(refused(&module, "status", Json::Null), ErrorKind::Invalid);
    }

    #[test]
    fn recording_needs_the_user() {
        let (demo, _) = Demo::start();
        let input = Input::new(demo);
        let keyboard = json!({"devices": ["keyboard"], "timeout": 1});
        for (focused, pressed) in [(false, true), (true, false)] {
            assert_eq!(input.capture(&keyboard, PAGE, focused, pressed).unwrap_err().kind, ErrorKind::Denied);
        }
        assert_eq!(input.capture(&keyboard, PAGE, true, true).unwrap(), json!({"type": "timeout"}));
        let (sticks, deaf) = (json!({"devices": ["joystick"]}), Input::new(Arc::new(NoSticks)));
        assert_eq!(deaf.capture(&sticks, PAGE, true, true).unwrap_err().kind, ErrorKind::Unavailable);
        assert!(!deaf.wants_input(PAGE));
        assert!(!input.wants_input(PAGE));
        assert_eq!(input.capture(&json!({"devices": []}), PAGE, true, true).unwrap_err().kind, ErrorKind::Invalid);
    }

    #[test]
    fn listening_stays_within_the_manifest() {
        let (demo, _) = Demo::start();
        let (input, deaf) = (Input::new(demo), Input::new(Arc::new(NoSticks)));
        let listen = |input: &Input, devices: Json, granted: Json| {
            input.listen(&json!({"devices": devices}), &[json!({"devices": granted})], PAGE, Box::new(|_, _| {}))
        };
        let kind = |refused: Result<_, HostError>| refused.err().unwrap().kind;
        assert_eq!(kind(listen(&input, json!(["keyboard", "joystick"]), json!(["joystick"]))), ErrorKind::Denied);
        assert_eq!(kind(listen(&input, json!([]), json!(["joystick"]))), ErrorKind::Invalid);
        assert_eq!(kind(listen(&input, json!(["wheel"]), json!(["wheel"]))), ErrorKind::Invalid);
        assert_eq!(kind(listen(&deaf, json!(["gamepad"]), json!(["gamepad"]))), ErrorKind::Unavailable);
        assert!(!input.observes_input(PAGE));
        let running = listen(&input, json!(["keyboard"]), json!(["keyboard", "mouse"])).unwrap();
        assert!(input.observes_input(PAGE) && !input.wants_input(PAGE));
        drop(running);
        assert!(!input.observes_input(PAGE));
    }

    #[test]
    fn a_manifest_says_which_devices() {
        let input = Input::new(Arc::new(NoSticks));
        let capabilities = input.capabilities();
        let listen = capabilities.iter().find(|c| c.name == "input.listen").unwrap();
        assert_eq!((listen.risk)(&Json::Null), Risk::High);
        assert!((listen.describe)(&json!({"devices": ["mouse", "gamepad"]})).is_ok());
        for wrong in [json!({}), json!({"devices": ["wheel"]}), json!({"devices": ["mouse"], "always": true})] {
            assert!((listen.describe)(&wrong).is_err(), "{wrong}");
        }
    }

    /// A computer whose sticks can't be read.
    struct NoSticks;

    impl Hardware for NoSticks {
        fn connected(&self) -> anyhow::Result<Vec<ConnectedDevice>> {
            Ok(Vec::new())
        }
        fn listen(&self, _: Listener) -> anyhow::Result<Capture> {
            anyhow::bail!("no sticks here")
        }
        fn game_is_running(&self) -> bool {
            false
        }
    }
}
