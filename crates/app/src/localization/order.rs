//! The player's order of vehicles, asked for before they are numbered: what is
//! in the translation on the left, what gets a number on the right.

use super::Source;
use crate::state::{Main, Page};
use rune::{El, ScrollSpec, TextEdit, Tx, col, el, row};
use rune_kit::{IconButtonVariant, Kit, SortableItem, SortableList, SortableMove, SortableState, TextInput};
use sctoolbox_core::localization::{self as core, Vehicle};
use sctoolbox_ui::i18n::t;
use sctoolbox_ui::theme::{self, BODY, SMALL};
use sctoolbox_ui::widgets::{Action, Dialog, card, field, icon_button, line, styled};
use sctoolbox_ui::{icons, motion};

/// How high an entry of both lists is, with the space below it.
const ROW: f32 = 58.0;

pub(super) struct Order {
    source: Source,
    vehicles: Vec<Vehicle>,
    /// What gets a number, as positions in `vehicles`.
    sorted: Vec<usize>,
    /// The rest, as far as it is looked for.
    rest: Vec<usize>,
    query: TextEdit,
    list: SortableState,
}

/// A vehicle on its way from the left to the right.
struct Dragged(usize);

impl Order {
    pub fn new(source: Source, text: &str, order: &[String]) -> Self {
        let vehicles = core::vehicles(text);
        let place = |key: &String| vehicles.iter().position(|vehicle| vehicle.key == *key);
        let sorted = order.iter().filter_map(place).collect();
        let mut order =
            Self { source, vehicles, sorted, rest: Vec::new(), query: TextEdit::default(), list: SortableState::new() };
        order.look();
        order
    }

    /// Looks for what is typed among those without a number.
    fn look(&mut self) {
        let wanted = self.query.text.trim().to_lowercase();
        let fits = |vehicle: &Vehicle| {
            vehicle.name.to_lowercase().contains(&wanted) || vehicle.key.to_lowercase().contains(&wanted)
        };
        let rest = (0..self.vehicles.len()).filter(|i| !self.sorted.contains(i) && fits(&self.vehicles[*i]));
        self.rest = rest.collect();
    }

    fn add(&mut self, vehicle: usize) {
        if vehicle < self.vehicles.len() && !self.sorted.contains(&vehicle) {
            self.sorted.push(vehicle);
            self.look();
        }
    }

    fn remove(&mut self, vehicle: usize) {
        self.sorted.retain(|&other| other != vehicle);
        self.look();
    }

    fn shift(&mut self, change: &SortableMove) {
        if change.from_index < self.sorted.len() {
            let vehicle = self.sorted.remove(change.from_index);
            self.sorted.insert(change.to_index.min(self.sorted.len()), vehicle);
        }
    }

    /// The order to keep: vehicles this translation doesn't have stay at its
    /// end, another one may have them.
    fn keys(&self, before: &[String]) -> Vec<String> {
        let here = self.sorted.iter().map(|&i| self.vehicles[i].key.clone());
        let gone = before.iter().filter(|key| !self.vehicles.iter().any(|vehicle| vehicle.key == **key));
        here.chain(gone.cloned()).collect()
    }
}

impl Main {
    /// Installs, after asking for the order of the vehicles if they get numbers.
    pub(super) fn install_asking(&mut self, source: Source) {
        if !self.localization.options.vehicles {
            return self.install_localization(source);
        }
        if self.localization.working.is_some() || self.handle.is_none() {
            return;
        }
        self.localization.working = Some(source.name().to_owned());
        self.localization.problem = None;
        let order = self.config.as_ref().map(|config| config.localization.vehicle_order.clone()).unwrap_or_default();
        let (api, dns) = (self.api.clone(), self.internal_dns());
        let read = move || {
            let text = source.text(&api, dns)?;
            Ok(Order::new(source, &text, &order))
        };
        self.run(read, |app, order: anyhow::Result<Order>, _| {
            app.localization.working = None;
            match order {
                Ok(order) => app.localization.order = Some(order),
                Err(error) => app.installation_failed(&error),
            }
        });
    }

