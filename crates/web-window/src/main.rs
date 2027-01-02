//! `sctoolbox-web`: windows with web pages. The program starts it when the
//! first one is wanted and tells it what to show: see [`sctoolbox_web`].
//!
//! Every page gets `page.js`: the bar above it, and the words that are
//! replaced. Requests to advertisers are stopped by the web engine itself
//! ([`system::block`]), which pages don't notice.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod filters;
#[cfg_attr(windows, path = "windows.rs")]
#[cfg_attr(target_os = "linux", path = "linux.rs")]
mod system;

use sctoolbox_web::{Go, Open, Order, Report, Rule, Texts, tell, words};
use serde_json::json;
use std::collections::HashMap;
use std::io::BufRead;
use std::time::{Duration, Instant};
use tao::dpi::LogicalSize;
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget};
use tao::window::{Window, WindowBuilder, WindowId};
use wry::{NewWindowResponse, PageLoadEvent, WebContext, WebView, WebViewBuilder};

const SCRIPT: &str = include_str!("page.js");
const LOADING: &str = include_str!("loading.html");
/// As v3's, where the screen is large enough.
const SIZE: (f64, f64) = (1920.0, 1080.0);
const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
const FRAME: Duration = Duration::from_millis(80);

enum Told {
    Order(Order),
    /// The program is gone.
    Alone,
    Page(WindowId, Page),
}

enum Page {
    Loading,
    Loaded,
    /// It has an address it didn't have before, and can be translated.
    Ready,
    /// Advertisers are blocked from now on, or can't be.
    Guarded,
    /// A link that wants a window of its own.
    Wants(String),
}

struct Shown {
    id: String,
    title: String,
    texts: Texts,
    rules: Vec<Rule>,
    gone: bool,
    guarded: bool,
    /// Where it is to go once it is.
    waits: Option<String>,
    loading: bool,
    // Before the window it is in.
    view: WebView,
    window: Window,
}

fn main() {
    let mut builder = EventLoopBuilder::<Told>::with_user_event();
    system::prepare(&mut builder);
    let events = builder.build();
    system::started();
    let proxy = events.create_proxy();
    let orders = proxy.clone();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            match serde_json::from_str(&line) {
                Ok(order) => drop(orders.send_event(Told::Order(order))),
                Err(error) => eprintln!("not an order: {error}"),
            }
        }
        let _ = orders.send_event(Told::Alone);
    });
    let mut windows: HashMap<WindowId, Shown> = HashMap::new();
    let mut context: Option<WebContext> = None;
    let began = Instant::now();
    events.run(move |event, target, flow| {
        match event {
            Event::UserEvent(Told::Alone) => return *flow = ControlFlow::Exit,
            Event::UserEvent(Told::Order(Order::Open(open))) => {
                if let Some(shown) = windows.values().find(|shown| shown.id == open.id) {
                    shown.window.set_minimized(false);
                    shown.window.set_focus();
                    report(&Report::Shown(open.id));
                } else {
                    let context = context.get_or_insert_with(|| WebContext::new(Some(open.data.clone())));
                    let id = open.id.clone();
                    match show(open, target, context, &proxy) {
                        Ok(shown) => {
                            windows.insert(shown.window.id(), shown);
                            report(&Report::Shown(id));
                        }
                        Err(error) => {
                            eprintln!("no window: {error:#}");
                            report(&Report::Failed(id));
                        }
                    }
                }
            }
            Event::UserEvent(Told::Order(Order::Go(go))) => {
                if let Some(shown) = windows.values_mut().find(|shown| shown.id == go.id) {
                    shown.go(go);
                }
            }
            Event::UserEvent(Told::Page(id, page)) => {
                if let Some(shown) = windows.get_mut(&id) {
                    shown.hears(page);
                }
            }
            Event::WindowEvent { window_id, event: WindowEvent::CloseRequested, .. } => {
                windows.remove(&window_id);
                if windows.is_empty() {
                    return *flow = ControlFlow::Exit;
                }
            }
            Event::NewEvents(StartCause::ResumeTimeReached { .. }) => {
                let frame = (began.elapsed().as_millis() / FRAME.as_millis()) as usize % FRAMES.len();
                for shown in windows.values().filter(|shown| shown.loading) {
                    shown.window.set_title(&format!("{} {}", shown.title, FRAMES[frame]));
                }
            }
            _ => {}
        }
        *flow = match windows.values().any(|shown| shown.loading) {
            // Not later each time something else happens.
            true if matches!(flow, ControlFlow::WaitUntil(time) if *time > Instant::now()) => *flow,
            true => ControlFlow::WaitUntil(Instant::now() + FRAME),
            false => ControlFlow::Wait,
        };
    });
}

fn report(what: &Report) {
    // Who doesn't listen any more ends this program in a moment.
    let _ = tell(&mut std::io::stdout().lock(), what);
}

