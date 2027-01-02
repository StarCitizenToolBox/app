//! What a plugin may do, and its settings.

use super::{Ask, Leave, Offered, channel_name, list, pins, texts};
use crate::state::{Main, Page};
use rune::{Color, El, Tx, col, el, icon, row};
use rune_kit::{Callout, Checkbox};
use sctoolbox_plugins::manifest::{Declared, Manifest, Shown};
use sctoolbox_plugins::store::{Item, Offer};
use sctoolbox_plugins::{Channel, Plugins as Store, Risk};
use sctoolbox_ui::i18n::{self, t};
use sctoolbox_ui::icons;
use sctoolbox_ui::theme::{self, SMALL};
use sctoolbox_ui::widgets::{self, Action, Dialog, body, line, note, styled};

const WIDTH: f32 = 560.0;

/// The offers are behind the others.
fn close(app: &mut Main) {
    if app.plugins.dialog.take().is_none() {
        app.plugins.offers.pop_front();
    }
}

pub fn dialog(app: &Main, page: &mut Page) {
    let shown = match &app.plugins.dialog {
        // These are drawn over whatever page there is.
        Some(Ask::Pin(..) | Ask::Telemetry(_) | Ask::Server(..)) => return,
        None => match app.plugins.offers.front() {
            None => return,
            Some(Offered::One(offer, knows)) => Some(install(page, offer, *knows)),
            Some(Offered::Several(offers, knows)) => Some(several(page, offers, *knows)),
        },
        Some(Ask::Missing(id, way)) => missing(app, page, id, *way),
        Some(Ask::Consent(id)) => app.plugins.item(id).and_then(|item| consent(app, page, item)),
        Some(Ask::Settings(id)) => app.plugins.item(id).map(|item| settings(app, page, item)),
        Some(Ask::Remove(id)) => app.plugins.item(id).map(|item| remove(page, item)),
    };
    page.layer.extend(shown.map(|dialog| dialog.build(page.window, close)));
}

fn cancel(page: &Page) -> El {
    Action::new("cancel", t::common::cancel(), |app: &mut Main, _: &mut Tx| close(app)).build(page.k)
}

fn install(page: &Page, offer: &Offer, knows: bool) -> Dialog {
    let manifest = &offer.package.manifest;
    let locale = i18n::locale().id;
    let name = manifest.name.get(locale);
    let title = match &offer.from {
        None => t::plugins::ask_install(name),
        Some(_) => t::plugins::ask_update(name),
    };
    let channel = manifest.channel.unwrap_or_default();
    let facts = [manifest.author.clone(), manifest.version.to_string(), channel_name(channel).into()].join(" · ");
    let closed = manifest.is_closed();
    let mut dialog = Dialog::new("plugin-install", title, WIDTH)
        .child(facts_row(facts, manifest))
        .children(closed.then(|| closed_source(page, Closed::One(manifest), Some(knows))))
        .child(body(manifest.description.get(locale)).key("about").mt(8.0).mb(12.0));
    if let Some(from) = offer.from.as_ref().filter(|_| offer.is_downgrade()) {
        let text = t::plugins::goes_back(from, &manifest.version);
        dialog = dialog.child(callout(page, "downgrade", text));
    }
    let dialog = dialog.child(rights(offer.shown.iter().map(|(shown, new)| (shown, *new && offer.from.is_some()))));
    let asks = manifest.capabilities.iter().any(changes_the_game).then(|| note(t::plugins::may_ask_rights()));
    let dialog = dialog.children(asks.map(|asks| asks.key("asks").mt(12.0)));
    let label = match &offer.from {
        None => t::plugins::agree_install(),
        Some(_) if offer.is_downgrade() => t::plugins::go_back(),
        Some(_) => t::plugins::agree_update(),
    };
    let agree = Action::new("agree", label, |app: &mut Main, tx: &mut Tx| {
        if let Some(Offered::One(offer, _)) = app.plugins.offers.pop_front() {
            app.install_plugin(*offer, tx);
        }
    });
    dialog.action(agree.primary().disabled(waits([offer], knows)).build(page.k)).action(cancel(page))
}

