//! The parts pages are made of.

use crate::i18n::t;
use crate::icons;
use crate::theme::{self, BODY, CARD_RADIUS, DIALOG_TITLE, RADIUS, SMALL, TITLE};
use crate::{motion, nebula};
use rune::{Color, El, Icon, Pixels, TextStyle, Tx, col, el, icon, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit, Progress, Select, SelectAppearance,
    SelectOption, SelectState, TextInput,
};
use std::collections::HashMap;

/// Text that wraps at the width it is given.
pub fn styled(content: impl Into<String>, style: TextStyle, color: Color) -> El {
    drawn(content.into(), style, color).wrap().shrink()
}

/// The built-in font has one weight. Its bold is that weight drawn thicker by
/// a 24th of its size, the same on every system.
fn drawn(content: String, style: TextStyle, color: Color) -> El {
    let text = text(content).color(color);
    if style.weight < 600.0 {
        return text.font(style);
    }
    text.font(TextStyle { weight: 400.0, ..style }).text_stroke(style.size / 48.0, color)
}

/// Text on one line, cut with an ellipsis; the pointer over it shows the rest.
pub fn line(content: impl Into<String>, style: TextStyle, color: Color) -> El {
    let content = content.into();
    drawn(content.clone(), style, color).truncate().shrink().min_w(0.0).help_when_truncated(content)
}

pub fn body(content: impl Into<String>) -> El {
    styled(content, BODY, theme::ink())
}

pub fn note(content: impl Into<String>) -> El {
    styled(content, SMALL, theme::muted())
}

/// A plain card: a film over the nebula. Set its padding.
pub fn card(key: impl Into<String>) -> El {
    col().key(key.into()).radius(CARD_RADIUS).fill(theme::card())
}

/// A card with its content side by side, centred on one line.
pub fn row_card(key: impl Into<String>) -> El {
    row().key(key.into()).center_y().radius(CARD_RADIUS).fill(theme::card())
}

/// A card that does something when pressed.
pub fn press_card<S: 'static>(card: El, label: impl Into<String>, press: impl Fn(&mut S, &mut Tx) + 'static) -> El {
    card.role("button").label(label).focusable(true).hover_fill(theme::white(0.09)).on_press(press)
}

pub fn rule() -> El {
    el().w_full().h(1.0).fill(theme::divider())
}

/// A card with a large heading and a line under it, as in the localization
/// dialog.
pub fn section(key: impl Into<String>, title: impl Into<String>, rows: impl IntoIterator<Item = El>) -> El {
    card(key)
        .w_full()
        .px(24.0)
        .py(12.0)
        .child(styled(title, TITLE, theme::ink()).key("title"))
        .child(rule().key("rule").mt(4.0).mb(12.0))
        .children(rows)
}

/// A kit button with the key its element gets. 40 high unless made smaller.
pub struct Action {
    key: String,
    framed: bool,
    button: Button,
}

impl Action {
    pub fn new<S: 'static>(
        key: impl Into<String>,
        label: impl Into<String>,
        press: impl Fn(&mut S, &mut Tx) + 'static,
    ) -> Self {
        Self {
            key: key.into(),
            framed: true,
            button: Button::new(label).control_size(ControlSize::Large).on_press(press),
        }
    }

    pub fn icon(mut self, glyph: &'static Icon) -> Self {
        self.button = self.button.leading_with(move |color| icon(glyph, 14.0).color(color));
        self
    }

    /// The one button a dialog is about.
    pub fn primary(mut self) -> Self {
        self.button = self.button.variant(ButtonVariant::Submit);
        self
    }

    /// Without a frame.
    pub fn ghost(mut self) -> Self {
        self.framed = false;
        self.button = self.button.variant(ButtonVariant::Ghost);
        self
    }

    pub fn small(mut self) -> Self {
        self.button = self.button.control_size(ControlSize::Regular);
        self
    }

    pub fn help(mut self, help: impl Into<String>) -> Self {
        self.button = self.button.help(help);
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.button = self.button.disabled(disabled);
        self
    }

    pub fn build(self, k: &Kit) -> El {
        let button = self.button.build(k).key(self.key);
        if self.framed { button.border(1.0, theme::edge()) } else { button }
    }
}

/// A square button with an icon; `label` is read out and shown on hover.
pub fn icon_button<S: 'static>(
    k: &Kit,
    key: impl Into<String>,
    glyph: &'static Icon,
    label: impl Into<String>,
    variant: IconButtonVariant,
    press: impl Fn(&mut S, &mut Tx) + 'static,
) -> El {
    let label = label.into();
    let button = IconButton::new(glyph).label(label.clone()).help(label).variant(variant).on_press(press);
    button.build(k).key(key.into())
}

