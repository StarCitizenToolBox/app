//! Texts by class: which of them the game shows in Chinese, in English or in
//! both.

use super::{Offer, Source, cache, connect, view};
use crate::state::{self, Main};
use anyhow::{Context, Result};
use rune::{El, ScrollSpec, Tx, col, el, row};
use sctoolbox_core::files;
use sctoolbox_core::localization::{Advanced, Channel, Class, Installed, Mode, offered};
use sctoolbox_core::p4k::Archive;
use sctoolbox_core::usage::Outcome;
use sctoolbox_ui::i18n::{self, t};
use sctoolbox_ui::theme::{self, BODY, SMALL};
use sctoolbox_ui::widgets::{self, Action, Dialog, card, line, styled, wide_button};
use sctoolbox_ui::{icons, motion};
use std::path::Path;
use std::sync::Arc;

const ENGLISH: &str = "Data/Localization/english/global.ini";
const COLUMNS: usize = 4;
const GAP: f32 = 12.0;

#[derive(Default)]
pub struct Page {
    /// The translation the texts are from; `None` for the player's file.
    version: Option<String>,
    texts: Option<Advanced>,
    error: Option<String>,
    /// The class whose texts are open.
    pub(super) preview: Option<usize>,
}

impl Page {
    pub fn ready(version: Option<String>, texts: Advanced) -> Self {
        Self { version, texts: Some(texts), ..Self::default() }
    }
}

impl Main {
    /// Loads the texts: those of the installed translation if it is still
    /// offered, else the first there is, or `custom`.
    pub(super) fn open_classes(&mut self, custom: Option<Arc<str>>) {
        self.usage.count("advanced_localization_launch", Outcome::Begun, None);
        let page = &mut self.localization;
        page.custom = None;
        page.advanced = Some(Page::default());
        page.loads += 1;
        let (load, language, api) = (page.loads, page.language, self.api.clone());
        let installed = page.status.as_ref().map(|status| status.installed.clone()).unwrap_or_default();
        let known = match &page.offer {
            Offer::Ready(versions) => Some(versions.clone()),
            Offer::Loading | Offer::Failed(_) => None,
        };
        let (game, dns) = (self.install.clone(), self.internal_dns());
        let work = move || -> Result<Page> {
            let (version, translated) = match custom {
                Some(text) => (None, text.to_string()),
                None => {
                    let api = connect(&api, dns);
                    let versions = match known {
                        Some(versions) => versions,
                        None => offered(&api.translations(language)?, Channel::of(Path::new(&game))),
                    };
                    let same = versions.iter().find(|v| installed == Installed::Version(v.name.clone()));
                    let version = same.or_else(|| versions.iter().find(|v| v.enable));
                    let name = version.context("no translation is offered")?.name.clone();
                    let text = api.translation(&name, &cache()?, |_, _| ())?;
                    (Some(name), text)
                }
            };
            let english = files::decode(&Archive::open(&Path::new(&game).join("Data.p4k"))?.read(ENGLISH)?);
            Ok(Page::ready(version, Advanced::new(&english, &translated)?))
        };
        self.run(work, move |app, page, _| {
            let localization = &mut app.localization;
            if localization.loads == load && localization.advanced.is_some() {
                let failed = |error| Page { error: Some(format!("{error:#}")), ..Page::default() };
                localization.advanced = Some(page.unwrap_or_else(failed));
            }
        });
    }

    pub fn close_classes(&mut self) {
        self.localization.advanced = None;
        self.load_localization();
    }

    fn set_mode(&mut self, class: usize, mode: Mode) {
        let texts = self.localization.advanced.as_mut().and_then(|page| page.texts.as_mut());
        if let Some(class) = texts.and_then(|texts| texts.classes.get_mut(class)) {
            class.mode = mode;
        }
    }

    pub(super) fn install_classes(&mut self) {
        if self.localization.working.is_some() || self.handle.is_none() {
            return;
        }
        let Some(page) = self.localization.advanced.take() else { return };
        let Some(texts) = &page.texts else { return };
        let source = Source::Classes { text: texts.compose(), version: page.version.clone() };
        self.localization.kept = Some(page);
        self.install_asking(source);
    }
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::English => t::localization::mode_original(),
        Mode::Translated => t::localization::mode_translated(),
        Mode::Both => t::localization::mode_both(),
        Mode::EnglishFirst => t::localization::mode_both_english_first(),
        Mode::TwoLines => t::localization::mode_both_lines(),
    }
}

fn class_name(class: &Class) -> &str {
    class.name(i18n::locale().id)
}

fn texts_of(app: &Main) -> Option<&Advanced> {
    app.localization.advanced.as_ref()?.texts.as_ref()
}

/// It fills the window, in place of the navigation and the page.
pub fn page(app: &Main, page: &mut state::Page) -> El {
    let Some(shown) = &app.localization.advanced else { return el() };
    let content = match (&shown.texts, &shown.error) {
        (Some(texts), _) => {
            let cards = (0..texts.classes.len()).map(|i| {
                let card = class_card(app, page, texts, i);
                motion::item(card.key(format!("class{i}")), i)
            });
            let cards: Vec<_> = cards.collect();
            let grid = row().key("classes-grid").w_full().padding(GAP).gap(GAP).flex_wrap().children(cards);
            let scroll = col().key("classes").w_full().grow(1.0).min_h(0.0).scroll(ScrollSpec::default());
            col().child(head(page, shown, texts)).child(scroll.child(grid))
        }
        (None, Some(error)) => {
            col().center().padding(24.0).child(styled(error.clone(), BODY, theme::bad()).key("error"))
        }
        (None, None) => col().center().child(view::waiting(page.k, t::localization::reading_texts())),
    };
    view::questions(app, page);
    if let Some(class) = shown.preview {
        preview(app, page, class);
    }
    content
}

