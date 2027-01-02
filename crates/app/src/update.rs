//! Newer versions of this app: looked for at the start and on the about page,
//! and offered with what is new in them. As in v3, the installed edition loads
//! the next installer and runs it; the others lead to where they are from.

use crate::home::open_link;
use crate::plugins::Leave;
use crate::state::{Main, Page, connect};
use anyhow::Context;
use rune::{El, Tx, col, row};
use sctoolbox_core::api::{AppVersion, Installer, Release};
use sctoolbox_core::notes::{self, Note};
use sctoolbox_core::{install, settings};
use sctoolbox_ui::i18n::t;
use sctoolbox_ui::theme::{self, BODY};
use sctoolbox_ui::widgets::{self, Action, Dialog, body, busy, styled};
use semver::Version;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// Goes on from v3's numbers, which the server's oldest allowed version is
/// given in. One more for every release.
const CODE: u32 = 89;
/// Where v3 sends its users as well.
const RELEASES: &str = "https://git.scbox.xkeyc.cn/SCToolBox/Release/releases";
/// Where the editions for Linux are.
const GITHUB: &str = "https://github.com/StarCitizenToolBox/app/releases";
const STORE: &str = "ms-windows-store://pdp/?productid=9NF3SWFWNKL1";

#[derive(Default)]
pub struct Update {
    checking: bool,
    offer: Option<Offer>,
}

struct Offer {
    /// To tell it from an earlier one of the same version.
    number: u64,
    version: Version,
    /// This one isn't supported any more.
    required: bool,
    news: News,
    /// Where this program can be replaced by it.
    installer: Option<Installer>,
    step: Step,
    /// It was tried, and didn't work.
    failed: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Step {
    Offered,
    /// How much of the installer is here, from 0 to 1.
    Loading(f32),
    /// It asks for administrator rights, and ends this program.
    Installing,
}

enum News {
    Loading,
    /// The page only, if it says nothing.
    Loaded(Vec<Note>, String),
}

impl Main {
    /// The first request of a run: for channels this version doesn't know, and
    /// for a newer version.
    pub fn greet_server(&mut self) {
        // The installer that brought this version.
        if let Some(folder) = folder().filter(|_| cfg!(windows)) {
            self.run(move || std::fs::remove_dir_all(folder), |_, _, _| ());
        }
        self.ask_version(|app, answer| match answer {
            Ok(version) => {
                let newer = offer(&version, sctoolbox_elevate::is_packaged());
                if install::learn_channels(version.game_channels) {
                    app.find_games();
                }
                if let Some(offer) = newer {
                    app.offer_update(offer);
                }
            }
            Err(error) => {
                tracing::warn!("the service can't be reached: {error:#}");
                app.notice = Some(t::update::offline().into());
            }
        });
    }

    pub fn check_update(&mut self) {
        if std::mem::replace(&mut self.update.checking, true) {
            return;
        }
        self.ask_version(|app, answer| {
            app.update.checking = false;
            match answer.map(|version| offer(&version, sctoolbox_elevate::is_packaged())) {
                Ok(Some(offer)) => app.offer_update(offer),
                Ok(None) => app.notice = Some(t::about::up_to_date().into()),
                Err(error) => {
                    tracing::warn!("no update check: {error:#}");
                    app.notice = Some(t::about::check_failed().into());
                }
            }
        });
    }

    fn ask_version(&self, then: impl FnOnce(&mut Main, anyhow::Result<AppVersion>) + Send + 'static) {
        let (api, dns) = (self.api.clone(), self.internal_dns());
        self.run(move || connect(&api, dns).app_version(), |app, answer, _| then(app, answer));
    }

    fn offer_update(&mut self, offer: Offer) {
        let (api, dns, name) = (self.api.clone(), self.internal_dns(), format!("V{}", offer.version));
        self.update.offer = Some(offer);
        let work = move || connect(&api, dns).release(&name);
        self.run(work, |app, release, _| {
            let Some(offer) = &mut app.update.offer else { return };
            // Without its notes it is still a newer version.
            let release = release.unwrap_or_else(|error| {
                tracing::warn!("no release notes: {error:#}");
                Release::default()
            });
            offer.installer = release.installer().filter(|_| is_installed());
            let Release { body, html_url, .. } = release;
            let page = if html_url.starts_with("https://") { html_url } else { RELEASES.into() };
            offer.news = News::Loaded(notes::read(&body), page);
        });
    }