    fn install_ordered(&mut self) {
        let Some(order) = self.localization.order.take() else { return };
        self.change_config(|config| {
            config.localization.vehicle_order = order.keys(&config.localization.vehicle_order);
        });
        self.install_localization(order.source);
    }

    fn close_order(&mut self) {
        self.localization.order = None;
        self.localization.advanced = self.localization.kept.take();
    }

    fn in_order(&mut self, change: impl FnOnce(&mut Order)) {
        if let Some(order) = &mut self.localization.order {
            change(order);
        }
    }
}

pub(super) fn dialog(app: &Main, page: &mut Page) {
    let Some(order) = &app.localization.order else { return };
    let close = Main::close_order;
    let width = page.window.0 * 0.75;
    // Besides the lists: the title, the note and the buttons.
    let height = page.window.1 * 0.86;
    let lists = row()
        .key("lists")
        .w_full()
        .h(height - 246.0)
        .gap(12.0)
        .child(rest(order, page.k).grow(2.0).flex_basis(0.0))
        .child(sorted(order, page.k).grow(3.0).flex_basis(0.0));
    let about = styled(t::localization::order_about(), BODY, theme::ink()).key("text");
    let about = el().key("about").w_full().padding(8.0).mb(12.0).radius(4.0).fill(theme::white(0.03)).child(about);
    let install =
        Action::new("install", t::localization::install(), |app: &mut Main, _: &mut Tx| app.install_ordered());
    let cancel = Action::new("cancel", t::common::cancel(), move |app: &mut Main, _: &mut Tx| close(app));
    let dialog = Dialog::new("vehicle-order", t::localization::vehicles(), width)
        .height(height)
        .child(about)
        .child(lists)
        .action(install.primary().build(page.k))
        .action(cancel.build(page.k));
    page.layer.push(dialog.build(page.window, close));
}

fn list(key: &'static str, title: String) -> El {
    let title = line(title, theme::bold(14.0, 20.0), theme::ink()).key("title").padding(4.0);
    card(key).h_full().min_w(0.0).pl(8.0).pt(8.0).pr(8.0).child(title)
}

fn vehicle(name: String, key: &str) -> El {
    col()
        .key("vehicle")
        .w_full()
        .h(ROW - 4.0)
        .px(8.0)
        .justify_center()
        .radius(4.0)
        .fill(theme::white(0.05))
        .child(line(name, BODY, theme::ink()).key("name"))
        .child(line(key.to_owned(), SMALL, theme::white(0.4)).key("key"))
}

/// Those without a number. Pressed or dropped on the other list, they get one.
fn rest(order: &Order, k: &Kit) -> El {
    let search = TextInput::new(&order.query)
        .label(t::localization::order_search())
        .placeholder(t::localization::order_search())
        .width(None)
        .on_edit_opt(|app: &mut Main| Some(&mut app.localization.order.as_mut()?.query))
        .on_change(|app: &mut Main, _| app.in_order(Order::look));
    let clear = Action::new("clear", t::common::clear(), |app: &mut Main, _| {
        app.in_order(|order| {
            order.query = TextEdit::default();
            order.look();
        });
    });
    let clear = clear.disabled(order.query.text.is_empty()).build(k);
    let search = row()
        .key("search")
        .w_full()
        .py(12.0)
        .gap(6.0)
        .center_y()
        .child(field(k, search).key("query").grow(1.0).min_w(0.0))
        .child(clear);
    let at = |app: &Main, i: usize| Some(*app.localization.order.as_ref()?.rest.get(i)?);
    let rows = col().key("rows").w_full().virtual_rows(
        order.rest.len(),
        ROW,
        move |app: &Main, i| at(app, i).unwrap_or(usize::MAX).to_string().into(),
        move |app: &Main, i| {
            let found = at(app, i).and_then(|i| Some((i, app.localization.order.as_ref()?.vehicles.get(i)?)));
            let Some((i, entry)) = found else { return el() };
            let preview = (entry.name.clone(), entry.key.clone());
            let entry = vehicle(entry.name.clone(), &entry.key)
                .role("button")
                .label(t::localization::order_add(&entry.name))
                .focusable(true)
                .hover_fill(theme::white(0.09))
                .drag_payload(Dragged(i))
                .drag_preview(move |_: &Main| {
                    vehicle(preview.0.clone(), &preview.1).w(320.0).fill(theme::popup()).border(1.0, theme::accent())
                })
                .on_press(move |app: &mut Main, _: &mut Tx| app.in_order(|order| order.add(i)));
            el().w_full().h(ROW).child(entry)
        },
    );
    let scroll = col().key("rest-scroll").w_full().grow(1.0).min_h(0.0).scroll(ScrollSpec::default()).child(rows);
    list("rest", t::localization::order_vehicles().into()).child(search).child(scroll)
}

