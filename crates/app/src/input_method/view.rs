//! What the dialog looks like.

use super::translation::Ask;
use super::{Step, quick_view};
use crate::home::open_link;
use crate::localization::{title, waiting};
use crate::state::{Main, Page};
use rune::{El, TextEdit, Tx, col, el, icon, row};
use rune_kit::headless::ShortcutRecorder;
use rune_kit::{Callout, IconButtonVariant, Keybind, Kit, Switch, TextArea, TextAreaMetrics};
use sctoolbox_ui::i18n::t;
use sctoolbox_ui::icons;
use sctoolbox_ui::theme::{self, BODY, SUBTITLE};
use sctoolbox_ui::widgets::{Action, Dialog, body, busy, field_frame, icon_button, line, note, row_card, styled};
use std::sync::OnceLock;

/// The field the player writes in.
pub const TYPED: &str = "input-method-typed";
const ONLINE: &str = "https://ime.citizenwiki.cn/";

pub fn dialog(app: &Main, page: &mut Page) {
    let shown = &app.input_method;
    let dialog = match shown.step {
        Step::Closed => return,
        Step::Missing => ask_to_install(page.k),
        Step::Looking | Step::Ready => {
            let dialog = Dialog::with_title("input-method", head(app, page), page.window.0 * 0.8);
            if shown.step == Step::Looking {
                dialog.child(waiting(page.k, ""))
            } else {
                content(app, page.k).into_iter().fold(dialog, Dialog::child)
            }
        }
    };
    page.layer.push(dialog.build(page.window, Main::close_input_method));
    if let Some(ask) = &shown.translation.ask {
        page.layer.push(ask_about_model(ask, page.k).build(page.window, close_question));
    }
    quick_view::dialog(app, page);
}

fn close_question(app: &mut Main) {
    app.input_method.translation.ask = None;
}

fn ask_about_model(ask: &Ask, k: &Kit) -> Dialog {
    let (title, text) = match ask {
        Ask::Download => (t::input_method::translate_question(), t::input_method::translate_about().to_owned()),
        Ask::Delete(error) => (t::input_method::translate_broken(), t::input_method::translate_delete(error)),
        Ask::Again(error) => (t::input_method::translate_broken(), t::input_method::translate_again(error)),
    };
    let deletes = matches!(ask, Ask::Delete(_));
    let yes =
        Action::new(
            "model-yes",
            t::common::ok(),
            move |app: &mut Main, _| {
                if deletes { app.delete_model() } else { app.download_model() }
            },
        );
    let no = Action::new("model-no", t::common::cancel(), |app: &mut Main, _| close_question(app));
    let dialog = Dialog::new("model-question", title, 492.0).child(body(text));
    dialog.action(yes.primary().build(k)).action(no.build(k))
}

fn ask_to_install(k: &Kit) -> Dialog {
    let install = Action::new("install", t::common::ok(), |app: &mut Main, _| app.install_input_method());
    let cancel = Action::new("cancel", t::common::cancel(), |app: &mut Main, _| app.close_input_method());
    Dialog::new("input-method-missing", t::input_method::install_question(), 492.0)
        .child(body(t::input_method::install_about()))
        .action(install.primary().build(k))
        .action(cancel.build(k))
}

fn head(app: &Main, page: &Page) -> El {
    let auto_copy = app.config.as_ref().is_some_and(|config| config.input_method.auto_copy);
    let label = t::input_method::auto_copy();
    let switch = Switch::new(auto_copy).label(label).hide_label().on_toggle(|app: &mut Main| {
        app.change_config(|config| config.input_method.auto_copy ^= true);
    });
    let copy = icon_button(
        page.k,
        "copy",
        &icons::COPY,
        t::input_method::copy(),
        IconButtonVariant::Contrast,
        |app: &mut Main, tx: &mut Tx| app.input_method.copy(tx),
    );
    title(t::input_method::title(), |app, _| app.close_input_method())
        .child(el().key("space").grow(1.0))
        .child(line(label, BODY, theme::ink()).key("auto-copy-label").mr(8.0))
        .child(switch.build(page.k).key("auto-copy"))
        .child(copy.ml(12.0))
}

