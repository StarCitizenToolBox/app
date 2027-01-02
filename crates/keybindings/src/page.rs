//! The plugin's page on the real modules. The plugin lives in the plugins
//! repository, so these tests need its build:
//! `PLUGIN=<plugins>/dist/keybindings cargo test -p sctoolbox-keybindings -- --ignored page`.

use crate::Input;
use crate::capture::{Hardware, Motion};
use crate::demo::Demo;
use sctoolbox_plugins::InputEvent;
use sctoolbox_plugins::canvas::{Ink, Item};
use sctoolbox_plugins::testing::{FakeApp, Page};
use sctoolbox_plugins::tree::Node;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct Opened {
    demo: Arc<Demo>,
    app: Arc<FakeApp>,
    page: Page,
}

fn open(locale: &str) -> Opened {
    open_with(locale, None)
}

/// On the demo's sticks, or others.
fn open_with(locale: &str, hardware: Option<Arc<dyn Hardware>>) -> Opened {
    let folder = PathBuf::from(std::env::var("PLUGIN").expect("PLUGIN is the built plugin's folder"));
    let (demo, module) = Demo::start();
    let app = Arc::new(FakeApp { locale: locale.to_owned().into(), ..FakeApp::default() });
    let data = demo.dir.path().join("plugins");
    let input = Input::new(hardware.unwrap_or_else(|| demo.clone()));
    let page = Page::open(&folder, app.clone(), &data, |modules| modules.with(module).with(input)).unwrap();
    page.session.focus(true);
    Opened { demo, app, page }
}

/// What to look for in a picture of the plugin.
#[derive(Clone, Copy, Debug)]
enum Shape {
    /// A circle, by its leftmost point.
    Circle(f32, f32),
    /// Anything in this colour.
    Colour(u32),
}

impl Shape {
    fn is(self, item: &Item) -> bool {
        let (Item::Fill { paint, .. } | Item::Rect { paint, .. } | Item::Stroke { paint, .. }) = item else {
            return false;
        };
        match (self, item) {
            (Self::Colour(colour), _) => paint.ink == Ink::Color(colour),
            (Self::Circle(x, y), Item::Fill { contours, .. }) => {
                let starts = |[left, top]: [f32; 2]| (left - x).hypot(top - y) < 0.5;
                contours.iter().any(|contour| contour.points.first().is_some_and(|point| starts(*point)))
            }
            _ => false,
        }
    }
}

/// What holds the device's picture; the small ones beside it have their own size.
fn room(page: &Node) -> Option<&Node> {
    page.find(&|node| node.kind == "view" && node.handler("onLayout").is_some())
}

fn canvas(page: &Node) -> Option<&Node> {
    room(page)?.find(&|node| node.kind == "canvas")
}

impl Opened {
    fn sees(&self, text: &str) {
        self.page.wait_text(text).unwrap();
    }

    fn press(&self, label: &str) {
        self.page.press(label).unwrap();
    }

