//! The dialog's looks: tools, what is installed, the versions there are, and
//! the smaller dialogs over it.

use super::{Localization, Offer, Source, order};
use crate::home::open_link;
use crate::state::{Main, Page};
use rune::{Color, El, Icon, ScrollSpec, Tx, col, el, icon, row};
use rune_kit::{Kit, Switch};
use sctoolbox_core::localization::{Installed, Language, Status, Version};
use sctoolbox_ui::i18n::t;
use sctoolbox_ui::theme::{self, BODY, DIALOG_TITLE, HEADING};
use sctoolbox_ui::widgets::{
    self, Action, Dialog, back_button, card, line, press_card, row_card, section, styled, wide_button,
};
use sctoolbox_ui::{icons, motion};

const FEEDBACK: &str = "https://support.citizenwiki.cn/all";
const SMALL_TEXT: rune::TextStyle = theme::style(13.0, 19.0);

/// Puts the dialog on `page.layer` while it is open.
pub fn dialog(app: &Main, page: &mut Page) {
    let shown = &app.localization;
    if !shown.open || shown.advanced.is_some() {
        return;
    }
    let head = head(app, page);
    let warnings = [shown.problem.clone().map(|problem| warning(problem).key("problem")), untranslated(shown)];
    let parts =
        warnings.into_iter().flatten().chain([tools(shown, page), game(shown, page.k)]).enumerate().map(|(i, part)| {
            // The first one keeps some distance from the title.
            let above = if i == 0 { 10.0 } else { 0.0 };
            el().key(format!("part{i}")).w_full().pt(above).px(11.0).child(part)
        });
    let dialog = Dialog::with_title("localization", head, page.window.0 * 0.7 - 34.0).height(page.window.1);
    let dialog = parts.fold(dialog, Dialog::child);
    page.layer.push(dialog.build(page.window, Main::close_localization));
    questions(app, page);
}

/// The smaller dialogs over it, and over the page of the texts by class.
pub fn questions(app: &Main, page: &mut Page) {
    let shown = &app.localization;
    if let Some(version) = &shown.chosen {
        install_options(app, page, version);
    }
    if shown.custom.is_some() {
        custom_file(app, page);
    }
    if shown.overridden {
        ask_about_override(page);
    }
    order::dialog(app, page);
}

/// A dialog's title with a way back.
pub fn title(text: &str, back: impl Fn(&mut Main, &mut Tx) + 'static) -> El {
    let back = back_button(back);
    row().ml(-1.0).gap(10.0).center_y().child(back).child(line(text, DIALOG_TITLE, theme::ink()).key("text"))
}

fn head(app: &Main, page: &mut Page) -> El {
    let shown = &app.localization;
    let busy = shown.working.is_some();
    let back = back_button(|app: &mut Main, _| app.close_localization());
    let languages = Language::ALL.map(|language| (language.id().to_owned(), language.name().to_owned()));
    let language = widgets::select(
        page.k,
        &mut page.layer,
        &app.menus,
        |app: &mut Main| &mut app.menus,
        "localization-language",
        t::common::language(),
        shown.language.id(),
        languages,
        Some(0.0),
        |app: &mut Main, id, _| {
            if let Some(language) = Language::from_id(id).filter(|_| app.localization.working.is_none()) {
                app.choose_language(language);
            }
        },
    );
    let refresh = wide_button(
        "refresh",
        &icons::REFRESH,
        14.0,
        (48.0, 40.0),
        t::common::refresh(),
        |app: &mut Main, _: &mut Tx| {
            if app.localization.working.is_none() {
                app.localization.problem = None;
                app.load_localization();
            }
        },
    );
    row()
        .gap(12.0)
        .center_y()
        .child(back.mr(-2.0))
        .child(line(t::localization::title(), DIALOG_TITLE, theme::ink()).key("text"))
        .child(line(app.install.clone(), theme::bold(13.0, 19.0), theme::ink()).key("path").ml(12.0).grow(1.0))
        .child(line(t::localization::language_label(), theme::bold(16.0, 23.0), theme::ink()).key("label"))
        .child(el().key("language").opacity(if busy { 0.5 } else { 1.0 }).child(language))
        .child(refresh.opacity(if busy { 0.5 } else { 1.0 }))
}

