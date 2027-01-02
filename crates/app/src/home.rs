//! The first page: news, links, the server's state and the way to everything
//! else.

mod news;

use crate::plugins;
use crate::shell::{drawing, picture};
use crate::state::{Main, Page, Tab, connect};
use crate::web::Site;
use rune::{Color, El, Icon, Pixels, Tx, col, el, icon, row};
use sctoolbox_core::api::{Article, Festival, Placard, ServerStatus};
use sctoolbox_core::usage::Outcome;
use sctoolbox_ui::i18n::t;
use sctoolbox_ui::icons;
use sctoolbox_ui::motion::{self, Turns};
use sctoolbox_ui::theme::{self, BODY, SMALL};
use sctoolbox_ui::widgets::{self, Action, line, medallion, pill, press_card, row_card, wide_button};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

pub use news::{Open, Shot, dialog};

const RADIUS: f32 = 12.0;
/// The cards on the left, and the news.
const LEFT: f32 = 304.0;
const NEWS: (f32, f32) = (316.0, 386.0);

/// What the service tells about the game and the community.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Home {
    pub placard: Option<Placard>,
    pub server_status: Vec<ServerStatus>,
    /// Nearest first.
    pub festivals: Vec<Festival>,
    pub videos: Vec<Article>,
    pub articles: Vec<Article>,
    /// The channel a newer localization is out for.
    pub localization_update_channel: Option<String>,
    /// By address; `None` while it is on its way or can't be had.
    #[serde(skip)]
    pub pictures: HashMap<String, news::Shot>,
    /// There is no news, and not because they are on the way.
    news_failed: bool,
    #[serde(skip)]
    pub festival_turns: Turns,
    #[serde(skip)]
    pub video_turns: Turns,
    /// The pointer is on the videos: they stand still and show their arrows.
    #[serde(skip)]
    videos_held: bool,
    #[serde(skip)]
    pub open: Option<Open>,
}

impl Main {
    /// Asks the service for what the home page shows. What can't be had stays
    /// out.
    pub fn load_home(&self) {
        let (api, dns) = (self.api.clone(), self.internal_dns());
        let work = move || {
            let api = connect(&api, dns);
            std::thread::scope(|scope| {
                let (placard, status) = (scope.spawn(|| api.placard()), scope.spawn(|| api.server_status()));
                let festivals = scope.spawn(|| api.festivals());
                (api.news(), placard.join(), status.join(), festivals.join())
            })
        };
        self.run(work, |app, (news, placard, status, festivals), _| {
            let closed = app.config.as_ref().and_then(|config| config.closed_placard.clone());
            let wanted = |placard: &Placard| {
                placard.enable && (placard.always_show || closed.as_ref() != Some(&placard.version))
            };
            if let Some(placard) = placard.ok().and_then(log_failure) {
                app.home.placard = Some(placard).filter(wanted);
            }
            // What was there before is better than nothing.
            if let Some(status) = status.ok().and_then(log_failure) {
                app.home.server_status = status;
            }
            if let Some(festivals) = festivals.ok().and_then(log_failure) {
                app.home.festivals = sctoolbox_core::news::upcoming(festivals, motion::now());
                app.home.festival_turns.run();
            }
            let news = log_failure(news);
            app.home.news_failed = news.as_ref().is_none_or(|news| news.videos.is_empty());
            let Some(news) = news else { return };
            app.home.videos = news.videos.into_iter().take(6).collect();
            app.home.articles = news.articles;
            app.home.video_turns.run();
            app.load_pictures(app.home.videos.iter().filter_map(Article::cover).collect());
        });
    }

    pub fn load_server_status(&self) {
        let (api, dns) = (self.api.clone(), self.internal_dns());
        self.run(
            move || connect(&api, dns).server_status(),
            |app, status, _| {
                if let Some(status) = log_failure(status) {
                    app.home.server_status = status;
                }
            },
        );
    }

    fn close_placard(&mut self) {
        if let Some(placard) = self.home.placard.take() {
            self.change_config(|config| config.closed_placard = Some(placard.version));
        }
    }
}

fn log_failure<T>(result: anyhow::Result<T>) -> Option<T> {
    result.inspect_err(|error| tracing::warn!("home page: {error:#}")).ok()
}

