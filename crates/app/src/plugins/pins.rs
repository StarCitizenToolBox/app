//! A plugin's ways in besides the list: its place in the navigation, which the
//! user gives it, and for what comes with the app a card on the home page.

use super::draw::glyph;
use super::window::{self, Way};
use super::{Ask, Leave, Plugins};
use crate::shell::entry;
use crate::state::{Main, Page, Tab};
use rune::{El, Icon, ScrollSpec, Tx, col, row};
use rune_kit::{Menu, MenuItem, SortableItem, SortableList};
use sctoolbox_plugins::manifest::{Form, Manifest, Place};
use sctoolbox_plugins::package::Package;
use sctoolbox_plugins::store::Item;
use sctoolbox_ui::i18n::{self, t};
use sctoolbox_ui::icons;
use sctoolbox_ui::theme;
use sctoolbox_ui::widgets::{Action, Dialog, body, note, rule};

pub fn name(item: &Item) -> String {
    let manifest = item.package.as_ref().map(|package| &package.manifest);
    manifest.map_or(&*item.id, |manifest| manifest.name.get(i18n::locale().id)).to_string()
}

pub fn picture(item: &Item) -> &'static Icon {
    let package = item.package.as_deref();
    package.and_then(|package| glyph(Some(package), &package.manifest.icon)).unwrap_or(&icons::PUZZLE)
}

/// A plugin where it has a place of its own. That stays, dimmed, while the
/// plugin is turned off, and for what comes with the app when it was removed.
pub struct Spot {
    pub id: String,
    pub name: String,
    pub about: String,
    pub picture: &'static Icon,
    /// Why it can't be used now.
    pub off: Option<&'static str>,
}

/// How what can't be used is drawn.
pub const DIM: f32 = 0.45;

impl Spot {
    fn of(id: &str, package: Option<&Package>, off: Option<&'static str>) -> Self {
        let locale = i18n::locale().id;
        let manifest: Option<&Manifest> = package.map(|package| &package.manifest);
        Self {
            id: id.into(),
            name: manifest.map_or(id, |manifest| manifest.name.get(locale)).into(),
            about: manifest.map(|manifest| manifest.description.get(locale)).unwrap_or_default().into(),
            picture: manifest.and_then(|manifest| glyph(package, &manifest.icon)).unwrap_or(&icons::PUZZLE),
            off,
        }
    }

    fn there(item: &Item) -> Self {
        let off = match &item.problem {
            _ if !item.enabled => Some(t::plugins::turned_off()),
            Some(_) => Some(t::plugins::unusable()),
            None => None,
        };
        Self::of(&item.id, item.package.as_deref(), off)
    }

    fn gone(package: &Package) -> Self {
        Self::of(&package.manifest.id, Some(package), Some(t::plugins::not_installed()))
    }
}

pub fn spot(plugins: &Plugins, id: &str) -> Option<Spot> {
    let gone = || plugins.removed.iter().find(|package| package.manifest.id == id).map(|package| Spot::gone(package));
    plugins.item(id).map(Spot::there).or_else(gone)
}

