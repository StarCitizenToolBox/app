//! A game to test on: the demo's profile, two sticks and a pad.

use crate::capture::{Capture, Hardware, Listener, Listening, Motion};
use crate::{App, Keybindings};
use sctoolbox_core::keybinding::{Aliases, ConnectedDevice, GameData, ProductId};
use sctoolbox_plugins::module::{ErrorKind, HostError};
use serde_json::{Value as Json, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Two sticks and a pad that do what the test says.
#[derive(Default)]
pub struct Script(Mutex<Vec<Arc<Listening>>>);

fn devices() -> [ConnectedDevice; 3] {
    let device = |id: &str, name: &str, product, is_xinput| ConnectedDevice {
        id: id.into(),
        name: name.into(),
        product: ProductId { vendor: 0x231D, product },
        is_xinput,
    };
    [
        device("dev-r", "VKB-Sim Gladiator NXT R", 0x0200, false),
        device("dev-l", "VKB-Sim Gladiator NXT L", 0x0201, false),
        device("xinput0", "Xbox Controller 1", 0, true),
    ]
}

impl Script {
    /// The left stick.
    pub fn stick(&self, input: &str, motion: Motion) {
        self.emit(1, input, motion);
    }

    pub fn pad(&self, input: &str, motion: Motion) {
        self.emit(2, input, motion);
    }

    fn emit(&self, device: usize, input: &str, motion: Motion) {
        self.0.lock().unwrap().iter().for_each(|listening| listening.emit(&devices()[device], input, motion));
    }

    pub fn was_asked(&self) -> bool {
        !self.0.lock().unwrap().is_empty()
    }

    /// Somebody listens now.
    pub fn is_heard(&self) -> bool {
        self.0.lock().unwrap().iter().any(|listening| listening.goes_on())
    }
}

impl Hardware for Script {
    fn connected(&self) -> anyhow::Result<Vec<ConnectedDevice>> {
        Ok(devices().into())
    }

    fn listen(&self, listener: Listener) -> anyhow::Result<Capture> {
        let (listening, capture) = Listening::start(listener);
        self.0.lock().unwrap().push(listening);
        Ok(capture)
    }

    fn game_is_running(&self) -> bool {
        false
    }
}

/// The demo's game in a folder of its own.
pub struct Demo {
    pub dir: tempfile::TempDir,
    aliases: Mutex<Aliases>,
    pub running: AtomicBool,
    /// What the player answers when asked for administrator rights, and the
    /// files that were written with them.
    pub allows: AtomicBool,
    pub with_rights: Mutex<Vec<(String, String)>>,
    pub script: Script,
}

impl Demo {
    pub fn start() -> (Arc<Self>, Keybindings) {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("LIVE/user/client/0/Profiles/default");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("actionmaps.xml"), demo("actionmaps.xml")).unwrap();
        let demo = Arc::new(Self {
            dir,
            aliases: Mutex::default(),
            running: AtomicBool::new(false),
            allows: AtomicBool::new(false),
            with_rights: Mutex::default(),
            script: Script::default(),
        });
        (demo.clone(), Keybindings::new(demo.clone(), demo))
    }
}

pub fn demo(file: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../demo/keybinding").join(file);
    std::fs::read_to_string(path).unwrap()
}

impl App for Demo {
    fn installation(&self) -> Option<PathBuf> {
        Some(self.dir.path().join("LIVE"))
    }
    fn cache(&self) -> PathBuf {
        self.dir.path().join("cache")
    }
    fn aliases(&self) -> Aliases {
        self.aliases.lock().unwrap().clone()
    }
    fn keep_aliases(&self, aliases: Aliases) {
        *self.aliases.lock().unwrap() = aliases;
    }
    fn write_with_rights(
        &self,
        _game: &Path,
        files: &[(String, String)],
        _refused: std::io::ErrorKind,
    ) -> Option<Result<(), HostError>> {
        if !self.allows.load(Ordering::Relaxed) {
            return Some(Err(HostError::new(ErrorKind::Cancelled, "no")));
        }
        self.with_rights.lock().unwrap().extend_from_slice(files);
        Some(Ok(()))
    }
    fn data(&self) -> Option<GameData> {
        let chinese = demo("global_chinese.ini");
        GameData::parse(&demo("defaultProfile.xml"), &demo("global_english.ini"), Some(&chinese)).ok()
    }
}

impl Hardware for Demo {
    fn connected(&self) -> anyhow::Result<Vec<ConnectedDevice>> {
        self.script.connected()
    }
    fn listen(&self, listener: Listener) -> anyhow::Result<Capture> {
        self.script.listen(listener)
    }
    fn game_is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }
}

/// What the page says in Chinese.
pub fn names() -> Json {
    json!({"names": {
        "leftMouse": "鼠标左键", "rightMouse": "鼠标右键", "middleMouse": "鼠标中键", "wheelUp": "滚轮上",
        "wheelDown": "滚轮下", "mouseButton": "鼠标按键 {number}", "mouseAxis": "鼠标 {axis} 轴",
        "button": "按钮 {number}", "hat": "帽键{number} {direction}", "slider": "滑块 {number}",
        "rotation": "{axis} 旋转", "axis": "{axis} 轴", "dpad": "十字键", "leftStick": "左摇杆",
        "rightStick": "右摇杆",
    }})
}

/// A stick for the whole system, made with uinput; unplugged when dropped. Three
/// buttons, 1, 3 and 18, and the axes X and Y, which rest at 512 of 1023.
#[cfg(target_os = "linux")]
pub fn virtual_stick(name: &str) -> evdev::uinput::VirtualDevice {
    use evdev::{AbsInfo, AbsoluteAxisCode, AttributeSet, BusType, InputId, KeyCode, UinputAbsSetup};
    let setup = |code| UinputAbsSetup::new(code, AbsInfo::new(512, 0, 1023, 0, 0, 0));
    let keys: AttributeSet<KeyCode> = [KeyCode(0x120), KeyCode(0x122), KeyCode(0x2C1)].into_iter().collect();
    let stick = evdev::uinput::VirtualDevice::builder()
        .unwrap()
        .name(name)
        .input_id(InputId::new(BusType::BUS_USB, 0x231D, 0x0200, 1))
        .with_keys(&keys)
        .unwrap()
        .with_absolute_axis(&setup(AbsoluteAxisCode::ABS_X))
        .unwrap()
        .with_absolute_axis(&setup(AbsoluteAxisCode::ABS_Y))
        .unwrap()
        .build()
        .unwrap();
    // udev needs a moment to hand it to this user.
    std::thread::sleep(std::time::Duration::from_millis(700));
    stick
}

#[cfg(target_os = "linux")]
pub fn key(code: u16, value: i32) -> evdev::InputEvent {
    evdev::InputEvent::new(evdev::EventType::KEY.0, code, value)
}

#[cfg(target_os = "linux")]
pub fn turn(axis: u16, value: i32) -> evdev::InputEvent {
    evdev::InputEvent::new(evdev::EventType::ABSOLUTE.0, axis, value)
}