fn warning(text: impl Into<String>) -> El {
    row()
        .w_full()
        .mb(12.0)
        .px(14.0)
        .py(12.0)
        .gap(12.0)
        .radius(theme::RADIUS)
        .fill(Color::srgb(0x9B_0707))
        .child(icon(&icons::WARNING, 16.0).color(theme::ink()).my(2.0))
        .child(styled(text, BODY, theme::ink()).key("text").grow(1.0))
}

/// The game is set to a language it has only its own texts for.
fn untranslated(shown: &Localization) -> Option<El> {
    let status = shown.status.as_ref()?;
    (status.enabled && status.installed == Installed::BuiltIn)
        .then(|| warning(t::localization::built_in_hint()).key("untranslated"))
}

fn tools(shown: &Localization, page: &Page) -> El {
    let busy = shown.working.is_some();
    let tool = |key: &'static str, glyph: &'static Icon, name: &'static str, press: Option<fn(&mut Main, &mut Tx)>| {
        let tile = match press.filter(|_| !busy) {
            Some(press) => press_card(row_card(key), name, press),
            None => row_card(key).role("button").label(name).disabled(true).opacity(0.5),
        };
        let width = (page.window.0 * 0.7 - 34.0 - 2.0 * (31.0 + 24.0 + 12.0)) / 3.0;
        let tile = tile
            .grow(1.0)
            .flex_basis(0.0)
            .min_w(0.0)
            .h(46.0)
            .px(12.0)
            .gap(12.0)
            .child(icon(glyph, 24.0).color(theme::ink()))
            .child(line(name, BODY, theme::ink()).key("name").grow(1.0))
            .child(widgets::chevron());
        if busy { tile } else { motion::lean(tile, key, (width, 46.0), theme::CARD_RADIUS) }
    };
    let tiles = [
        tool("launcher", &icons::C_PLUS_PLUS, t::localization::launcher(), Some(|app, _| app.open_launcher())),
        tool("advanced", &icons::QUEUE_ADVANCED, t::localization::by_class(), Some(|app, _| app.open_classes(None))),
        tool(
            "custom",
            &icons::CUSTOM_ACTIVITY,
            t::localization::install_file(),
            Some(|app, tx| app.pick_file(tx, false)),
        ),
    ];
    let tiles = row().key("tiles").w_full().gap(12.0).children(tiles);
    section("tools", t::localization::tools(), [tiles]).mb(12.0)
}

fn game(shown: &Localization, k: &Kit) -> El {
    let title = t::localization::game();
    let Some(status) = &shown.status else {
        return section("game", title, [waiting(k, "")]);
    };
    let busy = shown.working.is_some();
    let enabled = t::localization::enabled_label(shown.language.name());
    let switch = Switch::new(status.enabled)
        .label(enabled.clone())
        .hide_label()
        .on_toggle(|app: &mut Main| app.switch_localization())
        .build(k);
    let switch = row()
        .key("enabled")
        .w_full()
        .h(32.0)
        .center_y()
        .child(line(enabled, BODY, theme::ink()).key("label").grow(1.0))
        .child(switch);
    let list = match &shown.offer {
        Offer::Loading => waiting(k, ""),
        Offer::Failed(error) => {
            let text = t::localization::list_failed();
            centered(format!("{text} ({error})"), theme::bad())
        }
        Offer::Ready(versions) if versions.is_empty() => centered(t::localization::none_available(), theme::white(0.8)),
        Offer::Ready(versions) => grid(shown, status, versions, k),
    };
    let rule = widgets::rule().key("installed-rule").my(12.0);
    section("game", title, [switch, installed(shown, status, busy, k), rule, list])
}

fn centered(text: impl Into<String>, color: Color) -> El {
    row().key("message").w_full().justify_center().py(12.0).child(styled(text, SMALL_TEXT, color))
}

pub fn waiting(k: &Kit, text: &str) -> El {
    let text = (!text.is_empty()).then(|| line(text, BODY, theme::ink()).key("text"));
    col().key("waiting").w_full().py(24.0).gap(12.0).center().child(widgets::busy(k, 32.0)).children(text)
}

