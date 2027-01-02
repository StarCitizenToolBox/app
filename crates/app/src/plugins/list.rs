//! The list of installed plugins, and the catalogue.

use super::cover::{Cover, SHAPE};
use super::draw::glyph;
use super::fetch::working;
use super::pins::{self, DIM};
use super::window::Way;
use super::{Ask, Fetched, Leave, channel_name, server, unfit};
use crate::state::{Main, Page};
use rune::{El, Icon, ScrollSpec, SurfaceFit, Tx, col, el, icon, row};
use rune_kit::{Callout, IconButton, IconButtonVariant, Menu, MenuItem, MenuState, Placement, TextInput};
use sctoolbox_plugins::Channel;
use sctoolbox_plugins::catalogue::Release;
use sctoolbox_plugins::manifest::Source;
use sctoolbox_plugins::package::Package;
use sctoolbox_plugins::store::{Item, Problem, WorkerState};
use sctoolbox_ui::i18n::{self, t};
use sctoolbox_ui::icons;
use sctoolbox_ui::theme::{self, SMALL, SUBTITLE};
use sctoolbox_ui::widgets::{self, Action, card, icon_button, line, note, styled};
use std::sync::Arc;

/// Shown while nothing is installed, also without a network.
struct Recommended {
    id: &'static str,
    icon: &'static Icon,
    name: &'static str,
    about: &'static str,
}

fn recommended() -> [Recommended; 3] {
    [
        Recommended {
            id: "keybindings",
            icon: &icons::KEYBOARD_CLASSIC,
            name: t::plugins::keybindings(),
            about: t::plugins::keybindings_about(),
        },
        Recommended {
            id: "log-analyzer",
            icon: &icons::ANALYTICS_LOGO,
            name: t::plugins::log_analyzer(),
            about: t::plugins::log_analyzer_about(),
        },
        Recommended {
            id: "game-repair",
            icon: &icons::REPAIR,
            name: t::plugins::game_repair(),
            about: t::plugins::game_repair_about(),
        },
    ]
}

pub fn page(app: &Main, page: &mut Page) -> El {
    let plugins = &app.plugins;
    let updates = plugins.items.iter().filter(|item| item.update.is_some()).count();
    let count = t::plugins::installed_count(plugins.items.len() as u64);
    let title = col()
        .key("title")
        .grow(1.0)
        .min_w(0.0)
        .child(styled(t::nav::plugins(), theme::TITLE, theme::ink()).key("name"))
        .child(note(count).key("count"));
    let all = (updates > 0).then(|| {
        let update = |app: &mut Main, _: &mut Tx| {
            let waiting = app.plugins.items.iter().filter(|item| item.update.is_some());
            let waiting: Vec<_> = waiting.map(|item| (item.id.clone(), item.channel)).collect();
            waiting.iter().for_each(|(id, channel)| app.get_plugin(id, *channel));
        };
        let label = t::plugins::update_count(updates as u64);
        Action::new("update-all", label, update).icon(&icons::SYNC).build(page.k)
    });
    let install = Action::new("install", t::plugins::install(), |app: &mut Main, tx: &mut Tx| {
        app.browse(app.plugins.channel, tx);
    });
    let head = row()
        .key("head")
        .w_full()
        .center_y()
        .gap(10.0)
        .child(title)
        .children(all)
        .child(install.icon(&icons::ADD).primary().build(page.k))
        .child(page_menu(app, page));
    let (columns, width) = columns(page, crate::shell::RAIL);
    let body = if plugins.items.is_empty() {
        let cards = recommended().into_iter().map(|plugin| recommend(app, page, width, plugin)).collect();
        let welcome = note(t::plugins::empty());
        col().key("empty").w_full().gap(14.0).child(welcome.key("welcome")).child(grid(columns, cards))
    } else {
        let cards = plugins.items.iter().map(|item| installed(app, page, width, item)).collect();
        grid(columns, cards).key("installed")
    };
    col().scroll(ScrollSpec::default()).px(16.0).pt(12.0).pb(16.0).gap(16.0).child(head).child(body)
}

/// The three dots that open a menu.
fn dots(page: &Page, label: &str) -> El {
    let button = IconButton::new(&icons::MORE).label(label.to_owned()).help(label.to_owned());
    button.variant(IconButtonVariant::Ghost).build(page.k).size(32.0, 32.0)
}

