//! Web pages in windows of their own, translated to Chinese: the game's site,
//! and the sites that v3 had as well. The windows are those of another program,
//! `sctoolbox-web`, which runs while there is one.

use crate::home::open_link;
use crate::localization;
use crate::state::{Main, Page, connect};
use anyhow::{Context, Result};
use rune::Tx;
use sctoolbox_core::settings;
use sctoolbox_ui::i18n::{self, t};
use sctoolbox_ui::widgets::{Action, Dialog, body};
use sctoolbox_web::{Go, Open, Order, Report, Texts, tell};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};

/// Goes on from v3's: who agreed there isn't asked again.
const NOTICE: u64 = 2;
/// What Linux' loader ends with where a library is missing.
const NO_LIBRARY: i32 = 127;
/// Lines of what it said, for the log.
const KEPT: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Site {
    /// Of its window.
    pub id: &'static str,
    pub title: &'static str,
    pub url: &'static str,
}

#[derive(Default)]
pub struct Web {
    /// Waits for the player to agree to the notice.
    asks: Option<Site>,
    /// No window could be opened for it.
    failed: Option<(Site, Problem)>,
    helper: Option<Helper>,
    /// To tell a program from the one before.
    runs: u64,
    /// The graphics card's driver and WebKit don't get on with each other.
    plainly: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Problem {
    /// The system has no web engine.
    Missing,
    Other,
}

struct Helper {
    run: u64,
    orders: ChildStdin,
    /// What it was told and hasn't shown yet.
    waiting: BTreeMap<&'static str, (Site, Option<Go>)>,
}

/// The lists are Chinese, and only who reads that gets them.
fn translates() -> bool {
    i18n::locale().id.starts_with("zh")
}

impl Main {
    pub fn open_site(&mut self, site: Site, tx: &mut Tx) {
        // Pictures and tests have no program to start.
        if self.handle.is_none() {
            return open_link(tx, site.url);
        }
        let agreed = self.config.as_ref().is_some_and(|config| config.web_notice >= NOTICE);
        if translates() && !agreed {
            self.web.asks = Some(site);
            return;
        }
        self.show_site(site);
    }

    fn agree_to_web(&mut self) {
        self.change_config(|config| config.web_notice = NOTICE);
        if let Some(site) = self.web.asks.take() {
            self.show_site(site);
        }
    }

    fn show_site(&mut self, site: Site) {
        if let Err(error) = self.open_window(site) {
            tracing::error!("no web window: {error:#}");
            self.web.failed = Some((site, Problem::Other));
            return;
        }
        if !translates() {
            return self.send_site(Go { id: site.id.into(), url: site.url.into(), rules: Vec::new() });
        }
        let (api, dns) = (self.api.clone(), self.internal_dns());
        let work = move || connect(&api, dns).web_words(&localization::cache()?);
        self.run(work, move |app, rules: Result<_>, _| {
            let rules = rules.unwrap_or_else(|error| {
                tracing::warn!("no words for web pages: {error:#}");
                app.notice = Some(t::web::no_words().into());
                Vec::new()
            });
            app.send_site(Go { id: site.id.into(), url: site.url.into(), rules });
        });
    }

    /// In the program that runs, or else in a new one.
    fn open_window(&mut self, site: Site) -> Result<()> {
        let data = settings::folder().context("no folder for this user's data")?.join("web");
        let texts =
            Texts { back: t::web::back().into(), forward: t::web::forward().into(), reload: t::web::reload().into() };
        let open = Order::Open(Open { id: site.id.into(), title: site.title.into(), texts, data });
        if let Some(helper) = &mut self.web.helper
            && tell(&mut helper.orders, &open).is_ok()
        {
            helper.waiting.entry(site.id).or_insert((site, None));
            return Ok(());
        }
        let mut child = start(self.web.plainly)?;
        let mut orders = child.stdin.take().context("no way to tell it anything")?;
        tell(&mut orders, &open)?;
        self.web.runs += 1;
        let run = self.web.runs;
        self.web.helper = Some(Helper { run, orders, waiting: BTreeMap::from([(site.id, (site, None))]) });
        self.listen(child, run)
    }

    fn send_site(&mut self, go: Go) {
        // Where it has ended, `web_ended` says so.
        let Some(helper) = &mut self.web.helper else { return };
        if let Err(error) = tell(&mut helper.orders, &Order::Go(go.clone())) {
            tracing::warn!("the web window is gone: {error}");
        }
        if let Some((_, waiting)) = helper.waiting.get_mut(go.id.as_str()) {
            *waiting = Some(go);
        }
    }

    fn listen(&self, mut child: Child, run: u64) -> Result<()> {
        let handle = self.handle.clone().context("no window")?;
        let reports = child.stdout.take().context("it can't be heard")?;
        let words = child.stderr.take().context("it can't be heard")?;
        let words = std::thread::spawn(move || {
            let mut last = Vec::new();
            for line in BufReader::new(words).lines().map_while(Result::ok).filter(|line| !line.trim().is_empty()) {
                if last.len() == KEPT {
                    last.remove(0);
                }
                last.push(line);
            }
            last
        });
        std::thread::spawn(move || {
            for line in BufReader::new(reports).lines().map_while(Result::ok) {
                let Ok(report) = serde_json::from_str::<Report>(&line) else { continue };
                handle.update(move |app, _| app.web_reports(run, &report));
            }
            let code = child.wait().ok().and_then(|status| status.code());
            let words = words.join().unwrap_or_default();
            if code != Some(0) {
                tracing::warn!(code, "the web windows ended: {}", words.join("\n"));
            }
            handle.update(move |app, _| app.web_ended(run, code));
        });
        Ok(())
    }

