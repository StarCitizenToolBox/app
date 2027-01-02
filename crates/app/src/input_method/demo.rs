//! Made-up content for the pictures.

use super::Step;
use super::quick::Dialog;
use super::translation::{Ask, with_english};
use crate::state::{Main, Tab};
use rune::{Shortcut, TextEdit};
use rune_kit::headless::ShortcutRecorderState;
use sctoolbox_ui::i18n::t;

/// Codes as in the real table, for some characters.
const CODES: [(&str, &str); 9] = [
    ("你", "IH"),
    ("好", "E8"),
    ("，", "1P8"),
    ("！", "1PA"),
    ("一", "A"),
    ("起", "B1"),
    ("去", "C2"),
    ("采", "D3"),
    ("矿", "E4"),
];

fn open(app: &mut Main, step: Step, text: &str) {
    app.tab = Tab::Home;
    let page = &mut app.input_method;
    page.step = step;
    page.codes = CODES.map(|(c, code)| (c.to_owned(), code.to_owned())).into();
    page.typed = TextEdit::new(text);
    page.encode();
    page.hotkey.recorder = ShortcutRecorderState::new("ctrl+alt+enter".parse::<Shortcut>().ok());
}

pub fn empty(app: &mut Main) {
    open(app, Step::Ready, "");
}

pub fn text(app: &mut Main) {
    open(app, Step::Ready, "你好，一起去采矿！ @Hurston 😀");
    app.config.get_or_insert_default().input_method.auto_copy = true;
}

pub fn translated(app: &mut Main) {
    open(app, Step::Ready, "你好，一起去采矿！");
    let page = &mut app.input_method;
    let both = with_english(&page.encoded.text, "Hello, let's go mining together!");
    page.encoded.replace_text(both);
    app.config.get_or_insert_default().input_method.translate = true;
}

pub fn translating(app: &mut Main) {
    open(app, Step::Ready, "你好，一起去采矿！");
    app.input_method.translation.working = true;
    app.config.get_or_insert_default().input_method.translate = true;
}

pub fn model(app: &mut Main) {
    open(app, Step::Ready, "");
    app.input_method.translation.ask = Some(Ask::Download);
}

pub fn model_broken(app: &mut Main) {
    translated(app);
    app.input_method.translation.ask =
        Some(Ask::Delete("loading decoder_model_q4f16.onnx: Protobuf parsing failed".into()));
}

/// As on Windows.
pub fn quick(app: &mut Main) {
    translated(app);
    app.input_method.quick.shown = true;
    app.config.get_or_insert_default().input_method.quick.enabled = true;
}

pub fn quick_question(app: &mut Main) {
    empty(app);
    app.input_method.quick.shown = true;
    app.input_method.quick.dialog = Some(Dialog::Question);
}

pub fn quick_settings(app: &mut Main) {
    quick(app);
    app.input_method.quick.pretend_on();
    app.input_method.quick.dialog = Some(Dialog::Settings);
}

/// Waiting for keys, after some that are none, with a game out of reach.
pub fn quick_capture(app: &mut Main) {
    quick_settings(app);
    let quick = &mut app.input_method.quick;
    (quick.capturing, quick.rejected, quick.elevated) = (true, true, true);
    app.config.get_or_insert_default().input_method.quick.send = false;
}

pub fn looking(app: &mut Main) {
    open(app, Step::Looking, "");
}

pub fn missing(app: &mut Main) {
    open(app, Step::Missing, "");
}

pub fn hotkey_refused(app: &mut Main) {
    open(app, Step::Ready, "");
    app.config.get_or_insert_default().input_method.hotkey_enabled = true;
    app.input_method.hotkey.problem = Some(t::input_method::hotkey_taken().into());
}