fn installed(shown: &Localization, status: &Status, busy: bool, k: &Kit) -> El {
    let name = match &status.installed {
        Installed::BuiltIn => t::localization::built_in(),
        Installed::Custom => t::localization::own_file(),
        Installed::Version(name) => name,
    };
    let version = match status.advanced {
        true => t::localization::installed_by_class(name),
        false => t::localization::installed_version(name),
    };
    let method = status.input_method.as_ref();
    let method = method.map(t::localization::input_method_version);
    let published = shown.extensions.iter().map(|info| (info.file.as_str(), info.version.as_str()));
    let outdated = !sctoolbox_core::localization::extension_updates(status, published).is_empty();
    let extensions = (!status.extensions.is_empty()).then(|| match outdated {
        true => line(t::localization::extensions_outdated(), BODY, theme::accent_light()),
        false => line(t::localization::extensions_installed(), BODY, theme::ink()),
    });
    let buttons = (status.installed != Installed::BuiltIn).then(|| {
        let feedback = Action::new("feedback", t::localization::feedback(), |_: &mut Main, tx| open_link(tx, FEEDBACK));
        let remove = Action::new("remove", t::localization::uninstall(), |app: &mut Main, _: &mut Tx| {
            app.uninstall_localization();
        });
        [
            feedback.icon(&icons::FEEDBACK).build(k).ml(-9.0),
            remove.icon(&icons::DELETE).disabled(busy).build(k).ml(-9.0),
        ]
    });
    row()
        .key("installed")
        .w_full()
        .min_h(40.0)
        .mt(8.0)
        .gap(25.0)
        .center_y()
        .child(line(version, BODY, theme::ink()).key("version"))
        .children(method.map(|method| line(method, BODY, theme::ink()).key("method")))
        .children(extensions.map(|extensions| extensions.key("extensions")))
        .child(el().key("space").grow(1.0))
        .children(buttons.into_iter().flatten())
}

/// Two in a row, as high as the higher one.
fn grid(shown: &Localization, status: &Status, versions: &[Version], k: &Kit) -> El {
    let rows = versions.chunks(2).enumerate().map(|(i, pair)| {
        let cards = pair
            .iter()
            .enumerate()
            .map(|(j, version)| motion::item(version_card(shown, status, version, k), 2 * i + j));
        // A single one keeps its half.
        let rest = (pair.len() == 1).then(|| el().key("rest").grow(1.0).flex_basis(0.0));
        row().key(format!("row{i}")).w_full().gap(12.0).children(cards).children(rest)
    });
    col().key("versions").w_full().gap(12.0).pb(4.0).children(rows)
}

fn version_card(shown: &Localization, status: &Status, version: &Version, k: &Kit) -> El {
    let is_installed = status.installed == Installed::Version(version.name.clone());
    let working = shown.working.as_ref() == Some(&version.name);
    let usable = version.enable && shown.working.is_none();
    let [name, channel, updated] = details(version);
    let text = col()
        .key("text")
        .grow(1.0)
        .flex_basis(0.0)
        .min_w(0.0)
        .gap(3.0)
        .child(styled(version.info.clone(), HEADING, theme::ink()).key("info"))
        .child(name)
        .child(channel)
        .child(updated);
    let state = |glyph: &'static Icon, label: &str, bold: bool| {
        let (font, color) = if bold { (theme::bold(14.0, 20.0), theme::ink()) } else { (BODY, theme::white(0.8)) };
        row()
            .key("state")
            .gap(6.0)
            .center_y()
            .child(icon(glyph, 18.0).color(color))
            .child(line(label, font, color).key("label"))
    };
    let state = if working {
        widgets::busy(k, 32.0).mr(12.0)
    } else if is_installed {
        let done = state(&icons::CHECK_MARK, t::localization::installed(), true);
        if usable {
            let again = state(&icons::SYNC, t::localization::reinstall(), true).key("again");
            let again = again.absolute(0.0, 0.0).w_full().h_full().justify_end().group_opacity(0.0, 1.0);
            el().key("states").min_w(84.0).justify_end().child(done.group_opacity(1.0, 0.0)).child(again)
        } else {
            done
        }
    } else if version.enable {
        state(&icons::DOWNLOAD, t::localization::install(), false).child(widgets::chevron())
    } else {
        state(&icons::DISABLE_UPDATES, t::localization::unavailable(), false)
    };
    let note = version.note.as_ref().filter(|note| !note.trim().is_empty());
    let note = note.map(|note| {
        line(note.replace('\n', " "), SMALL_TEXT, theme::faint()).key("note").help_when_truncated(note.clone())
    });
    let key = format!("version-{}", version.name);
    let chosen = version.clone();
    let tile = if usable {
        let choose = move |app: &mut Main, _: &mut Tx| {
            app.localization.reset_options(app.config.as_ref());
            app.localization.chosen = Some(chosen.clone());
        };
        press_card(card(key), format!("{} {}", version.info, version.name), choose).hover_group()
    } else {
        card(key).fill(theme::white(0.03))
    };
    tile.grow(1.0)
        .flex_basis(0.0)
        .min_w(0.0)
        .padding(12.0)
        .gap(6.0)
        .child(row().key("main").w_full().gap(8.0).center_y().child(text).child(state))
        .children(note)
}