pub fn page(app: &Main, page: &mut Page) -> El {
    let center = col()
        .key("center")
        .w_full()
        .items_center()
        .pt(64.0)
        .gap(30.0)
        .child(game_logo())
        .child(status(&app.home.server_status));
    let top =
        el().key("top").w_full().min_h(NEWS.1).child(center).child(left(app, page).absolute(24.0, 0.0)).child(
            el().key("news-place").absolute(page.window.0 - 78.0 - 24.0 - NEWS.0, 0.0).child(news::card(app, page)),
        );
    let found = if app.scanning { t::home::scanning().into() } else { t::home::scan_done(app.installs.len() as u64) };
    let content = col()
        .key("home-content")
        .w_full()
        .child(banner(app, page))
        .child(top)
        .child(install_row(app, page).mt(24.0))
        .child(row().w_full().justify_center().mt(8.0).child(line(found, BODY, theme::ink()).key("found")))
        .child(features(app));
    // In the middle while there is room, otherwise it scrolls.
    let scroll = col().key("home-scroll").w_full().max_h_full().shrink().scroll(rune::ScrollSpec::default());
    col().justify_center().child(scroll.child(content))
}

fn game_logo() -> El {
    static LOGO: OnceLock<Option<Pixels>> = OnceLock::new();
    let logo = LOGO.get_or_init(|| widgets::decode_png(include_bytes!("../../../assets/sc_logo.png")));
    picture(logo, 217.0, 260.0).key("game-logo")
}

fn banner(app: &Main, page: &Page) -> El {
    let Some(placard) = &app.home.placard else { return el().key("no-placard") };
    let details = placard.link.clone().map(|link| {
        let title = (placard.link_type == "doc").then(|| placard.title.clone());
        let open = move |app: &mut Main, tx: &mut Tx| match &title {
            Some(title) => app.read_document(title.clone(), link.clone()),
            None => open_link(tx, &link),
        };
        Action::new("placard-open", t::home::placard_details(), open).small().build(page.k)
    });
    let close = widgets::close_button(page.k, Main::close_placard).key("placard-close");
    let content = row_card("placard")
        .px(15.0)
        .h(64.0)
        .gap(12.0)
        .child(icon(&icons::INFO_SOLID, 16.0).color(theme::accent()))
        .child(line(placard.title.clone(), theme::bold(14.0, 20.0), theme::ink()).key("title"))
        .child(line(placard.content.clone(), BODY, theme::ink()).key("content"))
        .children(details)
        .children((!placard.always_show).then_some(close));
    row().key("placard-row").w_full().justify_center().mb(6.0).child(content)
}

/// Opens a page in the browser; a link that can't be opened is only logged.
pub fn open_link(tx: &mut Tx, link: &str) {
    if let Err(error) = tx.open_url(link) {
        tracing::warn!(%error, link, "link not opened");
    }
}

/// A small chevron at the end of a row that leads somewhere.
fn chevron(size: f32, alpha: f32) -> El {
    icon(&icons::CHEVRON_RIGHT, size).mirror_in_rtl().color(theme::white(alpha))
}

