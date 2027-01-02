//! WebView2, which Windows 11 has and most of Windows 10.

use crate::Told;
use crate::filters::Filters;
use anyhow::Result;
use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use tao::event_loop::EventLoopBuilder;
use tao::platform::windows::IconExtWindows;
use tao::window::{Icon, Window, WindowBuilder};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{NavigationStartingEventHandler, WebResourceRequestedEventHandler, take_pwstr};
use windows::core::{BOOL, Interface, PWSTR, w};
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

/// As the lists name it; `None` for what a window or a frame leads to.
fn kind_of(kind: COREWEBVIEW2_WEB_RESOURCE_CONTEXT) -> Option<&'static str> {
    Some(match kind {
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

fn text(read: impl FnOnce(*mut PWSTR) -> windows::core::Result<()>) -> windows::core::Result<String> {
    let mut text = PWSTR::null();
    read(&mut text).map(|()| take_pwstr(text))
}

fn without_fragment(url: &str) -> &str {
    url.split('#').next().unwrap_or(url)
}

/// `done` is called once it works.
pub fn block(view: &WebView, _: &Path, done: Box<dyn FnOnce()>) -> Result<()> {
    let filters = Rc::new(Filters::new()?);
    let (environment, view) = (view.environment(), view.webview());
    let of_frames = filters.clone();
    // Frames that were cancelled: WebView2 asks for them all the same.
    let refused = Rc::new(RefCell::new(Vec::new()));
    let refuse = refused.clone();
    // SAFETY (both): called in the thread of the view; all of them write to
    // what they get before they return, and the texts are ours to free.
    let answer = WebResourceRequestedEventHandler::create(Box::new(move |view, asked| {
        let (Some(view), Some(asked)) = (view, asked) else { return Ok(()) };
        unsafe {
            let mut kind = COREWEBVIEW2_WEB_RESOURCE_CONTEXT::default();
            asked.ResourceContext(&mut kind)?;
            let request = asked.Request()?;
            let url = text(|url| request.Uri(url))?;
            let block = match kind_of(kind) {
                None => {
                    let mut refused = refused.borrow_mut();
                    let it = refused.iter().position(|it| it == without_fragment(&url));
                    it.map(|it| refused.swap_remove(it)).is_some()
                }
                Some(kind) => {
                    filters.block(&url, &text(|page| view.Source(page))?, kind, &text(|method| request.Method(method))?)
                }
            };
            if block {
                let none = environment.CreateWebResourceResponse(None, 403, w!("Blocked"), w!(""))?;
                asked.SetResponse(&none)?;
            }
        }
        Ok(())
    }));
    let leads = NavigationStartingEventHandler::create(Box::new(move |view, asked| {
        let (Some(view), Some(asked)) = (view, asked) else { return Ok(()) };
        unsafe {
            let url = text(|url| asked.Uri(url))?;
            if of_frames.block(&url, &text(|page| view.Source(page))?, "subdocument", "GET") {
                refuse.borrow_mut().push(without_fragment(&url).to_owned());
                asked.SetCancel(true)?;
            }
        }
        Ok(())
    }));
    // SAFETY: the view keeps what it is given.
    unsafe {
        let all = COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL;
        match view.cast::<ICoreWebView2_22>() {
            Ok(view) => view.AddWebResourceRequestedFilterWithRequestSourceKinds(
                w!("*"),
                all,
                COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
            )?,
            // Before 2024. Doesn't tell of what frames of other sites load.
            Err(_) => view.AddWebResourceRequestedFilter(w!("*"), all)?,
        }
        view.add_WebResourceRequested(&answer, &mut 0)?;
        view.add_FrameNavigationStarting(&leads, &mut 0)?;
    }
    done();
    Ok(())
}
