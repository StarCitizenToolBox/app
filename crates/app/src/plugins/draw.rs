//! A plugin's page, drawn with the app's components: one function for each
//! kind of `packages/api/src/ui.ts` in the plugins repository. What a page
//! says is data from outside: what makes no sense is left out.

use super::look::Ink;
use super::view::child_key;
use super::window::Open;
use crate::state::{Main, Page};
use rune::{Color, Drag, El, Icon, PointerButton, ScrollSpec, TextEdit, Tx, col, el, icon, row};
use rune_kit::{
    Button, ButtonVariant, Callout, Checkbox, ControlSize, IconButtonVariant, Kit, Menu, MenuItem, MenuState,
    Placement, RadioItem, SegmentedControl, Select, SelectAppearance, SelectOption, SelectState, Switch, TextArea,
    TextInput,
};
use sctoolbox_plugins::manifest::Form;
use sctoolbox_plugins::package::Package;
use sctoolbox_plugins::tree::Node;
use sctoolbox_ui::icons;
use sctoolbox_ui::theme::{self, BODY, SMALL};
use sctoolbox_ui::widgets::{self, Dialog};
use serde_json::{Value as Json, json};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

/// One of the app's icons, or an SVG from the package.
pub fn glyph(package: Option<&Package>, name: &str) -> Option<&'static Icon> {
    static NAMES: LazyLock<HashMap<&'static str, &'static Icon>> =
        LazyLock::new(|| icons::ALL.iter().map(|icon| (icon.name, *icon)).collect());
    // rune wants icons that live as long as the program. A plugin has few.
    static OWN: LazyLock<Mutex<HashMap<String, &'static Icon>>> = LazyLock::new(Mutex::default);
    let Some(file) = name.strip_prefix("asset:") else { return NAMES.get(name).copied() };
    let svg = &*package?.drawing(file)?;
    let mut own = OWN.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(icon) = own.get(svg) {
        return Some(icon);
    }
    let body: &'static str = Box::leak(svg.to_string().into_boxed_str());
    let icon: &'static Icon = Box::leak(Box::new(Icon::svg(body, body)));
    own.insert(svg.into(), icon);
    Some(icon)
}

pub fn row_key(row: usize) -> String {
    format!("row{row}")
}

/// Of the part of a list that scrolls: in the main window there can be two pages.
pub fn scroller(plugin: &str, list: &Node) -> String {
    format!("scroll-{plugin}-{}", list.text("key"))
}

pub fn heights(list: &Node) -> Vec<f32> {
    let height = |height: &Json| (height.as_f64().unwrap_or(32.0) as f32).clamp(1.0, 4000.0);
    match list.props.get("heights") {
        Some(Json::Array(heights)) => heights.iter().map(height).collect(),
        Some(all) => vec![height(all)],
        None => vec![32.0],
    }
}

/// How many rows a list has. For each of them something is kept, whatever number
/// the plugin gives.
fn rows(list: &Node) -> usize {
    list.count("count").unwrap_or(0).min(2_000_000)
}

/// How high the rows before this one are together.
pub fn above(list: &Node, row: usize) -> f32 {
    let (heights, row) = (heights(list), row.min(rows(list)));
    let known: f32 = heights.iter().take(row).sum();
    known + heights.last().copied().unwrap_or(0.0) * row.saturating_sub(heights.len()) as f32
}

/// The row that is so far down, or begins there.
fn row_at(heights: &[f32], count: usize, top: f32) -> usize {
    let (mut end, last) = (0.0, heights.last().copied().unwrap_or(32.0));
    for (row, height) in heights.iter().enumerate() {
        end += height;
        if end > top + 0.5 {
            return row;
        }
    }
    (heights.len() + ((top + 0.5 - end) / last) as usize).min(count.saturating_sub(1))
}

