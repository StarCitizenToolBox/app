//! What this is, where to ask, and how to support it.

mod donate;

use crate::home::open_link;
use crate::shell::{logo, version};
use crate::state::{Main, Page, connect};
use rune::{El, Icon, Tx, col, el, icon, row};
use sctoolbox_core::api::Usage;
use sctoolbox_ui::i18n::t;
use sctoolbox_ui::theme::{self, BODY, SMALL};
use sctoolbox_ui::widgets::{Action, card, line, styled};
use sctoolbox_ui::{icons, motion};
use std::cell::Cell;
use std::rc::Rc;

pub use donate::{Way, qr};

const DISCLAIMER: &str = "This is an unofficial Star Citizen fan-made tools, not affiliated with the Cloud Imperium \
    group of companies. All content on this Software not authored by its host or users are property of their \
    respective owners. \nStar Citizen®, Roberts Space Industries® and Cloud Imperium® are registered trademarks of \
    Cloud Imperium Rights LLC.";

/// Milliseconds the totals count up, and after which they are asked for again.
const COUNT_UP: i64 = 1000;
const REFRESH: i64 = 60_000;

#[derive(Default)]
pub struct About {
    /// The second page, below the first.
    pub donating: bool,
    pub way: Way,
    /// How far down its page is.
    scrolled: Rc<Cell<f32>>,
    /// The disclaimer in the program's language instead of in English.
    translated: bool,
    pub usage: Vec<Usage>,
    /// When the totals came.
    usage_at: i64,
}

impl Main {
    pub fn load_usage(&mut self) {
        if motion::now() - self.about.usage_at < REFRESH {
            return;
        }
        let (api, dns) = (self.api.clone(), self.internal_dns());
        let work = move || connect(&api, dns).usage();
        self.run(work, |app, usage, _| match usage {
            Ok(usage) => {
                app.about.usage = usage;
                app.about.usage_at = motion::now();
            }
            Err(error) => tracing::warn!("no usage count: {error:#}"),
        });
    }
}

pub fn page(app: &Main, page: &mut Page) -> El {
    let (shown, down) = if app.about.donating {
        (donate::page(app, page).key("donate"), true)
    } else {
        (first(app, page).key("first"), false)
    };
    // The wheel turns the page, unless there is more of it to see.
    let turn = |app: &mut Main, wheel: rune::WheelEvent, _: &mut Tx| {
        let down = wheel.dy < 0.0;
        let turns = wheel.dy != 0.0 && app.about.donating != down && (down || app.about.scrolled.get() <= 0.0);
        if turns {
            app.about.donating = down;
        }
        turns
    };
    let shown = shown.absolute(0.0, 0.0).w_full().h_full();
    el().clip_rounded(0.0).on_wheel(turn).child(motion::leaf(shown, down))
}

/// The button that leads from one page to the other.
fn turn(glyph: &'static Icon, label: &'static str, down: bool) -> El {
    row()
        .key("turn")
        .h(32.0)
        .px(10.0)
        .gap(8.0)
        .center_y()
        .radius(theme::RADIUS)
        .role("button")
        .label(label)
        .focusable(true)
        .hover_fill(theme::white(0.06))
        .on_press(move |app: &mut Main, _: &mut Tx| app.about.donating = down)
        .child(icon(glyph, 12.0).color(theme::ink()))
        .child(line(label, BODY, theme::ink()))
}

