//! What a plugin lays out itself: `view`, `text`, `image`, `icon` and `canvas`
//! with a style, what they look like under the pointer, and what they hear.

use super::draw::{Draw, Path, glyph};
use super::look::{self, Ink, Part};
use super::photos::{self, Source};
use super::picture::Brush;
use crate::state::Main;
use rune::{Drag, El, Key, KeyEvent, Mods, Phase, PointerButton, PointerEvent, Tx, WheelEvent, col, el, icon, row};
use sctoolbox_plugins::style::{self, Cells, Display, Style, TextAlign};
use sctoolbox_plugins::tree::Node;
use sctoolbox_ui::{icons, theme};
use serde_json::{Value as Json, json};
use std::sync::Arc;

/// What is true of an element right now.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Touch {
    hover: bool,
    pressed: bool,
    focus: bool,
}

/// Siblings that come one after the other don't keep anybody waiting.
const LONGEST_WAIT: f32 = 1.2;

fn known_role(name: &str) -> Option<&'static str> {
    const ROLES: [&str; 17] = [
        "button", "link", "checkbox", "switch", "radio", "tab", "option", "menuitem", "img", "figure", "heading",
        "group", "list", "listitem", "region", "status", "slider",
    ];
    ROLES.into_iter().find(|role| *role == name)
}

/// The name of a key as the web has it; `None` for what stays with the app.
fn key_name(key: &Key) -> Option<String> {
    let name = match key {
        Key::Text(text) => return Some(text.clone()),
        Key::Command(letter) => return Some(letter.to_string()),
        Key::Function(number) => return Some(format!("F{number}")),
        Key::Enter => "Enter",
        Key::Backspace => "Backspace",
        Key::Delete => "Delete",
        Key::Left => "ArrowLeft",
        Key::Right => "ArrowRight",
        Key::Up => "ArrowUp",
        Key::Down => "ArrowDown",
        Key::Home => "Home",
        Key::End => "End",
        Key::PageUp => "PageUp",
        Key::PageDown => "PageDown",
        Key::Insert => "Insert",
        _ => return None,
    };
    Some(name.into())
}

fn key_event(kind: &str, event: &KeyEvent) -> Option<Json> {
    let (key, mods) = (key_name(&event.key)?, event.mods);
    Some(json!({ "type": kind, "key": key, "shiftKey": mods.shift, "ctrlKey": mods.ctrl, "altKey": mods.alt }))
}