    fn load_update(&mut self) {
        let (api, dns, handle) = (self.api.clone(), self.internal_dns(), self.handle.clone());
        let Some(offer) = &mut self.update.offer else { return };
        let (Some(installer), Some(handle)) = (offer.installer.clone(), handle) else { return };
        let name = format!("V{}_SETUP.exe", offer.version);
        let number = offer.number;
        offer.step = Step::Loading(0.0);
        let work = move || -> anyhow::Result<PathBuf> {
            let path = folder().context("no folder for this user's data")?.join(name);
            let mut told = 0;
            connect(&api, dns).installer(&installer, &path, |done| {
                let part = done as f32 / installer.size.max(1) as f32;
                // Two digits are shown.
                if std::mem::replace(&mut told, (part * 1e4) as u32) != told {
                    handle.update(move |app, _| {
                        if let Some(offer) = app.loading(number) {
                            offer.step = Step::Loading(part.min(1.0));
                        }
                    });
                }
            })?;
            Ok(path)
        };
        self.run(work, move |app, loaded, _| {
            // The user has turned away meanwhile.
            let Some(offer) = app.loading(number) else { return };
            match loaded {
                Ok(path) => {
                    offer.step = Step::Installing;
                    app.run_installer(path);
                }
                Err(error) => {
                    tracing::error!("no installer: {error:#}");
                    (offer.step, offer.failed) = (Step::Offered, true);
                    app.notice = Some(t::update::load_failed().into());
                }
            }
        });
    }

    /// The offer of this number, while its installer is on the way.
    fn loading(&mut self, number: u64) -> Option<&mut Offer> {
        let offer = self.update.offer.as_mut()?;
        (offer.number == number && matches!(offer.step, Step::Loading(_))).then_some(offer)
    }

    /// The user keeps a page with changes instead.
    pub fn put_off_update(&mut self) {
        if let Some(offer) = &mut self.update.offer {
            offer.step = Step::Offered;
        }
    }

    /// It ends this program, so pages with changes come first.
    pub fn run_installer(&mut self, path: PathBuf) {
        if !self.may_end(|| Leave::Update(path.clone())) {
            return;
        }
        let program = path.clone();
        let work = move || sctoolbox_elevate::start_program(&program, "/SILENT", 0);
        self.run(work, move |app, started, tx| {
            let Err(error) = started else { return tx.quit() };
            if let Some(offer) = &mut app.update.offer {
                (offer.step, offer.failed) = (Step::Offered, true);
            }
            if !matches!(error, sctoolbox_elevate::Error::Cancelled) {
                tracing::error!("the installer: {error}");
                app.notice = Some(t::update::run_failed().into());
                // To be started by hand.
                let _ = tx.open_path(path.parent().unwrap_or(&path));
            }
        });
    }
}

fn folder() -> Option<PathBuf> {
    Some(settings::folder()?.join("update"))
}

/// Whether our installer put this program where it is: its uninstaller is
/// beside it. Not so the portable edition, nor the Store's.
fn is_installed() -> bool {
    if !cfg!(windows) || sctoolbox_elevate::is_packaged() {
        return false;
    }
    let folder = std::env::current_exe().ok().and_then(|program| Some(program.parent()?.to_owned()));
    folder.is_some_and(|folder| folder.join("unins000.exe").is_file())
}

/// What to offer after the server's answer. The Store has its own version.
fn offer(answer: &AppVersion, packaged: bool) -> Option<Offer> {
    let (published, oldest) = match packaged {
        true => (&answer.store_version, answer.store_min_version_code),
        false => (&answer.last_version, answer.min_version_code),
    };
    let version = Version::parse(published.trim_start_matches(['v', 'V'])).ok()?;
    let own = Version::parse(env!("CARGO_PKG_VERSION")).ok()?;
    let required = CODE < oldest;
    (version > own).then(|| Offer::new(version, required, News::Loading))
}

impl Offer {
    fn new(version: Version, required: bool, news: News) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        Self { number, version, required, news, installer: None, step: Step::Offered, failed: false }
    }
}

fn shown(note: &Note) -> El {
    match note {
        Note::Heading(text) => styled(text.as_str(), theme::bold(16.0, 23.0), theme::ink()).pt(8.0),
        Note::Item(text) => row().w_full().gap(8.0).child(body("•")).child(body(text.as_str()).grow(1.0).min_w(0.0)),
        Note::Text(text) => body(text.as_str()),
    }
}

