//! Ways to support the developer.

use super::turn;
use crate::home::{Shot, open_link};
use crate::shell::picture;
use crate::state::{Main, Page};
use qrcodegen::{QrCode, QrCodeEcc};
use rune::{Color, El, Icon, Pixels, ScrollSpec, Tx, col, el, icon, row};
use sctoolbox_ui::i18n::t;
use sctoolbox_ui::theme::{self, BODY, SMALL};
use sctoolbox_ui::widgets::{self, Action, line, styled};
use sctoolbox_ui::{icons, motion};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::OnceLock;

const AVATAR: &str = "https://git.scbox.xkeyc.cn/avatars/\
    56a93334e892ba48f4fab453b8205624d661e4f7748cdb52bed47e5dc0c85de5?size=512";
const ALIPAY: &str = "https://qr.alipay.com/tsx16308c4uai0ticmz4j96";
const WECHAT: &str = "wxp://f2f0J40rTCX7Vt79yooWNbiqH3U6UmwGJkqjcAYnrv9OZVzKyS5_W6trp8mo3KP-CTQ5";
const QQ: &str = "https://i.qianbao.qq.com/wallet/sqrcode.htm?m=tenpay&f=wallet&a=1&u=3334969096&n=xkeyC&ac=\
    CAEQiK6etgwY8ZuKvgYyGOa1geWKqOaRiuS9jee7j-iQpeaUtuasvjgBQiAzY2Y4NWY3MDI1MWUxYWEwMGYyN2Q0OTM4Y2U2ODFlMw%3D%3D\
    _xxx_sign";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Way {
    #[default]
    Alipay,
    WeChat,
    Qq,
    Fps,
    Currency,
    GitHub,
}

fn fps() -> &'static Option<Pixels> {
    static FPS: OnceLock<Option<Pixels>> = OnceLock::new();
    FPS.get_or_init(|| widgets::decode_png(include_bytes!("../../../../assets/ic_hk_fps.png")))
}

pub fn page(app: &Main, page: &Page) -> El {
    let bubble = |key: &'static str, text: &'static str| {
        let (sharp, round) = (4.0, 18.0);
        let text = styled(text, theme::style(14.0, 20.0), theme::ink()).selectable(true);
        el().key(key)
            .px(16.0)
            .py(10.0)
            .corners([sharp, round, round, round])
            .fill(theme::accent().alpha(0.2))
            .child(text)
    };
    let avatar = match app.home.pictures.get(AVATAR) {
        Some(Shot::Here(avatar)) => el().size(50.0, 50.0).pixels(avatar),
        _ => el().size(50.0, 50.0).fill(theme::white(0.1)),
    };
    let talk = col()
        .key("talk")
        .grow(1.0)
        .min_w(0.0)
        .items_start()
        .gap(8.0)
        .child(bubble("thanks", t::donate::thanks()))
        .child(bubble("referral", t::donate::referral()));
    let message = row().key("message").w_full().gap(12.0).items_start();
    let message = message.child(avatar.key("avatar").radius(25.0)).child(talk);

    let brand = |glyph: &'static Icon, color: u32| icon(glyph, 24.0).color(Color::srgb(color));
    let ways = row()
        .key("ways")
        .gap(16.0)
        .child(way(app, Way::Alipay, "AliPay", brand(&icons::FA_ALIPAY, 0x16_77FF)))
        .child(way(app, Way::WeChat, "WeChat", brand(&icons::FA_WEIXIN, 0x07_C160)))
        .child(way(app, Way::Qq, "QQ", brand(&icons::FA_QQ, 0x12_B7F5)))
        .child(way(app, Way::Fps, "FPS", picture(fps(), 24.0, 24.0)))
        .child(way(app, Way::Currency, "aUEC", brand(&icons::FA_GAMEPAD, 0xFF_D700)))
        .child(way(app, Way::GitHub, "GitHub", brand(&icons::FA_GITHUB, 0xFF_FFFF)));
    let (key, chosen) = match app.about.way {
        Way::Alipay => ("alipay", code(t::donate::alipay(), ALIPAY)),
        Way::WeChat => ("wechat", code(t::donate::wechat(), WECHAT)),
        Way::Qq => ("qq", code("QQ", QQ)),
        Way::Fps => {
            let fps = picture(fps(), 128.0, 128.0);
            let (id, done) = ("FPS ID: 122289838", t::donate::fps_copied());
            ("fps", copied(page, fps, t::donate::fps(), id, "122289838", done, t::donate::fps_about()))
        }
        Way::Currency => {
            let (id, done) = (t::donate::player(), t::donate::player_copied());
            let about = t::donate::currency_about();
            ("currency", copied(page, game_logo(), t::donate::currency(), id, "xkeyC", done, about))
        }
        Way::GitHub => ("github", star()),
    };
    let chosen = el().key("chosen").w_full().min_h(300.0).child(motion::fade(chosen.key(key).w_full(), 0.3));
    let scrolled = app.about.scrolled.clone();
    col()
        .scroll(ScrollSpec::default())
        .on_scroll_offset(move |at| scrolled.set(at.offset[1]))
        .items_center()
        .px(24.0)
        .pt(8.0)
        .pb(48.0)
        .child(turn(&icons::CHEVRON_UP, t::common::back(), false))
        .child(line(t::donate::title(), theme::bold(24.0, 34.0), theme::ink()).key("title").mt(12.0))
        .child(message.mt(32.0))
        .child(ways.mt(32.0))
        .child(chosen.mt(24.0))
}