fn page_menu(app: &Main, page: &mut Page) -> El {
    let label = t::plugins::more();
    let refresh = MenuItem::new(t::common::refresh()).key("refresh").icon(&icons::REFRESH);
    let mut menu = Menu::new("plugins-menu")
        .label(label)
        .trigger(dots(page, label))
        .placement(Placement::BottomEnd)
        .open_state(&app.plugins.list_menu, |app: &mut Main| &mut app.plugins.list_menu)
        .item(refresh.on_select(|app: &mut Main| app.refresh_plugins()));
    if app.plugins.developer {
        let folder = MenuItem::new(t::plugins::open_dev_folder()).key("dev-folder").icon(&icons::FOLDER_OPEN);
        menu = menu.item(folder.on_select_tx(|app: &mut Main, tx: &mut Tx| app.open_dev_folder(tx)));
    }
    row().key("more").shrink_by(0.0).child(menu.build(page.k, &mut page.layer))
}

/// Everything that isn't opening it.
fn card_menu(app: &Main, page: &mut Page, item: &Item) -> El {
    static CLOSED: MenuState = MenuState::new();
    let entry = |key: &str, label: &str, glyph| MenuItem::new(label).key(key).icon(glyph);
    let (own, label) = (item.id.clone(), t::plugins::more_of(pins::name(item)));
    let mut menu = Menu::new(format!("plugin-menu-{}", item.id))
        .label(label.clone())
        .trigger(dots(page, &label))
        .placement(Placement::BottomEnd)
        .open_state(app.plugins.card_menus.get(&item.id).unwrap_or(&CLOSED), move |app: &mut Main| {
            app.plugins.card_menus.entry(own.clone()).or_default()
        });
    let (id, pinned) = (item.id.clone(), app.plugins.pins.contains(&item.id));
    let pin = if pinned { t::plugins::unpin() } else { t::plugins::pin() };
    let pin = entry("pin", pin, &icons::PINNED).on_select(move |app: &mut Main| app.pin_plugin(&id, !pinned));
    let id = item.id.clone();
    let settings = entry("settings", t::plugins::settings(), &icons::SETTINGS)
        .on_select(move |app: &mut Main| app.plugins.dialog = Some(Ask::Settings(id.clone())));
    menu = menu.item(pin).item(settings);
    if item.channel == Channel::Dev {
        let reload = entry("reload", t::plugins::reload(), &icons::REFRESH);
        menu = menu.item(reload.on_select(|app: &mut Main| app.refresh_dev()));
    }
    if let Some(release) = &item.update {
        let (id, channel) = (item.id.clone(), item.channel);
        let update = entry("get", &t::plugins::update_to(&release.version), &icons::SYNC);
        menu = menu.item(update.on_select(move |app: &mut Main| app.get_plugin(&id, channel)));
    }
    menu = menu.separator();
    if item.enabled {
        let id = item.id.clone();
        let off = entry("disable", t::plugins::disable(), &icons::POWER_BUTTON);
        menu = menu.item(off.on_select_tx(move |app: &mut Main, tx: &mut Tx| app.leaves(&id, Leave::TurnOff, tx)));
    }
    // One in development goes with its folder.
    if item.channel == Channel::Dev {
        let folder = entry("folder", t::plugins::open_dev_folder(), &icons::FOLDER_OPEN);
        menu = menu.item(folder.on_select_tx(|app: &mut Main, tx: &mut Tx| app.open_dev_folder(tx)));
    } else {
        let id = item.id.clone();
        let remove = entry("remove", t::plugins::remove(), &icons::DELETE).danger(true);
        menu = menu.item(remove.on_select(move |app: &mut Main| {
            app.plugins.dialog = Some(Ask::Remove(id.clone()));
        }));
    }
    row().key("more").shrink_by(0.0).mr(-4.0).child(menu.build(page.k, &mut page.layer))
}

/// The narrowest card, and the room between them.
const CARD: f32 = 320.0;
pub(super) const GAP: f32 = 12.0;

/// As many cards in a row as fit, three in the window's first size, and how wide
/// each is. `beside`: what of the window isn't the
/// page's.
pub(super) fn columns(page: &Page, beside: f32) -> (usize, f32) {
    let room = page.window.0 - beside - 32.0;
    let count = ((room + GAP) / (CARD + GAP)).floor().max(1.0);
    (count as usize, ((room - GAP * (count - 1.0)) / count).floor())
}

