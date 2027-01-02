//! Colours, type and control shapes of the v3 app: Fluent's dark look over a
//! nebula.

use rune::{Color, TextStyle};
use rune_kit::{
    ButtonMetrics, BySize, CheckboxColors, FieldMetrics, IconButtonMetrics, Kit, MenuMetrics, PaletteFocus,
    PaletteSeed, PopupRowMetrics, ProgressMetrics, Radius, SegmentedMetrics, SelectMetrics, SwitchLook, SwitchMetrics,
    TextAreaMetrics,
};
use std::sync::OnceLock;

pub fn accent() -> Color {
    Color::srgb(0x54ADF7)
}

pub fn accent_light() -> Color {
    Color::srgb(0x8CC8FA)
}

pub fn accent_dark() -> Color {
    Color::srgb(0x1F6AA8)
}

/// Menus, lists that drop down, tooltips.
pub fn popup() -> Color {
    Color::srgb(0x0F171F)
}

/// Over the nebula in a dialog.
pub fn dialog_tint() -> Color {
    Color::srgba(0x0B11_18D9)
}

/// Over the nebula in a window.
pub fn window_tint() -> Color {
    Color::srgba(0x0B11_1899)
}

/// The content panel beside the navigation.
pub fn panel() -> Color {
    white(0.035)
}

pub fn card() -> Color {
    white(0.05)
}

/// The line around cards and panels.
pub fn stroke() -> Color {
    Color::BLACK.alpha(0.1)
}

/// Around buttons and fields.
pub fn edge() -> Color {
    white(0.07)
}

/// The line between things on one card.
pub fn divider() -> Color {
    white(0.1)
}

pub fn white(alpha: f32) -> Color {
    Color::WHITE.alpha(alpha)
}

pub fn ink() -> Color {
    Color::WHITE
}

/// Second lines and descriptions.
pub fn muted() -> Color {
    white(0.6)
}

/// Notes that may be overlooked.
pub fn faint() -> Color {
    white(0.4)
}

pub fn good() -> Color {
    Color::srgb(0x10893E)
}

pub fn caution() -> Color {
    Color::srgb(0xFFB900)
}

/// Behind white text.
pub fn caution_dark() -> Color {
    Color::srgb(0x8F5A00)
}

pub fn bad() -> Color {
    Color::srgb(0xE81123)
}

pub const fn style(size: f32, line_height: f32) -> TextStyle {
    TextStyle { line_height, ..TextStyle::new(size, 400.0) }
}

/// Bold, drawn from the one weight that is built in.
pub const fn bold(size: f32, line_height: f32) -> TextStyle {
    TextStyle { line_height, ..TextStyle::new(size, 700.0) }
}

pub const DIALOG_TITLE: TextStyle = bold(28.0, 36.0);
pub const TITLE: TextStyle = style(22.0, 30.0);
pub const HEADING: TextStyle = style(19.0, 26.0);
pub const SUBTITLE: TextStyle = style(16.0, 23.0);
pub const BODY: TextStyle = style(14.0, 20.0);
pub const SMALL: TextStyle = style(12.0, 17.0);
pub const TINY: TextStyle = style(10.0, 14.0);

/// The radius of buttons and fields; cards have [`CARD_RADIUS`].
pub const RADIUS: f32 = 4.0;
pub const CARD_RADIUS: f32 = 7.0;

/// rune-kit's components in this look.
pub fn kit() -> &'static Kit {
    static KIT: OnceLock<Kit> = OnceLock::new();
    KIT.get_or_init(|| {
        let seed = PaletteSeed { bg: popup(), fg: ink(), accent: accent() };
        let mut kit = Kit::from_palette_focus(seed, PaletteFocus::Ink);
        kit.radius = Radius { xs: 2.0, sm: RADIUS, md: RADIUS, lg: CARD_RADIUS, xl: 12.0 };
        // Controls are a light film over what is behind them, with a thin edge.
        kit.c.bg_button_neutral = white(0.06);
        kit.c.bg_base = white(0.06);
        kit.elevation = kit.elevation.with_input(Vec::new());
        kit.c.border_weak = white(0.08);
        // Hints in empty fields.
        kit.c.text_faint = white(0.7);
        kit.c.hover = white(0.06);
        kit.c.pressed = white(0.03);
        // What a dialog is about: black on the accent.
        kit.c.bg_icon_button_contrast = accent();
        kit.c.submit_highlight = Color::TRANSPARENT;
        kit.c.submit_fg = Color::BLACK;
        kit.c.submit_icon = Color::BLACK;
        // The dot in switches and radio buttons.
        kit.c.knob = Color::srgb(0xCF_CFCF);
        kit.c.knob_on = Color::BLACK;
        kit.ty.ui = BODY;
        kit.ty.ui_medium = BODY;
        kit.ty.ui_compact = BODY;
        kit.ty.small = SMALL;
        kit.ty.small_medium = SMALL;
        kit.ty.body = BODY;
        kit.ty.body_medium = BODY;
        let button = |height| {
            let padding_x = if height < 40.0 { 11.0 } else { 15.0 };
            ButtonMetrics { height, padding_x, radius: RADIUS, icon: 14.0 }
        };
        kit.metrics.button = Some(sizes(button));
        let square = |size| IconButtonMetrics { size, radius: RADIUS, icon: if size < 32.0 { 14.0 } else { 16.0 } };
        kit.metrics.icon_button = Some(sizes(square));
        kit.metrics.field =
            Some(FieldMetrics { height: 34.0, large_height: 40.0, padding_x: 11.0, ..FieldMetrics::kit(&kit) });
        // 40 by 20, the knob well inside an outlined track.
        let switch =
            SwitchMetrics { track_width: 40.0, track_height: 20.0, knob_width: 12.0, knob_height: 12.0, inset: 4.0 };
        kit.metrics.segmented = Some(SegmentedMetrics { height: 32.0, ..SegmentedMetrics::kit(&kit) });
        // Its text begins where that of a field does.
        kit.metrics.text_area = Some(TextAreaMetrics { padding: 10.0, ..TextAreaMetrics::kit(&kit) });
        kit.metrics.select = Some(SelectMetrics { chevron: 16.0, chevron_box: 16.0 });
        kit.metrics.switch = Some(sizes(|_| switch));
        kit.metrics.switch_look = Some(SwitchLook {
            track_border: 1.0,
            track_border_off: white(0.55),
            track_border_on: accent(),
            ..SwitchLook::flat(&kit)
        });
        kit.metrics.checkbox = Some(CheckboxColors {
            fill: accent(),
            border: accent(),
            mark: Color::BLACK,
            unchecked_border: Some(white(0.55)),
            size: 18.0,
            radius: RADIUS,
            ..CheckboxColors::kit(&kit)
        });
        kit.metrics.progress = Some(ProgressMetrics { height: 4.0, border_width: 0.0, ..ProgressMetrics::kit(&kit) });
        kit.metrics.popup_row = Some(PopupRowMetrics { height: 34.0, radius: RADIUS, ..PopupRowMetrics::kit(&kit) });
        kit.metrics.menu = Some(MenuMetrics { padding: 4.0, ..MenuMetrics::kit(&kit) });
        kit
    })
}

/// Small 28, regular 32, large 40 (the v3 app's usual button).
fn sizes<T>(make: impl Fn(f32) -> T) -> BySize<T> {
    BySize { mini: make(24.0), small: make(28.0), regular: make(32.0), large: make(40.0), extra_large: make(44.0) }
}
