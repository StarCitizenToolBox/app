//! Made-up content from `demo/`, the same the v3 baseline pictures in
//! `docs/v4/baseline` show: `--snap page.png --scene home` draws a page,
//! `--demo` opens a window with it. Nothing touches the disk or the network.

use crate::about::About;
use crate::downloads::demo as downloads;
use crate::guide::demo as guide;
use crate::home::{Open, Shot};
use crate::input_method::demo as input_method;
use crate::launcher::demo as launcher;
use crate::localization::demo as localization;
use crate::plugins::demo as plugins;
use crate::state::{Main, Tab};
use crate::wine::demo as wine;
use crate::{shell, state};
use sctoolbox_core::api::Usage;
use sctoolbox_ui::frame;
use sctoolbox_ui::widgets::decode_png;
use serde::Deserialize;

type Scene = (&'static str, fn(&mut Main));

const SCENES: &[Scene] = &[
    ("home", |app| app.tab = Tab::Home),
    ("donate", |app| {
        app.tab = Tab::About;
        app.about.donating = true;
    }),
    ("clear-cache", |app| {
        app.tab = Tab::Settings;
        app.asks_to_clear = true;
    }),
    ("article", |app| app.home.open = app.home.videos.first().cloned().map(Open::Article)),
    ("document", |app| {
        let text = "# 更新说明\n\n- 新增：**键位绑定**\n- 修复：`user.cfg` 的编码\n\n详见[发布页](https://example.org/release)。";
        let blocks = sctoolbox_core::news::markdown(text);
        app.home.open = Some(Open::Document("汉化盒子公告".into(), "https://example.org/".into(), Some(Ok(blocks))));
    }),
    ("festivals", |app| app.home.open = Some(Open::Festivals)),
    ("plugins", |app| app.tab = Tab::Plugins),
    ("settings", |app| app.tab = Tab::Settings),
    ("settings-wine", |app| {
        app.tab = Tab::Settings;
        wine::found(app);
    }),
    ("settings-launch-command", |app| {
        app.tab = Tab::Settings;
        wine::command(app);
    }),
    ("about", |app| app.tab = Tab::About),
    ("update", |app| crate::update::demo(app, false)),
    ("web-notice", crate::web::demo_notice),
    ("web-failed", crate::web::demo_failed),
    ("update-loading", crate::update::demo_loading),
    ("update-required", |app| crate::update::demo(app, true)),
    ("welcome-free", |app| crate::welcome::demo(app, false)),
    ("welcome-terms", |app| crate::welcome::demo(app, true)),
    ("localization", localization::open),
    ("localization-installing", localization::installing),
    ("localization-failed", localization::failed),
    ("localization-options", localization::options),
    ("localization-file", localization::custom_file),
    ("localization-vehicles", localization::vehicles),
    ("localization-classes", localization::classes),
    ("localization-class-texts", localization::class_texts),
    ("localization-override", localization::override_question),
    ("launcher", launcher::open),
    ("launcher-patched", launcher::patched),
    ("launcher-extras", launcher::extras),
    ("launcher-notice", launcher::notice),
    ("launcher-loading", launcher::loading),
    ("launcher-unsupported", launcher::unsupported),
    ("launcher-failed", launcher::failed),
    ("launcher-no-game", launcher::no_game),
    ("launcher-not-found", launcher::not_found),
    ("launcher-russian", |app| {
        launcher::extras(app);
        speak(app, "ru");
    }),
    ("input-method", input_method::text),
    ("input-method-empty", input_method::empty),
    ("input-method-looking", input_method::looking),
    ("input-method-missing", input_method::missing),
    ("input-method-hotkey", input_method::hotkey_refused),
    ("input-method-translated", input_method::translated),
    ("input-method-translating", input_method::translating),
    ("input-method-model", input_method::model),
    ("input-method-model-broken", input_method::model_broken),
    ("quick-input", input_method::quick),
    ("quick-input-question", input_method::quick_question),
    ("quick-input-settings", input_method::quick_settings),
    ("quick-input-capture", input_method::quick_capture),
    ("input-method-english", |app| {
        input_method::text(app);
        speak(app, "en");
    }),
    ("guide", guide::found),
    ("guide-nothing", guide::nothing),
    ("guide-plugins", guide::plugins),
    ("guide-plugins-fetching", |app| {
        guide::plugins(app);
        plugins::fetching_several(app);
    }),
    ("guide-plugins-ask", |app| {
        guide::plugins(app);
        plugins::ask_several(app);
    }),
    ("guide-plugins-ask-russian", |app| {
        speak(app, "ru");
        guide::plugins(app);
        plugins::ask_several(app);
    }),
    ("guide-plugins-russian", |app| {
        speak(app, "ru");
        guide::plugins(app);
    }),
    ("guide-english", |app| {
        guide::found(app);
        speak(app, "en");
    }),
    ("guide-no-launcher", guide::no_launcher),
    ("guide-no-game", guide::no_game),
    ("downloads", downloads::list),
    ("downloads-empty", downloads::empty),
    ("downloads-p4k", downloads::p4k),
    // With the longest labels.
    ("downloads-russian", |app| {
        speak(app, "ru");
        downloads::list(app);
    }),
    ("downloads-speed", downloads::speed),
    ("downloads-cancel", downloads::cancel),
    ("downloads-overwrite", downloads::overwrite),
    ("downloads-menu", downloads::menu),
    ("downloads-failed", downloads::failed),
    ("plugins-installed", plugins::list),
    ("plugins-catalogue", plugins::catalogue),
    ("plugins-fetching", |app| {
        plugins::catalogue(app);
        plugins::fetching(app);
    }),
    ("plugins-fetching-russian", |app| {
        speak(app, "ru");
        plugins::catalogue(app);
        plugins::fetching(app);
    }),
    ("plugins-offline", plugins::offline),
    ("plugins-install", plugins::install),
    ("plugins-install-closed", plugins::install_closed),
    ("plugins-install-closed-russian", |app| {
        speak(app, "ru");
        plugins::install_closed(app);
    }),
    ("plugins-catalogue-russian", |app| {
        speak(app, "ru");
        plugins::catalogue(app);
    }),
    ("plugins-settings-closed", plugins::settings_closed),
    ("plugins-settings", plugins::settings),
    ("plugins-pinned", plugins::pinned),
    ("plugins-home", plugins::home),
    ("plugins-off", plugins::off),
    ("plugins-home-off", plugins::home_off),
    ("plugins-missing", plugins::ask_missing),
    ("plugins-menu", plugins::card_menu),
    ("plugins-ask-pin", plugins::ask_pin),
    ("plugins-ask-telemetry", plugins::ask_telemetry),
    ("plugins-ask-phone-actions", plugins::ask_phone_actions),
    ("plugins-server", plugins::serving),
    ("plugins-server-start", plugins::ask_server),
    ("plugins-server-settings", plugins::server_settings),
    ("plugin-beside", plugins::beside),
    ("plugin-window", plugins::in_window),
    ("plugin-dialog", plugins::in_dialog),
    ("plugin-full", plugins::in_full),
    ("plugin-unsaved", |app| {
        plugins::in_full(app);
        plugins::unsaved(app);
    }),
    ("plugin-folder", plugins::folder_page),
    ("empty", |app| *app = Main::default()),
    ("english", |app| speak(app, "en")),
    ("japanese", |app| speak(app, "ja")),
    ("russian", |app| speak(app, "ru")),
    ("traditional", |app| speak(app, "zh-TW")),
];

fn speak(app: &mut Main, locale: &str) {
    app.config.get_or_insert_default().locale = Some(locale.into());
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Installs {
    installed_path: String,
    install_paths: Vec<String>,
}

fn fill() -> Main {
    let home = include_str!("../../../demo/home.json");
    let installs: Installs = serde_json::from_str(home).expect("demo/home.json names installations");
    let mut home: crate::home::Home = serde_json::from_str(home).expect("demo/home.json is a home page");
    let covers = [
        include_bytes!("../../../assets/countdown/citizencon.png") as &[u8],
        include_bytes!("../../../assets/countdown/iae.png"),
    ];
    for (video, cover) in home.videos.iter().zip(covers) {
        home.pictures.extend(video.cover().map(|url| (url, decode_png(cover).map_or(Shot::Missing, Shot::Here))));
    }
    let usage =
        [("launch", 1_824_516), ("gameLaunch", 402_377), ("firstLaunch", 318_042), ("install_localization", 976_230)];
    let mut about = About::default();
    about.usage = usage.map(|(kind, count)| Usage { kind: kind.into(), count }).into();
    Main {
        about,
        cache_size: Some(13_004_800),
        home,
        install: installs.installed_path,
        installs: installs.install_paths,
        ..state::Main::default()
    }
}

pub fn run() {
    let mut spec = shell::spec();
    spec.scenes = SCENES;
    spec.view = plugins::view;
    frame::dress(rune::App::new_with(spec, fill)).run();
}