/// What the list tells about a version, a line each.
fn details(version: &Version) -> [El; 3] {
    let texts = [
        ("name", t::localization::version(&version.name)),
        ("channel", t::localization::channel(&version.game_channel)),
        ("updated", t::localization::updated(&version.updated)),
    ];
    texts.map(|(key, text)| line(text, BODY, theme::muted()).key(key))
}

/// What to install with it. Without a name it is the texts by class.
fn install_options(app: &Main, page: &mut Page, version: &Version) {
    let shown = &app.localization;
    let by_class = version.name.is_empty();
    let title = if by_class { t::localization::by_class() } else { &version.info };
    // A long note scrolls.
    let height = if by_class { 270.0 } else { 460.0 } + if shown.options.with_extensions { 66.0 } else { 0.0 };
    let mut dialog = Dialog::new("install-options", title, page.window.0 * 0.45).height(height);
    if !by_class {
        let note = version.note.as_deref().filter(|note| !note.trim().is_empty());
        let note = note.unwrap_or(t::localization::no_description());
        let [name, channel, updated] = details(version).map(|detail| detail.mb(4.0));
        dialog = dialog.child(name).child(channel).child(updated).child(
            card("note")
                .w_full()
                .my(16.0)
                .padding(12.0)
                .child(styled(note, theme::style(15.0, 22.0), theme::ink()).selectable(true)),
        );
    }
    let close = |app: &mut Main| app.localization.chosen = None;
    let install = Action::new("install", t::localization::install(), |app: &mut Main, _: &mut Tx| {
        match app.localization.chosen.take() {
            Some(version) if version.name.is_empty() => app.install_classes(),
            Some(version) => app.install_asking(Source::Published(version.name)),
            None => {}
        }
    });
    let cancel = Action::new("cancel", t::common::cancel(), move |app: &mut Main, _: &mut Tx| close(app));
    let dialog =
        dialog.child(switches(app, page.k)).action(install.primary().build(page.k)).action(cancel.build(page.k));
    page.layer.push(dialog.build(page.window, close));
}