fn show(
    open: Open,
    target: &EventLoopWindowTarget<Told>,
    context: &mut WebContext,
    proxy: &EventLoopProxy<Told>,
) -> anyhow::Result<Shown> {
    let builder = WindowBuilder::new().with_title(&open.title).with_background_color((10, 29, 41, 255));
    let window = system::dress(builder.with_inner_size(size(target))).build(target)?;
    let id = window.id();
    let hears = |proxy: &EventLoopProxy<Told>| {
        let proxy = proxy.clone();
        move |page| drop(proxy.send_event(Told::Page(id, page)))
    };
    let (ready, loads, wants, guarded) = (hears(proxy), hears(proxy), hears(proxy), hears(proxy));
    let builder = WebViewBuilder::new_with_web_context(context)
        .with_html(LOADING)
        .with_background_color((10, 29, 41, 255))
        .with_devtools(cfg!(debug_assertions))
        .with_hotkeys_zoom(true)
        .with_back_forward_navigation_gestures(true)
        .with_initialization_script(SCRIPT)
        // All a page can say, whatever it writes.
        .with_ipc_handler(move |_| ready(Page::Ready))
        .with_navigation_handler(|url| is_page(&url))
        .with_on_page_load_handler(move |event, url| match event {
            _ if !url.starts_with("http") => {}
            PageLoadEvent::Started => loads(Page::Loading),
            PageLoadEvent::Finished => loads(Page::Loaded),
        })
        .with_new_window_req_handler(move |url, _| {
            wants(Page::Wants(url));
            NewWindowResponse::Deny
        });
    let view = system::build(builder, &window)?;
    if let Err(error) = system::block(&view, &open.data, Box::new(move || guarded(Page::Guarded))) {
        eprintln!("advertisers are not blocked: {error:#}");
        hears(proxy)(Page::Guarded);
    }
    let Open { id, title, texts, .. } = open;
    let (rules, waits) = (Vec::new(), None);
    Ok(Shown { id, title, texts, rules, gone: false, guarded: false, waits, loading: true, view, window })
}

/// What a window may lead to. Other programs' addresses are not started.
fn is_page(url: &str) -> bool {
    ["https:", "http:", "about:", "blob:", "data:"].iter().any(|scheme| url.starts_with(scheme))
}

fn size(target: &EventLoopWindowTarget<Told>) -> LogicalSize<f64> {
    let screen = target.primary_monitor().map(|screen| screen.size().to_logical::<f64>(screen.scale_factor()));
    fitting(screen.unwrap_or(LogicalSize::new(1280.0, 800.0)))
}

fn fitting(screen: LogicalSize<f64>) -> LogicalSize<f64> {
    LogicalSize::new(SIZE.0.min(screen.width * 0.85), SIZE.1.min(screen.height * 0.85))
}

impl Shown {
    fn go(&mut self, go: Go) {
        if std::mem::replace(&mut self.gone, true) || !go.url.starts_with("http") {
            return;
        }
        self.rules = go.rules;
        self.waits = Some(go.url);
        self.leave();
    }

    fn leave(&mut self) {
        if self.guarded
            && let Some(url) = self.waits.take()
        {
            // In place of the loading page, so nothing leads back to that.
            self.run(format!("location.replace({})", json!(url)));
        }
    }

    fn hears(&mut self, page: Page) {
        match page {
            Page::Loading => self.loading = true,
            Page::Loaded => {
                self.loading = false;
                self.window.set_title(&self.title);
            }
            Page::Ready => match self.view.url() {
                Ok(url) => self.run(format!("window.__sctoolbox?.learn({})", json!(words(&self.rules, &url)))),
                Err(error) => eprintln!("a page without an address: {error}"),
            },
            Page::Guarded => {
                self.guarded = true;
                return self.leave();
            }
            Page::Wants(url) => {
                if url.starts_with("http")
                    && let Err(error) = self.view.load_url(&url)
                {
                    eprintln!("not loaded: {error}");
                }
                return;
            }
        }
        let (back, forward) = system::ways(&self.view);
        let state = json!({ "back": back, "forward": forward, "loading": self.loading, "texts": self.texts });
        self.run(format!("window.__sctoolbox?.show({state})"));
    }

    fn run(&self, script: String) {
        if let Err(error) = self.view.evaluate_script(&script) {
            eprintln!("a script didn't run: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_fits_on_the_screen() {
        let fits = |width, height| <(f64, f64)>::from(fitting(LogicalSize::new(width, height)));
        assert_eq!(fits(3840.0, 2160.0), SIZE);
        assert_eq!(fits(1280.0, 800.0), (1088.0, 680.0));
    }

    #[test]
    fn only_pages_are_opened() {
        assert!(is_page("https://a.b/") && is_page("about:blank"));
        assert!(!is_page("file:///etc/passwd") && !is_page("ms-settings:") && !is_page("javascript:1"));
    }
}