    /// Presses a button at the bottom of the topmost dialog; the page behind may
    /// have one of the same name.
    fn answer(&self, label: &str) {
        fn buttons<'a>(node: &'a Node, label: &str, out: &mut Vec<&'a Node>) {
            if node.kind == "actions" {
                out.extend(
                    node.children
                        .iter()
                        .map(|child| &**child)
                        .filter(|b| b.text("label") == label && !b.flag("disabled")),
                );
            }
            node.children.iter().for_each(|child| buttons(child, label, out));
        }
        let page = self.page.session.page().unwrap();
        let mut found = Vec::new();
        buttons(&page, label, &mut found);
        let button = found.last().unwrap_or_else(|| panic!("no {label:?} on\n{}", page.outline()));
        self.page.session.press(button.handler("onPress").unwrap(), Vec::new(), true);
    }

    /// Until no dialog is open.
    fn closes(&self) {
        self.page.wait(|page| page.find(&|node| node.kind == "dialog").is_none()).unwrap();
    }

    /// Gives a picture that just came onto the page the room it needs for its own
    /// size.
    fn lays_out(&self, device: &str) {
        let (width, height) = match &device[..2] {
            "kb" => (900.0, 592.08),
            "gp" => (850.0, 600.0),
            _ => (896.0, 660.0),
        };
        let page = self.page.wait(|page| room(page).is_some() && canvas(page).is_none());
        let page = page.unwrap_or_else(|error| panic!("{device}: {error}"));
        let heard = room(&page).unwrap().handler("onLayout").unwrap();
        self.page.session.happened(heard, json!({ "type": "resize", "width": width, "height": height }));
        self.page.wait(|page| canvas(page).is_some()).unwrap();
    }

    /// Until the picture has, or hasn't, this among its shapes.
    fn draws(&self, shape: Shape, there: bool) {
        let has = |page: &Node| {
            let picture = canvas(page).and_then(|canvas| self.page.session.picture(canvas.text("canvas")));
            picture.is_some_and(|picture| picture.items.iter().any(|item| shape.is(item)) == there)
        };
        self.page.wait(has).map_err(|_| format!("{shape:?} should be {there}")).unwrap();
    }

    fn chooses(&self, device: &str) {
        self.press(device);
        self.lays_out(device);
    }

    fn opens_devices(&self) {
        self.sees("Saved · 7 customised");
        self.press("Devices");
        self.sees("VID:PID 231D:0200");
        self.lays_out("js1");
    }

    /// Until the page hears the sticks, as it does soon after it shows them.
    fn hears(&self, hears: bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while self.demo.script.is_heard() != hears {
            assert!(Instant::now() < end, "listening should be {hears}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn input(&self, event: InputEvent) {
        self.page.session.input(&event, false);
    }

    fn no_errors(&self) {
        assert_eq!(self.page.session.log(), Vec::<String>::new());
    }

    fn written(&self, file: &str) -> String {
        std::fs::read_to_string(self.demo.dir.path().join(Path::new("LIVE/user/client/0")).join(file)).unwrap()
    }
}

#[test]
#[ignore = "needs the built plugin"]
fn page_shows_the_bindings() {
    let opened = open("zh-CN");
    opened.sees("45 个动作 · 语言");
    opened.sees("已保存 · 7 项自定义");
    opened.sees("加力燃烧");
    opened.sees("触发方式");
    opened.page.change("搜索", json!("js1_button3")).unwrap();
    opened.sees("搜索结果");
    opened.sees("太空制动");
    opened.no_errors();
}

#[test]
#[ignore = "needs the built plugin"]
fn page_in_every_language() {
    for (locale, word) in
        [("en", "45 actions"), ("zh-CN", "45 个动作"), ("zh-TW", "45 個動作"), ("ja", "45 個のアクション")]
    {
        let opened = open(locale);
        opened.sees(word);
        opened.no_errors();
    }
}

#[test]
#[ignore = "needs the built plugin"]
fn page_records_a_key_and_saves_it() {
    let opened = open("en");
    opened.sees("Saved · 7 customised");
    opened.press("Record");
    opened.sees("Record keyboard input");
    let end = Instant::now() + Duration::from_secs(10);
    while !opened.page.session.wants_input() {
        assert!(Instant::now() < end, "it never listened");
        std::thread::sleep(Duration::from_millis(5));
    }
    for (code, down) in [("AltLeft", true), ("F9", true), ("F9", false), ("AltLeft", false)] {
        opened.page.session.input(&InputEvent::Key { code: code.into(), down }, false);
    }
    opened.sees("kb1_lalt+f9");
    opened.press("Bind");
    opened.sees("8 customised · unsaved changes");

    opened.press("Save");
    opened.sees("Save keybindings");
    opened.page.change("Write the live profile (actionmaps.xml)", json!(null)).unwrap();
    opened.sees("The game is not running");
    opened.answer("Save");
    opened.sees("actionmaps.xml written");
    assert!(opened.written("Profiles/default/actionmaps.xml").contains("kb1_lalt+f9"));
    opened.press("Done");
    opened.sees("Saved · 8 customised");
    opened.no_errors();
}

#[test]
#[ignore = "needs the built plugin"]
fn page_exports_a_profile_and_copies_the_command() {
    let opened = open("en");
    opened.sees("Saved · 7 customised");
    opened.press("Save");
    opened.sees("Save keybindings");
    opened.page.change("Profile name", json!("my sticks")).unwrap();
    opened.sees("pp_RebindKeys my_sticks");
    opened.answer("Save");
    opened.sees("Exported to");
    opened.press("Copy");
    opened.page.wait(|_| opened.app.asked().iter().any(|what| what == "copy pp_RebindKeys my_sticks")).unwrap();
    assert!(opened.written("Controls/Mappings/my_sticks.xml").contains("<ActionMaps"));
    opened.no_errors();
}

#[test]
#[ignore = "needs the built plugin"]
fn page_draws_every_device() {
    let opened = open("en");
    opened.sees("Saved · 7 customised");
    opened.press("Devices");
    opened.sees("Other inputs (no spot on this diagram)");
    opened.sees("VID:PID 231D:0200");
    opened.lays_out("js1");
    for layer in ["combo", "all", "base"] {
        opened.page.change("Layer", json!(layer)).unwrap();
        for (device, word) in [("gp1", "Face buttons"), ("kb1", "PrtSc"), ("js2", "VID:PID 231D:0201")] {
            opened.chooses(device);
            opened.sees(word);
        }
    }
    opened.chooses("kb1");
    opened.sees("PrtSc");
    opened.press("keyboard-f9");
    opened.sees("Nothing uses this input yet.");
    opened.page.change("Search actions by name…", json!("加力")).unwrap();
    // The button beside what was found.
    opened.page.wait(|page| page.find(&|node| node.text("label") == "Bind").is_some()).unwrap();
    opened.press("Bind");
    opened.sees("Bound to 1 action");
    opened.press("Cancel");
    opened.closes();
    opened.page.change("View", json!("list")).unwrap();
    opened.press("Back");
    opened.sees("Saved · 7 customised");
    opened.no_errors();
}

#[test]
#[ignore = "needs the built plugin"]
fn page_resets_and_discards() {
    let opened = open("en");
    opened.sees("Saved · 7 customised");
    opened.page.change("Profile", json!("reset")).unwrap();
    opened.sees("All custom bindings will be removed");
    opened.press("Reset");
    opened.sees("0 customised · unsaved changes");
    opened.page.change("Profile", json!("discard")).unwrap();
    opened.sees("Discard all unsaved keybinding changes?");
    opened.press("Discard");
    opened.sees("Saved · 7 customised");
    opened.page.change("Profile", json!("backup")).unwrap();
    opened.sees("No backups yet.");
    opened.no_errors();
}

/// `litSpot` around button 3 and button 1, and an axis' marker with the stick
/// to the right.
const BUTTON_3: Shape = Shape::Circle(386.0, 206.0);
const BUTTON_1: Shape = Shape::Circle(336.0, 312.0);
const RIGHT: Shape = Shape::Circle(631.0, 590.0);

#[test]
#[ignore = "needs the built plugin"]
fn page_lights_up_what_is_pressed() {
    let opened = open("en");
    opened.opens_devices();
    opened.chooses("js2");
    opened.hears(true);
    let script = &opened.demo.script;
    script.stick("button3", Motion::Press);
    opened.draws(BUTTON_3, true);
    // Afterburner is on it: its card lights up too.
    script.stick("button1", Motion::Press);
    opened.draws(BUTTON_1, true);
    let lit = |page: &Node| {
        let card = page.find(&|n| n.text("key").starts_with("card-js2_button1"));
        card.is_some_and(|card| card.props["style"]["background"].to_string().contains("0.45"))
    };
    opened.page.wait(lit).unwrap();
    script.stick("button3", Motion::Release);
    opened.draws(BUTTON_3, false);
    opened.draws(BUTTON_1, true);
    script.stick("x", Motion::Turn { value: 1.0, far: true });
    opened.draws(RIGHT, true);

    // Unplugged while held.
    script.stick("", Motion::Gone);
    opened.draws(BUTTON_1, false);
    opened.draws(RIGHT, false);

    // Another window takes the keyboard while held.
    script.stick("button3", Motion::Press);
    opened.draws(BUTTON_3, true);
    opened.page.session.focus(false);
    opened.draws(BUTTON_3, false);
    opened.hears(false);
    script.stick("button1", Motion::Press);
    opened.page.session.focus(true);
    opened.hears(true);
    script.stick("button3", Motion::Press);
    opened.draws(BUTTON_3, true);
    opened.draws(BUTTON_1, false);

    // The other stick's picture stays dark.
    opened.chooses("js1");
    opened.sees("VID:PID 231D:0200");
    opened.hears(true);
    script.stick("button3", Motion::Press);
    std::thread::sleep(Duration::from_millis(200));
    opened.draws(BUTTON_3, false);

    opened.chooses("gp1");
    opened.sees("Face buttons");
    opened.hears(true);
    script.pad("a", Motion::Press);
    opened.draws(Shape::Circle(611.0, 222.0), true);
    script.pad("a", Motion::Release);
    opened.draws(Shape::Circle(611.0, 222.0), false);
    script.pad("thumblx", Motion::Turn { value: 1.0, far: true });
    opened.draws(Shape::Circle(183.0, 165.0), true);

    // Nothing is listened to on the page with the actions.
    opened.press("Back");
    opened.hears(false);
    opened.no_errors();
}

#[test]
#[ignore = "needs the built plugin"]
fn page_lights_up_keys_and_mouse() {
    const LIT: Shape = Shape::Colour(0x54ad_f7bf);
    let opened = open("en");
    opened.opens_devices();
    opened.chooses("kb1");
    opened.sees("PrtSc");
    opened.page.wait(|_| opened.page.session.observes_input()).unwrap();
    let key = |down| InputEvent::Key { code: "F9".into(), down };
    for (down, up) in [
        (key(true), Some(key(false))),
        (InputEvent::Mouse { button: 2, down: true }, Some(InputEvent::Mouse { button: 2, down: false })),
        (InputEvent::Wheel { lines: 1.0 }, None),
    ] {
        opened.input(down);
        opened.draws(LIT, true);
        if let Some(up) = up {
            opened.input(up);
        }
        opened.draws(LIT, false);
    }
    opened.input(key(true));
    opened.draws(LIT, true);
    opened.page.session.focus(false);
    opened.draws(LIT, false);
    opened.no_errors();
}

#[test]
#[ignore = "needs the built plugin"]
fn page_identifies_whatever_is_used() {
    let opened = open("en");
    opened.opens_devices();
    opened.chooses("kb1");
    opened.sees("PrtSc");
    let script = &opened.demo.script;
    let click = |down| InputEvent::Mouse { button: 0, down };
    let identify = || {
        opened.press("identify");
        opened.sees("the first device used is selected");
        opened.hears(true);
        // Not armed yet: the click that started it.
        opened.input(click(true));
        opened.input(click(false));
        std::thread::sleep(Duration::from_millis(600));
        opened.sees("the first device used is selected");
    };
    identify();
    script.stick("x", Motion::Turn { value: 0.1, far: false });
    std::thread::sleep(Duration::from_millis(60));
    script.stick("x", Motion::Turn { value: 0.9, far: true });
    opened.sees("VKB-Sim Gladiator NXT L · JS2 · X axis");
    opened.sees("JS2");

    identify();
    script.pad("b", Motion::Press);
    opened.sees("Xbox Controller 1 · ");
    opened.sees("Face buttons");

    identify();
    opened.input(click(true));
    std::thread::sleep(Duration::from_millis(100));
    opened.sees("the first device used is selected");
    opened.input(click(false));
    opened.sees("Mouse · ");
    opened.lays_out("kb1");
    opened.sees("PrtSc");

    identify();
    opened.press("identify");
    opened.page.wait(|page| !page.outline().contains("the first device used is selected")).unwrap();
    opened.hears(false);
    opened.no_errors();
}

/// The whole way: evdev, the stream, the host, the script, the picture.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs the built plugin and creates a virtual input device"]
fn page_follows_a_virtual_stick() {
    use crate::demo::{key, turn, virtual_stick};
    let mut stick = virtual_stick("SCToolBox test stick on a page");
    let opened = open_with("en", Some(Arc::new(crate::capture::System)));
    opened.opens_devices();
    let identify = || {
        opened.press("identify");
        opened.sees("the first device used is selected");
        std::thread::sleep(Duration::from_millis(900));
    };
    // Which also chooses it.
    identify();
    stick.emit(&[key(0x122, 1)]).unwrap();
    opened.sees("SCToolBox test stick on a page · JS");
    opened.lays_out("js3");
    std::thread::sleep(Duration::from_millis(500));
    stick.emit(&[key(0x122, 0)]).unwrap();
    stick.emit(&[key(0x120, 1)]).unwrap();
    opened.draws(BUTTON_1, true);
    stick.emit(&[key(0x120, 0)]).unwrap();
    opened.draws(BUTTON_1, false);
    stick.emit(&[turn(0, 1023)]).unwrap();
    opened.draws(RIGHT, true);

    stick.emit(&[key(0x122, 1)]).unwrap();
    opened.draws(BUTTON_3, true);
    opened.page.session.focus(false);
    opened.draws(BUTTON_3, false);
    stick.emit(&[key(0x122, 0)]).unwrap();
    opened.page.session.focus(true);
    std::thread::sleep(Duration::from_millis(500));

    stick.emit(&[key(0x122, 1)]).unwrap();
    opened.draws(BUTTON_3, true);
    drop(stick);
    opened.draws(BUTTON_3, false);
    opened.no_errors();
}