/// Brighter than the app's fills, for text.
pub fn tone(name: &str) -> Color {
    match name {
        "muted" => theme::muted(),
        "faint" => theme::faint(),
        "accent" => theme::accent(),
        "good" => Color::srgb(0x6C_CB5F),
        "caution" => theme::caution(),
        "bad" => Color::srgb(0xFF_7A85),
        _ => theme::ink(),
    }
}

/// What shadows of a dialog's page have around it: of the dialog's margin.
pub const EDGE: f32 = 16.0;

pub fn page(id: &str, open: &Open, tree: &Arc<Node>, page: &mut Page) -> El {
    let natural = open.natural();
    let (k, window, layer) = (page.k, page.window, &mut page.layer);
    let mut draw = Draw::new(id.into(), open, tree, layer);
    (draw.k, draw.window, draw.natural) = (k, window, natural);
    draw.keys = first_for_keys(tree);
    let content = draw.node(tree, &mut Vec::new()).key("content");
    // Nothing of it is over the window's own parts. Shadows reach the edge.
    let (own, name) = (open.form() == Form::Dialog, id.to_string());
    let frame = if own {
        col().ml(-EDGE).mr(-EDGE).px(EDGE).pb(EDGE).pt(EDGE).mt(-EDGE)
    } else {
        // A page lays itself out in all of the room.
        col()
    };
    let sized = move |app: &mut Main, [_, _, w, h]: [f32; 4], tx: &mut Tx| {
        if let Some(open) = app.plugins.open.get_mut(&name) {
            open.sized(w, h);
        }
        tx.live_only();
    };
    let stretch = |el: El| match (natural, own) {
        (true, _) => el,
        (false, true) => stretched(el, tree),
        (false, false) => el.grow(1.0).min_h(0.0),
    };
    let content = stretch(content);
    let room = stretch(col().key(room_key(id)).w_full().on_layout_tx(sized));
    frame.clip_soft(0.0).child(room.child(content))
}

pub fn room_key(plugin: &str) -> String {
    format!("room-{plugin}")
}

/// A dialog has its own.
fn first_for_keys(node: &Node) -> Option<u32> {
    if node.handler("onKeyDown").is_some() && !node.flag("disabled") {
        return Some(node.id);
    }
    node.children.iter().filter(|child| child.kind != "dialog").find_map(|child| first_for_keys(child))
}

/// Whether something below takes what height it gets and has none itself.
pub fn fills(node: &Node) -> bool {
    node.children.iter().any(|child| match child.kind.as_str() {
        "list" | "code" | "view" if child.style.as_ref().is_some_and(|style| style.height.is_some()) => false,
        "list" | "code" => true,
        // Lies over the page.
        "dialog" => false,
        _ => fills(child),
    })
}

/// As high as its dialog, whose height is given. Where nothing in `node` can give
/// way, it may be higher, and the dialog scrolls with its margin at the end.
pub fn stretched(el: El, node: &Node) -> El {
    fn gives_way(node: &Node) -> bool {
        node.style.as_ref().is_some_and(|style| super::look::scrolls(style))
            || node.children.iter().any(|child| gives_way(child))
    }
    let el = el.grow(1.0);
    if node.kind == "list" || fills(node) || gives_way(node) { el.min_h(0.0) } else { el.shrink_by(0.0) }
}

/// As high as a button, for what stands in a row with one.
const CONTROL: f32 = 32.0;

pub struct Draw<'a> {
    pub id: Rc<str>,
    pub open: &'a Open,
    tree: &'a Arc<Node>,
    pub k: &'static Kit,
    window: (f32, f32),
    layer: &'a mut Vec<El>,
    /// What is drawn decides how high its dialog is, which scrolls as a whole:
    /// nothing in it gives way or scrolls by itself.
    pub natural: bool,
    /// How text looks that says nothing itself.
    pub ink: Ink,
    /// The pointer is over what this is in.
    pub hovered: bool,
    /// Seconds the next one comes in after its first sibling.
    pub later: f32,
    /// The one that gets the keys without having been pressed: the first that
    /// listens on the page, and in each dialog.
    pub keys: Option<u32>,
    pub in_dialog: bool,
}