/// Nothing closed is installed before the user says that they know.
fn waits<'a>(offers: impl IntoIterator<Item = &'a Offer>, knows: bool) -> bool {
    !knows && offers.into_iter().any(|offer| offer.package.manifest.is_closed())
}

/// Those whose source nobody can read come first.
fn closed_first(offers: &[Offer]) -> Vec<&Offer> {
    let mut sorted: Vec<&Offer> = offers.iter().collect();
    sorted.sort_by_key(|offer| !offer.package.manifest.is_closed());
    sorted
}

/// Chosen together: what each of them may do.
fn several(page: &Page, offers: &[Offer], knows: bool) -> Dialog {
    let locale = i18n::locale().id;
    let mut dialog = Dialog::new("plugins-install", t::plugins::ask_install_count(offers.len() as u64), WIDTH);
    let names = offers.iter().map(|offer| &offer.package.manifest).filter(|manifest| manifest.is_closed());
    let names: Vec<&str> = names.map(|manifest| manifest.name.get(locale)).collect();
    if !names.is_empty() {
        let warning = closed_source(page, Closed::Among(names.join(t::common::list())), Some(knows));
        dialog = dialog.child(warning.mt(0.0).mb(12.0));
    }
    for (i, offer) in closed_first(offers).into_iter().enumerate() {
        let manifest = &offer.package.manifest;
        let facts = [manifest.author.clone(), manifest.version.to_string()].join(" · ");
        let name = styled(manifest.name.get(locale), theme::HEADING, theme::ink()).key("name").shrink_by(1.0);
        let name =
            row().key("title").w_full().center_y().gap(8.0).child(name).children(list::closed_tag(manifest.source));
        let reason = manifest.closed_reason.as_ref().map(|reason| authors_reason(reason.get(locale)).mt(6.0));
        let head = col().key("head").w_full().gap(2.0).child(name).child(facts_row(facts, manifest)).children(reason);
        let shown = offer.shown.iter().map(|(shown, new)| (shown, *new && offer.from.is_some()));
        let part = widgets::card(format!("offer{i}")).w_full().padding(14.0).gap(12.0).mb(10.0);
        dialog = dialog.child(part.child(head).child(rights(shown)));
    }
    let agree = Action::new("agree", t::plugins::agree_install(), |app: &mut Main, _: &mut Tx| {
        if let Some(Offered::Several(offers, _)) = app.plugins.offers.pop_front() {
            app.install_several(offers, Vec::new());
        }
    });
    dialog.action(agree.primary().disabled(waits(offers, knows)).build(page.k)).action(cancel(page))
}

/// Who made it and which version, and the way to its source.
fn facts_row(facts: String, manifest: &Manifest) -> El {
    let source = manifest.source_url().map(|url| {
        let link = line(t::plugins::view_source(), SMALL, theme::accent()).key("source").role("link").help(url.clone());
        link.focusable(true).on_press(move |_: &mut Main, tx: &mut Tx| crate::home::open_link(tx, &url))
    });
    row().key("facts").w_full().gap(12.0).child(note(facts).key("text").shrink_by(1.0)).children(source)
}

/// What the warning is about.
enum Closed<'a> {
    One(&'a Manifest),
    /// The names of those among several; their reasons stand beside them.
    Among(String),
}

/// The author's own words, set apart from what the app says.
fn authors_reason(reason: &str) -> El {
    let bar = el().key("bar").w(3.0).radius(1.5).fill(theme::white(0.3)).shrink_by(0.0);
    let text = note(t::plugins::closed_reason(reason)).key("text").grow(1.0).w(0.0).min_w(0.0);
    row().key("closed-reason").w_full().gap(10.0).child(bar).child(text)
}