fn sorted(order: &Order, k: &Kit) -> El {
    let items = order.sorted.iter().enumerate().map(|(place, &i)| {
        let entry = &order.vehicles[i];
        let name = format!("{:03} - {}", place + 1, entry.name);
        let remove = icon_button(
            k,
            "remove",
            &icons::DELETE,
            t::localization::order_remove(&entry.name),
            IconButtonVariant::Ghost,
            move |app: &mut Main, _| app.in_order(|order| order.remove(i)),
        );
        let entry_row = row()
            .w_full()
            .h(ROW - 4.0)
            .gap(4.0)
            .center_y()
            .child(remove)
            .child(vehicle(name, &entry.key).w(0.0).grow(1.0));
        SortableItem::new(entry.key.clone(), entry.name.clone(), entry_row)
    });
    let items: Vec<_> = items.collect();
    let empty = items.is_empty();
    let rows = SortableList::new("sorted-list")
        .label(t::localization::order_sorted())
        .items(items)
        .gap(4.0)
        .scrollable(true)
        .state(&order.list, |app: &mut Main| {
            // The list is only drawn while the order is open.
            &mut app.localization.order.get_or_insert_with(|| Order::new(Source::Custom("".into()), "", &[])).list
        })
        .on_move(|app: &mut Main, change| app.in_order(|order| order.shift(&change)))
        .build(k);
    let hint = empty.then(|| {
        let hint = styled(t::localization::order_drop_here(), BODY, theme::muted()).key("hint");
        motion::fade(el().key("empty").absolute(0.0, 0.0).w_full().h_full().center().inert().child(hint), 0.167)
    });
    let body = col().key("sorted-body").w_full().grow(1.0).min_h(0.0).child(rows.w_full().grow(1.0).min_h(0.0));
    list("sorted", t::localization::order_sorted().into())
        .child(body.children(hint))
        .on_payload_drop_as(|app: &mut Main, dragged: &Dragged, _, _| app.in_order(|order| order.add(dragged.0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "vehicle_NameA=Alpha\nvehicle_NameB=Beta\nvehicle_NameC=Gamma\n";

    fn order(before: &[&str]) -> Order {
        let before: Vec<String> = before.iter().map(ToString::to_string).collect();
        Order::new(Source::Custom(TEXT.into()), TEXT, &before)
    }

    #[test]
    fn what_is_chosen_leaves_the_other_list() {
        let mut order = order(&["vehicle_NameC", "vehicle_NameGone"]);
        assert_eq!((order.sorted.clone(), order.rest.clone()), (vec![2], vec![0, 1]));
        order.add(0);
        order.add(0);
        assert_eq!((order.sorted.clone(), order.rest.clone()), (vec![2, 0], vec![1]));
        order.remove(2);
        assert_eq!((order.sorted.clone(), order.rest.clone()), (vec![0], vec![1, 2]));
    }

    #[test]
    fn searching_keeps_the_order() {
        let mut order = order(&["vehicle_NameB"]);
        order.query.text = " gam".into();
        order.look();
        assert_eq!((order.sorted.clone(), order.rest.clone()), (vec![1], vec![2]));
    }

    #[test]
    fn unknown_vehicles_are_kept_at_the_end() {
        let before = ["vehicle_NameGone", "vehicle_NameB"].map(String::from);
        let mut order = order(&["vehicle_NameGone", "vehicle_NameB"]);
        order.add(0);
        assert_eq!(order.keys(&before), ["vehicle_NameB", "vehicle_NameA", "vehicle_NameGone"]);
    }
}