fn way(app: &Main, way: Way, name: &'static str, mark: El) -> El {
    let chosen = app.about.way == way;
    col()
        .key(name)
        .items_center()
        .px(16.0)
        .py(8.0)
        .gap(4.0)
        .radius(theme::RADIUS)
        .fill(theme::white(if chosen { 0.08 } else { 0.005 }))
        .border(1.0, theme::white(0.06))
        .role("radio")
        .label(name)
        .focusable(true)
        .hover_fill(theme::white(0.08))
        .on_press(move |app: &mut Main, _: &mut Tx| app.about.way = way)
        .child(mark.key("mark"))
        .child(line(name, SMALL, theme::ink()).key("name"))
}

fn game_logo() -> El {
    static LOGO: OnceLock<Option<Pixels>> = OnceLock::new();
    let logo = LOGO.get_or_init(|| widgets::decode_png(include_bytes!("../../../../assets/sc_logo.png")));
    picture(logo, 128.0, 128.0)
}

/// A name to send something to, with a button that copies it.
fn copied(
    page: &Page,
    mark: El,
    title: &'static str,
    id: &'static str,
    copy: &'static str,
    done: &'static str,
    about: &'static str,
) -> El {
    let press = move |app: &mut Main, tx: &mut Tx| {
        tx.copy(copy);
        app.notice = Some(done.into());
    };
    let name = row()
        .key("name")
        .padding(16.0)
        .gap(12.0)
        .center_y()
        .radius(8.0)
        .fill(theme::white(0.05))
        .child(line(id, theme::style(16.0, 22.0), theme::ink()).key("id"))
        .child(Action::new("copy", t::common::copy(), press).small().build(page.k));
    col()
        .items_center()
        .child(mark.key("mark"))
        .child(line(title, theme::bold(18.0, 26.0), theme::ink()).key("title").mt(16.0))
        .child(name.mt(8.0))
        .child(styled(about, BODY, theme::ink()).key("about").mt(22.0))
}

fn star() -> El {
    let button = row()
        .key("star")
        .px(19.0)
        .py(12.0)
        .gap(12.0)
        .center_y()
        .radius(theme::RADIUS)
        .fill(theme::white(0.06))
        .border(1.0, theme::white(0.06))
        .role("link")
        .label(t::donate::star_button())
        .focusable(true)
        .hover_fill(theme::white(0.1))
        .on_press(|_: &mut Main, tx: &mut Tx| open_link(tx, "https://github.com/StarCitizenToolBox/app"))
        .child(icon(&icons::FA_GITHUB, 16.0).color(theme::ink()))
        .child(line(t::donate::star_button(), BODY, theme::ink()).key("label"));
    col()
        .items_center()
        .pt(28.0)
        .child(icon(&icons::FA_GITHUB, 64.0).color(theme::ink()).key("mark"))
        .child(line(t::donate::star(), BODY, theme::ink()).key("about").mt(32.0))
        .child(button.mt(32.0))
}

/// What a phone pays with.
fn code(title: &'static str, content: &'static str) -> El {
    thread_local! {
        static CODES: RefCell<HashMap<&'static str, Option<Pixels>>> = RefCell::default();
    }
    let pixels = CODES.with_borrow_mut(|codes| codes.entry(content).or_insert_with(|| qr(content)).clone());
    let paper = el().key("paper").size(200.0, 200.0).padding(16.0).radius(8.0).fill(Color::WHITE);
    col()
        .items_center()
        .child(line(title, theme::bold(18.0, 26.0), theme::ink()).key("title"))
        .child(paper.child(picture(&pixels, 168.0, 168.0).key("code")).mt(16.0))
        .child(line(t::donate::note(), theme::style(16.0, 22.0), theme::ink()).key("note").mt(16.0))
}

/// A QR code with enough pixels for each of its squares to stay sharp.
pub fn qr(content: &str) -> Option<Pixels> {
    const SCALE: i32 = 12;
    let code = QrCode::encode_text(content, QrCodeEcc::Low).ok()?;
    let side = code.size() * SCALE;
    let dots = (0..side).flat_map(|y| (0..side).map(move |x| (x / SCALE, y / SCALE)));
    let rgba = dots.flat_map(|(x, y)| if code.get_module(x, y) { [0, 0, 0, 255] } else { [255; 4] });
    Some(Pixels::from_rgba(side as u32, side as u32, rgba.collect::<Vec<u8>>()))
}

impl Main {
    pub fn load_avatar(&mut self) {
        self.load_pictures(vec![AVATAR.into()]);
    }
}
