//! A page as the plugin describes it: components by name, with their
//! properties. The script sends changes, as `ui.js` writes them; the tree they
//! belong to is kept here. What can't be drawn is refused, so the window only
//! meets pages of a sane size.

use crate::fonts;
use crate::package::Package;
use crate::style::{Props, STATES, Style, merged};
use serde_json::{Map, Value as Json};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Node {
    /// Stays the same while the component does.
    pub id: u32,
    pub kind: String,
    pub props: Arc<Props>,
    /// Of `style`, without its states.
    pub style: Option<Arc<Style>>,
    pub children: Vec<Arc<Node>>,
    /// Something in it looks different while the pointer is over what it is in.
    pub watches: bool,
    /// Something in it moves when it comes, goes or changes.
    pub moves: bool,
    /// The page has as many blurs as it may: this one has none, in no state.
    pub(crate) plain: bool,
}

pub const MAX_NODES: usize = 10_000;
const MAX_DEPTH: usize = 64;
/// Each of these costs the graphics card a pass of its own.
const MAX_BLURS: usize = 24;
const MAX_LOOPS: usize = 200;

impl Node {
    /// This one or the first below it that fits.
    pub fn find(&self, fits: &dyn Fn(&Node) -> bool) -> Option<&Node> {
        if fits(self) { Some(self) } else { self.children.iter().find_map(|child| child.find(fits)) }
    }

    /// For logs and tests: a line for each component with what it says.
    pub fn outline(&self) -> String {
        let mut out = String::new();
        self.write_outline(0, &mut out);
        out
    }

    fn write_outline(&self, depth: usize, out: &mut String) {
        out.push_str(&"  ".repeat(depth));
        out.push_str(&self.kind);
        for name in ["title", "label", "value", "text", "description", "placeholder"] {
            let text = self.text(name);
            if !text.is_empty() {
                out.push_str(&format!(" {text:?}"));
            }
        }
        out.push('\n');
        self.children.iter().for_each(|child| child.write_outline(depth + 1, out));
    }

    /// What is written in it, for who can't see it.
    pub fn words(&self) -> String {
        let mut words = Vec::new();
        self.collect_words(&mut words);
        words.join(" ")
    }

    fn collect_words<'a>(&'a self, words: &mut Vec<&'a str>) {
        let own = self.text(if self.kind == "text" { "value" } else { "label" });
        if !own.is_empty() {
            words.push(own);
        }
        self.children.iter().for_each(|child| child.collect_words(words));
    }

    pub fn text(&self, name: &str) -> &str {
        self.props.get(name).and_then(Json::as_str).unwrap_or_default()
    }

    /// Finite and not absurd.
    pub fn number(&self, name: &str) -> Option<f32> {
        let number = self.props.get(name)?.as_f64()? as f32;
        number.is_finite().then(|| number.clamp(-20_000.0, 20_000.0))
    }

    /// A value of the plugin's own, which may be any number.
    pub fn amount(&self, name: &str) -> Option<f64> {
        self.props.get(name)?.as_f64().filter(|number| number.abs() <= 1e9)
    }

    /// A number of things, or the place of one: these may be many.
    pub fn count(&self, name: &str) -> Option<usize> {
        let number = self.props.get(name)?.as_f64()?;
        number.is_finite().then(|| number.clamp(0.0, 1e9) as usize)
    }

    pub fn flag(&self, name: &str) -> bool {
        self.props.get(name).and_then(Json::as_bool).unwrap_or_default()
    }

    /// The number of a handler, for [`crate::Session::press`].
    pub fn handler(&self, name: &str) -> Option<u64> {
        self.props.get(name)?.as_u64()
    }

    /// The style for a state, where there is one.
    pub fn style_for(&self, state: &str) -> Option<&Props> {
        self.props.get("style")?.get(state)?.as_object()
    }

    /// The style while these of [`STATES`] are true, in that order.
    pub fn style_in(&self, states: &[&str]) -> Option<Arc<Style>> {
        let over: Vec<&Props> = states.iter().filter_map(|state| self.style_for(state)).collect();
        if over.is_empty() {
            return self.style.clone();
        }
        let from = self.props.get("style")?.as_object()?;
        // What is wrong was said when it came.
        let mut style = Style::read(&merged(from, over.into_iter()), &mut Vec::new());
        if self.plain {
            (style.blur, style.backdrop_blur) = (None, None);
        }
        style.repeat = self.style.as_ref().and_then(|own| own.repeat);
        Some(Arc::new(style))
    }
}

struct Part {
    kind: String,
    /// The component that drew it, for warnings.
    owner: String,
    props: Arc<Props>,
    style: Option<Arc<Style>>,
    plain: bool,
    blurs: bool,
    children: Vec<u32>,
    parent: Option<u32>,
    /// As it is drawn, while nothing in it changed.
    made: Option<Arc<Node>>,
}

