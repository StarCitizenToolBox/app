//! The community's videos and articles, and the verse's festivals.

use super::{LEFT, NEWS, RADIUS, chevron, open_link};
use crate::shell::{drawing, picture};
use crate::state::{Main, Page, connect};
use rune::{Color, El, Icon, Pixels, Tx, col, el, icon, row};
use rune_kit::Callout;
use sctoolbox_core::api::{Article, Festival};
use sctoolbox_core::news::Block;
use sctoolbox_ui::i18n::{self, t};
use sctoolbox_ui::theme::{self, BODY, DIALOG_TITLE, SMALL};
use sctoolbox_ui::widgets::{self, Action, Dialog, back_button, line, styled};
use sctoolbox_ui::{icons, motion};
use std::sync::OnceLock;

/// A picture from the net.
pub enum Shot {
    Loading,
    Here(Pixels),
    Missing,
}

/// Of the window, for what is read over it.
const WIDTH: f32 = 0.72;

/// The dialog over the home page.
pub enum Open {
    Article(Article),
    /// An announcement's: its title and address, and what it says once that is
    /// there.
    Document(String, String, Option<Result<Vec<Block>, String>>),
    Festivals,
}

impl Main {
    fn read(&mut self, article: Article) {
        let pictures = article.blocks().into_iter().filter_map(|block| match block {
            Block::Image(url) => Some(url),
            _ => None,
        });
        self.load_pictures(pictures.take(30).collect());
        self.home.open = Some(Open::Article(article));
    }

    pub fn read_document(&mut self, title: String, url: String) {
        self.home.open = Some(Open::Document(title, url.clone(), None));
        let own = url.clone();
        let (api, dns) = (self.api.clone(), self.internal_dns());
        let work = move || connect(&api, dns).document(&url);
        self.run(work, move |app, document: anyhow::Result<_>, _| {
            let Some(Open::Document(_, url, shown)) = &mut app.home.open else { return };
            if *url != own {
                return;
            }
            let document = document.map_err(|error| format!("{error:#}"));
            let pictures = document.iter().flatten().filter_map(|block| match block {
                Block::Image(url) => Some(url.clone()),
                _ => None,
            });
            let pictures = pictures.take(30).collect();
            shown.replace(document);
            app.load_pictures(pictures);
        });
    }

    /// Those that aren't there yet, or couldn't be had before.
    pub fn load_pictures(&mut self, urls: Vec<String>) {
        /// Large enough for a dialog on a dense screen.
        const SIDE: u32 = 1600;
        for url in urls {
            if matches!(self.home.pictures.get(&url), Some(Shot::Loading | Shot::Here(_))) {
                continue;
            }
            self.home.pictures.insert(url.clone(), Shot::Loading);
            let (api, dns, address) = (self.api.clone(), self.internal_dns(), url.clone());
            let work = move || {
                let file = connect(&api, dns).picture(&address);
                let file = file.inspect_err(|error| tracing::warn!("no picture: {error:#}")).ok()?;
                rune::image::decode_embedded_raster_rgba(&file, SIDE, 64 << 20)
            };
            self.run(work, |app, decoded, _| {
                let here = |(width, height, rgba)| Shot::Here(Pixels::from_rgba(width, height, rgba));
                app.home.pictures.insert(url, decoded.map_or(Shot::Missing, here));
            });
        }
    }
}

/// The forum's square brackets take less room.
fn title(article: &Article) -> String {
    article.title.replace('【', "[ ").replace('】', " ] ")
}

pub fn card(app: &Main, page: &mut Page) -> El {
    let rows = app.home.articles.iter().enumerate().map(|(i, article)| {
        let (key, article) = (format!("article{i}"), article.clone());
        let opened = article.clone();
        let item = row()
            .key(key.clone())
            .w_full()
            .h(25.0)
            .px(12.0)
            .center_y()
            .radius(RADIUS)
            .role("button")
            .label(article.title.clone())
            .focusable(true)
            .on_press(move |app: &mut Main, _: &mut Tx| app.read(opened.clone()))
            .child(source(&article.link).mr(6.0))
            .child(line(title(&article), theme::style(12.2, 17.0), theme::ink()).key("title").grow(1.0).mr(12.0))
            .child(chevron(12.0, 0.4));
        motion::lean(item, &key, (NEWS.0, 25.0), RADIUS)
    });
    let list = col().key("articles").w_full().pt(1.0).pb(12.0).children(rows);
    col()
        .key("news")
        .size(NEWS.0, NEWS.1)
        .radius(RADIUS)
        .clip_rounded(RADIUS)
        .fill(theme::white(0.1))
        .scroll(rune::ScrollSpec::default())
        .child(videos(app, page))
        .child(list)
}