/// A framed button with only an icon, wider than high.
pub fn wide_button<S: 'static>(
    key: &'static str,
    glyph: &'static Icon,
    icon_size: f32,
    (width, height): (f32, f32),
    label: impl Into<String>,
    press: impl Fn(&mut S, &mut Tx) + 'static,
) -> El {
    let label = label.into();
    el().key(key)
        .size(width, height)
        .center()
        .radius(RADIUS)
        .fill(theme::white(0.06))
        .border(1.0, theme::edge())
        .role("button")
        .label(label.clone())
        .help(label)
        .focusable(true)
        .hover_fill(theme::white(0.1))
        .on_press(press)
        .child(icon(glyph, icon_size).color(theme::ink()))
}

/// Puts a message away. In words: the cross belongs to the window.
pub fn close_button<S: 'static>(k: &Kit, close: impl Fn(&mut S) + 'static) -> El {
    Action::new("close", t::common::close(), move |state: &mut S, _: &mut Tx| close(state)).small().build(k)
}

/// The way back at the start of a dialog's title.
pub fn back_button<S: 'static>(press: impl Fn(&mut S, &mut Tx) + 'static) -> El {
    el().key("back")
        .size(38.0, 38.0)
        .center()
        .radius(RADIUS)
        .role("button")
        .label(t::common::back())
        .focusable(true)
        .hover_fill(theme::white(0.06))
        .on_press(press)
        .child(icon(&icons::BACK, 22.0).mirror_in_rtl().color(theme::ink()))
}

/// A round badge with a light icon, as on the home page's large cards.
pub fn medallion(glyph: &'static Icon, size: f32) -> El {
    let disc = el().size(size, size).center().radius(size / 2.0).fill(theme::white(0.2));
    disc.child(icon(glyph, size * 0.5).color(theme::ink()))
}

/// A small coloured label.
pub fn pill(content: impl Into<String>, fill: Color) -> El {
    row().px(8.0).h(24.0).center().radius(12.0).fill(fill).child(line(content, BODY, theme::ink()))
}

/// How much is done; `None` while that is unknown.
pub fn progress(k: &Kit, part: Option<f32>) -> El {
    Progress::new(part).color(theme::accent()).build(k)
}

/// Something is being worked on.
pub fn busy(_: &Kit, size: f32) -> El {
    motion::ring(size)
}

/// A dialog's place and size. Add one to the window's layer while it is open.
pub struct Dialog {
    key: String,
    title: El,
    width: f32,
    height: Option<f32>,
    max_height: Option<f32>,
    /// Below the content.
    end: f32,
    body: Vec<El>,
    actions: Vec<El>,
}

impl Dialog {
    /// `width` is that of the panel.
    pub fn new(key: impl Into<String>, title: impl Into<String>, width: f32) -> Self {
        Self::with_title(key, styled(title, DIALOG_TITLE, theme::ink()), width)
    }

    /// With a whole row in place of the title.
    pub fn with_title(key: impl Into<String>, title: El, width: f32) -> Self {
        Self {
            key: key.into(),
            title,
            width,
            height: None,
            max_height: None,
            end: 20.0,
            body: Vec::new(),
            actions: Vec::new(),
        }
    }

    /// Otherwise as high as what is inside.
    pub fn height(mut self, height: f32) -> Self {
        self.height = Some(height);
        self
    }

    /// Lower than the window lets it be; what is inside scrolls.
    pub fn max_height(mut self, height: f32) -> Self {
        self.max_height = Some(height);
        self
    }

    /// For content that brings so much of the margin at its lower end.
    pub fn margin_inside(mut self, part: f32) -> Self {
        self.end -= part;
        self
    }

    pub fn child(mut self, child: El) -> Self {
        self.body.push(child);
        self
    }

    pub fn children(mut self, children: impl IntoIterator<Item = El>) -> Self {
        self.body.extend(children);
        self
    }

    /// A button in the band at the bottom; they share its width.
    pub fn action(mut self, button: El) -> Self {
        self.actions.push(button);
        self
    }

    /// `close` runs on Escape.
    pub fn build<S: 'static>(self, window: (f32, f32), close: impl Fn(&mut S) + 'static) -> El {
        let limit = (window.1 - 2.0 * 36.0).min(self.max_height.unwrap_or(f32::INFINITY));
        let content = col()
            .key("dialog-body")
            .w_full()
            .min_h(0.0)
            .shrink()
            .scroll(rune::ScrollSpec::default())
            .px(20.0)
            .pt(12.0)
            .pb(self.end)
            .children(self.body);
        // Without a height the panel fits what is inside; growing would take
        // that away from it.
        let content = if self.height.is_some() { content.grow(1.0) } else { content };
        let band = (!self.actions.is_empty()).then(|| {
            let buttons = self.actions.into_iter().map(|button| button.grow(1.0));
            row().key("dialog-actions").w_full().gap(10.0).padding(20.0).fill(Color::BLACK.alpha(0.2)).children(buttons)
        });
        let panel = col()
            .key("dialog-panel")
            .w(self.width)
            .max_h(limit)
            .radius(12.0)
            .clip_rounded(12.0)
            .border(1.0, theme::white(0.05))
            .child(nebula::nebula(self.width, self.height.unwrap_or(limit).min(limit), false))
            .child(el().key("tint").absolute(0.0, 0.0).w_full().h_full().fill(theme::dialog_tint()))
            .child(self.title.key("dialog-title").w_full().px(20.0).pt(20.0))
            .child(content)
            .children(band);
        let panel = match self.height {
            Some(height) => motion::height(panel, height.min(limit)),
            None => panel,
        };
        let veil = el()
            .key(self.key)
            .absolute(0.0, 0.0)
            .size(window.0, window.1)
            .center()
            .fill(Color::BLACK.alpha(0.54))
            .child(motion::dialog(panel.role("dialog").modal(false, close)));
        motion::veil(veil)
    }
}