pub(super) fn grid(columns: usize, cards: Vec<El>) -> El {
    let mut cards = cards.into_iter().peekable();
    let mut rows = Vec::new();
    while cards.peek().is_some() {
        let cards: Vec<El> = cards.by_ref().take(columns).collect();
        rows.push(row().key(format!("row{}", rows.len())).w_full().gap(GAP).children(cards));
    }
    col().key("grid").w_full().gap(GAP).children(rows)
}

/// What a card says of a plugin, in the list and in the catalogue.
struct Face<'a> {
    id: &'a str,
    cover: Cover,
    /// In one colour, where there is no picture.
    glyph: &'static Icon,
    name: &'a str,
    tags: Vec<El>,
    about: Option<&'a str>,
    version: String,
    dim: bool,
    /// Over the picture of the page.
    remark: Option<El>,
    /// In place of the version and of what there is to press.
    working: Option<El>,
}

/// All of them are equally large: the page's picture, what it is, and what there
/// is to press.
fn face(width: f32, face: Face, actions: Vec<El>) -> El {
    let opacity = if face.dim { DIM } else { 1.0 };
    let high = (width * SHAPE).round();
    let shot = el().key("screenshot").absolute(0.0, 0.0).size(width, high).opacity(opacity);
    let shot = match &face.cover.screenshot {
        Some(pixels) => shot.pixels_fit(pixels, SurfaceFit::Fill),
        None => shot.center().fill(theme::white(0.04)).child(icon(face.glyph, 56.0).color(theme::white(0.16))),
    };
    let top = [theme::CARD_RADIUS, theme::CARD_RADIUS, 0.0, 0.0];
    let shot = col().key("top").size(width, high).clip_corners(top).justify_end().child(shot).children(face.remark);
    let picture = face.cover.icon(face.glyph, 36.0).key("icon").opacity(opacity);
    let name = row()
        .key("name")
        .w_full()
        .center_y()
        .gap(10.0)
        .child(picture)
        .child(line(face.name, SUBTITLE, theme::ink()).key("text").opacity(opacity))
        .children(face.tags);
    // Room for two lines, used or not.
    let about = face.about.map(|about| {
        let text = styled(about, SMALL, theme::muted()).max_lines(2).help_when_truncated(about);
        el().key("about").w_full().h(SMALL.line_height * 2.0).child(text)
    });
    let version = line(face.version, SMALL, theme::faint()).key("version").grow(1.0);
    let foot = row().key("foot").w_full().h(32.0).center_y().gap(6.0);
    let foot = match face.working {
        Some(working) => foot.child(working),
        None => foot.child(version).children(actions),
    };
    let texts =
        col().key("texts").w_full().px(12.0).pt(12.0).pb(10.0).gap(10.0).child(name).children(about).child(foot);
    card(format!("plugin-{}", face.id)).w(width).shrink_by(0.0).child(shot).child(texts)
}

fn tag(text: &str, fill: rune::Color) -> El {
    let text = line(text, theme::style(11.0, 14.0), theme::ink());
    row().key("tag").h(18.0).px(6.0).center().radius(4.0).fill(fill).shrink_by(0.0).child(text)
}

pub(super) fn included() -> El {
    tag(t::plugins::preinstalled(), theme::white(0.14))
}

/// Not where it is the same for all.
fn channel_tag(app: &Main, channel: Channel) -> Option<El> {
    let fill = match channel {
        Channel::Stable => return None,
        _ if app.plugins.only == Some(channel) => return None,
        Channel::Beta => theme::accent_dark(),
        Channel::Dev => theme::white(0.14),
    };
    Some(tag(channel_name(channel), fill))
}

/// Whose source nobody can read says so wherever it is shown.
pub(super) fn closed_tag(source: Source) -> Option<El> {
    let tag = (source == Source::Closed).then(|| tag(t::plugins::closed(), theme::caution_dark()))?;
    Some(tag.key("closed").help(t::plugins::closed_about()))
}

fn recommend(app: &Main, page: &Page, width: f32, plugin: Recommended) -> El {
    let id = plugin.id;
    let get = move |app: &mut Main, _: &mut Tx| app.get_plugin(id, app.plugins.channel);
    let button = Action::new("get", t::plugins::get(), get).icon(&icons::DOWNLOAD).small().build(page.k);
    let shown = Face {
        id,
        cover: Cover::default(),
        glyph: plugin.icon,
        name: plugin.name,
        tags: Vec::new(),
        about: Some(plugin.about),
        version: String::new(),
        dim: false,
        remark: None,
        working: working(app, page, id),
    };
    face(width, shown, vec![button])
}