fn missing() -> El {
    icon(&icons::PICTURE, 32.0).color(theme::white(0.3))
}

/// The site an article is on.
fn source(link: &str) -> El {
    static TIEBA: OnceLock<Option<Pixels>> = OnceLock::new();
    if link.starts_with("https://tieba.baidu.com") {
        drawing(&TIEBA, include_bytes!("../../../../assets/tieba.svg"), 14.0, 14.0)
    } else if link.starts_with("https://www.bilibili.com") {
        icon(&icons::FA_BILIBILI, 14.0).color(Color::srgb(0x00_A1D6))
    } else {
        icon(&icons::FA_RSS, 14.0).color(theme::ink())
    }
}

fn videos(app: &Main, page: &mut Page) -> El {
    const SIZE: (f32, f32) = (NEWS.0, 210.0);
    let videos = &app.home.videos;
    if videos.is_empty() {
        let here = if app.home.news_failed { missing() } else { widgets::busy(page.k, 32.0) };
        return el().key("videos").size(SIZE.0, SIZE.1).center().fill(theme::white(0.1)).child(here);
    }
    let turns = &app.home.video_turns;
    page.wake_at(turns.next(page.now));
    let frame = turns.frame(SIZE, videos.len(), page.now, |i| {
        let video = videos[i].clone();
        let cover = video.cover().and_then(|url| app.home.pictures.get(&url));
        let cover = match cover {
            // As high as there is room; what is wider than the card is cut.
            Some(Shot::Here(pixels)) => {
                let (wide, high) = pixels.size();
                let width = (180.0 * wide as f32 / high.max(1) as f32).min(SIZE.0);
                el().size(width, 180.0).pixels_fit(pixels, rune::SurfaceFit::Fill)
            }
            Some(Shot::Missing) => missing(),
            _ => widgets::busy(page.k, 32.0),
        };
        let cover = el().size(SIZE.0, 180.0).center().child(cover.key("picture"));
        let caption = line(format!("{}. {}", i + 1, video.title), SMALL, theme::ink());
        col()
            .role("button")
            .label(video.title.clone())
            .focusable(true)
            .on_press(move |app: &mut Main, _: &mut Tx| app.read(video.clone()))
            .child(cover.key("cover"))
            .child(row().key("caption").w_full().h(30.0).px(6.0).center_y().fill(Color::BLACK).child(caption))
    });
    let held = app.home.videos_held;
    let arrow = |key: &'static str, glyph: &'static Icon, label: &'static str, left: f32, by: i64| {
        el().key(key)
            .absolute(left, (SIZE.1 - 28.0) / 2.0)
            .size(28.0, 28.0)
            .center()
            .radius(theme::RADIUS)
            .fill(Color::BLACK.alpha(0.3))
            .role("button")
            .label(label)
            .opacity(if held { 1.0 } else { 0.0 })
            .on_press(move |app: &mut Main, _: &mut Tx| app.home.video_turns.step(by))
            .child(icon(glyph, 24.0).color(theme::white(0.8)))
    };
    let leaning = motion::lean(el().key("turning").size(SIZE.0, SIZE.1).child(frame), "videos", SIZE, 0.0);
    el().key("videos")
        .size(SIZE.0, SIZE.1)
        .on_hover_change(|app: &mut Main, inside, _| {
            app.home.videos_held = inside;
            app.home.video_turns.hold(inside);
        })
        .child(leaning)
        .child(arrow("previous", &icons::CHEVRON_LEFT, t::home::previous(), 8.0, -1))
        .child(arrow("next", &icons::CHEVRON_RIGHT, t::home::next(), SIZE.0 - 36.0, 1))
}

