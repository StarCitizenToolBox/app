//! WebView2, which Windows 11 has and most of Windows 10.

use crate::Told;
use crate::filters::Filters;
use anyhow::Result;
use std::path::Path;
use tao::event_loop::EventLoopBuilder;
use tao::platform::windows::IconExtWindows;
use tao::window::{Icon, Window, WindowBuilder};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{WebResourceRequestedEventHandler, take_pwstr};
use windows::core::{BOOL, PWSTR, w};
use wry::{WebView, WebViewBuilder, WebViewExtWindows};

pub fn prepare(_: &mut EventLoopBuilder<Told>) {}

pub fn started() {}

pub fn dress(window: WindowBuilder) -> WindowBuilder {
    // That of this program's file.
    window.with_window_icon(Icon::from_resource(1, None).ok())
}

pub fn build(builder: WebViewBuilder<'_>, window: &Window) -> Result<WebView> {
    Ok(builder.build(window)?)
}

/// Whether there is a page before and one after this.
pub fn ways(view: &WebView) -> (bool, bool) {
    let view = view.webview();
    let (mut back, mut forward) = (BOOL::default(), BOOL::default());
    // SAFETY: both are written to before the calls return.
    let asked = unsafe { view.CanGoBack(&mut back).and_then(|()| view.CanGoForward(&mut forward)) };
    if let Err(error) = asked {
        eprintln!("no history: {error}");
    }
    (back.as_bool(), forward.as_bool())
}

/// As the lists name it; `None` for what a link leads to, which the user wanted.
fn kind_of(kind: COREWEBVIEW2_WEB_RESOURCE_CONTEXT, goal: &str) -> Option<&'static str> {
    Some(match kind {
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT if matches!(goal, "iframe" | "frame") => "subdocument",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT => return None,
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_STYLESHEET => "stylesheet",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_IMAGE => "image",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_MEDIA => "media",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FONT => "font",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_SCRIPT => "script",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_XML_HTTP_REQUEST | COREWEBVIEW2_WEB_RESOURCE_CONTEXT_FETCH => "xhr",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_WEBSOCKET => "websocket",
        COREWEBVIEW2_WEB_RESOURCE_CONTEXT_PING => "ping",
        _ => "other",
    })
}

/// SAFETY: in the thread of `view`.
unsafe fn blocked(
    filters: &Filters,
    view: &ICoreWebView2,
    asked: &ICoreWebView2WebResourceRequestedEventArgs,
) -> windows::core::Result<bool> {
    let text = |read: &dyn Fn(*mut PWSTR) -> windows::core::Result<()>| {
        let mut text = PWSTR::null();
        read(&mut text).map(|()| take_pwstr(text))
    };
    // SAFETY: all of them write to what they get before they return, and the
    // texts are ours to free.
    unsafe {
        let mut kind = COREWEBVIEW2_WEB_RESOURCE_CONTEXT::default();
        asked.ResourceContext(&mut kind)?;
        let request = asked.Request()?;
        let goal = match kind {
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT => {
                let headers = request.Headers()?;
                text(&|goal| headers.GetHeader(w!("Sec-Fetch-Dest"), goal)).unwrap_or_default()
            }
            _ => String::new(),
        };
        let Some(kind) = kind_of(kind, &goal) else { return Ok(false) };
        let (url, method) = (text(&|url| request.Uri(url))?, text(&|method| request.Method(method))?);
        Ok(filters.block(&url, &text(&|page| view.Source(page))?, kind, &method))
    }
}

/// `done` is called once it works.
pub fn block(view: &WebView, _: &Path, done: Box<dyn FnOnce()>) -> Result<()> {
    let filters = Filters::new()?;
    let (environment, view) = (view.environment(), view.webview());
    let answer = WebResourceRequestedEventHandler::create(Box::new(move |view, asked| {
        let (Some(view), Some(asked)) = (view, asked) else { return Ok(()) };
        // SAFETY: this is called in the thread of the view.
        unsafe {
            if blocked(&filters, &view, &asked)? {
                let none = environment.CreateWebResourceResponse(None, 403, w!("Blocked"), w!(""))?;
                asked.SetResponse(&none)?;
            }
        }
        Ok(())
    }));
    // SAFETY: the view keeps what it is given.
    unsafe {
        view.AddWebResourceRequestedFilter(w!("*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?;
        view.add_WebResourceRequested(&answer, &mut 0)?;
    }
    done();
    Ok(())
}
