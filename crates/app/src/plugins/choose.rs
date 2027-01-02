//! The guide's second step: which plugins the user wants. What is ticked is
//! installed or brought up to date, what isn't is removed, all at once.

use super::cover::{Cover, SHAPE};
use super::draw::glyph;
use super::fetch::working;
use super::list::{GAP, closed_tag, columns, grid, included};
use super::{Fetched, Leave, Offered, explain, unfit};
use crate::state::{Main, Page};
use rune::{El, Icon, ScrollSpec, SurfaceFit, Tx, col, el, icon, row};
use rune_kit::{Callout, Checkbox};
use sctoolbox_plugins::Channel;
use sctoolbox_plugins::catalogue::{FetchError, Release};
use sctoolbox_plugins::download::Progress;
use sctoolbox_plugins::store::{InstallError, Offer};
use sctoolbox_ui::i18n::{self, t};
use sctoolbox_ui::icons;
use sctoolbox_ui::theme::{self, BODY, SMALL, SUBTITLE};
use sctoolbox_ui::widgets::{self, Action, card, line, note, press_card, styled};
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, PoisonError};

/// Packages that are fetched at the same time.
const AT_ONCE: usize = 4;

#[derive(Default)]
pub struct Choice {
    /// What the user changed; the rest is as it is now.
    changed: HashMap<String, bool>,
    /// It is being done.
    works: bool,
    /// Something was left undone.
    failed: bool,
}

/// What ticking it means.
#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Installed,
    /// There is a newer one.
    Old,
    /// It came with the app and is not in use.
    Here,
    /// To be downloaded.
    There,
}

struct Plugin<'a> {
    id: &'a str,
    state: State,
    cover: Cover,
    glyph: &'static Icon,
    name: &'a str,
    about: &'a str,
    tags: Vec<El>,
    /// Of the download.
    size: u64,
    /// Why it can't be had.
    unfit: Option<&'static str>,
}

/// What is to be done, by the plugins' names.
#[derive(Debug, Default, PartialEq, Eq)]
struct Plan {
    remove: Vec<String>,
    restore: Vec<String>,
    get: Vec<(String, Channel)>,
    size: u64,
}

/// What came with the app first, then the rest as the repository lists it.
fn all(app: &Main) -> Vec<Plugin<'_>> {
    let (plugins, locale) = (&app.plugins, i18n::locale().id);
    let mut all = Vec::new();
    // One in development goes with its folder.
    for item in plugins.items.iter().filter(|item| item.channel != Channel::Dev) {
        let Some(package) = &item.package else { continue };
        let manifest = &package.manifest;
        all.push(Plugin {
            id: &item.id,
            state: if item.update.is_some() { State::Old } else { State::Installed },
            cover: plugins.covers.of(package),
            glyph: glyph(Some(package), &manifest.icon).unwrap_or(&icons::PUZZLE),
            name: manifest.name.get(locale),
            about: manifest.description.get(locale),
            tags: closed_tag(manifest.source).into_iter().chain(item.preinstalled.then(included)).collect(),
            size: item.update.as_ref().map_or(0, |update| update.size),
            unfit: None,
        });
    }
    all.extend(plugins.removed.iter().map(|package| {
        let manifest = &package.manifest;
        Plugin {
            id: &manifest.id,
            state: State::Here,
            cover: plugins.covers.of(package),
            glyph: glyph(Some(package), &manifest.icon).unwrap_or(&icons::PUZZLE),
            name: manifest.name.get(locale),
            about: manifest.description.get(locale),
            tags: closed_tag(manifest.source).into_iter().chain([included()]).collect(),
            size: 0,
            unfit: None,
        }
    }));
    if let Some(Fetched::Ready(catalogue)) = plugins.catalogues.get(&plugins.usual_channel()) {
        let known: BTreeSet<String> = (plugins.items.iter().map(|item| item.id.clone()))
            .chain(plugins.removed.iter().map(|package| package.manifest.id.clone()))
            .collect();
        // What can never run on this system is no choice.
        let fits = |release: &&Release| !known.contains(&release.id) && release.runs_here();
        // They live as long as the catalogue.
        all.extend(
            catalogue
                .plugins
                .iter()
                .filter(|release| {
                    fits(release) && catalogue.best(&release.id).is_some_and(|best| std::ptr::eq(best, *release))
                })
                .map(|release| Plugin {
                    id: &release.id,
                    state: State::There,
                    cover: plugins.covers.offered(release),
                    glyph: glyph(None, &release.icon).unwrap_or(&icons::PUZZLE),
                    name: release.name.get(locale),
                    about: release.description.get(locale),
                    tags: closed_tag(release.source).into_iter().collect(),
                    size: release.size,
                    unfit: release.api.check().err().map(unfit),
                }),
        );
    }
    all.sort_by_key(|plugin| plugin.state == State::There);
    all
}