impl Draw<'_> {
    fn touch(&self, node: &Node) -> Touch {
        self.open.touched.get(&node.id).copied().unwrap_or_default()
    }

    /// What it looks like now.
    pub fn look(&self, node: &Node) -> Option<Arc<Style>> {
        node.style.as_ref()?;
        let touch = self.touch(node);
        let now = [
            ("parentHover", self.hovered),
            ("hover", touch.hover),
            ("selected", node.flag("selected")),
            ("focus", touch.focus),
            ("pressed", touch.pressed),
            ("disabled", node.flag("disabled")),
        ];
        let now: Vec<&str> = now.into_iter().filter_map(|(state, now)| now.then_some(state)).collect();
        node.style_in(&now)
    }

    pub fn view(&mut self, node: &Node, path: &mut Path) -> El {
        let style = self.look(node).unwrap_or_default();
        if style.display == Some(Display::None) {
            return el().hidden(true);
        }
        let frame = match style.display {
            Some(Display::Grid) => el(),
            _ if look::is_row(Some(&style)) => row().items_stretch(),
            _ => col(),
        };
        let frame = frame.min_w(0.0).shrink();
        let frame = look::inside(self.dressed(frame, &style), &style, self.natural);
        let frame = self.hearing(frame, node, path);

        let ink = self.ink.under(&style);
        let outer = std::mem::replace(&mut self.ink, ink);
        let hovered = self.hovered;
        if self.groups(node) {
            self.hovered = self.touch(node).hover;
        }
        let mut children = self.children(node, path, style.stagger);
        (self.ink, self.hovered) = (outer, hovered);
        if style.display == Some(Display::Grid) {
            let cells: Vec<(Option<Cells>, Option<Cells>)> = node
                .children
                .iter()
                .map(|child| child.style.as_ref().map_or((None, None), |s| (s.column, s.row)))
                .collect();
            if let Some(places) = look::cells(style.columns.as_ref(), &cells) {
                let place = |(child, [x, w, y, h]): (El, [usize; 4])| child.grid_place(x, w, y, h);
                children = children.into_iter().zip(places).map(place).collect();
            }
        }
        if look::scrolls(&style) {
            // What can be scrolled to needn't get smaller to fit.
            let keep = |(child, node): (El, &Arc<Node>)| {
                let shrinks = node.style.as_ref().is_some_and(|style| style.shrink.is_some());
                if shrinks { child } else { child.shrink_by(0.0) }
            };
            children = children.into_iter().zip(&node.children).map(keep).collect();
        }
        frame.children(children)
    }

    /// Whether what is in it looks at the pointer over this one.
    fn groups(&self, node: &Node) -> bool {
        node.watches && (node.handler("onPress").is_some() || node.style_for("hover").is_some())
    }

    /// Any component with a style of its own: in a frame that has it.
    pub fn framed(&mut self, control: El, node: &Node) -> El {
        let Some(style) = self.look(node) else { return control };
        if style.display == Some(Display::None) {
            return el().hidden(true);
        }
        let frame = look::inside(self.dressed(col().min_w(0.0).shrink(), &style), &style, self.natural);
        let frame = self.states(frame, node);
        frame.child(control.key("control"))
    }

    /// Its place, its looks and its movement.
    pub fn dressed(&mut self, frame: El, style: &Style) -> El {
        let later = std::mem::take(&mut self.later).min(LONGEST_WAIT);
        let frame = look::placed(frame, style);
        let open = self.open;
        let frame = look::painted(frame, style, |name, blur| open.image(name, blur));
        let frame = look::moved(frame, style, later);
        match style.cursor {
            Some(cursor) => frame.hit().cursor(look::cursor(cursor)),
            None => frame,
        }
    }

    /// Keeps what the styles of an element depend on.
    fn states(&self, frame: El, node: &Node) -> El {
        let set = |change: fn(&mut Touch, bool)| {
            let (id, own) = (self.id.clone(), node.id);
            move |app: &mut Main, on: bool, tx: &mut Tx| {
                let Some(open) = app.plugins.open.get_mut(&*id) else { return tx.live_only() };
                let touch = open.touched.entry(own).or_default();
                let before = *touch;
                change(touch, on);
                match *touch {
                    touch if touch == before => tx.live_only(),
                    touch if touch == Touch::default() => drop(open.touched.remove(&own)),
                    _ => {}
                }
            }
        };
        let mut frame = frame;
        if node.style_for("hover").is_some() || self.groups(node) {
            let keep = set(|touch, on| touch.hover = on);
            let told = node.handler("onHover").map(|handler| self.teller(handler));
            frame = frame.on_hover_change(move |app: &mut Main, on, tx: &mut Tx| {
                keep(app, on, tx);
                if let Some(told) = &told {
                    told(app, hover_event(on));
                }
            });
        } else if let Some(handler) = node.handler("onHover") {
            let told = self.teller(handler);
            frame = frame.on_hover_change(move |app: &mut Main, on, tx: &mut Tx| {
                told(app, hover_event(on));
                tx.live_only();
            });
        }
        if node.style_for("pressed").is_some() {
            frame = frame.on_pressing_change(set(|touch, on| touch.pressed = on));
        }
        let told = node.handler("onFocus").map(|handler| self.teller(handler));
        if node.style_for("focus").is_some() || told.is_some() {
            let keep = set(|touch, on| touch.focus = on);
            let styled = node.style_for("focus").is_some();
            frame = frame.on_focus_change(move |app: &mut Main, on, tx: &mut Tx| {
                if styled {
                    keep(app, on, tx);
                } else {
                    tx.live_only();
                }
                if let Some(told) = &told {
                    told(app, json!({ "type": "focus", "focused": on }));
                }
            });
        }
        frame
    }

    /// Tells a handler of what happened; the page stays as it is until it
    /// answers.
    fn teller(&self, handler: u64) -> impl Fn(&Main, Json) + Clone + 'static {
        let id = self.id.clone();
        move |app: &Main, event| {
            if let Some(open) = app.plugins.open.get(&*id) {
                open.session.happened(handler, event);
            }
        }
    }

    pub fn hearing(&mut self, frame: El, node: &Node, path: &Path) -> El {
        let mut frame = self.states(frame, node);
        let off = node.flag("disabled");
        let role = known_role(node.text("role"));
        let pressed = node.handler("onPress").filter(|_| !off);
        if let Some(role) = role.or(node.handler("onPress").map(|_| "button")) {
            let label = node.text("label");
            let words = if label.is_empty() && node.handler("onPress").is_some() { node.words() } else { label.into() };
            frame = frame.role(role).label(words);
        }
        if node.flag("selected") {
            frame = frame.a11y_selected(true);
        }
        if off {
            frame = frame.disabled(true);
        }
        if pressed.is_some() {
            let press = self.press(node, "onPress");
            let plain = node.style_for("hover").is_none() && !self.groups(node);
            frame = frame.focusable(true).on_press(move |app: &mut Main, tx: &mut Tx| {
                if tx.button() != PointerButton::Middle {
                    press(app, vec![]);
                }
            });
            // Something has to say that it can be pressed.
            if plain && node.style.as_ref().is_none_or(|style| style.cursor.is_none()) {
                frame = frame.cursor(rune::Cursor::Pointer);
            }
        }
        if node.handler("onDoublePress").is_some() {
            let press = self.press(node, "onDoublePress");
            frame = frame.on_double_press(move |app: &mut Main, _: &mut Tx| press(app, vec![]));
        }
        if node.handler("onContextMenu").is_some() {
            let press = self.press(node, "onContextMenu");
            frame = frame.on_secondary_press_local(move |app: &mut Main, at: PointerEvent, _: &mut Tx| {
                press(app, vec![json!({ "x": at.x, "y": at.y })]);
            });
        }
        let pointer = ["onPointerDown", "onPointerMove", "onPointerUp"].map(|name| node.handler(name));
        if pointer.iter().any(Option::is_some) {
            frame = self.pointer(frame, pointer);
        }
        if let Some(handler) = node.handler("onWheel") {
            frame = self.wheel(frame, handler);
        }
        if let Some(handler) = node.handler("onKeyDown") {
            frame = self.keys(frame.focusable(true), handler);
            if self.keys == Some(node.id) {
                frame = self.first_for_keys(frame, node, path);
            }
        }
        if let Some(handler) = node.handler("onKeyUp") {
            let told = self.teller(handler);
            frame = frame.focusable(true).on_key_up(move |app: &mut Main, event: &KeyEvent, tx: &mut Tx| {
                let Some(event) = key_event("keyup", event) else { return false };
                told(app, event);
                tx.live_only();
                true
            });
        }
        if let Some(handler) = node.handler("onLayout") {
            frame = self.measured(frame, node.id, handler);
        }
        if !node.text("help").is_empty() {
            frame = frame.help(node.text("help"));
        }
        if node.flag("capture") {
            frame = self.capture(frame, path);
        }
        frame
    }

    fn wheel(&self, frame: El, handler: u64) -> El {
        let told = self.teller(handler);
        frame.on_wheel(move |app: &mut Main, wheel: WheelEvent, tx: &mut Tx| {
            let WheelEvent { dx, dy, x, y, mods, .. } = wheel;
            // As the web has it: what is further down comes up.
            let event = json!({
                "type": "wheel", "deltaX": -dx, "deltaY": -dy, "x": x, "y": y, "shiftKey": mods.shift,
                "ctrlKey": mods.ctrl,
            });
            told(app, event);
            tx.live_only();
            true
        })
    }

    /// Never what is typed into a field inside it, and not what moves the focus.
    fn keys(&self, frame: El, handler: u64) -> El {
        let told = self.teller(handler);
        frame.on_key(move |app: &mut Main, event: &KeyEvent, tx: &mut Tx| {
            let Some(event) = key_event("keydown", event).filter(|_| !tx.text_focused()) else { return false };
            told(app, event);
            tx.live_only();
            true
        })
    }

    /// It has the keys from the start, unless the user is typing.
    fn first_for_keys(&self, frame: El, node: &Node, path: &Path) -> El {
        if self.in_dialog {
            return frame.autofocus();
        }
        let room = super::draw::room_key(&self.id);
        let own = if path.is_empty() { "content".into() } else { child_key(node) };
        frame.on_mount_any(move |tx: &mut Tx| {
            if !tx.text_focused() {
                tx.focus_in(room.clone(), own.clone(), false);
            }
            tx.live_only();
        })
    }

    /// Tells how large it is, whenever that changes.
    fn measured(&self, frame: El, own: u32, handler: u64) -> El {
        let id = self.id.clone();
        frame.on_layout_tx(move |app: &mut Main, [_, _, w, h]: [f32; 4], tx: &mut Tx| {
            tx.live_only();
            let Some(open) = app.plugins.open.get_mut(&*id) else { return };
            if open.rooms.insert(own, (w, h)) == Some((w, h)) {
                return;
            }
            open.session.happened(handler, json!({ "type": "layout", "width": w, "height": h }));
        })
    }

    /// Text of any look: its own, or that of what it is in.
    pub fn words(&mut self, node: &Node, path: &Path) -> El {
        let style = self.look(node).unwrap_or_default();
        if style.display == Some(Display::None) {
            return el().hidden(true);
        }
        let ink = self.ink.under(&style);
        let (mut content, mut parts) = (String::new(), Vec::new());
        gather(node, &ink, &mut content, &mut parts);
        let own = &*style;
        let mut words = look::written(&content, &parts, &ink, Some(own));
        if node.flag("selectable") {
            words = words.selectable(true);
        }
        if let Some(role) = known_role(node.text("role")) {
            words = words.role(role);
        }
        let heard = ["onPress", "onHover", "onContextMenu", "onLayout"].iter().any(|name| node.handler(name).is_some());
        if !look::boxed(own) && !heard {
            let words = self.dressed(words.min_w(0.0).shrink(), own);
            return self.states(words, node);
        }
        let frame = match own.text_align {
            Some(TextAlign::Center) => col().items_center(),
            _ => col(),
        };
        let frame = look::inside(self.dressed(frame.min_w(0.0).shrink(), own), own, self.natural);
        self.hearing(frame, node, path).child(words.min_w(0.0).key("words"))
    }

    pub fn symbol(&mut self, node: &Node) -> El {
        let style = self.look(node).unwrap_or_default();
        let ink = self.ink.under(&style);
        let size = node.number("size").unwrap_or(16.0).clamp(1.0, 512.0);
        let Some(glyph) = glyph(Some(&self.open.package), node.text("name")) else { return el() };
        let drawn = icon(glyph, size).color(ink.color());
        if node.style.is_none() {
            return drawn;
        }
        let frame = look::inside(self.dressed(row().center().shrink_by(0.0), &style), &style, self.natural);
        self.states(frame, node).child(drawn.key("glyph"))
    }

    pub fn picture(&mut self, node: &Node, path: &Path) -> El {
        if let Some(source) = Source::of(node) {
            return self.photo(node, path, &source);
        }
        let mut style = (*self.look(node).unwrap_or_default()).clone();
        let pixels = self.open.image_of(node);
        let fit = look::fitted(style.fit.unwrap_or(style::Fit::Contain));
        // As wide as it is, or as high, where only the other is given.
        if let Some(pixels) = &pixels
            && style.aspect.is_none()
            && (style.width.is_none() || style.height.is_none())
        {
            let (w, h) = pixels.size();
            style.aspect = Some(w as f32 / (h as f32).max(1.0));
            if style.width.is_none() && style.height.is_none() && style.flex.is_none() {
                style.width = Some(style::Length::Points(w as f32));
            }
        }
        let frame = self.dressed(el().shrink(), &style);
        let frame = match &pixels {
            Some(pixels) => frame.pixels_fit(pixels, fit),
            None => frame,
        };
        let frame = match node.text("label") {
            "" if node.handler("onPress").is_none() => frame.a11y_hidden(),
            label => frame.role("img").label(label),
        };
        self.hearing(frame, node, path)
    }

    /// One of the user's files. Where its style doesn't say how high it is, it is
    /// as high as its shape asks for.
    fn photo(&mut self, node: &Node, path: &Path, source: &Source) -> El {
        let mut style = (*self.look(node).unwrap_or_default()).clone();
        let photo = self.open.photos.look(node.id, source);
        let free = style.flex.or(style.grow).is_none() && style.absolute != Some(true) && style.aspect.is_none();
        if free && (style.width.is_none() || style.height.is_none()) {
            let [width, height] = photo.natural.unwrap_or([16, 9]);
            style.aspect = Some(width as f32 / height.max(1) as f32);
            if style.height.is_none() {
                style.width.get_or_insert(style::Length::Share(1.0));
            }
        }
        let fit = look::fitted(style.fit.unwrap_or(style::Fit::Contain));
        let empty = photo.pixels.is_none() && style.background.is_none();
        let frame = self.dressed(el().shrink(), &style);
        let frame = if empty { frame.fill(theme::white(0.05)) } else { frame };
        let frame = match photo.pixels {
            Some(pixels) => frame.pixels_fit(&self.open.held(node, &pixels, photo.moves), fit),
            None if photo.failed => {
                let sign = icon(&icons::WARNING, 20.0).color(theme::faint());
                frame.center().clip_soft(0.0).child(sign.key("failed"))
            }
            None => frame,
        };
        let frame = match node.text("label") {
            "" if node.handler("onPress").is_none() => frame.a11y_hidden(),
            label => frame.role("img").label(label),
        };
        let frame = self.hearing(frame, node, path);
        let (id, own) = (self.id.clone(), node.id);
        let frame = frame.on_intersection(photos::nearby(), move |app: &mut Main, seen, tx| {
            app.photo_seen(&id, own, seen.is_intersecting, seen.target_rect, tx);
        });
        let id = self.id.clone();
        frame.chain_on_layout_tx(move |app: &mut Main, [_, _, w, h]: [f32; 4], tx: &mut Tx| {
            app.photo_sized(&id, own, (w, h), tx);
            tx.live_only();
        })
    }

    /// A surface to draw on, 300 by 150 points if nothing says otherwise. What
    /// happens to it is what happens to a `view`.
    pub fn canvas(&mut self, node: &Node, path: &Path) -> El {
        let mut style = (*self.look(node).unwrap_or_default()).clone();
        let free = style.flex.or(style.grow).is_none() && style.absolute != Some(true) && style.aspect.is_none();
        if free && style.height.is_none() {
            style.height = Some(style::Length::Points(150.0));
            style.width.get_or_insert(style::Length::Points(300.0));
        }
        let mut frame = self.dressed(el().min_w(0.0).shrink(), &style);
        frame = match style.radius {
            Some(radii) => frame.clip_corners(radii),
            None => frame.clip_soft(0.0),
        };
        frame = match node.text("label") {
            "" => frame.a11y_hidden(),
            label => frame.role("img").label(label),
        };
        frame = self.hearing(frame, node, path);
        let Some(room) = self.open.rooms.get(&node.id).copied() else { return frame };
        let Some(picture) = self.open.session.picture(node.text("canvas")) else { return frame };
        let asset = |name: &str| self.open.image(name, 0.0).cloned();
        frame.children(Brush { shown: &self.open.shown, asset: &asset }.draw(&picture, room))
    }

    /// A list or a text to read: it scrolls by itself, and takes the room there
    /// is unless its style says how high it is.
    pub fn filling(&mut self, node: &Node, path: &mut Path) -> El {
        let later = std::mem::take(&mut self.later);
        let content = if node.kind == "list" {
            self.list(node, path).key(super::draw::scroller(&self.id, node))
        } else {
            self.code(node).key("control")
        };
        self.later = later;
        let mut style = (*self.look(node).unwrap_or_default()).clone();
        if style.height.is_none() && style.flex.or(style.grow).is_none() {
            style.flex = Some(1.0);
        }
        let frame = self.dressed(col().min_w(0.0).min_h(0.0).shrink(), &style);
        self.states(look::inside(frame, &style, self.natural), node).child(content)
    }

    /// Where the pointer is: also outside, while a button is held that went down
    /// here.
    fn pointer(&self, frame: El, [down, moved, up]: [Option<u64>; 3]) -> El {
        fn which(button: PointerButton) -> u8 {
            match button {
                PointerButton::Middle => 1,
                PointerButton::Secondary => 2,
                _ => 0,
            }
        }
        let [down, drag, up] = [down, moved, up].map(|handler| handler.map(|handler| self.teller(handler)));
        let over = drag.clone();
        let all = [PointerButton::Primary, PointerButton::Secondary, PointerButton::Middle];
        let event = |kind: &str, at: [f32; 4], button: u8, held: bool, mods: Mods| {
            let [x, y, width, height] = at;
            json!({
                "type": kind, "x": x, "y": y, "width": width, "height": height, "button": button, "held": held,
                "shiftKey": mods.shift, "ctrlKey": mods.ctrl, "altKey": mods.alt,
            })
        };
        frame
            .pointer_buttons(all)
            .on_drag(move |app: &mut Main, moved: &mut Drag, tx: &mut Tx| {
                let (told, kind, held) = match moved.phase {
                    Phase::Down => (&down, "pointerdown", true),
                    Phase::Move => (&drag, "pointermove", true),
                    Phase::Up => (&up, "pointerup", false),
                };
                if let Some(told) = told {
                    let at = [moved.x, moved.y, moved.w, moved.h];
                    told(app, event(kind, at, which(tx.button()), held, tx.mods()));
                }
                tx.live_only();
            })
            .on_pointer_move_local(move |app: &mut Main, at: PointerEvent, tx: &mut Tx| {
                if let Some(told) = over.as_ref().filter(|_| !at.pressing) {
                    told(app, event("pointermove", [at.x, at.y, at.w, at.h], 0, false, tx.mods()));
                }
                tx.live_only();
            })
    }
}