/// The festivals ahead, one after the other.
pub fn festival(app: &Main, page: &mut Page) -> Option<El> {
    const SIZE: (f32, f32) = (LEFT, 78.0);
    let festivals: Vec<&Festival> = app.home.festivals.iter().take(6).collect();
    if festivals.is_empty() {
        return None;
    }
    // The clock on it runs.
    page.wake_at(Some((page.now / 1000 + 1) * 1000));
    let turns = &app.home.festival_turns;
    let inner = (SIZE.0 - 24.0, 62.0);
    let frame = turns.frame(inner, festivals.len(), page.now, |i| {
        let festival = festivals[i];
        let text = col()
            .key("text")
            .items_center()
            .gap(3.0)
            .child(line(festival.name.clone(), theme::style(15.0, 21.0), theme::ink()).key("name"))
            .child(countdown(festival.time, page.now));
        row()
            .center_y()
            .justify_evenly()
            .children(round(&festival.icon, 48.0))
            .child(text)
            .child(chevron(14.0, 0.6).ml(12.0))
    });
    let card = widgets::press_card(widgets::row_card("festival"), t::home::festivals(), |app: &mut Main, _| {
        app.home.open = Some(Open::Festivals);
    });
    let card = card.size(SIZE.0, SIZE.1).px(12.0).radius(RADIUS).child(frame.key("turning"));
    Some(motion::lean(card, "festival", SIZE, RADIUS))
}