impl Choice {
    fn is_wanted(&self, plugin: &Plugin) -> bool {
        let now = matches!(plugin.state, State::Installed | State::Old);
        plugin.unfit.is_none() && self.changed.get(plugin.id).copied().unwrap_or(now)
    }
}

fn plan(app: &Main) -> Plan {
    let mut plan = Plan::default();
    for plugin in all(app) {
        let id = plugin.id.to_string();
        match (app.plugins.choice.is_wanted(&plugin), plugin.state) {
            (false, State::Installed | State::Old) => plan.remove.push(id),
            (true, State::Here) => plan.restore.push(id),
            (true, State::Old | State::There) => {
                let channel = app.plugins.item(&id).map_or(app.plugins.usual_channel(), |item| item.channel);
                plan.get.push((id, channel));
                plan.size += plugin.size;
            }
            _ => {}
        }
    }
    plan
}

impl Main {
    /// The list may be older than this page, and have no pictures yet.
    pub fn begin_choice(&mut self, tx: &mut Tx) {
        self.plugins.choice = Choice::default();
        self.load_covers(tx);
        let channel = self.plugins.usual_channel();
        match self.plugins.catalogues.get(&channel) {
            Some(Fetched::Ready(_)) => self.load_offered_covers(channel, tx),
            Some(Fetched::Loading) => {}
            _ => self.refresh_catalogue(channel, false),
        }
    }

    pub(super) fn carry_out(&mut self, tx: &mut Tx) {
        let plan = plan(self);
        let gone = plan.remove.iter().chain(plan.get.iter().map(|(id, _)| id));
        if let Some(id) = gone.into_iter().find(|id| self.is_unsaved(id)).cloned() {
            self.leaves(&id, Leave::Choose, tx);
        } else {
            self.work_off(plan);
        }
    }