fn installed(app: &Main, page: &mut Page, width: f32, item: &Item) -> El {
    let name = pins::name(item);
    let menu = card_menu(app, page, item);
    let working = working(app, page, &item.id);
    let works = working.is_some();
    let action = (!item.enabled).then(|| enable(page, item));
    let closed = item.package.as_ref().and_then(|package| closed_tag(package.manifest.source));
    let shown = Face {
        id: &item.id,
        cover: item.package.as_ref().map(|package| app.plugins.covers.of(package)).unwrap_or_default(),
        glyph: pins::picture(item),
        name: &name,
        tags: closed
            .into_iter()
            .chain(channel_tag(app, item.channel).or_else(|| item.preinstalled.then(included)))
            .collect(),
        about: None,
        version: item.package.as_ref().map(|package| package.manifest.version.to_string()).unwrap_or_default(),
        dim: !item.enabled,
        remark: remark_of(page, item),
        working,
    };
    let card = face(width, shown, action.into_iter().chain([menu]).collect());
    // The card itself is the way in, where there is one.
    if works || !item.enabled || !matches!(item.problem, None | Some(Problem::NeedsConsent)) {
        return card;
    }
    let id = item.id.clone();
    widgets::press_card(card, t::plugins::open(&name), move |app: &mut Main, tx| app.enter_plugin(&id, Way::List, tx))
}

fn enable(page: &Page, item: &Item) -> El {
    let id = item.id.clone();
    let on = move |app: &mut Main, _: &mut Tx| {
        let id = id.clone();
        app.change_plugins(move |store| store.set_enabled(&id, true));
    };
    Action::new("enable", t::plugins::enable(), on).small().build(page.k)
}

/// What the user should know of it, one thing at a time, the most urgent first.
fn remark_of(page: &Page, item: &Item) -> Option<El> {
    if !item.enabled {
        return None;
    }
    problem(page, item)
        .or_else(|| server::remark(page, item))
        .or_else(|| overlay(page, item))
        .or_else(|| given_up(page, item))
        .or_else(|| behind(page, item))
        .or_else(|| update(page, item))
}

/// Over the lower edge of the picture of the page.
const REMARK: f32 = 44.0;

pub(super) fn remark(
    key: &str,
    picture: &'static Icon,
    color: rune::Color,
    text: String,
    actions: impl IntoIterator<Item = Action>,
    page: &Page,
) -> El {
    let actions = actions.into_iter().map(|action| action.small().build(page.k));
    row()
        .key(key.to_owned())
        .w_full()
        .h(REMARK)
        .shrink_by(0.0)
        .px(12.0)
        .center_y()
        .gap(8.0)
        .fill(rune::Color::BLACK.alpha(0.78))
        .child(icon(picture, 16.0).color(color))
        .child(line(text, SMALL, color).grow(1.0).key("text"))
        .children(actions)
}

/// Why it doesn't run.
pub fn trouble(problem: &Problem) -> String {
    match problem {
        Problem::NeedsConsent => t::plugins::needs_consent().into(),
        Problem::Broken(detail) => t::plugins::broken(detail),
        Problem::NotHere => t::plugins::not_here().into(),
        Problem::Misfit(misfit) => unfit(*misfit).into(),
    }
}

fn problem(page: &Page, item: &Item) -> Option<El> {
    let problem = item.problem.as_ref()?;
    let text = match problem {
        Problem::NeedsConsent if item.channel == Channel::Dev => t::plugins::dev_needs_consent().into(),
        problem => trouble(problem),
    };
    let review = (*problem == Problem::NeedsConsent).then(|| {
        let id = item.id.clone();
        let ask = move |app: &mut Main, _: &mut Tx| app.plugins.dialog = Some(Ask::Consent(id.clone()));
        Action::new("review", t::plugins::review(), ask)
    });
    Some(remark("problem", &icons::WARNING, theme::caution(), text, review, page))
}

