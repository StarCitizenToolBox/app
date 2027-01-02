//! `<code>`: a text to read, from the page or from a native module, with its
//! search.

use super::draw::Draw;
use super::window::{Due, Open};
use crate::state::Main;
use rune::{Color, El, Key, KeyEvent, Tx, el, row};
use rune_kit::{IconButtonVariant, TextInput};
use sctoolbox_plugins::kept::Content;
use sctoolbox_plugins::tree::Node;
use sctoolbox_ui::code::{self, Code, Source};
use sctoolbox_ui::i18n::t;
use sctoolbox_ui::theme::{self, SMALL};
use sctoolbox_ui::widgets::{icon_button, line};
use sctoolbox_ui::{icons, widgets};
use std::ops::Range;
use std::sync::Arc;

#[derive(Default)]
pub struct Reader {
    /// What was asked for: a name or the text itself, and the language.
    given: Option<(String, String)>,
    /// The text that was asked for is not here yet.
    waits: bool,
    /// `None` while it is made ready, or when it isn't there.
    code: Option<Code>,
    /// Counts texts, and searches: an answer to an earlier one is nothing now.
    turn: u64,
    searches: u64,
    /// A new text starts at its top.
    texts: u64,
    /// Which text is on the page: only there can it be scrolled.
    shown: u64,
    goal: Option<usize>,
}

/// What is new to a reader.
pub struct Given {
    pub text: bool,
    pub line: bool,
}

/// What a search found, and which one that was.
pub struct Found {
    turn: u64,
    /// `None`: the text is short enough to be searched at once.
    matches: Option<Vec<Range<usize>>>,
}

impl Reader {
    fn is_shown(&self) -> bool {
        !self.waits && self.shown == self.texts
    }

    /// Takes over what the page says now.
    pub fn give(&mut self, node: &Node) -> Given {
        let given = if node.text("source").is_empty() { node.text("value") } else { node.text("source") };
        let language = node.text("language");
        let text = self.given.as_ref().is_none_or(|(own, named)| own != given || named != language);
        if text {
            self.given = Some((given.into(), language.into()));
            self.waits = true;
            self.turn += 1;
        }
        let goal = node.count("scrollTo").map(|line| line.max(1));
        let line = goal.is_some() && (goal != self.goal || text);
        self.goal = goal;
        Given { text, line }
    }
}

fn of<'a>(app: &'a mut Main, id: &str, key: &str) -> Option<&'a mut Reader> {
    app.plugins.open.get_mut(id)?.readers.get_mut(key)
}

fn code_of<'a>(app: &'a mut Main, id: &str, key: &str) -> Option<&'a mut Code> {
    of(app, id, key)?.code.as_mut()
}

fn step(app: &mut Main, id: &str, key: &str, tx: &mut Tx, by: isize) {
    if let Some(code) = code_of(app, id, key) {
        code.go(by, tx);
    }
}

impl Main {
    pub fn plugin_readers(&mut self, id: &str) {
        let Some(open) = self.plugins.open.get_mut(id) else { return };
        for key in std::mem::take(&mut open.unread) {
            self.reader_text(id, &key);
        }
    }

    fn reader_text(&mut self, id: &str, key: &str) {
        let Some(open) = self.plugins.open.get_mut(id) else { return };
        let Some(reader) = open.readers.get_mut(key) else { return };
        let (given, named) = reader.given.clone().unwrap_or_default();
        let (text, language) = if sctoolbox_plugins::kept::is_name(&given) {
            match open.session.kept(&given) {
                Some(Content::Text { text, language }) => (text, language),
                _ => {
                    open.session.warn(format!("<code> {key}: there is no text {given}"));
                    (reader.code, reader.waits) = (None, false);
                    return;
                }
            }
        } else {
            (given.into(), None)
        };
        let language = code::language(&named).or(language);
        if !code::is_long(&text) {
            return self.reader_ready(id, key, Source::new(text, language));
        }
        let turn = reader.turn;
        let (id, key) = (id.to_string(), key.to_string());
        self.run(
            move || Source::new(text, language),
            move |app, source, _| {
                if of(app, &id, &key).is_some_and(|reader| reader.turn == turn) {
                    app.reader_ready(&id, &key, source);
                }
            },
        );
    }