/// The pinned plugins under a line of their own; they can be dragged into
/// another order.
pub fn rail(app: &Main, page: &mut Page) -> Option<El> {
    let plugins = &app.plugins;
    let pinned: Vec<Spot> = plugins.pins.iter().filter_map(|id| spot(plugins, id)).collect();
    if pinned.is_empty() {
        return None;
    }
    let shown = plugins.full.as_deref().filter(|_| app.tab == Tab::Pinned);
    let items: Vec<_> = pinned
        .into_iter()
        .map(|spot| {
            let (id, menu, name) = (spot.id.clone(), spot.id.clone(), spot.name);
            let selected = shown == Some(&*spot.id);
            let down = selected.then_some(app.last_tab != Tab::Pinned);
            let entry = entry(format!("pin-{id}"), spot.picture, &name, down, move |app, tx| app.open_pinned(&id, tx));
            let entry = match spot.off {
                Some(why) => entry.opacity(DIM).help(format!("{name} · {why}")),
                None => entry.help_when_truncated(name.clone()),
            };
            let entry = entry.on_secondary_press(move |app: &mut Main, at, _| {
                app.plugins.pin_menu = Some((menu.clone(), at.x, at.y));
            });
            SortableItem::new(spot.id, name, entry)
        })
        .collect();
    menu(app, page);
    let list = SortableList::new("pins")
        .label(t::plugins::pinned())
        .items(items)
        .gap(2.0)
        .state(&plugins.pin_list, |app: &mut Main| &mut app.plugins.pin_list)
        .on_move(|app: &mut Main, change| app.move_pin(change.from_index, change.to_index))
        .build(page.k);
    let list = col().key("scroll").w_full().shrink().min_h(0.0).scroll(ScrollSpec::default()).child(list);
    let line = row().key("line").w_full().px(10.0).py(6.0).child(rule());
    Some(col().key("pinned").w_full().shrink().min_h(0.0).child(line).child(list))
}

fn menu(app: &Main, page: &mut Page) {
    let Some((id, x, y)) = app.plugins.pin_menu.clone() else { return };
    let close = |app: &mut Main| app.plugins.pin_menu = None;
    let unpin =
        MenuItem::new(t::plugins::unpin()).icon(&icons::REMOVE).on_select_tx(move |app: &mut Main, tx: &mut Tx| {
            app.plugins.pin_menu = None;
            if app.tab == Tab::Pinned && app.plugins.full.as_deref() == Some(&*id) {
                app.leaves(&id, Leave::Unpin, tx);
            } else {
                app.unpin(&id);
            }
        });
    Menu::new("pin-menu").at(x, y).open(true).on_close(close).item(unpin).build_overlay(page.k, &mut page.layer);
}

/// What comes with the app and belongs on the home page, also when it was
/// removed. Always in the same order.
pub fn on_home(app: &Main) -> Vec<Spot> {
    let here = |package: &Package| package.manifest.places.contains(&Place::Home);
    let there = app.plugins.items.iter().filter(|item| item.preinstalled && item.package.as_deref().is_some_and(here));
    let gone = app.plugins.removed.iter().filter(|package| here(package)).map(|package| Spot::gone(package));
    let mut spots: Vec<Spot> = there.map(Spot::there).chain(gone).collect();
    spots.sort_by(|a, b| a.id.cmp(&b.id));
    spots
}

/// Its icon in colour, for a dialog.
pub fn large_picture(plugins: &Plugins, id: &str) -> El {
    let package = plugins.item(id).and_then(|item| item.package.as_ref());
    let package = package.or_else(|| plugins.removed.iter().find(|package| package.manifest.id == id));
    let glyph = package.and_then(|package| glyph(Some(package), &package.manifest.icon)).unwrap_or(&icons::PUZZLE);
    package.map(|package| plugins.covers.of(package)).unwrap_or_default().icon(glyph, 48.0)
}

/// The picture of a plugin beside what it does and what is asked.
pub fn about(picture: El, first: impl Into<String>, second: impl Into<String>) -> El {
    let texts = col()
        .key("texts")
        .grow(1.0)
        .min_w(0.0)
        .gap(4.0)
        .child(body(first).key("about"))
        .child(note(second).key("later"));
    row().key("plugin").w_full().center_y().gap(16.0).child(picture).child(texts)
}