/// A newer version, or one for a newer app.
fn update(page: &Page, item: &Item) -> Option<El> {
    if let Some(release) = &item.update {
        let (id, channel) = (item.id.clone(), item.channel);
        let get = move |app: &mut Main, _: &mut Tx| app.get_plugin(&id, channel);
        let get = Action::new("update", t::plugins::update(), get);
        let size = sctoolbox_core::files::size(release.size);
        let text = format!("{} · {size}", t::plugins::new_version(&release.version));
        return Some(remark("newer", &icons::SYNC, theme::accent(), text, Some(get), page));
    }
    let text = t::plugins::newer_app_has(&item.beyond.as_ref()?.version);
    Some(remark("beyond", &icons::INFO, theme::muted(), text, None, page))
}

/// Background tasks that failed: nothing else shows it.
fn given_up(page: &Page, item: &Item) -> Option<El> {
    let given_up = item.workers.iter().any(|(_, state)| *state == WorkerState::GivenUp);
    given_up.then(|| remark("tasks", &icons::CLOCK, theme::caution(), t::plugins::task_stopped().into(), None, page))
}

/// Its page was closed while it was at work.
fn behind(page: &Page, item: &Item) -> Option<El> {
    let id = item.id.clone();
    let stop = Action::new("stop", t::plugins::behind_stop(), move |app: &mut Main, _: &mut Tx| {
        let id = id.clone();
        app.change_plugins(move |store| {
            store.stop_behind(&id);
            Ok(())
        });
    });
    item.behind.then(|| remark("behind", &icons::CLOCK, theme::ink(), t::plugins::behind().into(), Some(stop), page))
}

/// What lies over the game can always be taken away here.
fn overlay(page: &Page, item: &Item) -> Option<El> {
    let state = item.overlay.as_ref().filter(|overlay| overlay.on)?;
    let id = item.id.clone();
    let stop = Action::new("stop", t::plugins::overlay_stop(), move |app: &mut Main, _: &mut Tx| {
        let id = id.clone();
        app.change_plugins(move |store| store.stop_overlay(&id));
    });
    let (text, color) = match &state.failed {
        Some(why) => (t::plugins::overlay_failed(why), theme::caution()),
        None => (t::plugins::overlay_on().to_string(), theme::ink()),
    };
    Some(remark("overlay", &icons::OPEN_IN_NEW_WINDOW, color, text, Some(stop), page))
}

impl Main {
    pub(super) fn turn_off(&mut self, id: &str) {
        self.close_plugin(id);
        let id = id.to_string();
        self.change_plugins(move |store| store.set_enabled(&id, false));
    }
}

pub fn catalogue(app: &Main, page: &mut Page) -> El {
    let plugins = &app.plugins;
    let channel = plugins.channel;
    let (columns, width) = columns(page, 0.0);
    let placeholder = t::plugins::search();
    let search = TextInput::new(&plugins.search)
        .label(placeholder)
        .placeholder(placeholder)
        .large()
        .on_edit(|app: &mut Main| &mut app.plugins.search);
    let select = plugins.only.is_none().then(|| {
        let channels = [Channel::Stable, Channel::Beta];
        widgets::select(
            page.k,
            &mut page.layer,
            &plugins.menus,
            |app: &mut Main| &mut app.plugins.menus,
            "catalogue-channel",
            t::plugins::channel(),
            channel.name(),
            channels.map(|channel| (channel.name().to_string(), channel_name(channel).to_string())),
            Some(150.0),
            move |app: &mut Main, chosen, tx| {
                let chosen = channels.into_iter().find(|channel| channel.name() == chosen);
                app.browse(chosen.unwrap_or_default(), tx);
            },
        )
    });
    let refresh = icon_button(
        page.k,
        "refresh",
        &icons::REFRESH,
        t::common::refresh(),
        IconButtonVariant::Neutral,
        move |app: &mut Main, _: &mut Tx| app.refresh_catalogue(channel, true),
    );
    let head = row()
        .key("head")
        .w_full()
        .center_y()
        .gap(10.0)
        .child(row().key("search").grow(1.0).w(0.0).min_w(0.0).max_w(420.0).child(search.build(page.k).grow(1.0)))
        .child(el().key("space").grow(1.0))
        .children(select)
        .child(refresh.size(40.0, 40.0));
    let locale = i18n::locale().id;
    let wanted = plugins.search.text.trim().to_lowercase();
    let fits = |texts: [&str; 3]| texts.iter().any(|text| text.to_lowercase().contains(&wanted));
    // What came with the app is here without the network.
    let gone = plugins.removed.iter().filter(|package| {
        let manifest = &package.manifest;
        fits([&manifest.id, manifest.name.get(locale), manifest.description.get(locale)])
    });
    let mut cards: Vec<El> = gone.map(|package| left_out(app, page, width, package)).collect();
    let (mut rest, mut nothing) = (None, None);
    match plugins.catalogues.get(&channel) {
        None | Some(Fetched::Loading) => {
            rest =
                Some(col().key("loading").w_full().grow(1.0).min_h(120.0).center().child(widgets::busy(page.k, 32.0)));
        }
        Some(Fetched::Failed(why)) => {
            let again = Action::new("again", t::common::retry(), move |app: &mut Main, _: &mut Tx| {
                app.refresh_catalogue(channel, true);
            });
            let title = t::plugins::list_failed();
            let callout = Callout::warning().title(title).description(why.clone()).action(again.build(page.k));
            rest = Some(el().key("failed").w_full().child(callout.build(page.k)));
        }
        Some(Fetched::Ready(catalogue)) => {
            let own = |id: &str| plugins.removed.iter().any(|package| package.manifest.id == id);
            let all = catalogue.all();
            let shown = all.iter().filter(|release| {
                !own(&release.id) && fits([&release.id, release.name.get(locale), release.description.get(locale)])
            });
            cards.extend(shown.map(|release| offered(app, page, width, release)));
            nothing = cards
                .is_empty()
                .then(|| col().key("nothing").w_full().grow(1.0).center().child(note(t::plugins::none_found())));
        }
    }
    let body = (!cards.is_empty()).then(|| grid(columns, cards));
    col()
        .scroll(ScrollSpec::default())
        .px(16.0)
        .pt(16.0)
        .pb(16.0)
        .gap(16.0)
        .child(head)
        .children(body)
        .children(rest)
        .children(nothing)
}