fn content(app: &Main, k: &Kit) -> Vec<El> {
    let shown = &app.input_method;
    let usage = Callout::info().title(t::input_method::usage()).description(t::input_method::usage_about());
    let online = el()
        .key("online")
        .padding(3.0)
        .radius(theme::RADIUS)
        .role("link")
        .label(t::input_method::online())
        .focusable(true)
        .hover_fill(theme::white(0.06))
        .on_press(|_: &mut Main, tx: &mut Tx| open_link(tx, ONLINE))
        .child(styled(t::input_method::online(), theme::SMALL, theme::accent()));
    let hint = t::input_method::type_here();
    // The model is no good at lines in both languages.
    let hint = if app.translates() { t::input_method::translate_hint(hint) } else { hint.to_owned() };
    let typed = field(&shown.typed, &hint, |app| &mut app.input_method.typed)
        .on_change(|app: &mut Main, _| app.typed())
        // In the dialog Enter is a new line, as in v3.
        .return_inserts_newline(!shown.from_game)
        .on_submit(|app: &mut Main, tx| {
            if app.input_method.from_game {
                app.back_to_game(tx);
            }
        })
        .autofocus();
    let encoded = field(&shown.encoded, t::input_method::result_here(), |app| &mut app.input_method.encoded)
        .return_inserts_newline(true);
    let lost = (!shown.unsupported.is_empty()).then(|| {
        let characters = shown.unsupported.join(" ");
        styled(t::input_method::unsupported(&characters), theme::SMALL, theme::caution()).key("unsupported")
    });
    let between = col().key("between").w_full().h(56.0).center().gap(4.0);
    let arrow = match shown.translation.working {
        true => busy(k, 24.0).key("working"),
        false => el().key("arrow").size(24.0, 24.0).center().child(icon(&icons::DOWN, 16.0).color(theme::ink())),
    };
    let hotkey = (!shown.quick.is_offered()).then(|| hotkey(app, k).mt(24.0));
    let parts = [
        el().key("usage").w_full().child(usage.build(k)),
        row().key("online-row").w_full().justify_end().my(12.0).child(online),
        typed.build(fields()).key(TYPED).w_full(),
        between.child(arrow).children(lost),
        encoded.build(fields()).key("input-method-encoded").w_full(),
        switches(app, k).mt(24.0),
    ];
    let disclaimer = row().key("disclaimer").w_full().mt(24.0).child(note(t::input_method::disclaimer()).grow(1.0));
    parts.into_iter().chain(hotkey).chain([disclaimer]).collect()
}

/// What else it can do, and what came of it.
fn switches(app: &Main, k: &Kit) -> El {
    let shown = &app.input_method;
    let label = t::input_method::translate();
    let switch = Switch::new(app.translates()).label(label).hide_label();
    let switch = switch.on_toggle(|app: &mut Main| app.switch_translation()).build(k);
    let translate = row()
        .key("translate")
        .gap(6.0)
        .center_y()
        .child(line(label, BODY, theme::ink()).key("label"))
        .child(switch.key("translate-switch"));
    let message = shown.translation.message.clone().map(|message| note(message).color(theme::caution()).key("message"));
    row()
        .key("switches")
        .w_full()
        .gap(24.0)
        .center_y()
        .child(col().key("room").grow(1.0).min_w(0.0).flex_basis(0.0).children(message))
        .children(shown.quick.is_offered().then(|| quick_view::switch(app, k)))
        .child(translate)
}

fn field(edit: &TextEdit, hint: &str, find: fn(&mut Main) -> &mut TextEdit) -> TextArea {
    TextArea::new(edit)
        .label(hint)
        .placeholder(hint)
        .rows(5)
        .max_height(135.0)
        .width(None)
        .spellcheck(false)
        .on_edit(find)
}

/// The kit with larger text in its fields.
fn fields() -> &'static Kit {
    static FIELDS: OnceLock<Kit> = OnceLock::new();
    FIELDS.get_or_init(|| {
        let mut kit = theme::kit().clone();
        kit.metrics.text_area = Some(TextAreaMetrics { style: SUBTITLE, padding: 10.0 });
        kit
    })
}

/// The switch for the hotkey, which one it is, and what came of it.
fn hotkey(app: &Main, k: &Kit) -> El {
    let hotkey = &app.input_method.hotkey;
    let on = app.config.as_ref().is_some_and(|config| config.input_method.hotkey_enabled);
    let name = t::input_method::hotkey();
    let recording = hotkey.recorder.is_recording();
    // Called as the text beside it calls it.
    let name_key = |key: String| if key == "Return" { "Enter".to_owned() } else { key };
    let keys: Vec<String> = hotkey.recorder.keycaps().into_iter().map(name_key).collect();
    let shown = if keys.is_empty() {
        line(t::input_method::hotkey_press(), BODY, theme::muted())
    } else {
        Keybind::new(&keys).build(k)
    };
    let frame = field_frame("keys").h(32.0).w(250.0).justify_center().child(shown);
    let frame = if recording { frame.border(1.0, theme::accent()) } else { frame.hover_fill(theme::white(0.09)) };
    let recorder = ShortcutRecorder::new("hotkey", &hotkey.recorder, frame, |app: &mut Main| {
        &mut app.input_method.hotkey.recorder
    });
    let recorder = recorder
        .label(name)
        .placeholders("", t::input_method::hotkey_press())
        .recording_description(t::input_method::hotkey_rules())
        .disabled(hotkey.asking)
        .on_change(|app: &mut Main, shortcut, _| app.choose_hotkey(shortcut));
    let switch = Switch::new(on).label(name).hide_label().disabled(hotkey.asking);
    let switch = switch.on_toggle(|app: &mut Main| app.switch_hotkey()).build(k);
    let about = if hotkey.recorder.rejection().is_some() {
        note(t::input_method::hotkey_rules()).color(theme::caution())
    } else if recording {
        note(t::input_method::hotkey_rules())
    } else if hotkey.asking {
        note(t::input_method::hotkey_asking())
    } else if let Some(problem) = &hotkey.problem {
        note(problem.clone()).color(theme::caution())
    } else {
        note(t::input_method::hotkey_about())
    };
    let text = col().key("text").grow(1.0).min_w(0.0).gap(3.0);
    row_card("hotkey-row")
        .w_full()
        .px(12.0)
        .py(10.0)
        .gap(16.0)
        .child(icon(&icons::KEYBOARD_CLASSIC, 20.0).color(theme::ink()))
        .child(text.child(body(name).key("name")).child(about.key("about")))
        .child(recorder.build())
        .child(switch.key("hotkey-switch"))
}