    fn reader_ready(&mut self, id: &str, key: &str, source: Source) {
        let Some(reader) = of(self, id, key) else { return };
        // Going through files, the search stays.
        let find = reader.code.take().and_then(|code| code.find);
        let mut code = Code::of(format!("code-{key}"), source);
        code.find = find;
        (reader.code, reader.waits) = (Some(code), false);
        reader.texts += 1;
        self.reader_search(id, key);
        self.plugin_settle(id);
    }

    /// Looks for what is typed now and goes to the first match.
    fn reader_search(&mut self, id: &str, key: &str) {
        let Some(reader) = of(self, id, key) else { return };
        let Some(code) = &mut reader.code else { return };
        let Some(query) = code.find.as_ref().map(code::Find::query) else { return };
        reader.searches += 1;
        let turn = reader.searches;
        // `None`: short enough to be searched here.
        let text = code.long();
        let (id, key) = (id.to_string(), key.to_string());
        self.run(
            move || text.map(|text| code::find(&text, &query)),
            move |app, matches, _| {
                if let Some(open) = app.plugins.open.get_mut(&id) {
                    open.dues.push(Due::Found(key, Found { turn, matches }));
                    app.plugin_settle(&id);
                }
            },
        );
    }

    /// Ctrl+F: the search of a text on the page. Returns whether there is one.
    pub fn reader_find(&mut self, id: &str, tx: &mut Tx) -> bool {
        let Some(open) = self.plugins.open.get(id) else { return false };
        let is_code = |node: &Node| node.kind == "code";
        let key = open.page.as_ref().and_then(|page| page.find(&is_code)).map(|node| node.text("key").to_string());
        let Some(key) = key else { return false };
        self.reader_open_search(id, &key, tx);
        true
    }

    fn reader_open_search(&mut self, id: &str, key: &str, tx: &mut Tx) {
        let Some(code) = code_of(self, id, key) else { return };
        code.find.get_or_insert_default();
        tx.focus_when_shown(format!("find-{key}"), false);
    }
}

fn place(key: &str) -> String {
    format!("code-{key}")
}