    fn web_reports(&mut self, run: u64, report: &Report) {
        let Some(helper) = self.web.helper.as_mut().filter(|helper| helper.run == run) else { return };
        match report {
            Report::Shown(id) => drop(helper.waiting.remove(id.as_str())),
            Report::Failed(id) => {
                if let Some((site, _)) = helper.waiting.remove(id.as_str()) {
                    self.web.failed = Some((site, Problem::Missing));
                }
            }
        }
    }

    fn web_ended(&mut self, run: u64, code: Option<i32>) {
        let Some(helper) = self.web.helper.take_if(|helper| helper.run == run) else { return };
        // It was asked for just when the last window was closed.
        let again = code == Some(0);
        // By far the most common reason on Linux. Slower, and works.
        let plainly = cfg!(target_os = "linux") && code != Some(NO_LIBRARY) && !again && !self.web.plainly;
        for (site, go) in helper.waiting.into_values() {
            if again || plainly {
                self.web.plainly |= plainly;
                if self.open_window(site).is_ok() {
                    if let Some(go) = go {
                        self.send_site(go);
                    }
                    continue;
                }
            }
            let problem = if code == Some(NO_LIBRARY) { Problem::Missing } else { Problem::Other };
            self.web.failed = Some((site, problem));
        }
    }
}

fn start(plainly: bool) -> Result<Child> {
    let program = program()?;
    let mut command = Command::new(&program);
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if plainly {
        command.env("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
    }
    command.spawn().with_context(|| format!("starting {}", program.display()))
}

/// Beside this one.
fn program() -> Result<PathBuf> {
    let name = format!("sctoolbox-web{}", std::env::consts::EXE_SUFFIX);
    Ok(std::env::current_exe()?.with_file_name(name))
}

pub fn dialog(app: &Main, page: &mut Page) {
    if app.web.asks.is_some() {
        let close = |app: &mut Main| app.web.asks = None;
        let agree = Action::new("agree", t::web::go_on(), |app: &mut Main, _| app.agree_to_web());
        let dialog = Dialog::new("web-notice", t::web::notice_title(), 480.0)
            .child(body(t::web::notice()).pb(8.0))
            .child(body(t::web::notice_account()))
            .action(agree.primary().build(page.k))
            .action(Action::new("cancel", t::common::cancel(), move |app: &mut Main, _| close(app)).build(page.k));
        page.layer.push(dialog.build(page.window, close));
    }
    if let Some((site, problem)) = app.web.failed {
        let close = |app: &mut Main| app.web.failed = None;
        let why = match problem {
            Problem::Missing if cfg!(windows) => t::web::no_webview2(),
            Problem::Missing => t::web::no_webkit(),
            Problem::Other => t::web::failed_about(),
        };
        let browser = Action::new("browser", t::web::in_browser(), move |app: &mut Main, tx: &mut Tx| {
            close(app);
            open_link(tx, site.url);
        });
        let dialog = Dialog::new("web-failed", t::web::failed(), 480.0)
            .child(body(why))
            .action(browser.primary().build(page.k))
            .action(Action::new("cancel", t::common::cancel(), move |app: &mut Main, _| close(app)).build(page.k));
        page.layer.push(dialog.build(page.window, close));
    }
}

const DEMO: Site = Site { id: "rsi", title: "RSI", url: "https://robertsspaceindustries.com" };

/// For demo scenes.
pub fn demo_notice(app: &mut Main) {
    app.web.asks = Some(DEMO);
}

/// For demo scenes.
pub fn demo_failed(app: &mut Main) {
    app.web.failed = Some((DEMO, Problem::Missing));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_helper(run: u64) -> Main {
        let mut command = Command::new(if cfg!(windows) { "cmd" } else { "true" });
        let mut child = command.args(["/c", "exit"]).stdin(Stdio::piped()).stdout(Stdio::null()).spawn().unwrap();
        let orders = child.stdin.take().unwrap();
        child.wait().unwrap();
        let mut app = Main::default();
        app.web.runs = run;
        app.web.helper = Some(Helper { run, orders, waiting: BTreeMap::from([(DEMO.id, (DEMO, None))]) });
        app
    }

    #[test]
    fn what_was_shown_has_not_failed() {
        let mut app = with_helper(1);
        app.web_reports(1, &Report::Shown("rsi".into()));
        app.web_ended(1, Some(1));
        assert!(app.web.failed.is_none() && app.web.helper.is_none());
    }

    #[test]
    fn a_missing_engine_is_named() {
        let mut app = with_helper(2);
        app.web_ended(1, Some(NO_LIBRARY));
        assert!(app.web.helper.is_some(), "that was the one before");
        app.web_ended(2, Some(NO_LIBRARY));
        assert_eq!(app.web.failed, Some((DEMO, Problem::Missing)));
        let mut app = with_helper(1);
        app.web_reports(1, &Report::Failed("rsi".into()));
        assert_eq!(app.web.failed, Some((DEMO, Problem::Missing)));
    }
}
