//! Quick input's switch in the input method's dialog, and its own dialogs.

use super::quick;
use crate::state::{Main, Page};
use rune::{El, Tx, col, row};
use rune_kit::{Callout, IconButtonVariant, Kit, Switch};
use sctoolbox_core::settings::{Chat, QuickInput};
use sctoolbox_ui::i18n::t;
use sctoolbox_ui::icons;
use sctoolbox_ui::theme::{self, BODY};
use sctoolbox_ui::widgets::{self, Action, Dialog, body, close_action, icon_button, line, note};

/// The name, the switch, and once it is on the way to its settings.
pub fn switch(app: &Main, k: &Kit) -> El {
    let quick = &app.input_method.quick;
    let on = app.config.as_ref().is_some_and(|config| config.input_method.quick.enabled);
    let label = t::quick_input::switch();
    let switch = Switch::new(on).label(label).hide_label().disabled(quick.busy).on_toggle(move |app: &mut Main| {
        if on { app.switch_quick_input(false) } else { app.input_method.quick.dialog = Some(quick::Dialog::Question) }
    });
    let settings = on.then(|| {
        let open = |app: &mut Main, _: &mut Tx| app.input_method.quick.dialog = Some(quick::Dialog::Settings);
        let name = t::quick_input::settings();
        let button = icon_button(k, "quick-settings", &icons::SETTINGS, name, IconButtonVariant::Ghost, open);
        let wrong = quick.problem.is_some() || quick.elevated;
        if wrong { button.color(theme::bad()) } else { button }
    });
    row()
        .key("quick")
        .gap(6.0)
        .center_y()
        .child(line(label, BODY, theme::ink()).key("label"))
        .child(switch.build(k).key("switch"))
        .children(settings)
}

pub fn dialog(app: &Main, page: &mut Page) {
    let dialog = match app.input_method.quick.dialog {
        None => return,
        Some(quick::Dialog::Question) => question(page.k),
        Some(quick::Dialog::Settings) => settings(app, page),
    };
    page.layer.push(dialog.build(page.window, Main::close_quick_dialog));
}

fn question(k: &Kit) -> Dialog {
    let yes = Action::new("enable", t::common::ok(), |app: &mut Main, _| app.switch_quick_input(true));
    let no = Action::new("cancel", t::common::cancel(), |app: &mut Main, _| app.close_quick_dialog());
    Dialog::new("quick-question", t::quick_input::question(), 492.0)
        .child(body(t::quick_input::question_about()))
        .action(yes.primary().build(k))
        .action(no.build(k))
}

fn settings(app: &Main, page: &mut Page) -> Dialog {
    let k = page.k;
    let quick = &app.input_method.quick;
    let config = app.config.as_ref().map(|config| config.input_method.quick.clone()).unwrap_or_default();
    let name = app.quick_hotkey().name();
    let problem = quick.problem.clone().or_else(|| quick.elevated.then(|| t::quick_input::elevated().into()));
    let problem = problem
        .map(|problem| widgets::card("problem").w_full().mt(12.0).child(Callout::danger().title(problem).build(k)));
    let usage = Callout::info().title(t::quick_input::usage(&name)).build(k);

    let keys = if quick.capturing { t::quick_input::press_keys().to_owned() } else { name };
    let keys = Action::new("hotkey", keys, |app: &mut Main, _| app.capture_hotkey()).disabled(!quick.is_on());
    let rules = note(t::quick_input::hotkey_rules());
    let rules = if quick.capturing && quick.rejected { rules.color(theme::bad()) } else { rules };
    let flip = |on: bool, label: &'static str, flip: fn(&mut QuickInput)| {
        let switch = Switch::new(on).label(label).hide_label();
        switch.on_toggle(move |app: &mut Main| app.change_quick_input(flip)).build(k)
    };
    let game_only = flip(config.game_only, t::quick_input::game_only(), |quick| quick.game_only ^= true);
    let send = flip(config.send, t::quick_input::send(), |quick| quick.send ^= true);
    let (current, choices) = chats(config.chat, config.send);
    let chat = widgets::select(
        k,
        &mut page.layer,
        &app.menus,
        |app: &mut Main| &mut app.menus,
        "quick-chat",
        t::quick_input::chat(),
        id(current),
        choices.into_iter().map(|(chat, text)| (id(chat).to_owned(), text.to_owned())),
        Some(330.0),
        move |app: &mut Main, chosen, _| {
            let chosen = [Chat::Open, Chat::KeepOpen, Chat::Close].into_iter().find(|chat| id(*chat) == chosen);
            if let Some(chosen) = chosen.filter(|chosen| *chosen != current) {
                app.change_quick_input(|quick| quick.chat = chosen);
            }
        },
    );
    let reset = Action::new("reset", t::quick_input::reset_position(), |app: &mut Main, _| {
        app.change_quick_input(|quick| quick.position = None);
    });
    let about = |text| Some(note(text));
    Dialog::new("quick-settings-dialog", t::quick_input::title(), 640.0)
        .child(note(t::quick_input::about()).key("about"))
        .children(problem)
        .child(row().key("usage").w_full().mt(12.0).mb(10.0).child(usage.w_full()))
        .child(item("hotkey-item", t::quick_input::hotkey(), Some(rules), keys.build(k)))
        .child(item("game-item", t::quick_input::game_only(), about(t::quick_input::game_only_about()), game_only))
        .child(item("send-item", t::quick_input::send(), about(t::quick_input::send_about()), send))
        .child(item("chat-item", t::quick_input::chat(), about(t::quick_input::chat_about()), chat))
        .child(item("position-item", t::quick_input::position(), None, reset.build(k)))
        .action(close_action(k, |app: &mut Main, _| app.close_quick_dialog()))
}

fn item(key: &'static str, name: &'static str, about: Option<El>, control: El) -> El {
    let text = col().key("text").grow(1.0).min_w(0.0).flex_basis(0.0).gap(2.0);
    let text = text.child(body(name).key("name")).children(about.map(|about| about.key("about")));
    row().key(key).w_full().py(6.0).gap(16.0).center_y().child(text).child(control)
}

fn id(chat: Chat) -> &'static str {
    match chat {
        Chat::Open => "open",
        Chat::KeepOpen => "keep-open",
        Chat::Close => "close",
    }
}

/// The choice shown, and all there are. When nothing is sent, whether the chat
/// stays open afterwards makes no difference.
fn chats(chat: Chat, send: bool) -> (Chat, Vec<(Chat, &'static str)>) {
    let open = (Chat::Open, t::quick_input::chat_open());
    if send {
        let (keep, close) = (t::quick_input::chat_keep_open(), t::quick_input::chat_close());
        return (chat, vec![open, (Chat::KeepOpen, keep), (Chat::Close, close)]);
    }
    let chat = if chat == Chat::KeepOpen { Chat::Close } else { chat };
    (chat, vec![open, (Chat::Close, t::quick_input::chat_manual())])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_sending_there_are_two_ways() {
        for (chat, shown) in [(Chat::Open, Chat::Open), (Chat::KeepOpen, Chat::Close), (Chat::Close, Chat::Close)] {
            let (current, choices) = chats(chat, false);
            assert_eq!((current, choices.len()), (shown, 2));
            assert!(choices.iter().any(|(choice, _)| *choice == current));
            assert_eq!((chats(chat, true).0, chats(chat, true).1.len()), (chat, 3));
        }
    }
}