fn left(app: &Main, page: &mut Page) -> El {
    static DPS: OnceLock<Option<Pixels>> = OnceLock::new();
    static UEX: OnceLock<Option<Pixels>> = OnceLock::new();
    static RSI: OnceLock<Option<Pixels>> = OnceLock::new();
    let rsi = drawing(&RSI, include_bytes!("../../../assets/rsi.svg"), 63.0, 18.0).pixels_tint(theme::ink()).mr(4.0);
    let uex = drawing(&UEX, include_bytes!("../../../assets/uex.svg"), 42.0, 18.0).mr(12.0);
    let dps = DPS.get_or_init(|| widgets::decode_png(include_bytes!("../../../assets/dps.png")));
    let dps = picture(dps, 20.0, 20.0).mr(12.0);

    let site = |key: &'static str, mark: El, title: &'static str, about: &'static str, link: &'static str| {
        let text = col()
            .key("text")
            .grow(1.0)
            .min_w(0.0)
            .gap(4.0)
            .child(row().key("head").center_y().child(mark.key("mark")).child(line(title, BODY, theme::ink())))
            .children((!about.is_empty()).then(|| line(about, SMALL, theme::muted()).key("about")));
        let card = press_card(row_card(key), title, move |app: &mut Main, tx| {
            let counted = match key {
                "rsi" => "webLocalization_rsi",
                "uex" => "webLocalization_uex",
                _ => "webLocalization_dps",
            };
            app.usage.count(counted, Outcome::Begun, None);
            app.open_site(Site { id: key, title, url: link }, tx);
        })
        .w_full()
        .h(56.0)
        .px(8.0)
        .gap(12.0)
        .radius(RADIUS)
        .child(text)
        .child(chevron(14.0, 0.6));
        motion::lean(card, key, (LEFT - 24.0, 56.0), RADIUS)
    };
    let browser = |key: &'static str, glyph: &'static Icon, name: &'static str, link: &'static str| {
        wide_button(key, glyph, 18.0, (42.0, 33.0), name, move |_: &mut Main, tx| open_link(tx, link))
    };
    const ADDONS: &str = "https://addons.mozilla.org/zh-CN/firefox/addon/%E6%98%9F%E9%99%85%E5%85%AC%E6%B0%91%E7%9B%92%E5%AD%90%E6%B5%8F%E8%A7%88%E5%99%A8%E6%8B%93%E5%B1%95/";
    let browsers = row()
        .key("browsers")
        .gap(12.0)
        .child(browser(
            "chrome",
            &icons::FA_CHROME,
            "Chrome",
            "https://chrome.google.com/webstore/detail/gocnjckojmledijgmadmacoikibcggja",
        ))
        .child(browser(
            "edge",
            &icons::FA_EDGE,
            "Edge",
            "https://microsoftedge.microsoft.com/addons/detail/lipbbcckldklpdcpfagicipecaacikgi",
        ))
        .child(browser("firefox", &icons::FA_FIREFOX_BROWSER, "Firefox", ADDONS))
        .child(browser(
            "github",
            &icons::FA_GITHUB,
            "GitHub",
            "https://github.com/StarCitizenToolBox/StarCitizenBoxBrowserEx",
        ));
    let links = col()
        .key("links")
        .w_full()
        .padding(12.0)
        .gap(12.0)
        .radius(RADIUS)
        .fill(theme::white(0.03))
        .child(site("rsi", rsi, t::home::site_rsi(), "", "https://robertsspaceindustries.com"))
        .child(site("uex", uex, "UEX", t::home::site_uex_about(), "https://uexcorp.space/?set_lang=zh_CN"))
        .child(site("dps", dps, t::home::site_dps(), t::home::site_dps_about(), "https://www.erkul.games"))
        .child(line(t::home::browser_extensions(), BODY, theme::ink()).key("browsers-label"))
        .child(browsers);
    col().key("left").w(LEFT).gap(16.0).child(links).children(news::festival(app, page))
}

fn status(services: &[ServerStatus]) -> El {
    const SIZE: (f32, f32) = (340.0, 44.0);
    let lamps = services.iter().enumerate().map(|(i, service)| {
        let name = match service.name.as_str() {
            "Platform" => t::home::status_platform(),
            "Persistent Universe" => t::home::status_universe(),
            "Electronic Access" => t::home::status_access(),
            "Arena Commander" => t::home::status_arena(),
            other => other,
        };
        let color = match service.status.as_str() {
            "operational" => Color::srgb(0x00_8000),
            "maintenance" => theme::accent(),
            "degraded" | "partial" => theme::caution(),
            _ => theme::bad(),
        };
        row()
            .key(format!("service{i}"))
            .gap(5.0)
            .center_y()
            .label(format!("{name}: {}", service.status))
            .child(el().key("lamp").size(12.0, 12.0).radius(6.0).fill(color))
            .child(line(name, theme::style(13.0, 18.0), theme::ink()))
    });
    let card = press_card(row_card("status"), t::home::server_status(), |app: &mut Main, tx| {
        let url = "https://status.robertsspaceindustries.com/";
        app.open_site(Site { id: "status", title: t::home::server_status(), url }, tx);
    });
    let card = card.size(SIZE.0, SIZE.1).px(12.0).radius(RADIUS).justify_between();
    if services.is_empty() {
        // Until it is known, and where it can't be had.
        return card.justify_center().child(widgets::busy(theme::kit(), 20.0));
    }
    let card = card
        .child(line(t::home::status_label(), BODY, theme::ink()).key("label"))
        .children(lamps)
        .child(chevron(12.0, 0.4));
    motion::lean(card, "status", SIZE, RADIUS)
}