/// "Close" for a dialog that only shows something.
pub fn close_action<S: 'static>(k: &Kit, close: impl Fn(&mut S, &mut Tx) + 'static) -> El {
    Action::new("close", t::common::close(), close).build(k)
}

/// A PNG's pixels; `None` when it is none we can show.
pub fn decode_png(png: &[u8]) -> Option<Pixels> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png));
    decoder.set_transformations(png::Transformations::normalize_to_color8() | png::Transformations::ALPHA);
    let mut reader = decoder.read_info().ok()?;
    let mut data = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut data).ok()?;
    data.truncate(frame.buffer_size());
    let rgba = match frame.color_type {
        png::ColorType::Rgba => data,
        png::ColorType::GrayscaleAlpha => data.as_chunks().0.iter().flat_map(|[g, a]| [*g, *g, *g, *a]).collect(),
        _ => return None,
    };
    Some(Pixels::from_rgba(frame.width, frame.height, rgba))
}

/// Which menus of a window are open, by key.
#[derive(Default)]
pub struct Menus(HashMap<String, SelectState>);

/// A field that drops down a list of `(id, label)`. `menus` finds the window's
/// [`Menus`] in its state. Fills its parent's width, or with a `width` is as
/// wide as its content, at least that.
#[allow(clippy::too_many_arguments)]
pub fn select<S: 'static>(
    k: &Kit,
    layer: &mut Vec<El>,
    menus: &Menus,
    access: fn(&mut S) -> &mut Menus,
    key: &str,
    label: &str,
    current: &str,
    options: impl IntoIterator<Item = (String, String)>,
    width: Option<f32>,
    choose: impl Fn(&mut S, &str, &mut Tx) + Clone + 'static,
) -> El {
    static CLOSED: SelectState = SelectState::new();
    let state = menus.0.get(key).unwrap_or(&CLOSED);
    let own = key.to_string();
    let options: Vec<(String, String)> = options.into_iter().collect();
    // A line nobody sees gives the field the room for what is chosen.
    let room = width.map(|_| {
        let chosen = options.iter().find(|(id, _)| id == current).map(|(_, label)| label.clone());
        let line = text(chosen.unwrap_or_default()).font(BODY);
        row().key("room").h(40.0).pl(12.0).pr(33.5).opacity(0.0).inert().a11y_hidden().child(line)
    });
    let options = options.into_iter().map(|(id, label)| SelectOption::new(id, label));
    let select = Select::options(format!("{key}-select"), options)
        .label(label)
        .current(Some(current))
        .appearance(SelectAppearance::Field)
        .control_size(ControlSize::Large)
        .max_height(360.0)
        .open_state(state, move |s: &mut S| access(s).0.entry(own.clone()).or_default())
        .on_choose(choose);
    let select = select.fill().build(k, layer).pl(12.0).pr(9.0).border(1.0, theme::edge());
    match room {
        Some(room) => {
            let frame = el().key(key.to_string()).w_fit().min_w(width.unwrap_or_default());
            frame.child(room).child(select.absolute(0.0, 0.0))
        }
        None => select,
    }
}

/// A text field with the line under it that says one can type there.
pub fn field(k: &Kit, input: TextInput) -> El {
    let line = el().key("line").absolute(0.0, 0.0).w_full().h_full().radius(RADIUS).inert();
    input.build(k).border(1.0, theme::edge()).child(line.border_sides([0.0, 0.0, 1.25, 0.0], theme::white(0.55)))
}

/// A chevron at the end of a row that leads somewhere.
pub fn chevron() -> El {
    icon(&icons::CHEVRON_RIGHT, 14.0).mirror_in_rtl().color(theme::muted())
}

/// The frame of fields that are no text input.
pub fn field_frame(key: impl Into<String>) -> El {
    row()
        .key(key.into())
        .h(40.0)
        .px(12.0)
        .center_y()
        .radius(RADIUS)
        .fill(theme::white(0.06))
        .border(1.0, theme::white(0.04))
}