/// What came with the app and was removed: back without the network.
fn left_out(app: &Main, page: &Page, width: f32, package: &Arc<Package>) -> El {
    let manifest = &package.manifest;
    let locale = i18n::locale().id;
    let id = manifest.id.clone();
    let restore = Action::new("restore", t::plugins::get(), move |app: &mut Main, _: &mut Tx| {
        let id = id.clone();
        app.change_plugins(move |store| store.restore(&id));
    });
    let shown = Face {
        id: &manifest.id,
        cover: app.plugins.covers.of(package),
        glyph: glyph(Some(package), &manifest.icon).unwrap_or(&icons::PUZZLE),
        name: manifest.name.get(locale),
        tags: closed_tag(manifest.source).into_iter().chain([included()]).collect(),
        about: Some(manifest.description.get(locale)),
        version: [manifest.version.to_string(), manifest.author.clone()].join(" · "),
        dim: false,
        remark: None,
        working: None,
    };
    face(width, shown, vec![restore.icon(&icons::DOWNLOAD).small().build(page.k)])
}

fn offered(app: &Main, page: &Page, width: f32, release: &Release) -> El {
    let locale = i18n::locale().id;
    let size = sctoolbox_core::files::size(release.size);
    let id = release.id.clone();
    let item = app.plugins.item(&id);
    let newer = item.and_then(|item| item.update.as_ref()).is_some_and(|update| update.version == release.version);
    let get = move |app: &mut Main, _: &mut Tx| app.get_plugin(&id, app.plugins.channel);
    let action = if newer {
        Action::new("get", t::plugins::update(), get).icon(&icons::SYNC).small().build(page.k)
    } else if item.is_some() {
        line(t::plugins::installed(), SMALL, theme::faint()).key("installed")
    } else if let Err(misfit) = release.api.check() {
        line(unfit(misfit), SMALL, theme::caution()).key("unfit").max_w(width * 0.6)
    } else if !release.runs_here() {
        line(t::plugins::not_here(), SMALL, theme::faint()).key("elsewhere").max_w(width * 0.6)
    } else {
        Action::new("get", t::plugins::get(), get).icon(&icons::DOWNLOAD).small().build(page.k)
    };
    let shown = Face {
        id: &release.id,
        cover: app.plugins.covers.offered(release),
        glyph: glyph(None, &release.icon).unwrap_or(&icons::PUZZLE),
        name: release.name.get(locale),
        tags: closed_tag(release.source).into_iter().chain(channel_tag(app, app.plugins.channel)).collect(),
        about: Some(release.description.get(locale)),
        version: [release.version.to_string(), release.author.clone(), size].join(" · "),
        dim: false,
        remark: None,
        working: working(app, page, &release.id),
    };
    face(width, shown, vec![action])
}