    fn work_off(&mut self, plan: Plan) {
        self.notice = None;
        self.plugins.choice.failed = false;
        let Some(store) = self.plugins.store.clone().filter(|_| plan != Plan::default()) else {
            self.end_choice(Vec::new());
            return;
        };
        self.plugins.choice.works = true;
        plan.remove.iter().for_each(|id| self.close_plugin(id));
        let get: Vec<(String, Channel, Arc<Progress>)> =
            plan.get.into_iter().map(|(id, channel)| (id, channel, Arc::default())).collect();
        let getting: Vec<String> = get.iter().map(|(id, ..)| id.clone()).collect();
        for (id, _, progress) in &get {
            self.plugins.busy.insert(id.clone(), progress.clone());
            self.watch_download(progress);
        }
        let work = move || {
            let mut failed: Vec<(String, InstallError)> = Vec::new();
            for id in plan.remove {
                failed.extend(store.remove(&id).err().map(|error| (id, error.into())));
            }
            for id in plan.restore {
                failed.extend(store.restore(&id).err().map(|error| (id, error.into())));
            }
            // A large one holds up none of the others.
            let (waiting, fetched) = (Mutex::new(get.into_iter()), Mutex::new((Vec::new(), failed)));
            let next = || waiting.lock().unwrap_or_else(PoisonError::into_inner).next();
            let fetch = || {
                while let Some((id, channel, progress)) = next() {
                    let offer = store.offer(&id, channel, &progress);
                    let (offers, failed) = &mut *fetched.lock().unwrap_or_else(PoisonError::into_inner);
                    match offer {
                        Ok(offer) => offers.push(offer),
                        Err(error) => failed.push((id, error)),
                    }
                }
            };
            std::thread::scope(|scope| (0..AT_ONCE).for_each(|_| drop(scope.spawn(fetch))));
            fetched.into_inner().unwrap_or_else(PoisonError::into_inner)
        };
        self.run(work, move |app, (offers, failed), _| {
            app.plugins.busy.retain(|id, _| !getting.contains(id));
            app.plugins.reload();
            if offers.iter().any(Offer::asks) {
                app.plugins.choice.works = false;
                app.say_failed(&failed);
                app.plugins.offers.push_back(Offered::Several(offers, false));
            } else {
                app.install_several(offers, failed);
            }
        });
    }

    /// The user agreed to what they may do.
    pub(super) fn install_several(&mut self, offers: Vec<Offer>, mut failed: Vec<(String, InstallError)>) {
        let Some(store) = self.plugins.store.clone() else { return };
        self.plugins.choice.works = true;
        let work = move || {
            for offer in offers {
                let id = offer.package.manifest.id.clone();
                failed.extend(store.install(offer, false).err().map(|error| (id, error)));
            }
            failed
        };
        self.run(work, |app, failed, _| app.end_choice(failed));
    }

    /// With something left undone the user stays, to try again or do without.
    fn end_choice(&mut self, failed: Vec<(String, InstallError)>) {
        self.plugins.reload();
        self.plugins.choice.works = false;
        if failed.is_empty() && !self.plugins.choice.failed {
            self.plugins.choice = Choice::default();
            self.leave_guide();
        } else {
            self.say_failed(&failed);
        }
    }

    fn say_failed(&mut self, failed: &[(String, InstallError)]) {
        // What the user cancelled is no news to them.
        let failed: Vec<_> =
            failed.iter().filter(|(_, error)| !matches!(error, InstallError::Fetch(FetchError::Cancelled))).collect();
        let Some((_, first)) = failed.first() else { return };
        self.plugins.choice.failed = true;
        let why = explain(first);
        let names = all(self);
        let name = |id: &String| {
            names.iter().find(|plugin| plugin.id == id).map_or_else(|| id.clone(), |plugin| plugin.name.to_string())
        };
        let names = failed.iter().map(|(id, _)| name(id)).collect::<Vec<_>>();
        self.notice = Some(t::guide::plugins_failed(names.join(t::common::list()), why));
    }
}