fn head(page: &state::Page, shown: &Page, texts: &Advanced) -> El {
    let version = shown.version.as_deref().unwrap_or(t::localization::own_file());
    let (english, translated) = texts.counts();
    let switch = wide_button(
        "switch",
        &icons::SWITCH_WIDGET,
        16.0,
        (50.0, 35.0),
        t::localization::use_own_file(),
        |app: &mut Main, tx| app.pick_file(tx, true),
    );
    let reset = shown.version.is_none().then(|| {
        wide_button(
            "reset",
            &icons::DELETE,
            16.0,
            (50.0, 35.0),
            t::localization::use_published(),
            |app: &mut Main, _| app.open_classes(None),
        )
    });
    let install = Action::new("install-classes", t::localization::install_classes(), |app: &mut Main, _: &mut Tx| {
        app.localization.reset_options(app.config.as_ref());
        app.localization.chosen = Some(Default::default());
    });
    let counts = t::localization::line_counts(translated, english);
    row()
        .key("classes-head")
        .w_full()
        .px(GAP)
        .gap(GAP)
        .center_y()
        .child(line(t::localization::loaded_from(version), BODY, theme::ink()).key("version"))
        .child(switch)
        .children(reset)
        .child(el().key("space").grow(1.0))
        .child(line(counts, BODY, theme::ink()).key("counts").mr(20.0))
        .child(install.build(page.k).px(23.0))
}

fn class_card(app: &Main, page: &mut state::Page, texts: &Advanced, index: usize) -> El {
    let class = &texts.classes[index];
    let name = class_name(class);
    let head = row()
        .key("head")
        .w_full()
        .h(52.0)
        .px(20.0)
        .gap(6.0)
        .center_y()
        .role("button")
        .label(t::localization::preview(name))
        .focusable(true)
        .hover_fill(theme::white(0.05))
        .on_press(move |app: &mut Main, _: &mut Tx| {
            if let Some(page) = &mut app.localization.advanced {
                page.preview = Some(index);
            }
        })
        .child(line(name, theme::bold(16.0, 23.0), theme::ink()).key("name").grow(1.0))
        .child(line(class.keys.len().to_string(), BODY, theme::muted()).key("count"))
        .child(widgets::chevron());
    let label = t::localization::mode();
    let mode = if class.locked {
        line(mode_name(class.mode), BODY, theme::muted()).key("locked")
    } else {
        let options = Mode::ALL.iter().enumerate().map(|(i, mode)| (i.to_string(), mode_name(*mode).to_owned()));
        let current = Mode::ALL.iter().position(|mode| *mode == class.mode).unwrap_or_default();
        widgets::select(
            page.k,
            &mut page.layer,
            &app.menus,
            |app: &mut Main| &mut app.menus,
            &format!("mode{index}"),
            label,
            &current.to_string(),
            options.collect::<Vec<_>>(),
            Some(0.0),
            move |app: &mut Main, id, _| {
                if let Some(mode) = id.parse().ok().and_then(|i: usize| Mode::ALL.get(i)) {
                    app.set_mode(index, *mode);
                }
            },
        )
    };
    let values = col().key("values").w_full().virtual_rows(
        class.keys.len(),
        17.0,
        move |_: &Main, i| i.to_string().into(),
        move |app: &Main, i| {
            let text = texts_of(app).and_then(|texts| {
                let class = texts.classes.get(index)?;
                Some(texts.text(class.keys.get(i)?, class.mode))
            });
            line(text.unwrap_or_default(), SMALL, theme::ink()).h(17.0)
        },
    );
    let values = values.virtual_rows_version(());
    let columns = COLUMNS as f32;
    card("class")
        // Four in a row.
        .w(((page.window.0 - (columns + 1.0) * GAP) / columns).floor())
        .radius(theme::RADIUS)
        .h(304.0)
        .child(head)
        .child(widgets::rule().key("rule"))
        .child(
            row()
                .key("mode-row")
                .w_full()
                .h(58.0)
                .px(12.0)
                .center_y()
                .child(line(label, BODY, theme::ink()).key("label").grow(1.0))
                .child(mode),
        )
        .child(
            col()
                .key("list")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .px(12.0)
                .mb(8.0)
                .scroll(ScrollSpec::default())
                .child(values),
        )
}

/// Every text of a class with its key.
fn preview(app: &Main, page: &mut state::Page, index: usize) {
    let Some(class) = texts_of(app).and_then(|texts| texts.classes.get(index)) else { return };
    let close = |app: &mut Main| {
        if let Some(page) = &mut app.localization.advanced {
            page.preview = None;
        }
    };
    let title = t::localization::preview(class_name(class));
    let title = view::title(&title, move |app, _| close(app));
    let list = view::code(class.keys.len(), 480.0, move |app, i| {
        let texts = texts_of(app)?;
        let class = texts.classes.get(index)?;
        let key = class.keys.get(i)?;
        Some(format!("{key}={}", texts.text(key, class.mode)))
    });
    let dialog = Dialog::with_title("class-texts", title, page.window.0 * 0.8).height(590.0).child(list);
    page.layer.push(dialog.build(page.window, close));
}