/// Where a node is in the page.
pub type Path = Vec<usize>;

pub fn at<'a>(tree: &'a Node, path: &[usize]) -> Option<&'a Node> {
    path.iter().try_fold(tree, |node, i| node.children.get(*i).map(Arc::as_ref))
}

impl<'a> Draw<'a> {
    fn new(id: Rc<str>, open: &'a Open, tree: &'a Arc<Node>, layer: &'a mut Vec<El>) -> Self {
        let (k, window, natural) = (theme::kit(), (0.0, 0.0), false);
        Self {
            id,
            open,
            tree,
            k,
            window,
            layer,
            natural,
            ink: Ink::default(),
            hovered: false,
            later: 0.0,
            keys: None,
            in_dialog: false,
        }
    }

    pub fn press(&self, node: &Node, name: &str) -> impl Fn(&mut Main, Vec<Json>) + Clone + 'static {
        let (id, handler) = (self.id.clone(), node.handler(name));
        move |app: &mut Main, args| app.plugin_press(&id, handler, args, true)
    }

    fn icon(&self, node: &Node, name: &str) -> Option<&'static Icon> {
        glyph(Some(&self.open.package), node.text(name))
    }

    pub fn children(&mut self, node: &Node, path: &mut Path, stagger: Option<f32>) -> Vec<El> {
        let mut children = Vec::with_capacity(node.children.len());
        for (i, child) in node.children.iter().enumerate() {
            path.push(i);
            self.later = stagger.map_or(0.0, |step| step * i as f32);
            let drawn = self.node(child, path);
            self.later = 0.0;
            path.pop();
            children.push(drawn.key(child_key(child)));
        }
        children
    }

    fn node(&mut self, node: &Node, path: &mut Path) -> El {
        match node.kind.as_str() {
            "page" | "view" => return self.view(node, path),
            "canvas" => return self.canvas(node, path),
            "image" => return self.picture(node, path),
            "video" => return self.film(node, path),
            "icon" => return self.symbol(node),
            "text" => return self.words(node, path),
            "list" | "code" => return self.filling(node, path),
            _ => {}
        }
        let later = std::mem::take(&mut self.later);
        let control = self.component(node, path);
        if node.style.is_none() {
            return control;
        }
        self.later = later;
        self.framed(control, node)
    }

    fn component(&mut self, node: &Node, path: &mut Path) -> El {
        match node.kind.as_str() {
            "divider" => widgets::rule().shrink_by(0.0),
            "badge" => {
                let color = tone(node.text("tone"));
                let label = widgets::line(node.text("value"), SMALL, color);
                row().px(7.0).h(20.0).center().radius(10.0).fill(color.alpha(0.16)).self_center().child(label)
            }
            "keycap" => {
                let color = tone(node.text("tone"));
                let label = widgets::line(node.text("value"), SMALL, color);
                let cap = row().px(7.0).min_w(24.0).h(24.0).center().radius(theme::RADIUS).self_center();
                cap.fill(theme::white(0.08)).border(1.0, theme::white(0.16)).child(label)
            }
            "callout" => self.callout(node, path),
            "button" => self.button(node),
            "toggle" => {
                let (press, on) = (self.press(node, "onChange"), node.flag("on"));
                let switch = Switch::new(on).label(node.text("label")).hide_label();
                let switch = switch.on_toggle(move |app| press(app, vec![json!(!on)])).build(self.k);
                if node.flag("hideLabel") {
                    return disabled(switch, node);
                }
                let label = widgets::line(node.text("label"), BODY, theme::ink());
                disabled(row().center_y().gap(10.0).child(switch.key("switch")).child(label.key("label")), node)
            }
            "checkbox" => {
                let (press, on) = (self.press(node, "onChange"), node.flag("on"));
                let toggle = move |app: &mut Main| press(app, vec![json!(!on)]);
                disabled(Checkbox::new(on).label(node.text("label")).on_toggle(toggle).build(self.k), node)
            }
            "radio" => {
                let press = self.press(node, "onChange");
                let radio =
                    RadioItem::new(node.text("label"), node.flag("on")).on_select(move |app| press(app, vec![]));
                disabled(radio.build(self.k), node)
            }
            "select" => self.select(node),
            "menu" => self.menu(node),
            "tabs" => self.tabs(node),
            "input" if node.count("rows").is_some() => self.area(node),
            "input" => self.input(node),
            "slider" => self.slider(node),
            "audio" => self.tune(node),
            "model" => self.stage(node),
            "progress" => {
                let value = node.number("value").map(|value| value.clamp(0.0, 1.0));
                widgets::progress(self.k, value).w_full()
            }
            "busy" => widgets::busy(self.k, node.number("size").unwrap_or(20.0).clamp(8.0, 64.0)),
            "dialog" => self.dialog(node, path),
            _ => el(),
        }
    }

    /// Buttons and the wheel over it go to a module that listens: see
    /// `Main::plugin_event`, which wants to know where it is.
    pub fn capture(&self, frame: El, path: &Path) -> El {
        let (id, place) = (self.id.clone(), path.clone());
        let all = [PointerButton::Primary, PointerButton::Secondary, PointerButton::Middle];
        frame.pointer_buttons(all).on_drag(|_: &mut Main, _: &mut Drag, tx: &mut Tx| tx.live_only()).on_layout_tx(
            move |app: &mut Main, rect, tx| {
                if let Some(open) = app.plugins.open.get_mut(&*id) {
                    open.captures.insert(place.clone(), rect);
                }
                tx.live_only();
            },
        )
    }

    fn callout(&mut self, node: &Node, path: &mut Path) -> El {
        let callout = match node.text("tone") {
            "good" => Callout::success(),
            "caution" => Callout::warning(),
            "bad" => Callout::danger(),
            _ => Callout::info(),
        };
        let mut callout = callout.title(node.text("title"));
        if !node.text("text").is_empty() {
            callout = callout.description(node.text("text"));
        }
        if node.handler("onClose").is_some() {
            let press = self.press(node, "onClose");
            callout = callout.trailing(widgets::close_button(self.k, move |app: &mut Main| press(app, vec![])));
        }
        let children = self.children(node, path, None);
        // Buttons stand in a row below the text, as wide as they are.
        let button = |child: &Arc<Node>| matches!(child.kind.as_str(), "button" | "menu" | "select");
        let children = if !children.is_empty() && node.children.iter().all(button) {
            vec![row().key("actions").flex_wrap().gap(8.0).pt(4.0).children(children)]
        } else {
            children
        };
        // As tall as its text, also where it is all there is on a page.
        col().w_full().child(callout.children(children).build(self.k).w_full())
    }

    fn button(&self, node: &Node) -> El {
        let press = self.press(node, "onPress");
        let press = move |app: &mut Main, _: &mut Tx| press(app, vec![]);
        let glyph = self.icon(node, "icon");
        let label = node.text("label");
        if node.flag("hideLabel") && glyph.is_some() {
            let variant = match node.text("kind") {
                "ghost" => IconButtonVariant::Ghost,
                _ => IconButtonVariant::Neutral,
            };
            let button = widgets::icon_button(self.k, "button", glyph.unwrap_or(&icons::MORE), label, variant, press);
            return disabled(button, node);
        }
        let size = if node.flag("small") { ControlSize::Small } else { ControlSize::Regular };
        let mut button = Button::new(label).control_size(size).disabled(node.flag("disabled")).on_press(press);
        if let Some(glyph) = glyph {
            button = button.leading_with(move |color| icon(glyph, 14.0).color(color));
        }
        button = match node.text("kind") {
            "primary" => button.variant(ButtonVariant::Submit),
            "ghost" => button.variant(ButtonVariant::Ghost),
            "danger" => button.variant(ButtonVariant::Danger),
            _ => button,
        };
        if !node.text("help").is_empty() {
            button = button.help(node.text("help"));
        }
        button.build(self.k)
    }

    fn select(&mut self, node: &Node) -> El {
        static CLOSED: SelectState = SelectState::new();
        let press = self.press(node, "onChange");
        let (id, key) = (self.id.clone(), node.text("key").to_string());
        let options = options(node).into_iter().map(|(id, label)| SelectOption::new(id, label));
        let select = Select::options(format!("select-{key}"), options)
            .label(node.text("label"))
            .current(Some(node.text("value")))
            .appearance(SelectAppearance::Field)
            .control_size(ControlSize::Regular)
            .max_height(360.0)
            .open_state(self.open.selects.get(&key).unwrap_or(&CLOSED), move |app: &mut Main| {
                let Main { plugins, .. } = app;
                match plugins.open.get_mut(&*id) {
                    Some(open) => open.selects.entry(key.clone()).or_default(),
                    None => &mut plugins.no_select,
                }
            })
            .on_choose(move |app: &mut Main, chosen: &str, _: &mut Tx| press(app, vec![json!(chosen)]));
        // The list finds its place by the key of what it dropped from: a page's
        // own key goes around it.
        disabled(row().w_full().min_w(0.0).shrink().child(select.fill().build(self.k, self.layer)), node)
    }

    fn menu(&mut self, node: &Node) -> El {
        static CLOSED: MenuState = MenuState::new();
        let (id, key) = (self.id.clone(), node.text("key").to_string());
        let size = if node.flag("small") { ControlSize::Small } else { ControlSize::Regular };
        let mut trigger = Button::new(node.text("label"))
            .control_size(size)
            .disabled(node.flag("disabled"))
            .trailing_with(|color| icon(&icons::CHEVRON_DOWN, 10.0).color(color));
        if let Some(glyph) = self.icon(node, "icon") {
            trigger = trigger.leading_with(move |color| icon(glyph, 14.0).color(color));
        }
        let mut menu = Menu::new(format!("menu-{key}"))
            .label(node.text("label"))
            .trigger(trigger.build(self.k))
            .placement(Placement::BottomEnd)
            .open_state(self.open.menus.get(&key).unwrap_or(&CLOSED), move |app: &mut Main| {
                // The state of a window that just closed is nobody's.
                let Main { plugins, .. } = app;
                match plugins.open.get_mut(&*id) {
                    Some(open) => open.menus.entry(key.clone()).or_default(),
                    None => &mut plugins.no_menu,
                }
            });
        for item in node.props.get("items").and_then(Json::as_array).into_iter().flatten() {
            let (Some(id), Some(label)) = (item["id"].as_str(), item["label"].as_str()) else { continue };
            let press = self.press(node, "onSelect");
            let (chosen, off) = (id.to_string(), item["disabled"].as_bool().unwrap_or_default());
            let mut entry = MenuItem::new(label).key(id).disabled(off);
            if let Some(glyph) = item["icon"].as_str().and_then(|name| glyph(Some(&self.open.package), name)) {
                entry = entry.icon(glyph);
            }
            menu = menu.item(entry.on_select(move |app: &mut Main| press(app, vec![json!(chosen)])));
        }
        row().shrink_by(0.0).child(menu.build(self.k, self.layer))
    }

    fn tabs(&self, node: &Node) -> El {
        let (ids, labels): (Vec<String>, Vec<String>) = options(node).into_iter().unzip();
        let selected = ids.iter().position(|id| id == node.text("value"));
        let press = self.press(node, "onChange");
        SegmentedControl::new(&labels, selected)
            .label(node.text("label"))
            .as_tabs()
            .fit()
            .on_pick(move |app: &mut Main, i, _: &mut Tx| {
                if let Some(id) = ids.get(i) {
                    press(app, vec![json!(id)]);
                }
            })
            .build(self.k)
    }

    fn input(&self, node: &Node) -> El {
        static EMPTY: LazyLock<TextEdit> = LazyLock::new(TextEdit::default);
        let key: Rc<str> = node.text("key").into();
        let edit = self.open.texts.get(&*key).map_or(&*EMPTY, |text| &text.edit);
        let (id, field) = (self.id.clone(), key.clone());
        let mut input = TextInput::new(edit)
            .label(node.text("label"))
            .placeholder(node.text("placeholder"))
            .width(None)
            .disabled(node.flag("disabled"))
            .on_edit(move |app: &mut Main| app.plugin_text(&id, &field));
        if node.flag("search") {
            input = input.leading(icon(&icons::SEARCH, 12.0).color(theme::muted()));
        }
        let (id, field) = (self.id.clone(), key.clone());
        let input = input.on_change(move |app: &mut Main, _: &mut Tx| app.plugin_typed(&id, &field));
        let id = self.id.clone();
        let input = input.on_submit(move |app: &mut Main, _: &mut Tx| app.plugin_submit(&id, &key));
        input.build(self.k).h(CONTROL).min_w(60.0)
    }

    /// A field of several lines, which grows with its text.
    fn area(&self, node: &Node) -> El {
        static EMPTY: LazyLock<TextEdit> = LazyLock::new(TextEdit::default);
        let field: Rc<str> = node.text("key").into();
        let edit = self.open.texts.get(&*field).map_or(&*EMPTY, |text| &text.edit);
        let rows = node.count("rows").unwrap_or(1).clamp(1, 40);
        let most = node.count("maxRows").unwrap_or(rows).clamp(rows, 40);
        let ((id, key), (id2, key2)) = ((self.id.clone(), field.clone()), (self.id.clone(), field));
        TextArea::new(edit)
            .label(node.text("label"))
            .placeholder(node.text("placeholder"))
            .width(None)
            .auto_grow(rows, most)
            .return_inserts_newline(true)
            .disabled(node.flag("disabled"))
            .on_edit(move |app: &mut Main| app.plugin_text(&id, &key))
            .on_change(move |app: &mut Main, _: &mut Tx| app.plugin_typed(&id2, &key2))
            .build(self.k)
            .w_full()
    }

    pub fn list(&mut self, node: &Node, path: &mut Path) -> El {
        // A menu in a row opens over everything; its row is made by the list
        // alone, later.
        for (i, child) in node.children.iter().enumerate() {
            if child.find(&|node| matches!(node.kind.as_str(), "menu" | "select" | "dialog")).is_some() {
                path.push(i);
                self.node(child, path);
                path.pop();
            }
        }
        let count = rows(node);
        let heights: Rc<[f32]> = heights(node).into();
        let all = heights.clone();
        let height = move |row: usize| heights.get(row).or(heights.last()).copied().unwrap_or(32.0);
        let first = node.count("first").unwrap_or(0);
        let (tree, place, id) = (self.tree.clone(), path.clone(), self.id.clone());
        let (known, guess) = (height.clone(), height(0));
        let version: Vec<u32> = all.iter().map(|height| height.to_bits()).collect();
        let (ink, hovered) = (self.ink.clone(), self.hovered);
        let build = move |app: &Main, i: usize| {
            let frame = el().w_full().h(height(i));
            let (Some(open), Some(k)) = (app.plugins.open.get(&*id), i.checked_sub(first)) else { return frame };
            let mut path = place.clone();
            path.push(k);
            let Some(node) = at(&tree, &path) else { return frame };
            let mut layer = Vec::new();
            let mut draw = Draw::new(id.clone(), open, &tree, &mut layer);
            (draw.ink, draw.hovered) = (ink.clone(), hovered);
            frame.child(draw.node(node, &mut path).w_full().h_full())
        };
        let (id, own) = (self.id.clone(), node.text("key").to_string());
        let rows = col()
            .key("rows")
            .w_full()
            .growth(rune::GrowthSpec::default())
            .virtual_rows(count, guess, |_: &Main, i| row_key(i).into(), build)
            .virtual_row_heights(move |_: &Main, i| known(i))
            // Otherwise a million rows are asked for both in every frame.
            .virtual_rows_version(())
            .virtual_rows_append_only()
            .virtual_row_heights_version(version)
            .on_visible_rows(move |app: &mut Main, rows| {
                if let Some(open) = app.plugins.open.get_mut(&*id) {
                    let others = open.sees(&own, rows);
                    if !open.dues.is_empty() {
                        app.plugin_settle(&id);
                    }
                    if others {
                        app.plugin_photos(&id);
                    }
                }
                // The rows come with the plugin's next page.
                false
            });
        let scroller = col().grow(1.0).min_h(0.0).min_w(0.0).scroll(ScrollSpec::default()).child(rows);
        let Some(handler) = node.handler("onScroll") else { return scroller };
        let id = self.id.clone();
        scroller.on_scroll_offset_state(move |app: &mut Main, at: rune::ScrollPos, tx: &mut Tx| {
            tx.live_only();
            let (top, height) = (at.offset[1].max(0.0), at.viewport[1]);
            let event = json!({
                "type": "scroll", "row": row_at(&all, count, top), "top": top, "height": height,
                "total": at.max[1] + height,
            });
            if let Some(open) = app.plugins.open.get(&*id) {
                open.session.happened(handler, event);
            }
        })
    }

    fn dialog(&mut self, node: &Node, path: &mut Path) -> El {
        let width = node.number("width").unwrap_or(480.0).min(self.window.0 - 48.0).max(200.0);
        let key = format!("dialog-{}", node.text("key"));
        // Without buttons of its own it has the way back.
        let mut dialog = if node.children.iter().any(|child| child.kind == "actions") {
            Dialog::new(key, node.text("title"), width)
        } else {
            let press = self.press(node, "onClose");
            let back = widgets::back_button(move |app: &mut Main, _| press(app, vec![])).ml(-1.0);
            let title = widgets::line(node.text("title"), theme::DIALOG_TITLE, theme::ink()).key("title");
            Dialog::with_title(key, row().w_full().center_y().gap(10.0).child(back).child(title), width)
        };
        if let Some(height) = node.number("height") {
            dialog = dialog.height(height.min(self.window.1 - 72.0));
        }
        let mut body = Vec::new();
        // Menus of a dialog open over it.
        let below = std::mem::take(self.layer);
        let outer = std::mem::replace(&mut self.natural, node.number("height").is_none() && !fills(node));
        let keys = std::mem::replace(&mut self.keys, first_for_keys(node));
        let behind = std::mem::replace(&mut self.in_dialog, true);
        for (i, child) in node.children.iter().enumerate() {
            path.push(i);
            if child.kind == "actions" {
                for action in self.children(child, path, None) {
                    dialog = dialog.action(action);
                }
            } else {
                body.push(self.node(child, path).key(child_key(child)));
            }
            path.pop();
        }
        (self.natural, self.keys, self.in_dialog) = (outer, keys, behind);
        let content = col().key("content").w_full().gap(14.0).children(body);
        let content = if node.number("height").is_some() { stretched(content, node) } else { content };
        let press = self.press(node, "onClose");
        let dialog = dialog.child(content).build(self.window, move |app: &mut Main| press(app, vec![]));
        let above = std::mem::replace(self.layer, below);
        self.layer.push(dialog);
        self.layer.extend(above);
        el().absolute(0.0, 0.0)
    }
}

pub fn disabled(control: El, node: &Node) -> El {
    if node.flag("disabled") { control.disabled(true).opacity(0.45) } else { control }
}

fn options(node: &Node) -> Vec<(String, String)> {
    let options = node.props.get("options").and_then(Json::as_array).into_iter().flatten();
    options.filter_map(|option| Some((option["id"].as_str()?.into(), option["label"].as_str()?.into()))).collect()
}