/// What nobody could review. `knows`: the tick without which it isn't
/// installed; `None` where it is already.
fn closed_source(page: &Page, closed: Closed, knows: Option<bool>) -> El {
    let (title, reason) = match closed {
        Closed::One(manifest) => (t::plugins::closed_title().to_string(), manifest.closed_reason.as_ref()),
        Closed::Among(names) => (t::plugins::closed_names(names), None),
    };
    let reason = reason.map(|reason| authors_reason(reason.get(i18n::locale().id)).mt(6.0));
    let texts = col()
        .key("texts")
        .w_full()
        .gap(4.0)
        .child(styled(title, theme::SUBTITLE, theme::ink()).key("title"))
        .child(body(t::plugins::closed_about()).key("about"))
        .children(reason);
    let tick = knows.map(|knows| {
        let tick = Checkbox::new(knows).label(t::plugins::closed_know());
        let tick = tick.on_toggle(|app: &mut Main| {
            if let Some(Offered::One(_, knows) | Offered::Several(_, knows)) = app.plugins.offers.front_mut() {
                *knows = !*knows;
            }
        });
        tick.build(page.k).key("know").mt(8.0)
    });
    let texts = col().key("inner").grow(1.0).w(0.0).min_w(0.0).child(texts).children(tick);
    row()
        .key("closed-source")
        .w_full()
        .items_start()
        .gap(12.0)
        .mt(12.0)
        .mb(4.0)
        .padding(14.0)
        .radius(theme::CARD_RADIUS)
        .fill(theme::caution().alpha(0.12))
        .border(1.0, theme::caution().alpha(0.7))
        .role("alert")
        .child(icon(&icons::WARNING, 22.0).color(theme::caution()))
        .child(texts)
}

/// Whether the system may ask for administrator rights for it. Only Windows
/// has the helper that makes such changes.
fn changes_the_game(declared: &Declared) -> bool {
    let files = ["files.write", "files.delete"].contains(&&*declared.name)
        && declared.params.get("scope").is_some_and(|scope| scope == "game");
    cfg!(windows) && (files || declared.name == "keybindings.write")
}

fn callout(page: &Page, key: &'static str, text: impl Into<String>) -> El {
    el().key(key).w_full().mb(12.0).child(Callout::warning().title(text).build(page.k))
}

/// Each with its risk, its meaning and the author's reason.
fn rights<'a>(shown: impl Iterator<Item = (&'a Shown, bool)>) -> El {
    let rows: Vec<El> = shown.enumerate().map(|(i, (shown, new))| right(i, shown, new)).collect();
    let empty = rows.is_empty().then(|| note(t::plugins::no_permissions()).key("none"));
    let title = t::plugins::it_can();
    col()
        .key("rights")
        .w_full()
        .gap(8.0)
        .child(styled(title, theme::SUBTITLE, theme::ink()).key("title"))
        .children(empty)
        .children(rows)
}

fn risk(risk: Risk) -> (&'static str, Color) {
    match risk {
        Risk::Low => (t::plugins::risk_low(), theme::good()),
        Risk::Medium => (t::plugins::risk_medium(), theme::caution()),
        Risk::High => (t::plugins::risk_high(), theme::bad()),
    }
}

fn right(i: usize, shown: &Shown, new: bool) -> El {
    let (label, color) = risk(shown.risk);
    let text = texts::say(&shown.text);
    let reason = shown.reason.as_ref().map(|reason| {
        let reason = reason.get(i18n::locale().id);
        note(t::plugins::reason(reason)).key("reason")
    });
    let texts = col().key("texts").grow(1.0).min_w(0.0).gap(2.0).child(body(text).key("text")).children(reason);
    let badge = new.then(|| widgets::pill(t::plugins::new_permission(), theme::accent_dark()).key("new"));
    row()
        .key(format!("right{i}"))
        .w_full()
        .items_start()
        .gap(10.0)
        .child(el().key("risk").size(8.0, 8.0).mt(6.0).radius(4.0).fill(color).label(label).help(label))
        .child(texts)
        .children(badge)
        .child(line(label, SMALL, theme::faint()).key("label").mt(2.0))
}

fn consent(app: &Main, page: &Page, item: &Item) -> Option<Dialog> {
    let (store, package) = (app.plugins.store.as_ref()?, item.package.as_ref()?);
    let dev = item.channel == Channel::Dev;
    let text = if dev { t::plugins::ask_turn_on(pins::name(item)) } else { t::plugins::ask_consent(pins::name(item)) };
    let shown = package.manifest.shown(store.modules());
    let id = item.id.clone();
    let agree = Action::new("agree", t::plugins::agree_enable(), move |app: &mut Main, _: &mut Tx| {
        close(app);
        let id = id.clone();
        app.change_plugins(move |store| store.consent(&id));
    });
    let unsigned = dev.then(|| callout(page, "unsigned", t::plugins::unsigned()));
    let closed = (!dev && package.manifest.is_closed())
        .then(|| closed_source(page, Closed::One(&package.manifest), None).mt(0.0).mb(12.0));
    let dialog = Dialog::new("plugin-consent", text, WIDTH).children(unsigned).children(closed);
    let dialog = dialog.child(rights(shown.iter().map(|shown| (shown, false))));
    Some(dialog.action(agree.primary().build(page.k)).action(cancel(page)))
}