fn plugin(app: &Main, page: &Page, width: f32, plugin: Plugin) -> El {
    let wanted = app.plugins.choice.is_wanted(&plugin);
    let works = app.plugins.choice.works;
    let size = || sctoolbox_core::files::size(plugin.size);
    let (state, color) = match (plugin.state, plugin.unfit) {
        (_, Some(why)) => (why.to_string(), theme::caution()),
        (State::Installed | State::Old, _) if !wanted => (t::guide::goes().into(), theme::caution()),
        (State::Installed, _) => (t::plugins::installed().into(), theme::faint()),
        (State::Here, _) => (t::guide::no_download().into(), theme::faint()),
        (State::Old, _) => (t::guide::has_update(size()), theme::accent()),
        (State::There, _) => (t::guide::download_size(size()), theme::faint()),
    };
    let (id, name) = (plugin.id.to_string(), plugin.name);
    let toggle = move |app: &mut Main, _: &mut Tx| {
        app.plugins.choice.changed.insert(id.clone(), !wanted);
    };
    let (own, free) = (toggle.clone(), plugin.unfit.is_none() && !works);
    let tick = Checkbox::new(wanted).label(String::new()).disabled(!free);
    let tick = tick.on_toggle_tx(move |app: &mut Main, tx: &mut Tx| own(app, tx)).build(page.k);
    let changes = wanted && matches!(plugin.state, State::Old | State::There | State::Here);
    // The whole card is what is pressed and named.
    let tick = tick.key("tick").label(name).focusable(false);
    let working = working(app, page, plugin.id);
    let mark = if works && changes && working.is_none() { widgets::busy(page.k, 18.0).key("busy") } else { tick };
    let below = working.unwrap_or_else(|| row().key("state").h(32.0).center_y().child(line(state, SMALL, color)));
    // Within the edge, which says what is chosen.
    let inner = width - 2.0;
    let high = (inner * SHAPE).round();
    let shot = el().key("screenshot").size(inner, high);
    let shot = match &plugin.cover.screenshot {
        Some(pixels) => shot.pixels_fit(pixels, SurfaceFit::Fill),
        None => shot.center().fill(theme::white(0.04)).child(icon(plugin.glyph, 56.0).color(theme::white(0.16))),
    };
    let round = theme::CARD_RADIUS - 1.0;
    let top = [round, round, 0.0, 0.0];
    let shot = col().key("top").size(inner, high).clip_corners(top).child(shot.opacity(if wanted { 1.0 } else { 0.6 }));
    let head = row()
        .key("name")
        .w_full()
        .center_y()
        .gap(10.0)
        .child(plugin.cover.icon(plugin.glyph, 32.0).key("icon"))
        .child(line(name, SUBTITLE, theme::ink()).key("text"))
        .children(plugin.tags)
        .child(el().key("space").grow(1.0))
        .child(mark.shrink_by(0.0));
    let about = styled(plugin.about, SMALL, theme::muted()).max_lines(2).help_when_truncated(plugin.about);
    let texts = col()
        .key("texts")
        .w_full()
        .px(12.0)
        .pt(10.0)
        .pb(10.0)
        .gap(6.0)
        .child(head)
        .child(el().key("about").w_full().h(SMALL.line_height * 2.0).child(about))
        .child(below);
    let edge = if wanted { theme::accent().alpha(0.7) } else { theme::white(0.06) };
    let card = card(format!("choose-{}", plugin.id))
        .w(width)
        .shrink_by(0.0)
        .padding(1.0)
        .border(1.0, edge)
        .opacity(if plugin.unfit.is_some() { super::pins::DIM } else { 1.0 })
        .child(shot)
        .child(texts);
    if free { press_card(card, name, toggle).role("checkbox") } else { card }
}