pub fn dialog(app: &Main, page: &mut Page) {
    let Some(offer) = &app.update.offer else { return };
    let required = offer.required;
    let close = move |app: &mut Main| {
        if !required {
            app.update.offer = None;
        }
    };
    let (news, target) = match &offer.news {
        News::Loading => {
            let text = styled(t::update::loading(), BODY, theme::ink());
            (col().w_full().py(20.0).gap(16.0).items_center().child(busy(page.k, 32.0)).child(text), RELEASES)
        }
        News::Loaded(notes, page) => (col().w_full().gap(6.0).children(notes.iter().map(shown)), page.as_str()),
    };
    let target = match () {
        () if !cfg!(windows) => GITHUB,
        () if sctoolbox_elevate::is_packaged() => STORE,
        () => target,
    };
    let target = target.to_owned();
    let itself = offer.installer.is_some();
    let get = Action::new("get", t::update::get(), {
        let target = target.clone();
        move |app: &mut Main, tx: &mut Tx| {
            if itself {
                return app.load_update();
            }
            close(app);
            open_link(tx, &target);
        }
    });
    let by_hand = Action::new("by-hand", t::update::by_hand(), move |_: &mut Main, tx| open_link(tx, &target));
    let mut dialog = Dialog::new("update", t::about::new_version(&offer.version), 560.0).max_height(560.0);
    if required {
        dialog = dialog.child(body(t::update::required()).pb(8.0));
    }
    dialog = dialog.child(news);
    dialog = match offer.step {
        // Until the notes are here it isn't known whether it can replace itself.
        Step::Offered => {
            let waits = matches!(offer.news, News::Loading) && is_installed();
            let dialog = dialog.action(get.primary().disabled(waits).build(page.k));
            if offer.failed && itself { dialog.action(by_hand.build(page.k)) } else { dialog }
        }
        Step::Loading(part) => {
            let text = t::update::downloading(format!("{:.2}", part * 100.0));
            dialog.child(bar(page, text, Some(part))).action(by_hand.build(page.k))
        }
        Step::Installing => dialog.child(bar(page, t::update::installing(), None)),
    };
    if !required && offer.step != Step::Installing {
        dialog =
            dialog.action(Action::new("later", t::update::later(), move |app: &mut Main, _| close(app)).build(page.k));
    }
    page.layer.push(dialog.build(page.window, close));
}

fn bar(page: &Page, text: impl Into<String>, part: Option<f32>) -> El {
    let bar = widgets::progress(page.k, part).grow(1.0).min_w(0.0);
    row().key("bar").w_full().pt(18.0).gap(12.0).center_y().child(styled(text, BODY, theme::ink())).child(bar)
}

/// For demo scenes: one that is being loaded.
pub fn demo_loading(app: &mut Main) {
    demo(app, false);
    if let Some(offer) = &mut app.update.offer {
        offer.step = Step::Loading(0.3725);
    }
}

/// For demo scenes: with v3's last notes.
pub fn demo(app: &mut Main, required: bool) {
    let notes = "### 本次更新\n- 新增：游戏键位绑定（测试版），可以在不开启游戏的情况下绑定 键鼠、手柄、飞行摇杆 的按键绑定\n\
        - 新增：社区中文输入法快捷输入模式，可以在不切换游戏窗口的情况下快捷输入聊天框文字，体验更顺畅\n\
        - 修复：部分页面无法关闭的问题\n- 优化：游戏下载器功能稳定性\n### 历史更新\n- 星云动态 UI 背景，带来全新视觉体验\n\
        - 优化游戏下载工具超时处理";
    let news = News::Loaded(notes::read(notes), RELEASES.into());
    let version = Version::new(4, 1, 0);
    app.update.offer = Some(Offer::new(version, required, news));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_newer_versions_are_offered() {
        let answer = |version: &str, oldest| AppVersion {
            last_version: version.into(),
            min_version_code: oldest,
            store_version: "V99.1.0".into(),
            ..AppVersion::default()
        };
        assert!(offer(&answer("V3.4.1", 58), false).is_none());
        assert!(offer(&answer("soon", 58), false).is_none());
        assert!(!offer(&answer("V99.0.0", CODE), false).unwrap().required);
        assert!(offer(&answer("V99.0.0", CODE + 1), false).unwrap().required);
        assert_eq!(offer(&answer("V3.4.1", 58), true).unwrap().version, Version::new(99, 1, 0));
    }
}