/// A festival's emblem; the list may name one that came after this version.
fn round(name: &str, size: f32) -> Option<El> {
    macro_rules! emblems {
        ($($name:literal),*) => {
            [$(($name, include_bytes!(concat!("../../../../assets/countdown/", $name)) as &[u8])),*]
        };
    }
    static ALL: OnceLock<Vec<(&'static str, Option<Pixels>)>> = OnceLock::new();
    let all = ALL.get_or_init(|| {
        let files = emblems![
            "alen.png",
            "bar_citizen.png",
            "citizencon.png",
            "coramor.png",
            "ff.png",
            "fortuna.png",
            "iae.png",
            "ilw.png",
            "luminalia.png",
            "pirate.png",
            "red.png"
        ];
        files.into_iter().map(|(name, file)| (name, widgets::decode_png(file))).collect()
    });
    let (_, pixels) = all.iter().find(|(known, _)| *known == name)?;
    Some(picture(pixels, size, size).key("emblem").radius(size / 2.0))
}

/// Days, hours, minutes and seconds until `time`.
fn countdown(time: i64, now: i64) -> El {
    let left = (time - now) / 1000;
    if left <= 0 {
        let going = line(t::home::festival_now(), theme::bold(18.0, 26.0), Color::srgb(0x20_DC59));
        return going.key("countdown");
    }
    let (days, hours) = (left / 86_400, left / 3600 % 24);
    let color = if days < 30 { Color::srgb(0xF0_B35A) } else { theme::ink() };
    let clock = format!("{hours:02}:{:02}:{:02}", left / 60 % 60, left % 60);
    row()
        .key("countdown")
        .center_y()
        .gap(10.0)
        .child(line(t::home::festival_days(days).trim(), theme::style(24.0, 32.0), color).key("days"))
        .child(line(clock, BODY, theme::ink()).key("clock"))
}

pub fn dialog(app: &Main, page: &mut Page) {
    let close = |app: &mut Main| app.home.open = None;
    let dialog = match &app.home.open {
        None => return,
        Some(Open::Article(article)) => read(app, page, article),
        Some(Open::Document(title, url, text)) => document(app, page, title, url, text.as_ref()),
        Some(Open::Festivals) => festivals(app, page),
    };
    page.layer.push(dialog.build(page.window, close));
}

fn link(text: String, url: String) -> El {
    let label = text.clone();
    let link = styled(text, theme::style(14.0, 22.0), theme::accent()).role("link").label(label);
    link.focusable(true).on_press(move |_: &mut Main, tx: &mut Tx| open_link(tx, &url))
}

fn read(app: &Main, page: &Page, article: &Article) -> Dialog {
    let published = sctoolbox_plugins::locale::stamp(i18n::locale().id, &article.published);
    let about = [article.author.trim().to_owned(), article.tag.trim().to_owned(), published];
    let about = about.into_iter().filter(|text| !text.is_empty()).enumerate();
    let about = about.map(|(i, text)| line(text, SMALL, theme::muted()).key(format!("about{i}")));
    sheet(page, &article.title, &article.link)
        .child(row().key("about").w_full().px(12.0).gap(10.0).children(about))
        .child(blocks(app, page, article.blocks()))
}

fn document(app: &Main, page: &Page, title: &str, url: &str, text: Option<&Result<Vec<Block>, String>>) -> Dialog {
    sheet(page, title, url).child(match text {
        None => row().key("waits").w_full().h(120.0).center().child(widgets::busy(page.k, 32.0)),
        Some(Ok(text)) => blocks(app, page, text.clone()),
        Some(Err(error)) => col().key("failed").w_full().child(Callout::danger().title(error.clone()).build(page.k)),
    })
}

fn blocks(app: &Main, page: &Page, blocks: Vec<Block>) -> El {
    let width = page.window.0 * WIDTH;
    let blocks = blocks.into_iter().enumerate().map(|(i, block)| {
        let block = match block {
            Block::Heading(text) => styled(text, theme::bold(18.0, 26.0), theme::ink()),
            Block::Text(text) => styled(text, theme::style(14.0, 22.0), theme::ink()).selectable(true),
            Block::Link { text, url } => link(text, url),
            Block::Video(Some(url)) => link(t::home::play_video().into(), url),
            Block::Video(None) => styled(t::home::video_in_post(), theme::style(14.0, 22.0), theme::muted()),
            Block::Image(url) => match app.home.pictures.get(&url) {
                Some(Shot::Here(pixels)) => {
                    let (wide, high) = pixels.size();
                    let scale = ((width - 72.0) / wide as f32).min(1.0);
                    el().size(wide as f32 * scale, high as f32 * scale).radius(theme::RADIUS).pixels(pixels)
                }
                Some(Shot::Loading) => el().size(48.0, 48.0).center().child(widgets::busy(page.k, 24.0)),
                // Also those of a very long post that aren't loaded.
                Some(Shot::Missing) | None => el().size(48.0, 48.0).center().child(missing()),
            },
        };
        block.key(format!("block{i}"))
    });
    col().key("text").w_full().px(12.0).pt(12.0).gap(12.0).children(blocks)
}

/// What is read over the home page, with the way to where it comes from.
fn sheet(page: &Page, title: &str, link: &str) -> Dialog {
    let link = link.to_owned();
    let original = Action::new("original", t::home::open_original(), move |_: &mut Main, tx| open_link(tx, &link));
    let close = Action::new("close", t::common::close(), |app: &mut Main, _| app.home.open = None).primary();
    Dialog::new("article", title, page.window.0 * WIDTH)
        .max_height(page.window.1 * 0.82)
        .action(original.build(page.k))
        .action(close.build(page.k))
}

/// The least width of a festival's card.
const FESTIVAL: f32 = 220.0;

fn festivals(app: &Main, page: &mut Page) -> Dialog {
    page.wake_at(Some((page.now / 1000 + 1) * 1000));
    let width = page.window.0 * 0.65;
    // Three in a row as in v3, fewer where the time left wouldn't fit.
    let room = width - 48.0 - 24.0;
    let count = ((room + 12.0) / (FESTIVAL + 12.0)).floor().clamp(1.0, 3.0);
    let cell = (room - 12.0 * (count - 1.0)) / count;
    let cards = app.home.festivals.iter().enumerate().map(|(i, festival)| {
        let text = col()
            .key("text")
            .min_w(0.0)
            .shrink()
            .child(line(festival.name.clone(), BODY, theme::ink()).key("name"))
            .child(countdown(festival.time, page.now));
        let emblem = round(&festival.icon, 38.0).unwrap_or_else(|| el().size(38.0, 38.0));
        let card = widgets::row_card(format!("festival{i}")).w(cell).padding(12.0).gap(12.0).radius(RADIUS);
        motion::item(card.child(emblem).child(text), i)
    });
    let back = back_button(|app: &mut Main, _| app.home.open = None);
    let title = row()
        .center_y()
        .ml(-1.0)
        .gap(10.0)
        .child(back)
        .child(line(t::home::festivals(), DIALOG_TITLE, theme::ink()).key("text"));
    let note = styled(t::home::festivals_note(), theme::style(13.0, 18.0), theme::white(0.3));
    Dialog::with_title("festivals", title, width)
        .child(row().key("cards").w_full().flex_wrap().px(12.0).gap(12.0).children(cards))
        .child(note.key("note").px(12.0).pt(12.0))
}