impl Draw<'_> {
    pub fn code(&self, node: &Node) -> El {
        let key: Arc<str> = node.text("key").into();
        let (id, place) = (self.id.to_string(), place(&key));
        let size = self.open.sizes.get(&place).copied();
        let watched = {
            let id = id.clone();
            move |app: &mut Main, [_, _, w, h]: [f32; 4]| {
                if let Some(open) = app.plugins.open.get_mut(&id) {
                    open.sizes.insert(place.clone(), (w, h));
                }
            }
        };
        let frame = el().w_full().min_w(0.0).radius(theme::RADIUS).fill(Color::BLACK.alpha(0.28)).on_layout(watched);
        let frame = frame.grow(1.0).min_h(0.0);
        let Some(reader) = self.open.readers.get(&*key) else { return frame };
        let Some(code) = &reader.code else {
            return frame.center().children(reader.waits.then(|| widgets::busy(self.k, 24.0)));
        };
        let Some((_, height)) = size else { return frame };
        let ((own, name), (id2, key2)) = ((id.clone(), key.clone()), (id.clone(), key.clone()));
        let text = code.view(
            self.k,
            height,
            move |app: &mut Main| code_of(app, &own, &name),
            move |app: &Main| app.plugins.open.get(&id2)?.readers.get(&*key2)?.code.as_ref(),
        );
        let (own, name, number) = (id.clone(), key.clone(), reader.texts);
        let text = text.key(format!("text{number}")).on_layout(move |app: &mut Main, _: [f32; 4]| {
            if let Some(reader) = of(app, &own, &name).filter(|reader| reader.shown != number) {
                reader.shown = number;
                app.plugin_settle(&own);
            }
        });
        frame.child(text).child(self.code_tools(&id, &key, code))
    }

    /// Over the text's upper right corner.
    fn code_tools(&self, id: &str, key: &Arc<str>, code: &Code) -> El {
        type Do = fn(&mut Main, &str, &str, &mut Tx);
        let tool = |name: &str, glyph, label: &str, act: Do| {
            let (id, key) = (id.to_string(), key.clone());
            icon_button(self.k, name, glyph, label, IconButtonVariant::Ghost, move |app: &mut Main, tx| {
                act(app, &id, &key, tx);
            })
        };
        let fold = code.can_fold().then(|| {
            tool("fold", &icons::COLLAPSE_CONTENT, t::code::fold_all(), |app, id, key, _| {
                if let Some(code) = code_of(app, id, key) {
                    code.fold_all();
                }
            })
        });
        let bar = row().key("tools").center_y().gap(2.0).padding(3.0).radius(theme::RADIUS);
        // A long line goes on below it.
        let bar = bar.fill(theme::popup()).border(1.0, theme::white(0.1)).pin(None, Some(6.0), Some(18.0), None);
        let Some(find) = &code.find else {
            let search = tool("search", &icons::SEARCH, t::code::search(), Main::reader_open_search);
            return bar.child(search).children(fold);
        };
        let close: Do = |app, id, key, _| {
            if let Some(code) = code_of(app, id, key) {
                code.stop_search();
            }
        };
        let (id2, key2) = (id.to_string(), key.clone());
        let (own, name) = (id.to_string(), key.clone());
        let typed = move |app: &mut Main, _: &mut Tx| app.reader_search(&own, &name);
        let (own, name) = (id.to_string(), key.clone());
        let keys = move |app: &mut Main, event: &KeyEvent, tx: &mut Tx| {
            match event.key {
                Key::Escape => close(app, &own, &name, tx),
                Key::Enter => step(app, &own, &name, tx, if event.mods.shift { -1 } else { 1 }),
                _ => return false,
            }
            true
        };
        let field = TextInput::new(&find.text)
            .label(t::code::search())
            .placeholder(t::code::search_hint())
            .width(Some(190.0))
            .on_edit_opt(move |app: &mut Main| code_of(app, &id2, &key2)?.find.as_mut().map(|find| &mut find.text))
            .on_change(typed)
            .build(self.k)
            .key(format!("find-{key}"));
        let option = |name: &'static str,
                      sign: &'static str,
                      label: &'static str,
                      on: bool,
                      turn: fn(&mut code::Find)| {
            let (id, key) = (id.to_string(), key.clone());
            let turned = move |app: &mut Main, _: &mut Tx| {
                if let Some(find) = code_of(app, &id, &key).and_then(|code| code.find.as_mut()) {
                    turn(find);
                    app.reader_search(&id, &key);
                }
            };
            let (fill, ink) =
                if on { (theme::accent().alpha(0.3), theme::accent()) } else { (Color::TRANSPARENT, theme::muted()) };
            el().key(name)
                .size(30.0, 26.0)
                .center()
                .radius(theme::RADIUS)
                .fill(fill)
                .hover_fill(if on { theme::accent().alpha(0.4) } else { theme::white(0.1) })
                .role("checkbox")
                .checked(on)
                .label(label)
                .help(label)
                .focusable(true)
                .on_press(turned)
                .child(line(sign, SMALL, ink))
        };
        bar.on_key_preview(keys)
            .child(field)
            .child(option("case", "Aa", t::code::case(), find.case, |find| find.case = !find.case))
            .child(option("regex", ".*", t::code::regex(), find.regex, |find| find.regex = !find.regex))
            .child(line(code.position(), SMALL, theme::muted()).key("position").min_w(40.0).px(6.0))
            .child(tool("previous", &icons::CHEVRON_UP, t::code::previous(), |app, id, key, tx| {
                step(app, id, key, tx, -1);
            }))
            .child(tool("next", &icons::CHEVRON_DOWN, t::code::next(), |app, id, key, tx| {
                step(app, id, key, tx, 1);
            }))
            .children(fold)
            .child(tool("search", &icons::SEARCH, t::common::close(), close).fill(theme::white(0.1)))
    }
}

impl Open {
    /// Goes to the line the page asks for. Returns whether that is over.
    pub fn reader_line(&mut self, key: &str, tx: &mut Tx) -> bool {
        let Some(reader) = self.readers.get_mut(key) else { return true };
        let shown = reader.is_shown();
        let (Some(goal), Some(code)) = (reader.goal, &mut reader.code) else { return reader.goal.is_none() };
        if shown {
            code.go_to_line(goal, tx);
        }
        shown
    }

    pub fn reader_found(&mut self, key: &str, found: &Found, tx: &mut Tx) -> bool {
        let Some(reader) = self.readers.get_mut(key).filter(|reader| reader.searches == found.turn) else {
            return true;
        };
        let shown = reader.is_shown();
        let (true, Some(code)) = (shown, &mut reader.code) else { return false };
        match &found.matches {
            Some(matches) => code.found(matches.clone(), tx),
            None => code.search(tx),
        }
        true
    }
}