fn first(app: &Main, page: &mut Page) -> El {
    let link = |key: &'static str, glyph: &'static Icon, label: &'static str, to: &'static str| {
        row()
            .key(key)
            .h(32.0)
            .px(8.0)
            .gap(8.0)
            .center_y()
            .radius(theme::RADIUS)
            .role("link")
            .label(label)
            .focusable(true)
            .hover_fill(theme::white(0.06))
            .on_press(move |_: &mut Main, tx: &mut Tx| open_link(tx, to))
            .child(icon(glyph, 14.0).color(theme::ink()))
            .child(line(label, BODY, theme::muted()))
    };
    const GROUP: &str = "https://qm.qq.com/cgi-bin/qm/qr?k=TdyR3QU-x77OeD0NQ5w--F0uiNxPq-Tn&jump_from=webapi&authKey=\
        m8s5GhF/7bRCvm5vI4aNl7RQEx5KOViwkzzIl54K+u9w2hzFpr9N/3avG4W/HaVS";
    let links = row()
        .key("links")
        .gap(24.0)
        .child(link("faq", &icons::FA_QUESTION, t::about::faq(), "https://support.citizenwiki.cn/t/sc-toolbox"))
        .child(link("feedback", &icons::FA_LINK, t::about::feedback(), "https://support.citizenwiki.cn/all"))
        .child(link("group", &icons::FA_QQ, t::about::qq_group(), GROUP))
        .child(link("mail", &icons::FA_ENVELOPE, t::about::email(), "mailto:xkeyc@qq.com"))
        .child(link("source", &icons::FA_GITHUB, t::about::source_code(), "https://github.com/StarCitizenToolBox/app"));
    let check = Action::new("check", t::about::check_update(), |app: &mut Main, _| app.check_update());
    let about = card("about-text").max_w(page.window.0 - 126.0).padding(24.0).radius(12.0);
    let about = about.child(styled(t::about::description(), BODY, theme::white(0.9)).key("text"));
    let disclaimer = if app.about.translated { t::about::disclaimer() } else { DISCLAIMER };
    let disclaimer = card("disclaimer")
        .w(page.window.0 * 0.35)
        .px(11.0)
        .py(11.0)
        .radius(12.0)
        .role("button")
        .label(disclaimer)
        .focusable(true)
        .hover_fill(theme::white(0.1))
        .on_press(|app: &mut Main, _: &mut Tx| app.about.translated = !app.about.translated)
        .child(styled(disclaimer, SMALL, theme::white(0.9)).key("text"));
    let space = |key: &str| el().key(key.to_string()).grow(1.0);
    let column = col()
        .key("column")
        .w_full()
        .h_full()
        .items_center()
        .child(space("above"))
        .child(logo(128.0).key("logo").mt(32.0))
        .child(line(version(), theme::style(18.0, 25.0), theme::ink()).key("version").mt(6.0))
        .child(check.build(page.k).mt(12.0))
        .child(about.mt(56.0))
        .child(usage(app, page).mt(48.0))
        .child(links.mt(24.0))
        .child(space("below"))
        .child(row().key("end").w_full().px(12.0).justify_end().child(disclaimer).mb(12.0));
    let more = turn(&icons::CHEVRON_DOWN, t::about::more(), true);
    let foot = row().key("foot").w_full().h_full().items_end().justify_center().pb(12.0).child(more);
    el().child(column).child(foot.absolute(0.0, 0.0))
}

/// How often everyone did what.
fn usage(app: &Main, page: &mut Page) -> El {
    let passed = page.now - app.about.usage_at;
    let part = bounce((passed as f32 / COUNT_UP as f32).clamp(0.0, 1.0));
    if (0..COUNT_UP).contains(&passed) && !app.about.usage.is_empty() {
        page.wake_at(Some(page.now + 16));
    }
    let names = app.about.usage.iter().filter_map(|usage| {
        let name = match usage.kind.as_str() {
            "launch" => t::about::launches(),
            "gameLaunch" => t::about::game_launches(),
            "firstLaunch" => t::about::users(),
            "install_localization" => t::about::localizations(),
            "performance_apply" => t::about::tunings(),
            "p4k_download" => t::about::p4k_downloads(),
            _ => return None,
        };
        Some((usage, name))
    });
    let cards = names.enumerate().map(|(i, (usage, name))| {
        let unit = if usage.kind == "firstLaunch" { t::about::unit_users() } else { t::about::unit_times() };
        let count = grouped((usage.count as f64 * f64::from(part)) as u64);
        let count = row()
            .key("count")
            .items_end()
            .gap(4.0)
            .child(line(count, theme::style(20.0, 27.0), theme::ink()).key("number"))
            .child(line(unit, BODY, theme::ink()).key("unit").mb(2.0));
        let card = card(usage.kind.clone()).items_center().padding(12.0).gap(4.0).radius(12.0);
        let card = card.child(line(name, theme::style(13.0, 18.0), theme::muted()).key("name")).child(count);
        motion::item(card, i)
    });
    row().key("usage").gap(36.0).children(cards)
}

/// Falls onto its value and bounces off it, as Flutter's `bounceOut`.
fn bounce(part: f32) -> f32 {
    let arc = |from: f32, height: f32| 7.5625 * (part - from) * (part - from) + height;
    match part * 2.75 {
        at if at < 1.0 => arc(0.0, 0.0),
        at if at < 2.0 => arc(1.5 / 2.75, 0.75),
        at if at < 2.5 => arc(2.25 / 2.75, 0.9375),
        _ => arc(2.625 / 2.75, 0.984_375),
    }
}

/// `1234567` as `1,234,567`.
fn grouped(number: u64) -> String {
    let digits = number.to_string();
    let first = (digits.len() - 1) % 3 + 1;
    let (head, rest) = digits.split_at(first);
    rest.as_bytes().chunks(3).fold(head.to_owned(), |text, chunk| format!("{text},{}", String::from_utf8_lossy(chunk)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_read_well() {
        assert_eq!([0, 12, 999, 1000, 1_234_567].map(grouped), ["0", "12", "999", "1,000", "1,234,567"]);
    }

    #[test]
    fn counting_ends_on_the_number() {
        assert_eq!(bounce(0.0), 0.0);
        assert!((bounce(1.0) - 1.0).abs() < 1e-6);
        assert!((0..=100).all(|i| (0.0..=1.000_01).contains(&bounce(i as f32 / 100.0))));
    }
}