fn hover_event(on: bool) -> Json {
    json!({ "type": "hover", "over": on })
}

/// The text of a node and of the texts in it, and which parts of it look
/// different.
fn gather(node: &Node, ink: &Ink, content: &mut String, parts: &mut Vec<Part>) {
    content.push_str(node.text("value"));
    for child in node.children.iter().filter(|child| child.kind == "text") {
        let from = content.len();
        if child.style.is_none() && child.props.len() <= 1 {
            gather(child, ink, content, parts);
            continue;
        }
        let own = ink.under(child.style.as_deref().unwrap_or(&Style::default()));
        let before = parts.len();
        gather(child, &own, content, parts);
        // What is inside another part goes over it: that one ends where it starts.
        let mut at = from;
        let inner: Vec<Part> = parts.drain(before..).collect();
        for part in inner {
            if part.range.start > at {
                parts.push(Part { range: at..part.range.start, ink: own.clone() });
            }
            at = part.range.end;
            parts.push(part);
        }
        if content.len() > at {
            parts.push(Part { range: at..content.len(), ink: own });
        }
    }
}

/// Stays with what a component is, wherever it goes.
pub fn child_key(child: &Node) -> String {
    match child.text("key") {
        "" => format!("n{}", child.id),
        key => key.into(),
    }
}
