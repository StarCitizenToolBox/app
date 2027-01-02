//! WebKitGTK, in a window of GTK.

use crate::Told;
use crate::blocked::BLOCKED;
use anyhow::{Context, Result};
use gtk::gio::ffi::{GAsyncResult, GCancellable};
use gtk::glib::translate::{IntoGlibPtr, ToGlibPtr, from_glib_full};
use gtk::glib::{Bytes, Error};
use gtk::prelude::GtkSettingsExt;
use gtk::{gdk_pixbuf, glib};
use serde_json::{Value, json};
use std::ffi::{CString, c_void};
use std::io::Cursor;
use std::path::Path;
use std::ptr::null_mut;
use tao::event_loop::EventLoopBuilder;
use tao::platform::unix::WindowExtUnix;
use tao::window::{Window, WindowBuilder};
use webkit2gtk::{UserContentManager, WebViewExt};
use webkit2gtk_sys as ffi;
use wry::{WebView, WebViewBuilder, WebViewBuilderExtUnix, WebViewExtUnix};

/// A dot per inch is 1024.
const USUAL_DPI: i32 = 96 * 1024;
/// Goes up when [`BLOCKED`] changes: WebKit keeps what it compiled.
const LIST: &str = "blocked-1";

pub fn prepare(_: &mut EventLoopBuilder<Told>) {
    // By it a desktop finds the program's name and icon.
    glib::set_prgname(Some("org.scbox.toolbox"));
}

/// After GTK is.
pub fn started() {
    // Without a desktop's settings it is -1, and so would be the size of pages.
    if let Some(settings) = gtk::Settings::default()
        && settings.gtk_xft_dpi() <= 0
    {
        settings.set_gtk_xft_dpi(USUAL_DPI);
    }
}

pub fn dress(window: WindowBuilder) -> WindowBuilder {
    window
}

pub fn build(builder: WebViewBuilder<'_>, window: &Window) -> Result<WebView> {
    use gtk::prelude::GtkWindowExt;
    let icon = include_bytes!("../../../assets/app_logo.png");
    window.gtk_window().set_icon(Some(&gdk_pixbuf::Pixbuf::from_read(Cursor::new(icon))?));
    Ok(builder.build_gtk(window.default_vbox().context("a window without content")?)?)
}

/// Whether there is a page before and one after this.
pub fn ways(view: &WebView) -> (bool, bool) {
    let view = view.webview();
    (view.can_go_back(), view.can_go_forward())
}

/// In the language of WebKit's content blockers.
fn list() -> Value {
    BLOCKED
        .iter()
        .map(|(host, path)| {
            let (host, path) = (host.replace('.', r"\."), path.replace('.', r"\."));
            let end = if path.is_empty() { "[:/]".into() } else { path };
            let what = format!(r"^https?://([^/:]*\.)?{host}{end}");
            json!({
                "trigger": { "url-filter": what, "load-type": ["third-party"] },
                "action": { "type": "block" },
            })
        })
        .collect()
}

pub fn block(view: &WebView, data: &Path) -> Result<()> {
    let manager = view.webview().user_content_manager().context("no content manager")?;
    let folder = CString::new(data.join("blocked").to_str().context("a folder's name")?)?;
    let name = CString::new(LIST)?;
    let list = Bytes::from_owned(list().to_string().into_bytes());
    // SAFETY: WebKit copies the names and keeps the list and the store while it
    // works. `done` runs once, in this thread, and takes the manager back.
    unsafe {
        let store = ffi::webkit_user_content_filter_store_new(folder.as_ptr());
        let none = null_mut::<GCancellable>();
        let manager = Box::into_raw(Box::new(manager)).cast::<c_void>();
        let list: *mut glib::ffi::GBytes = list.to_glib_none().0;
        ffi::webkit_user_content_filter_store_save(store, name.as_ptr(), list, none, Some(done), manager);
        glib::gobject_ffi::g_object_unref(store.cast());
    }
    Ok(())
}

/// SAFETY: only for [`block`], which says what it is called with.
unsafe extern "C" fn done(store: *mut glib::gobject_ffi::GObject, result: *mut GAsyncResult, manager: *mut c_void) {
    // SAFETY: as above; the filter is ours to give back once the manager has it.
    unsafe {
        let manager = Box::from_raw(manager.cast::<UserContentManager>());
        let mut error = null_mut();
        let filter = ffi::webkit_user_content_filter_store_save_finish(store.cast(), result, &mut error);
        if filter.is_null() {
            let error: Error = from_glib_full(error);
            return eprintln!("advertisers are not blocked: {error}");
        }
        let manager: *mut ffi::WebKitUserContentManager = (*manager).into_glib_ptr();
        ffi::webkit_user_content_manager_add_filter(manager, filter);
        ffi::webkit_user_content_filter_unref(filter);
        glib::gobject_ffi::g_object_unref(manager.cast());
    }
}