/// The installation everything on this page is about.
fn install_row(app: &Main, page: &mut Page) -> El {
    let options = app.installs.iter().map(|path| (path.clone(), path.clone()));
    let none = || vec![(String::new(), t::home::not_installed().into())];
    let options: Vec<_> = if app.installs.is_empty() { none() } else { options.collect() };
    let choose = widgets::select(
        page.k,
        &mut page.layer,
        &app.menus,
        |app: &mut Main| &mut app.menus,
        "install",
        t::home::install_location(),
        &app.install,
        options,
        None,
        |app: &mut Main, path, _| app.install = path.into(),
    );
    let tool = |key, glyph, label, press: fn(&mut Main)| {
        wide_button(key, glyph, 16.0, (50.0, 40.0), label, move |app, _| press(app))
    };
    row()
        .key("install-row")
        .w_full()
        .px(24.0)
        .center_y()
        .child(line(t::home::install_label(), BODY, theme::ink()).key("label").mr(12.0))
        .child(tool("folders", &icons::SETTINGS, t::home::folders(), |app| app.open_guide()))
        .children((!app.install.is_empty()).then(|| {
            let open = |app: &mut Main, tx: &mut Tx| app.show_folder(&PathBuf::from(&app.install), tx);
            let label = t::downloads::open_folder();
            wide_button("open-folder", &icons::FOLDER_OPEN, 16.0, (50.0, 40.0), label, open).ml(6.0)
        }))
        .child(el().key("choose").grow(1.0).min_w(0.0).ml(6.0).mr(12.0).child(choose))
        .child(tool("input-method", &icons::KEYBOARD_CLASSIC, t::home::input_method(), |app| app.open_input_method()))
        .child(tool("scan", &icons::REFRESH, t::home::scan(), |app| app.scan()).ml(12.0))
}

fn features(app: &Main) -> El {
    let [localization, downloads] = [
        feature(
            "localization",
            &icons::LOCALE_LANGUAGE,
            t::localization::title(),
            t::home::localization_about(),
            app.home.localization_update_channel.clone(),
            |app, _| app.open_localization(),
        ),
        feature(
            "download-manager",
            &icons::INSTALLATION,
            t::downloads::title(),
            t::home::downloads_about(),
            None,
            |app, _| app.open(Tab::Downloads),
        ),
    ];
    // The first row is the one of the versions before. Plugins that come with
    // the app stand between the app's own.
    let plugins = plugins::on_home(app).into_iter().map(|spot| {
        let id = spot.id.clone();
        let open = move |app: &mut Main, tx: &mut Tx| app.enter_plugin(&id, plugins::Way::List, tx);
        let about = spot.off.map_or(spot.about, Into::into);
        let card = feature(format!("plugin-{}", spot.id), spot.picture, &spot.name, &about, None, open);
        let place = ["game-doctor", "", "performance", ""].iter().position(|known| *known == spot.id);
        (place.unwrap_or(4), if spot.off.is_some() { card.opacity(plugins::DIM) } else { card })
    });
    let mut cards: Vec<(usize, El)> = [(1, localization), (3, downloads)].into_iter().chain(plugins).collect();
    cards.sort_by_key(|(place, _)| *place);
    let mut cards = cards.into_iter().map(|(_, card)| card).peekable();
    let mut rows = Vec::new();
    while cards.peek().is_some() {
        let mut row = row().key(format!("row{}", rows.len())).w_full().gap(12.0);
        for place in 0..3 {
            let empty = || el().key(format!("empty{place}")).grow(1.0).w(0.0).padding(12.0);
            row = row.child(cards.next().unwrap_or_else(empty));
        }
        rows.push(row);
    }
    col().key("features").w_full().padding(24.0).gap(12.0).children(rows)
}

fn feature(
    key: impl Into<String>,
    glyph: &'static Icon,
    title: &str,
    about: &str,
    badge: Option<String>,
    press: impl Fn(&mut Main, &mut Tx) + 'static,
) -> El {
    let text = col()
        .key("text")
        .grow(1.0)
        .min_w(0.0)
        .gap(4.0)
        .child(line(title, theme::style(18.0, 26.0), theme::ink()).key("title"))
        .child(line(about, BODY, theme::muted()).key("about"));
    press_card(row_card(key), title, press)
        .grow(1.0)
        .w(0.0)
        .min_w(0.0)
        .h(120.0)
        .padding(12.0)
        .radius(RADIUS)
        .child(medallion(glyph, 48.0).mr(24.0))
        .child(text)
        .children(badge.map(|badge| pill(badge, theme::bad()).key("badge")))
        .child(chevron(16.0, 1.0).ml(12.0))
}
