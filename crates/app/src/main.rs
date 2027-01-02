//! SCToolBox: localization and downloads for Star Citizen.
//! Everything else is a plugin.
//!
//! How the program is put together:
//!
//! * [`state::Main`] is the main window's state. Every page has a module with a
//!   state struct that is a field of `Main`, and
//!   `pub fn page(app: &Main, page: &mut Page) -> El`; [`shell`] lists them in
//!   `shell::view`. A page pushes its menus and dialogs to `page.layer` and
//!   changes `Main` in its handlers.
//! * Slow work runs on a thread of its own and comes back with
//!   `app.handle.update(|app, tx| ..)`; [`state::Main::run`] does both.
//! * Plugins' overlays are in a window of their own, with a second `Main`:
//!   `plugins::overlay`.
//! * [`demo`] fills everything from `demo/` for `--snap` and `--demo`; each
//!   scene is a function on `Main`.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod about;
mod demo;
mod downloads;
mod edition;
mod guide;
mod home;
mod input_method;
mod launcher;
mod localization;
mod log;
mod notify;
mod plugins;
mod settings;
mod shell;
mod shortcut;
mod state;
mod update;
mod web;
mod welcome;
mod wine;

use sctoolbox_ui::frame;
use state::Main;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

const ID: &str = "org.scbox.toolbox";

fn main() {
    // This program is its own helper with administrator rights.
    if let Some(code) = sctoolbox_elevate::helper_main() {
        std::process::exit(code);
    }
    // `--snap`, `--tree` and the like draw the windows without running
    // anything; `--demo` shows the same content in a real window.
    // `SCTOOLBOX_LIVE=1` runs the real program headless, for `--script`;
    // with `new` it also asks what a new player is asked.
    let live = std::env::var_os("SCTOOLBOX_LIVE").is_some();
    if rune::is_headless() && !live || std::env::args().any(|arg| arg == "--demo") {
        return demo::run();
    }
    if !rune::is_headless() && !rune::single_instance(&edition::instance(ID)) {
        return;
    }
    log::start();
    if let Err(error) = rune::set_app_icon(include_bytes!("../../../assets/app_logo.png").as_slice()) {
        tracing::warn!(error, "window icon not set");
    }
    let spec = rune::AppSpec { on_key: Some(Main::plugin_key), ..shell::spec() };
    let mut app = frame::dress(rune::App::new_with(spec, Main::default))
        .app_id(ID)
        // The nebula stays behind while the window is moved.
        .on_placement(|_, placement, _| {
            let (x, y) = placement.position;
            let points = |pixels: i32| (f64::from(pixels) / placement.scale) as f32;
            sctoolbox_ui::nebula::set_place([points(x), points(y)])
        })
        // For a plugin's page in the main window that listens to keys.
        .on_window_event(Main::plugin_event)
        .on_visibility(Main::plugin_visible)
        // Closing it ends the program.
        .on_close_request(|app, _| app.may_quit())
        .on_quit(|app, _| {
            // Gives the clipboard back what quick input borrowed.
            sctoolbox_quick_input::quit();
            app.stop_downloads();
        })
        // Headless pictures wait for what is still loading.
        .settle_ready(Duration::from_secs(30), |app| app.handle.is_some() && app.jobs.load(Relaxed) == 0);
    let handle = app.handle();
    let overlay = plugins::add_overlay(&mut app);
    handle.clone().update(move |app, _| app.start(handle, overlay));
    app.run();
}
