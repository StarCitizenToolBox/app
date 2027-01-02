//! WebKitGTK, in a window of GTK.

use crate::Told;
use crate::filters::{VERSION, for_webkit};
use anyhow::{Context, Result};
use gtk::gio::ffi::{GAsyncResult, GCancellable};
use gtk::glib::translate::{ToGlibPtr, from_glib_full};
use gtk::glib::{Bytes, Error};
use gtk::prelude::GtkSettingsExt;
use gtk::{gdk_pixbuf, glib};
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

/// Kept for the next time: WebKit needs seconds and half a gigabyte for it.
const FOLDER: &str = "filters";

struct Blocking {
    manager: UserContentManager,
    done: Box<dyn FnOnce()>,
}

/// `done` is called once it works or is known not to.
pub fn block(view: &WebView, data: &Path, done: Box<dyn FnOnce()>) -> Result<()> {
    let manager = view.webview().user_content_manager().context("no content manager")?;
    let (folder, name) = (data.join(FOLDER).join(VERSION), CString::new(VERSION)?);
    if !folder.is_dir() {
        // Those of an older version.
        let _ = std::fs::remove_dir_all(data.join(FOLDER));
    }
    let folder = CString::new(folder.to_str().context("a folder's name")?)?;
    let blocking = Box::into_raw(Box::new(Blocking { manager, done })).cast::<c_void>();
    // SAFETY: WebKit copies the names and keeps the store while it works.
    // `loaded` runs once, in this thread, and takes `blocking` back.
    unsafe {
        let store = ffi::webkit_user_content_filter_store_new(folder.as_ptr());
        let none = null_mut::<GCancellable>();
        ffi::webkit_user_content_filter_store_load(store, name.as_ptr(), none, Some(loaded), blocking);
        glib::gobject_ffi::g_object_unref(store.cast());
    }
    Ok(())
}

/// SAFETY: only for [`block`], which says what it is called with.
unsafe extern "C" fn loaded(store: *mut glib::gobject_ffi::GObject, result: *mut GAsyncResult, data: *mut c_void) {
    // SAFETY: as above. What fails here isn't there yet.
    unsafe {
        let mut error = null_mut();
        let filter = ffi::webkit_user_content_filter_store_load_finish(store.cast(), result, &mut error);
        if !filter.is_null() {
            return finish(filter, data);
        }
        glib::ffi::g_error_free(error);
        let list = match for_webkit() {
            Ok(list) => Bytes::from_owned(list),
            Err(error) => {
                eprintln!("advertisers are not blocked: {error:#}");
                return finish(null_mut(), data);
            }
        };
        let list: *mut glib::ffi::GBytes = list.to_glib_none().0;
        let Ok(name) = CString::new(VERSION) else { return finish(null_mut(), data) };
        let none = null_mut::<GCancellable>();
        ffi::webkit_user_content_filter_store_save(store.cast(), name.as_ptr(), list, none, Some(saved), data);
    }
}

/// SAFETY: as of [`loaded`].
unsafe extern "C" fn saved(store: *mut glib::gobject_ffi::GObject, result: *mut GAsyncResult, data: *mut c_void) {
    // SAFETY: as above.
    unsafe {
        let mut error = null_mut();
        let filter = ffi::webkit_user_content_filter_store_save_finish(store.cast(), result, &mut error);
        if filter.is_null() {
            let error: Error = from_glib_full(error);
            eprintln!("advertisers are not blocked: {error}");
        }
        finish(filter, data);
    }
}

/// SAFETY: `data` is from [`block`] and not used again; `filter` is null or
/// ours to give back.
unsafe fn finish(filter: *mut ffi::WebKitUserContentFilter, data: *mut c_void) {
    // SAFETY: as above; the manager keeps the filter for itself.
    let Blocking { manager, done } = unsafe {
        let blocking = *Box::from_raw(data.cast::<Blocking>());
        if !filter.is_null() {
            let manager: *mut ffi::WebKitUserContentManager = blocking.manager.to_glib_none().0;
            ffi::webkit_user_content_manager_add_filter(manager, filter);
            ffi::webkit_user_content_filter_unref(filter);
        }
        blocking
    };
    drop(manager);
    done();
}