/// `back`: to the step before this one.
pub fn page(app: &Main, page: &mut Page, back: fn(&mut Main)) -> El {
    let plugins = &app.plugins;
    let (columns, width) = columns(page, 16.0);
    let cards: Vec<El> = all(app).into_iter().map(|each| plugin(app, page, width, each)).collect();
    let fetched = plugins.catalogues.get(&plugins.usual_channel());
    let rest = match fetched {
        Some(Fetched::Ready(_)) => None,
        Some(Fetched::Failed(why)) => {
            let again = Action::new("again", t::common::retry(), |app: &mut Main, _: &mut Tx| {
                let channel = app.plugins.usual_channel();
                app.plugins.catalogues.remove(&channel);
                app.refresh_catalogue(channel, true);
            });
            let callout = Callout::warning().title(t::guide::only_included()).description(why.clone());
            Some(el().key("failed").w_full().child(callout.action(again.build(page.k)).build(page.k)))
        }
        None | Some(Fetched::Loading) => {
            let text = note(t::guide::looking_for_more()).key("text");
            let wait = widgets::busy(page.k, 18.0);
            Some(row().key("loading").w_full().h(56.0).center().gap(10.0).child(wait).child(text))
        }
    };
    let works = plugins.choice.works;
    let plan = plan(app);
    let counts = [
        (plan.get.len() + plan.restore.len(), t::guide::will_install as fn(u64) -> String),
        (plan.remove.len(), t::guide::will_remove),
    ];
    let mut summary: Vec<String> =
        counts.into_iter().filter(|(count, _)| *count > 0).map(|(count, text)| text(count as u64)).collect();
    summary.extend((plan.size > 0).then(|| t::guide::download_size(sctoolbox_core::files::size(plan.size))));
    let back = Action::new("back", t::guide::back(), move |app: &mut Main, _: &mut Tx| back(app)).disabled(works);
    let next = Action::new("next", t::guide::next(), |app: &mut Main, tx: &mut Tx| app.carry_out(tx));
    let fetches = plugins.busy.values().any(|progress| !progress.is_cancelled());
    let cancel = Action::new("cancel", t::common::cancel(), |app: &mut Main, _: &mut Tx| {
        app.plugins.busy.values().for_each(|progress| progress.cancel());
    });
    let cancel = (works && fetches).then(|| cancel.build(page.k));
    let next = next.primary().disabled(works || plugins.store.is_none());
    let foot = row()
        .key("foot")
        .w_full()
        .center_y()
        .gap(12.0)
        .px(24.0)
        .py(14.0)
        .shrink_by(0.0)
        .child(line(summary.join(" · "), BODY, theme::muted()).key("summary").grow(1.0))
        .children(works.then(|| widgets::busy(page.k, 20.0)))
        .children(cancel)
        .child(back.build(page.k))
        .child(next.build(page.k));
    let head = col()
        .key("head")
        .w_full()
        .px(24.0)
        .pt(18.0)
        .pb(14.0)
        .gap(4.0)
        .shrink_by(0.0)
        .child(styled(t::guide::choose_plugins(), theme::TITLE, theme::ink()).key("title"))
        .child(note(t::guide::choose_plugins_about()).key("about"));
    let list = col().key("list").w_full().grow(1.0).min_h(0.0).scroll(ScrollSpec::default()).px(24.0).pb(12.0).gap(GAP);
    col()
        .key("choose")
        .child(head)
        .child(list.child(grid(columns, cards)).children(rest))
        .child(widgets::rule())
        .child(foot)
}

/// For pictures: some changed.
pub fn demo(app: &mut Main) {
    app.tab = crate::state::Tab::Guide;
    for (id, wanted) in [("log-analyzer", true), ("gallery", true), ("performance", false)] {
        app.plugins.choice.changed.insert(id.into(), wanted);
    }
}

/// For pictures: what was chosen is being done.
pub fn demo_works(app: &mut Main) {
    app.plugins.choice.works = true;
    app.plugins.choice.changed.extend(app.plugins.busy.keys().map(|id| (id.clone(), true)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Tab;

    #[test]
    fn nothing_to_do_is_done_at_once() {
        let mut app = Main { tab: Tab::Guide, ..Main::default() };
        assert_eq!(plan(&app), Plan::default());
        // Something else that was said doesn't hold the user up.
        app.notice = Some("offline".into());
        app.work_off(plan(&app));
        assert!(app.tab == Tab::Home);
    }

    #[test]
    fn what_could_not_be_fetched_keeps_the_user_here() {
        let mut app = Main { tab: Tab::Guide, ..Main::default() };
        app.plugins.choice.works = true;
        app.end_choice(vec![("log-analyzer".into(), InstallError::Fetch(FetchError::Offline("no".into())))]);
        assert!(app.tab == Tab::Guide && !app.plugins.choice.works);
        assert!(app.notice.is_some_and(|notice| notice.contains("log-analyzer")));
    }
}
