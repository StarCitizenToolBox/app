//! The program's own settings.

use crate::state::{Main, Page};
use crate::{guide, localization, log, plugins, wine};
use rune::{El, FileDialogOptions, FileDialogResult, Icon, ScrollSpec, Tx, col, el, icon, row};
use rune_kit::{Callout, Switch};
use sctoolbox_core::settings::Settings;
use sctoolbox_ui::i18n::{self, t};
use sctoolbox_ui::icons;
use sctoolbox_ui::theme::{self, BODY, SMALL};
use sctoolbox_ui::widgets::{self, Action, Dialog, line, row_card, styled};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub fn page(app: &Main, page: &mut Page) -> El {
    let config = app.config.clone().unwrap_or_default();
    let system = [(String::new(), t::settings::follow_system().to_string())];
    let languages = i18n::locales().iter().map(|locale| (locale.id.to_string(), locale.name.clone()));
    // v3 wrote `zh_CN`.
    let locale = config.locale.as_deref().unwrap_or_default().replace('_', "-");
    let language = widgets::select(
        page.k,
        &mut page.layer,
        &app.menus,
        |app: &mut Main| &mut app.menus,
        "language",
        t::common::language(),
        &locale,
        system.into_iter().chain(languages),
        Some(0.0),
        |app: &mut Main, language, _| {
            let locale = (!language.is_empty()).then(|| language.to_string());
            app.change_config(|config| config.locale = locale);
        },
    );
    // The card does what its switch does.
    let switch = |key, glyph, label: &'static str, about: &'static str, on: bool, flip: fn(&mut Settings)| {
        let switch = Switch::new(on).hide_label().label(label);
        let switch = switch.on_toggle(move |app: &mut Main| app.change_config(flip)).build(page.k);
        pressed(setting(key, glyph, label, about, switch), label, move |app, _| app.change_config(flip))
    };
    let moving = switch(
        "background-row",
        &icons::PHOTO2,
        t::settings::moving_background(),
        t::settings::moving_background_about(),
        !config.still_background,
        |config| config.still_background = !config.still_background,
    );
    let dns = switch(
        "dns-row",
        &icons::FA_NETWORK_WIRED,
        t::settings::built_in_dns(),
        t::settings::built_in_dns_about(),
        config.internal_dns,
        |config| config.internal_dns = !config.internal_dns,
    );
    let xnnpack = switch(
        "xnnpack-row",
        &icons::PROCESSING,
        t::settings::xnnpack(),
        t::settings::xnnpack_about(),
        !config.input_method.without_xnnpack,
        |config| config.input_method.without_xnnpack ^= true,
    );
    // The demo shows all rows.
    let shortcut = (cfg!(windows) || app.handle.is_none()).then(|| {
        let (title, about) = (t::settings::shortcut(), t::settings::shortcut_about());
        pressed(setting("shortcut-row", &icons::LINK, title, about, el()), title, |app, tx| app.make_shortcut(tx))
    });
    let status = app.telemetry();
    let (title, flip) = (t::telemetry::setting(), |app: &mut Main| app.switch_telemetry());
    let telemetry = Switch::new(status.enabled).hide_label().label(title).on_toggle(flip).build(page.k);
    let about = plugins::telemetry_about(status);
    let telemetry = setting("telemetry-row", &icons::SPEED_HIGH, title, about, telemetry);
    let telemetry = pressed(telemetry, title, move |app, _| flip(app));
    let actions = status.enabled.then(|| {
        let (title, flip) = (t::telemetry::actions_setting(), |app: &mut Main| app.switch_actions());
        let switch = Switch::new(status.actions).hide_label().label(title).on_toggle(flip).build(page.k);
        let row = setting("actions-row", &icons::TOUCH_POINTER, title, t::telemetry::actions_setting_about(), switch);
        pressed(row, title, move |app, _| flip(app))
    });
    let on = app.developer();
    let (title, flip) = (t::plugins::developer(), |app: &mut Main| app.switch_developer());
    let open = on.then(|| {
        let open = |app: &mut Main, tx: &mut Tx| app.open_dev_folder(tx);
        Action::new("dev-folder", t::downloads::open_folder(), open).build(page.k)
    });
    let switch = Switch::new(on).hide_label().label(title).on_toggle(flip).build(page.k);
    let control = row().key("controls").center_y().gap(12.0).children(open).child(switch);
    let folder = app.dev_folder().filter(|_| on).map(|folder| folder.display().to_string());
    let about = folder.unwrap_or_else(|| t::plugins::developer_about().into());
    let developer = setting("developer-row", &icons::CODE, title, about, control);
    let developer = pressed(developer, title, move |app, _| flip(app));
    let megabytes = app.cache_size.map_or_else(|| "–".into(), |size| format!("{:.2}", size as f64 / 1_048_576.0));
    let (clear, about) = (t::settings::clear_cache(), t::settings::clear_cache_about(megabytes));
    let clear = pressed(setting("cache-row", &icons::DELETE, clear, about, el()), clear, |app, _| {
        app.asks_to_clear = true;
    });
    let log = t::settings::log();
    let log = pressed(setting("log-row", &icons::DOCUMENT_SET, log, t::settings::log_about(), el()), log, |_, tx| {
        let Some(path) = log::path() else { return };
        if let Err(error) = tx.reveal_path(&path) {
            tracing::warn!(?error, "log not shown");
        }
    });
    let forget = config.game_folder.is_some().then(|| {
        let forget = |app: &mut Main, _: &mut Tx| {
            app.change_config(|config| config.game_folder = None);
            app.scan();
        };
        Action::new("forget", t::settings::find_game(), forget).build(page.k)
    });
    let folder = match &config.game_folder {
        Some(folder) => folder.display().to_string(),
        None => t::settings::find_game_about().into(),
    };
    let control =
        row().key("buttons").gap(8.0).children(forget).children(config.game_folder.clone().map(|f| show(page, f)));
    let choose = setting("folder-row", &icons::GAME, t::settings::game_folder(), folder, control);
    let choose = pressed(choose, t::settings::choose_folder(), choose_game_folder);
    let forget = config.launcher_folder.is_some().then(|| {
        let forget = |app: &mut Main, _: &mut Tx| {
            app.change_config(|config| config.launcher_folder = None);
            app.scan();
        };
        Action::new("forget", t::settings::find_game(), forget).build(page.k)
    });
    let folder = match &config.launcher_folder {
        Some(folder) => folder.display().to_string(),
        None => t::settings::find_launcher_about().into(),
    };
    let control =
        row().key("buttons").gap(8.0).children(forget).children(config.launcher_folder.clone().map(|f| show(page, f)));
    let launcher = setting("launcher-row", &icons::FOLDER_OPEN, t::settings::launcher_folder(), folder, control);
    let launcher = pressed(launcher, t::guide::choose_launcher(), guide::choose_launcher);
    let failed = (app.config.is_none() && app.handle.is_some() && !app.scanning).then(|| {
        let title = t::settings::unreadable();
        el().key("failed").w_full().child(Callout::danger().title(title).build(page.k))
    });
    let wine = cfg!(not(windows)).then(|| wine::rows(app, page.k, &config.wine));
    let title = |key: &str, title| line(title, theme::style(24.0, 34.0), theme::ink()).key(key.to_owned());
    let (about, name) = (t::settings::language_about(), t::common::language());
    col()
        .scroll(ScrollSpec::default())
        .px(16.0)
        .pt(28.0)
        .pb(28.0)
        .gap(12.0)
        .child(title("general", t::settings::general()))
        .children(failed)
        .child(setting("language-row", &icons::FA_LANGUAGE, name, about, language.mr(12.0)))
        .child(moving)
        .children(shortcut)
        .child(dns)
        .child(xnnpack)
        .child(clear)
        .child(log)
        .child(title("game", t::settings::game()).mt(12.0))
        .child(choose)
        .child(launcher)
        .children(wine.into_iter().flatten())
        .child(title("plugins", t::nav::plugins()).mt(12.0))
        .child(telemetry)
        .children(actions)
        .child(developer)
}