fn switches(app: &Main, k: &Kit) -> El {
    let shown = &app.localization;
    let options = &shown.options;
    let switch = |key: &'static str, label: &'static str, on: bool, toggle: fn(&mut Main)| {
        let switch = Switch::new(on).label(label).hide_label().on_toggle(toggle).build(k);
        row()
            .key(key)
            .w_full()
            .h(31.0)
            .center_y()
            .child(line(label, BODY, theme::ink()).key("label").grow(1.0))
            .child(switch)
    };
    let method = shown.input_method.is_some().then(|| {
        switch("input-method", t::localization::input_method(), options.input_method, |app| {
            app.localization.options.input_method ^= true
        })
    });
    let vehicles = switch("vehicles", t::localization::vehicles(), options.vehicles, |app| {
        app.localization.options.vehicles ^= true;
    });
    let extensions = (!shown.extensions.is_empty()).then(|| {
        switch("with-extensions", t::localization::extensions(), options.with_extensions, |app| {
            app.localization.options.with_extensions ^= true;
        })
    });
    let chips = (!shown.extensions.is_empty()).then(|| {
        let chips = shown.extensions.iter().map(|info| {
            let (file, on) = (info.file.clone(), options.extensions.contains(&info.file));
            let glyph = if on { &icons::CHECK_MARK } else { &icons::CIRCLE_RING };
            row()
                .key(format!("extension-{file}"))
                .h(34.0)
                .px(12.0)
                .gap(8.0)
                .center_y()
                .radius(6.0)
                .fill(if on { theme::good() } else { theme::white(0.08) })
                .role("checkbox")
                .label(info.name())
                .a11y_selected(on)
                .focusable(true)
                .on_press(move |app: &mut Main, _: &mut Tx| {
                    let chosen = &mut app.localization.options.extensions;
                    if !chosen.remove(&file) {
                        chosen.insert(file.clone());
                    }
                })
                .child(icon(glyph, 14.0).color(theme::ink()))
                .child(line(info.name(), SMALL_TEXT, theme::ink()).key("name"))
        });
        let chips = row_card("extensions").w_full().padding(12.0).gap(8.0).flex_wrap().children(chips);
        motion::unfold("unfold", el().w_full().pt(8.0).child(chips), options.with_extensions)
    });
    col().key("switches").w_full().children(method).child(vehicles).children(extensions).children(chips)
}

/// Lines of a file; only those in sight are made.
pub fn code(count: usize, height: f32, text: impl Fn(&Main, usize) -> Option<String> + 'static) -> El {
    const LINE: f32 = 17.0;
    let style = theme::style(12.0, LINE);
    let lines = col().key("lines").w_full().virtual_rows(
        count,
        LINE,
        |_: &Main, i| i.to_string().into(),
        move |app: &Main, i| line(text(app, i).unwrap_or_default(), style, theme::white(0.85)).h(LINE),
    );
    // A line's key is its number: no need to ask for all of them every time.
    let lines = lines.virtual_rows_version(());
    card("code").w_full().h(height).padding(10.0).scroll(ScrollSpec::default()).child(lines)
}

fn custom_file(app: &Main, page: &mut Page) {
    let shown = &app.localization;
    let Some(custom) = &shown.custom else { return };
    let close = |app: &mut Main| app.localization.custom = None;
    let confirm = Action::new("confirm", t::common::ok(), |app: &mut Main, _: &mut Tx| {
        let Some(custom) = app.localization.custom.take() else { return };
        if custom.for_classes {
            app.open_classes(Some(custom.text));
        } else {
            app.install_asking(Source::Custom(custom.text));
        }
    });
    let text = t::localization::choose_own_file();
    let title =
        title(text, move |app, _| close(app)).child(el().key("space").grow(1.0)).child(confirm.primary().build(page.k));
    // What the title and the switches leave, more when the chips are open.
    let rest = if custom.for_classes {
        120.0
    } else if shown.options.with_extensions {
        284.0
    } else {
        220.0
    };
    let lines = code(custom.lines.len(), page.window.1 * 0.8 - rest, |app, i| {
        app.localization.custom.as_ref()?.lines.get(i).cloned()
    });
    let options = (!custom.for_classes).then(|| switches(app, page.k).mt(12.0));
    let (width, height) = (page.window.0 * 0.75 - 36.0, page.window.1 * 0.8 - 24.0);
    let dialog = Dialog::with_title("custom-file", title, width).height(height).child(lines);
    let dialog = options.into_iter().fold(dialog, Dialog::child);
    page.layer.push(dialog.build(page.window, close));
}

fn ask_about_override(page: &mut Page) {
    let close = |app: &mut Main| app.localization.overridden = false;
    let text = t::localization::other_language_note();
    let confirm = Action::new("confirm", t::common::ok(), |app: &mut Main, _: &mut Tx| app.clear_override());
    let cancel = Action::new("cancel", t::common::cancel(), move |app: &mut Main, _: &mut Tx| close(app));
    let title = t::localization::other_language_question();
    let dialog = Dialog::new("override", title, page.window.0 * 0.35 + 40.0)
        .height(296.0)
        .child(widgets::body(text).key("text"))
        .action(confirm.primary().build(page.k))
        .action(cancel.build(page.k));
    page.layer.push(dialog.build(page.window, close));
}