fn settings(app: &Main, page: &mut Page, item: &Item) -> Dialog {
    let shown = match (&app.plugins.store, &item.package) {
        (Some(store), Some(package)) => package.manifest.shown(store.modules()),
        _ => Vec::new(),
    };
    let version = item.package.as_ref().map(|package| {
        let manifest = &package.manifest;
        let facts = [manifest.author.clone(), manifest.version.to_string()].join(" · ");
        col().key("version").w_full().mb(12.0).child(facts_row(facts, manifest))
    });
    let closed = item.package.as_ref().map(|package| &package.manifest).filter(|manifest| manifest.is_closed());
    let closed = closed.map(|manifest| closed_source(page, Closed::One(manifest), None).mt(0.0).mb(16.0));
    let current = item.channel;
    let channel = (current != Channel::Dev && app.plugins.only.is_none()).then(|| {
        let id = item.id.clone();
        let channels = [Channel::Stable, Channel::Beta];
        let select = widgets::select(
            page.k,
            &mut page.layer,
            &app.plugins.menus,
            |app: &mut Main| &mut app.plugins.menus,
            "plugin-channel",
            t::plugins::channel(),
            current.name(),
            channels.map(|channel| (channel.name().to_string(), channel_name(channel).to_string())),
            Some(150.0),
            move |app: &mut Main, chosen, _| {
                let chosen = channels.into_iter().find(|channel| channel.name() == chosen);
                app.follow(&id, chosen.unwrap_or_default());
            },
        );
        let about = t::plugins::channel_about();
        let texts = col()
            .key("texts")
            .grow(1.0)
            .min_w(0.0)
            .gap(2.0)
            .child(body(t::plugins::channel()).key("title"))
            .child(note(about).key("about"));
        row().key("channel").w_full().center_y().gap(12.0).mb(16.0).child(texts).child(select)
    });
    let log = log(app, item);
    let count = item.workers.len() as u64;
    let tasks = (count > 0).then(|| note(t::plugins::task_count(count)).key("tasks").mt(12.0));
    let mut dialog = Dialog::new("plugin-settings", pins::name(item), WIDTH);
    for part in [version, closed, channel, Some(rights(shown.iter().map(|shown| (shown, false)))), tasks, log]
        .into_iter()
        .flatten()
    {
        dialog = dialog.child(part);
    }
    dialog.action(widgets::close_action(page.k, |app: &mut Main, _: &mut Tx| close(app)))
}

/// What the plugin said last, for reports to its author.
fn log(app: &Main, item: &Item) -> Option<El> {
    let store: &Store = app.plugins.store.as_ref()?;
    let page = app.plugins.open.get(&item.id).map(|open| open.session.log()).unwrap_or_default();
    let workers = item.workers.iter().flat_map(|(worker, _)| store.worker_log(&item.id, &worker.id));
    let mut lines: Vec<String> = workers.chain(page).collect();
    let lines = lines.split_off(lines.len().saturating_sub(20));
    (!lines.is_empty()).then(|| {
        let style = rune::TextStyle { family: rune::Family::Mono, ..SMALL };
        let text = styled(lines.join("\n"), style, theme::muted()).selectable(true).key("lines");
        let title = styled(t::plugins::log(), theme::SUBTITLE, theme::ink()).key("title");
        let lines = widgets::card("log-card").w_full().padding(10.0).child(text);
        col().key("log").w_full().gap(8.0).mt(16.0).child(title).child(lines)
    })
}