fn show(page: &Page, folder: PathBuf) -> El {
    let open = move |app: &mut Main, tx: &mut Tx| app.show_folder(&folder, tx);
    Action::new("show", t::downloads::open_folder(), open).build(page.k)
}

/// The card is a button, which its chevron shows.
pub fn pressed(card: El, label: &'static str, press: impl Fn(&mut Main, &mut Tx) + 'static) -> El {
    let chevron = icon(&icons::CHEVRON_RIGHT, 16.0).mirror_in_rtl().color(theme::ink());
    widgets::press_card(card, label, press).child(chevron.key("chevron"))
}

pub fn dialog(app: &Main, page: &mut Page) {
    if !app.asks_to_clear {
        return;
    }
    let close = |app: &mut Main| app.asks_to_clear = false;
    let clear = Action::new("clear", t::common::ok(), |app: &mut Main, _| {
        app.asks_to_clear = false;
        app.clear_cache();
    });
    let cancel = Action::new("cancel", t::common::cancel(), move |app: &mut Main, _| close(app));
    let dialog = Dialog::new("clear-cache", t::settings::clear_cache_ask(), 420.0)
        .child(styled(t::settings::clear_cache_ask_about(), BODY, theme::ink()).key("about"))
        .action(clear.primary().build(page.k))
        .action(cancel.build(page.k));
    page.layer.push(dialog.build(page.window, close));
}