pub struct Tree {
    parts: HashMap<u32, Part>,
    blurs: usize,
    loops: usize,
    warnings: Vec<String>,
    /// With the fonts that styles name.
    package: Option<Arc<Package>>,
}

const ROOT: u32 = 0;

impl Default for Tree {
    fn default() -> Self {
        let mut tree = Self { parts: HashMap::new(), blurs: 0, loops: 0, warnings: Vec::new(), package: None };
        tree.insert(ROOT, "page", "", Map::new());
        tree
    }
}

fn bad() -> String {
    "view() returned a broken page".into()
}

fn id_of(value: Option<&Json>) -> Result<u32, String> {
    value.and_then(Json::as_u64).and_then(|id| u32::try_from(id).ok()).ok_or_else(bad)
}

impl Tree {
    pub fn of(package: Arc<Package>) -> Self {
        Self { package: Some(package), ..Self::default() }
    }

    /// `asset:Title.ttf` in a style becomes the name the font is drawn by.
    fn name_fonts(&mut self, style: &mut Json) {
        let Some(style) = style.as_object_mut() else { return };
        for (name, value) in style {
            match value {
                Json::Object(_) if STATES.contains(&name.as_str()) => self.name_fonts(value),
                Json::String(font) if name == "fontFamily" && font.starts_with(fonts::PREFIX) => {
                    let Some(package) = &self.package else { continue };
                    let found = fonts::load(package, font);
                    *value = match found.map(|at| fonts::get(at).map(|font| font.family)) {
                        Ok(family) => family.into(),
                        Err(problem) => {
                            self.warnings.push(problem);
                            Json::Null
                        }
                    };
                }
                _ => {}
            }
        }
    }

    /// Takes over a turn's changes.
    pub fn change(&mut self, changes: &str) -> Result<Arc<Node>, String> {
        let mut new = Vec::new();
        let changes: Vec<Vec<Json>> = serde_json::from_str(changes).map_err(|error| format!("{}: {error}", bad()))?;
        for change in changes {
            let mut change = change.into_iter();
            let what = change.next();
            let id = id_of(change.next().as_ref())?;
            match (what.as_ref().and_then(Json::as_str), change.next()) {
                (Some("n"), Some(Json::String(kind))) => {
                    let Some(Json::Object(props)) = change.next() else { return Err(bad()) };
                    let owner = change.next();
                    if id == ROOT || self.parts.contains_key(&id) || self.parts.len() > 5 * MAX_NODES {
                        return Err(bad());
                    }
                    self.insert(id, &kind, owner.as_ref().and_then(Json::as_str).unwrap_or_default(), props);
                    new.push(id);
                }
                (Some("p"), Some(Json::Object(props))) => self.set(id, props)?,
                (Some("k"), Some(Json::Array(children))) => {
                    let children = children.iter().map(|child| id_of(Some(child))).collect::<Result<_, _>>()?;
                    self.adopt(id, children)?;
                }
                _ => return Err(bad()),
            }
        }
        // What a component left behind that failed halfway.
        new.retain(|id| self.parts.get(id).is_some_and(|part| part.parent.is_none()));
        self.drop_all(new);
        if self.parts.len() > MAX_NODES {
            return Err(format!("the page has more than {MAX_NODES} components; use <list> for long lists"));
        }
        let root = self.make(ROOT, 0)?;
        // What a page returned, if it is one thing.
        Ok(if let [only] = &root.children[..] { only.clone() } else { root })
    }

