//! WebView2, which Windows 11 has and most of Windows 10.

use crate::Told;
use crate::blocked::BLOCKED;
use anyhow::Result;
use std::path::Path;
use tao::event_loop::EventLoopBuilder;
use tao::platform::windows::IconExtWindows;
use tao::window::{Icon, Window, WindowBuilder};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT,
};
use webview2_com::WebResourceRequestedEventHandler;
use windows::core::{BOOL, HSTRING, w};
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

pub fn block(view: &WebView, _: &Path) -> Result<()> {
    let (environment, view) = (view.environment(), view.webview());
    let answer = WebResourceRequestedEventHandler::create(Box::new(move |_, request| {
        let Some(request) = request else { return Ok(()) };
        let mut kind = COREWEBVIEW2_WEB_RESOURCE_CONTEXT::default();
        // SAFETY: `kind` is written to before the call returns, and everything
        // is used in the thread it belongs to, which calls this.
        unsafe {
            request.ResourceContext(&mut kind)?;
            // What a link leads to, the user wanted.
            if kind != COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT {
                let none = environment.CreateWebResourceResponse(None, 403, w!("Blocked"), w!(""))?;
                request.SetResponse(&none)?;
            }
        }
        Ok(())
    }));
    // SAFETY: the view keeps what it is given.
    unsafe {
        for (host, path) in BLOCKED {
            let below = if path.is_empty() { "/" } else { path };
            for what in [format!("*://{host}{below}*"), format!("*://*.{host}{below}*")] {
                view.AddWebResourceRequestedFilter(&HSTRING::from(what), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?;
            }
        }
        view.add_WebResourceRequested(&answer, &mut 0)?;
    }
    Ok(())
}