impl Main {
    pub fn measure_cache(&self) {
        self.run(|| localization::cache().map(|cache| size(&cache)), |app, size, _| app.cache_size = size.ok());
    }

    fn clear_cache(&mut self) {
        let clear = || match fs::remove_dir_all(localization::cache()?) {
            Err(error) if error.kind() != ErrorKind::NotFound => Err(anyhow::Error::from(error)),
            _ => Ok(()),
        };
        self.run(clear, |app, cleared, _| {
            if let Err(error) = cleared {
                tracing::error!("cache not cleared: {error:#}");
                app.notice = Some(format!("{error:#}"));
            }
            app.measure_cache();
        });
    }
}

/// Of everything in a folder; what can't be read counts nothing.
fn size(folder: &Path) -> u64 {
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    let size_of = |entry: fs::DirEntry| match entry.file_type() {
        Ok(kind) if kind.is_dir() => size(&entry.path()),
        _ => entry.metadata().map_or(0, |data| data.len()),
    };
    entries.map(size_of).sum()
}

pub fn choose_game_folder(_: &mut Main, tx: &mut Tx) {
    let options = FileDialogOptions::default();
    tx.open_folder(options, |app: &mut Main, answer: FileDialogResult, _: &mut Tx| {
        let Ok(Some(folder)) = answer else { return };
        app.change_config(|config| config.game_folder = Some(folder));
        app.scan();
    });
}

/// One card: what it is, what it does, and the control.
pub fn setting(
    key: &'static str,
    glyph: &'static Icon,
    title: impl Into<String>,
    about: impl Into<String>,
    control: El,
) -> El {
    let text = col()
        .key("text")
        .grow(1.0)
        .min_w(0.0)
        .gap(3.0)
        .child(styled(title, BODY, theme::ink()).key("title"))
        .child(styled(about, SMALL, theme::muted()).key("about"));
    row_card(key)
        .w_full()
        .min_h(79.0)
        .px(12.0)
        .py(12.0)
        .gap(12.0)
        .radius(theme::RADIUS)
        .border(1.0, theme::white(0.06))
        .child(icon(glyph, 20.0).color(theme::ink()).mr(6.0))
        .child(text)
        .child(control)
}
