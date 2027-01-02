//! The main window: title bar, navigation and the page.

use crate::edition;
use crate::state::{Main, Page, Tab};
use crate::{
    about, downloads, guide, home, input_method, launcher, localization, plugins, settings, update, web, welcome, wine,
};
use rune::{AppSpec, Cx, El, Icon, Pixels, Tx, col, el, icon, row, text};
use rune_kit::Callout;
use sctoolbox_ui::i18n::{self, t};
use sctoolbox_ui::theme::{self, BODY, SMALL};
use sctoolbox_ui::widgets;
use sctoolbox_ui::widgets::{decode_png, line};
use sctoolbox_ui::{frame, icons, motion, nebula};
use std::sync::OnceLock;

pub const RAIL: f32 = 78.0;

pub fn spec() -> AppSpec<Main> {
    frame::spec("SCToolBox", Main::default, view)
}

fn tabs() -> [(Tab, [&'static Icon; 2], &'static str); 4] {
    [
        (Tab::Home, [&icons::HOME, &icons::HOME], t::nav::home()),
        (Tab::Plugins, [&icons::TOOLBOX, &icons::TOOLBOX], t::nav::plugins()),
        (Tab::Settings, [&icons::SETTINGS, &icons::SETTINGS], t::nav::settings()),
        (Tab::About, [&icons::INFO, &icons::INFO], t::nav::about()),
    ]
}

pub fn view(app: &Main, cx: &mut Cx<Main>) -> El {
    let system = cx.system_languages();
    let config = app.config.as_ref();
    i18n::set_language(config.and_then(|config| config.locale.as_deref()).unwrap_or_default(), system);
    app.tell_plugins();
    nebula::set_moving(config.is_none_or(|config| !config.still_background));
    let mut page = Page {
        k: theme::kit(),
        layer: Vec::new(),
        window: cx.window_size(),
        now: cx.unix_ms(),
        wake: None,
        calm: cx.is_reduced_motion(),
    };
    let (mut full, mut pinned) = (None, None);
    let by_class = app.localization.advanced.is_some();
    let (name, body) = match app.tab {
        _ if by_class => ("by-class", localization::advanced::page(app, &mut page)),
        _ if let Some((head, body)) = plugins::full(app, &mut page) => {
            full = Some(head);
            ("plugin", body)
        }
        Tab::Home => ("home", home::page(app, &mut page)),
        Tab::Pinned if let Some((head, body)) = plugins::beside(app, &mut page) => {
            pinned = Some(head);
            ("pinned", body)
        }
        Tab::Plugins | Tab::Pinned => ("plugins", plugins::page(app, &mut page)),
        Tab::Catalogue => ("catalogue", plugins::catalogue(app, &mut page)),
        Tab::Settings => ("settings", settings::page(app, &mut page)),
        Tab::About => ("about", about::page(app, &mut page)),
        Tab::Downloads => ("downloads", downloads::page(app, &mut page)),
        Tab::Guide => ("guide", guide::page(app, &mut page)),
    };
    localization::dialog(app, &mut page);
    launcher::dialog(app, &mut page);
    input_method::dialog(app, &mut page);
    home::dialog(app, &mut page);
    update::dialog(app, &mut page);
    web::dialog(app, &mut page);
    welcome::dialog(app, &mut page);
    settings::dialog(app, &mut page);
    wine::dialog(app, &mut page);
    plugins::dialog(app, &mut page);
    plugins::questions(app, &mut page);
    plugins::pin_question(app, &mut page, None);
    plugins::unsaved_question(app, &mut page, None);
    plugins::telemetry_question(app, &mut page, None);
    plugins::server_question(app, &mut page, None);
    if let Some(time) = page.wake {
        cx.wake_at_unix(time);
    }
    let notice = app.notice.clone().map(|notice| {
        let callout = Callout::info().title(notice);
        let callout = callout.trailing(widgets::close_button(page.k, |app: &mut Main| app.notice = None));
        el().key("notice").w_full().px(24.0).pt(14.0).child(callout.build(page.k))
    });
    let content = |inset: bool| {
        let panel = col().grow(1.0).h_full().min_w(0.0).min_h(0.0).fill(theme::panel()).border(1.0, theme::stroke());
        let panel = if inset { panel.key("panel").corners([8.0, 0.0, 0.0, 0.0]) } else { panel.key("sheet") };
        let body = body.key(name).w_full().grow(1.0).min_h(0.0);
        // A sheet moves as a whole.
        let body = if inset { motion::page(body, page.window.1 - frame::TITLEBAR) } else { body };
        panel.children(notice).child(body)
    };
    if by_class {
        let head =
            frame::back_head(t::localization::by_class_of(&app.install), |app: &mut Main, _| app.close_classes());
        return frame::window(cx, lone(app, head), row().child(motion::sheet(content(false))), page.layer);
    }
    // A page of its own has no navigation beside it, only a way back.
    if let Some(head) = full {
        return frame::window(cx, lone(app, head), row().child(motion::sheet(content(false))), page.layer);
    }
    if app.tab == Tab::Catalogue {
        let head = frame::back_head(t::plugins::install(), |app: &mut Main, _| app.open(Tab::Plugins));
        return frame::window(cx, lone(app, head), row().child(motion::sheet(content(false))), page.layer);
    }
    if app.tab == Tab::Downloads {
        let head = frame::back_head("", |app: &mut Main, _| {
            let before = if app.last_tab == Tab::Downloads { Tab::Home } else { app.last_tab };
            app.open(before);
        });
        return frame::window(cx, lone(app, head), row().child(motion::sheet(content(false))), page.layer);
    }
    if app.tab == Tab::Guide {
        return frame::window(cx, nameplate(), row().child(motion::sheet(content(false))), page.layer);
    }
    let content = content(true);
    let body = row().child(rail(app, &mut page)).child(content);
    frame::window(cx, head(app, pinned), body, page.layer)
}

pub fn version() -> String {
    format!("{} V{}{}", t::common::app_name(), env!("CARGO_PKG_VERSION"), edition::mark())
}

/// The program's picture.
pub fn logo(size: f32) -> El {
    static LOGO: OnceLock<Option<Pixels>> = OnceLock::new();
    let logo = LOGO.get_or_init(|| decode_png(include_bytes!("../../../assets/app_logo.png")));
    picture(logo, size, size)
}

/// The same, drawn for the title bar.
fn mark() -> El {
    static MARK: OnceLock<Option<Pixels>> = OnceLock::new();
    let mark = MARK.get_or_init(|| decode_png(include_bytes!("../../../assets/app_logo_mini.png")));
    picture(mark, 20.0, 20.0)
}

/// A drawing in its own colours, as [`picture`].
pub fn drawing(slot: &OnceLock<Option<Pixels>>, svg: &[u8], width: f32, height: f32) -> El {
    let pixels = slot.get_or_init(|| {
        // Sharp on dense screens too.
        let options = rune::SvgRasterOptions::new((width.max(height) * 3.0) as u32);
        let (width, height, rgba) = rune::svg_rgba_with_options(svg, &options).ok()?;
        Some(Pixels::from_rgba(width, height, rgba))
    });
    picture(pixels, width, height)
}

/// Nothing where the picture can't be read.
pub fn picture(pixels: &Option<Pixels>, width: f32, height: f32) -> El {
    let frame = el().size(width, height).a11y_hidden();
    match pixels {
        Some(pixels) => frame.pixels_fit(pixels, rune::SurfaceFit::Fit),
        None => frame,
    }
}

fn nameplate() -> El {
    let name = text(version()).font(BODY).color(theme::ink()).ml(12.0);
    row().center_y().child(mark().key("logo")).child(name)
}

fn head(app: &Main, plugin: Option<El>) -> El {
    let count = app.downloads.running();
    let badge = (count > 0).then(|| {
        let number = text(count.to_string()).font(theme::TINY).color(theme::ink());
        el().key("badge").absolute(19.0, 18.0).size(16.0, 14.0).center().radius(7.0).fill(theme::bad()).child(number)
    });
    let glyph = icon(&icons::INSTALLATION, 22.0).color(theme::white(0.6));
    let downloads =
        head_button("downloads", glyph, t::downloads::title(), |app: &mut Main, _| app.open(Tab::Downloads));
    let downloads = downloads.mr(18.0).children(badge);
    let plugin = plugin.map(|plugin| plugin.key("plugin").ml(20.0));
    nameplate().children(plugin).child(el().key("space").grow(1.0)).children(serving(app)).child(downloads)
}

fn head_button(key: &'static str, glyph: El, label: impl Into<String>, press: fn(&mut Main, &mut Tx)) -> El {
    let label = label.into();
    el().key(key)
        .size(36.0, 36.0)
        .center()
        .radius(theme::RADIUS)
        .role("button")
        .label(label.clone())
        .help(label)
        .focusable(true)
        .hover_fill(theme::white(0.06))
        .on_press(press)
        .child(glyph)
}

/// The sign that something of this computer is open to the network, and the
/// way to what it is.
fn serving(app: &Main) -> Option<El> {
    let count = app.plugins.serving();
    let glyph = icon(&icons::FA_MOBILE_SCREEN, 18.0).color(theme::accent());
    (count > 0).then(|| head_button("serving", glyph, t::server::sign(count), Main::show_serving).mr(6.0))
}

/// The title bar of a page that fills the window.
fn lone(app: &Main, head: El) -> El {
    row().center_y().child(head.key("own").grow(1.0).min_w(0.0)).children(serving(app))
}

fn rail(app: &Main, page: &mut Page) -> El {
    let (current, last) = (app.tab, app.last_tab);
    let items = tabs().into_iter().enumerate().map(|(i, (tab, glyphs, label))| {
        let selected = (tab == current).then_some(tab > last);
        let glyph = glyphs[usize::from(selected.is_some())];
        entry(format!("tab{i}"), glyph, label, selected, move |app, _| app.open(tab))
    });
    let rail = col().key("rail").w(RAIL).h_full().px(4.0).py(8.0).gap(2.0).role("tablist").children(items);
    rail.children(plugins::rail(app, page))
}

/// Names of more than one word get a line more, and long words smaller letters.
fn entry_label(label: &str) -> El {
    let longest = label.split(' ').map(|word| word.chars().count()).max().unwrap_or(0);
    let style = if longest > 9 { theme::TINY } else { SMALL };
    let text = if label.contains(' ') && label.chars().count() > 10 {
        widgets::styled(label, theme::style(style.size, 13.0), theme::ink()).align(rune::Align::Center).max_lines(2)
    } else {
        line(label, style, theme::ink())
    };
    text.key("label").max_w(RAIL - 12.0)
}

/// One of the navigation; `selected` with the way its mark comes: down.
pub fn entry(
    key: String,
    glyph: &'static Icon,
    label: &str,
    selected: Option<bool>,
    press: impl Fn(&mut Main, &mut Tx) + 'static,
) -> El {
    let item = col()
        .key(key)
        .w(RAIL - 8.0)
        .h(56.0)
        .center()
        .gap(3.0)
        .radius(theme::RADIUS)
        .role("tab")
        .label(label)
        .a11y_selected(selected.is_some())
        .focusable(true)
        .on_press(press)
        .child(icon(glyph, 22.0).color(theme::ink()))
        .child(entry_label(label));
    match selected {
        Some(down) => {
            let mark = el().key("mark").absolute(0.0, 10.0).size(3.0, 36.0).radius(2.0).fill(theme::accent());
            item.fill(theme::white(0.08)).child(motion::mark(mark, down))
        }
        None => item.hover_fill(theme::white(0.05)),
    }
}