/// A plugin asked for a place in the navigation. The question is in the
/// plugin's own window, where it has one: `here` is that window's plugin.
pub fn ask(app: &Main, page: &mut Page, here: Option<&str>) {
    let Some(Ask::Pin(id, _)) = &app.plugins.dialog else { return };
    let windowed = app.plugins.open.get(id).is_some_and(|open| open.form() == Form::Window);
    let Some(item) = app.plugins.item(id).filter(|_| here == windowed.then_some(&**id)) else { return };
    let name = name(item);
    let content = about(large_picture(&app.plugins, id), t::plugins::ask_pin_about(), t::plugins::ask_pin_later());
    let yes = Action::new("pin-yes", t::plugins::pin_it(), |app: &mut Main, _: &mut Tx| app.answer_pin()).primary();
    let no = Action::new("pin-no", t::plugins::not_now(), |app: &mut Main, _: &mut Tx| app.plugins.dialog = None);
    let dialog = Dialog::new("plugin-pin", t::plugins::ask_pin(&name), 460.0).child(content);
    let dialog = dialog.action(yes.build(page.k)).action(no.build(page.k));
    page.layer.push(dialog.build(page.window, |app: &mut Main| app.plugins.dialog = None));
}

impl Main {
    pub fn pin_plugin(&mut self, id: &str, pinned: bool) {
        // At once; the store says it again when it is written.
        self.plugins.pins.retain(|other| other != id);
        if pinned {
            self.plugins.pins.push(id.into());
        }
        let pins = self.plugins.pins.clone();
        self.change_plugins(move |store| store.set_pins(pins));
    }

    /// Its page goes with its place, when it is shown there.
    pub(super) fn unpin(&mut self, id: &str) {
        self.pin_plugin(id, false);
        if self.tab == Tab::Pinned && self.plugins.full.as_deref() == Some(id) {
            self.close_plugin(id);
            self.tab = Tab::Plugins;
        }
    }

    /// Places count what is shown: one in development may be away for now.
    fn move_pin(&mut self, from: usize, to: usize) {
        let plugins = &mut self.plugins;
        let shown: Vec<String> = plugins.pins.iter().filter(|id| spot(plugins, id).is_some()).cloned().collect();
        let (Some(moved), Some(goal)) = (shown.get(from), shown.get(to)) else { return };
        let Some(goal) = plugins.pins.iter().position(|id| id == goal) else { return };
        plugins.pins.retain(|id| id != moved);
        plugins.pins.insert(goal.min(plugins.pins.len()), moved.clone());
        let pins = plugins.pins.clone();
        self.change_plugins(move |store| store.set_pins(pins));
    }

    /// From the navigation, over whatever page there is: a full page opens
    /// beside it, a dialog over the page, and a window by itself.
    fn open_pinned(&mut self, id: &str, tx: &mut Tx) {
        self.enter_plugin(id, Way::Navigation, tx);
    }

    fn answer_pin(&mut self) {
        let Some(Ask::Pin(id, answer)) = self.plugins.dialog.take() else { return };
        self.plugins.pins.retain(|other| *other != id);
        self.plugins.pins.push(id);
        let pins = self.plugins.pins.clone();
        self.change_plugins(move |store| {
            let saved = store.set_pins(pins);
            // Only now: the plugin may ask at once whether it is there. It may
            // also have been closed meanwhile.
            let _ = answer.send(saved.is_ok());
            saved
        });
    }
}

/// The page that was opened from the navigation, with the line for the title
/// bar that says whose it is.
pub fn beside(app: &Main, page: &mut Page) -> Option<(El, El)> {
    let id = app.plugins.full.as_ref().filter(|_| app.tab == Tab::Pinned && app.plugins.beside)?;
    let open = app.plugins.open.get(id)?;
    Some((window::head(open, theme::BODY), window::content(id, open, page)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins::demo;

    #[test]
    fn what_isnt_shown_keeps_its_place() {
        let mut app = Main::default();
        demo::list(&mut app);
        app.plugins.pins = ["log-analyzer", "away", "keybindings"].map(String::from).to_vec();
        app.move_pin(1, 0);
        assert_eq!(app.plugins.pins, ["keybindings", "log-analyzer", "away"]);
        app.move_pin(0, 1);
        assert_eq!(app.plugins.pins, ["log-analyzer", "keybindings", "away"]);
        app.pin_plugin("keybindings", false);
        assert_eq!(app.plugins.pins, ["log-analyzer", "away"]);
    }
}