    /// What was wrong with styles since the last time.
    pub fn warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }

    fn insert(&mut self, id: u32, kind: &str, owner: &str, mut props: Props) {
        props.get_mut("style").into_iter().for_each(|style| self.name_fonts(style));
        let mut part = Part {
            kind: kind.into(),
            owner: owner.into(),
            props: Arc::new(props),
            style: None,
            plain: false,
            blurs: false,
            children: Vec::new(),
            parent: None,
            made: None,
        };
        self.style(&mut part);
        self.parts.insert(id, part);
    }

    fn set(&mut self, id: u32, mut props: Props) -> Result<(), String> {
        props.get_mut("style").into_iter().for_each(|style| self.name_fonts(style));
        let mut part = self.parts.remove(&id).ok_or_else(bad)?;
        let styled = props.contains_key("style");
        let own = Arc::make_mut(&mut part.props);
        for (name, value) in props {
            if value.is_null() {
                own.remove(&name);
            } else {
                own.insert(name, value);
            }
        }
        if styled {
            self.release(&part);
            self.style(&mut part);
        }
        self.parts.insert(id, part);
        self.touch(id);
        Ok(())
    }

    fn adopt(&mut self, id: u32, children: Vec<u32>) -> Result<(), String> {
        let before = std::mem::take(&mut self.parts.get_mut(&id).ok_or_else(bad)?.children);
        for child in &children {
            let part = self.parts.get_mut(child).ok_or_else(bad)?;
            // Nothing is in two places, or in itself.
            if *child == ROOT || *child == id || part.parent.is_some_and(|parent| parent != id) {
                return Err(bad());
            }
            part.parent = Some(id);
        }
        let kept: std::collections::HashSet<_> = children.iter().copied().collect();
        if kept.len() != children.len() {
            return Err(bad());
        }
        self.drop_all(before.into_iter().filter(|child| !kept.contains(child)).collect());
        // One that became its own descendant went with that.
        self.parts.get_mut(&id).ok_or_else(bad)?.children = children;
        self.touch(id);
        Ok(())
    }

    fn drop_all(&mut self, mut gone: Vec<u32>) {
        while let Some(child) = gone.pop() {
            if let Some(part) = self.parts.remove(&child) {
                self.release(&part);
                gone.extend(part.children);
            }
        }
    }

    /// It and what it is in have to be made again.
    fn touch(&mut self, id: u32) {
        let mut next = Some(id);
        while let Some(part) = next.and_then(|id| self.parts.get_mut(&id)) {
            // What isn't made is in nothing that is, except the one that changed.
            if part.made.take().is_none() && next != Some(id) {
                return;
            }
            next = part.parent;
        }
    }

    fn make(&mut self, id: u32, depth: usize) -> Result<Arc<Node>, String> {
        if depth > MAX_DEPTH {
            return Err(format!("the page is nested deeper than {MAX_DEPTH}"));
        }
        let part = self.parts.get(&id).ok_or_else(bad)?;
        if let Some(made) = &part.made {
            return Ok(made.clone());
        }
        let children = part.children.clone();
        let children = children.into_iter().map(|child| self.make(child, depth + 1)).collect::<Result<Vec<_>, _>>()?;
        let part = self.parts.get_mut(&id).ok_or_else(bad)?;
        let (kind, props, style) = (part.kind.clone(), part.props.clone(), part.style.clone());
        let watches = children.iter().any(|child| child.watches || child.style_for("parentHover").is_some());
        let own = style.as_ref().is_some_and(|style| {
            style.transition.is_some() || style.enter.is_some() || style.exit.is_some() || style.layout_id.is_some()
        });
        let moves = own || children.iter().any(|child| child.moves);
        let node = Arc::new(Node { id, kind, props, style, children, watches, moves, plain: part.plain });
        part.made = Some(node.clone());
        Ok(node)
    }

    fn style(&mut self, part: &mut Part) {
        let Some(from) = part.props.get("style").and_then(Json::as_object) else {
            (part.style, part.blurs, part.plain) = (None, false, false);
            return;
        };
        let mut wrong = Vec::new();
        let mut style = Style::read(from, &mut wrong);
        let mut blurs = style.backdrop_blur.is_some() || style.blur.is_some();
        for state in STATES {
            if let Some(over) = from.get(state).and_then(Json::as_object) {
                let mut inner = Vec::new();
                let style = Style::read(over, &mut inner);
                blurs |= style.backdrop_blur.is_some() || style.blur.is_some();
                wrong.extend(inner.into_iter().map(|wrong| format!("{state}: {wrong}")));
                if let Some(deeper) = STATES.iter().find(|name| over.contains_key(**name)) {
                    wrong.push(format!("{state}: no {deeper:?} inside another state"));
                }
            }
        }
        (part.blurs, part.plain) = (false, false);
        if blurs {
            if self.blurs < MAX_BLURS {
                self.blurs += 1;
                part.blurs = true;
            } else {
                (style.blur, style.backdrop_blur) = (None, None);
                part.plain = true;
                wrong.push(format!("more than {MAX_BLURS} blurs on a page"));
            }
        }
        if style.repeat.is_some() {
            if self.loops < MAX_LOOPS {
                self.loops += 1;
            } else {
                style.repeat = None;
                wrong.push(format!("more than {MAX_LOOPS} loops on a page"));
            }
        }
        part.style = Some(Arc::new(style));
        // Once for a list of the same things.
        for wrong in wrong {
            let key = part.props.get("key").map(|key| format!(" {key}")).unwrap_or_default();
            let place = if part.owner.is_empty() { String::new() } else { format!("{} › ", part.owner) };
            self.warnings.push(format!("{place}<{}{key}> style: {wrong}", part.kind));
        }
    }

    /// Gives back what a part used of the limits.
    fn release(&mut self, part: &Part) {
        self.blurs -= usize::from(part.blurs);
        self.loops -= usize::from(part.style.as_ref().is_some_and(|style| style.repeat.is_some()));
    }
}