fn remove(page: &Page, item: &Item) -> Dialog {
    let title = t::plugins::ask_remove(pins::name(item));
    let text = if item.preinstalled { t::plugins::remove_included() } else { t::plugins::remove_about() };
    let id = item.id.clone();
    let yes = Action::new("confirm", t::plugins::remove(), move |app: &mut Main, tx: &mut Tx| {
        close(app);
        app.leaves(&id, Leave::Remove, tx);
    });
    Dialog::new("plugin-remove", title, 492.0)
        .child(body(text))
        .action(yes.primary().build(page.k))
        .action(cancel(page))
}

/// What the place belongs to isn't there, or is turned off.
fn missing(app: &Main, page: &Page, id: &str, way: super::Way) -> Option<Dialog> {
    let spot = pins::spot(&app.plugins, id)?;
    let off = app.plugins.item(id).is_some();
    let (title, text, label) = if off {
        (t::plugins::ask_turn_on(&spot.name), t::plugins::turn_on_about(), t::plugins::enable())
    } else {
        (t::plugins::ask_install(&spot.name), t::plugins::missing_about(), t::plugins::get())
    };
    let content = pins::about(pins::large_picture(&app.plugins, id), spot.about, text);
    let id = id.to_string();
    let yes = Action::new("confirm", label, move |app: &mut Main, _: &mut Tx| {
        close(app);
        app.bring_back(id.clone(), way);
    });
    let dialog = Dialog::new("plugin-missing", title, 460.0).child(content);
    Some(dialog.action(yes.primary().build(page.k)).action(cancel(page)))
}

/// A page would lose what the user changed in it. In its own window where that
/// is about to close: `here` is that window's plugin.
pub fn unsaved_question(app: &Main, page: &mut Page, here: Option<&str>) {
    let Some(at) = app.unsaved_at(here) else { return };
    let Some(open) = app.plugins.open.get(&app.plugins.unsaved[at].0) else { return };
    let (window, again) = (here.map(str::to_owned), here.map(str::to_owned));
    let name = open.package.manifest.name.get(i18n::locale().id);
    let drop = Action::new("drop", t::plugins::unsaved_drop(), move |app: &mut Main, tx: &mut Tx| {
        let asked = app.unsaved_at(window.as_deref()).and_then(|at| app.plugins.unsaved.remove(at));
        if let Some((id, leave)) = asked {
            app.leave_now(&id, leave, tx);
        }
    });
    let window = here.map(str::to_owned);
    let stay = Action::new("stay", t::plugins::unsaved_stay(), move |app: &mut Main, _: &mut Tx| {
        app.stay(window.as_deref());
    });
    let dialog = Dialog::new("plugin-unsaved", t::plugins::ask_unsaved(name), 460.0)
        .child(body(t::plugins::unsaved_about()).key("about"));
    let dialog = dialog.action(drop.build(page.k)).action(stay.primary().build(page.k));
    page.layer.push(dialog.build(page.window, move |app: &mut Main| app.stay(again.as_deref())));
}

impl Main {
    /// Another channel for updates. A newer version there shows as an update;
    /// an older one is offered with a warning.
    fn follow(&mut self, id: &str, channel: Channel) {
        let Some(store) = self.plugins.store.clone() else { return };
        let (own, id) = (id.to_string(), id.to_string());
        self.plugins.dialog = None;
        self.run(
            move || store.set_channel(&own, channel),
            move |app, result, _| match result {
                Ok(()) => app.get_plugin(&id, channel),
                Err(error) => app.notice = Some(error.to_string()),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::demo;

    #[test]
    fn closed_source_waits_for_the_tick() {
        let mut app = Main::default();
        demo::install_closed(&mut app);
        let Some(Offered::One(offer, knows)) = app.plugins.offers.front() else { panic!("no dialog") };
        assert!(waits([&**offer], *knows) && !waits([&**offer], true));
        demo::ask_several(&mut app);
        let Some(Offered::Several(offers, knows)) = app.plugins.offers.back() else { panic!("no dialog") };
        assert!(offers.len() > 1 && waits(offers, *knows) && !waits(offers, true));
        let sorted = closed_first(offers);
        assert!(sorted[0].package.manifest.is_closed());
        assert!(
            sorted[1..].iter().all(|offer| !offer.package.manifest.is_closed())
                && !waits(sorted[1..].iter().copied(), false)
        );
    }
}
