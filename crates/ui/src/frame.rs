//! The window around every page: nebula, title bar, window buttons.

use crate::i18n::{self, t};
use crate::theme::{self, BODY};
use crate::{FAMILIES, FONTS, TEXT, icons, nebula};
use rune::{App, AppSpec, Color, Cx, El, TextTuning, Titlebar, Tx, col, el, icon, row, text};

pub const TITLEBAR: f32 = 50.0;
/// Also the smallest.
pub const SIZE: (f32, f32) = (1280.0, 810.0);

/// A window's description with the shared fonts and sizes.
pub fn spec<S: 'static>(title: &'static str, init: fn() -> S, view: fn(&S, &mut Cx<S>) -> El) -> AppSpec<S> {
    AppSpec { min_size: Some(SIZE), fonts: FONTS, families: FAMILIES, ..AppSpec::new(title, SIZE, init, view) }
}

/// What every window's `App` or `WindowSpec` is set up with: the title bar is
/// ours, also where the desktop would draw one (KDE).
pub fn dress<S: 'static>(app: App<S>) -> App<S> {
    let titlebar = Titlebar::new(TITLEBAR).own_frame(true).controls(!cfg!(target_os = "linux"));
    app.titlebar(titlebar).font_smoothing(TEXT).text_tuning(tuning())
}

/// A little more ink than the drawing gives white text by itself, as v3 has it.
pub fn tuning() -> TextTuning {
    TextTuning::new().gamma(1.0, 0.5)
}

/// The whole window: `head` fills the title bar left of the window buttons,
/// `layer` holds open menus and dialogs.
pub fn window<S: 'static>(cx: &Cx<S>, head: El, content: El, layer: Vec<El>) -> El {
    let (width, height) = cx.window_size();
    let insets = cx.chrome_insets();
    let buttons = (cfg!(target_os = "linux") && !cx.is_full_screen()).then(|| window_buttons::<S>(cx.is_maximized()));
    let titlebar = row()
        .key("titlebar")
        .w_full()
        .h(TITLEBAR)
        .pl(insets.leading.max(18.0))
        .pr(insets.trailing)
        .center_y()
        .window_drag()
        .child(head.key("head").grow(1.0).min_w(0.0))
        .children(buttons);
    let window = col()
        .key("window")
        .size(width, height)
        .child(titlebar)
        .child(content.key("content").w_full().grow(1.0).min_h(0.0));
    // Nothing moves behind a dialog, or in a window nobody looks at.
    let sky = nebula::nebula(width, height, cx.window_focused() && layer.is_empty());
    let tint = el().key("tint").absolute(0.0, 0.0).size(width, height).fill(theme::window_tint());
    let direction = if i18n::locale().right_to_left { rune::Direction::Rtl } else { rune::Direction::Ltr };
    rune_kit::root(el().key("root").size(width, height).child(sky).child(tint).child(window), layer).dir(direction)
}

/// A title bar with a way back and a title.
pub fn back_head<S: 'static>(title: impl Into<String>, back: impl Fn(&mut S, &mut Tx) + 'static) -> El {
    let button = el()
        .key("back")
        .size(28.0, 36.0)
        .center()
        .radius(theme::RADIUS)
        .role("button")
        .label(t::common::back())
        .focusable(true)
        .hover_fill(theme::white(0.06))
        .on_press(back)
        .child(icon(&icons::BACK, 14.0).mirror_in_rtl().color(theme::ink()));
    row().center_y().gap(2.0).child(button).child(text(title.into()).font(BODY).color(theme::ink()).truncate())
}

/// Minimize, maximize and close, where the system leaves them to the program:
/// Windows and macOS put their own over the title bar.
fn window_buttons<S: 'static>(maximized: bool) -> El {
    let button = |key: &'static str, glyph, label: &'static str, hover, press: fn(&mut Tx)| {
        el().key(key)
            .size(46.0, TITLEBAR)
            .center()
            .role("button")
            .label(label)
            .hover_fill(hover)
            .on_press(move |_: &mut S, tx: &mut Tx| press(tx))
            .child(icon(glyph, 10.0).color(theme::ink()))
    };
    let (glyph, label) = if maximized {
        (&icons::SEGOE_CHROME_RESTORE, t::window::restore())
    } else {
        (&icons::SEGOE_CHROME_MAXIMIZE, t::window::maximize())
    };
    let film = theme::white(0.08);
    row()
        .key("window-buttons")
        .h_full()
        .child(button("minimize", &icons::SEGOE_CHROME_MINIMIZE, t::window::minimize(), film, |tx| tx.minimize()))
        .child(button("maximize", glyph, label, film, |tx| tx.toggle_maximized()))
        .child(button("close", &icons::SEGOE_CHROME_CLOSE, t::common::close(), Color::srgb(0xC4_2B1C), |tx| {
            tx.close_window()
        }))
}
