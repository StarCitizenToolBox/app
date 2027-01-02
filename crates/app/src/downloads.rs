//! The downloads page, and the engine behind it.
//!
//! The engine starts when something needs it: [`Main::resume_downloads`] after
//! the settings are read, if there are tasks to go on with, or the first
//! [`Main::with_downloader`].

pub mod demo;
mod p4k;

use crate::edition;
use crate::state::{Main, Page};
use rune::{El, LocalTime, ScrollSpec, TextEdit, Tx, col, el, icon, row};
use rune_kit::{Button, ControlSize, Menu, MenuItem, MenuState, Placement, TextInput};
use sctoolbox_core::files::size;
use sctoolbox_core::launcher;
use sctoolbox_core::settings::{self, parse_limit};
use sctoolbox_core::usage::Outcome;
use sctoolbox_download::{self as download, Downloader, Error, Limits, Options, Stats, Status, Task};
use sctoolbox_elevate::{Elevator, Operation, Run};
use sctoolbox_ui::i18n::t;
use sctoolbox_ui::icons;
use sctoolbox_ui::theme::{self, BODY};
use sctoolbox_ui::widgets::{self, Action, Dialog, body, line, note, row_card, styled};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

/// How often the list is read while the engine runs.
const LOOK: Duration = Duration::from_millis(500);

#[derive(Default)]
pub struct Downloads {
    /// Set by the first worker that needs it.
    engine: Engine,
    /// The list as last read.
    tasks: Vec<Task>,
    started: bool,
    menus: HashMap<u64, MenuState>,
    dialog: Option<Ask>,
    limits: LimitTexts,
    /// The game's archive, until it is counted how its download ended.
    counted: Option<u64>,
}

/// What is typed in the speed dialog.
#[derive(Default)]
struct LimitTexts {
    upload: TextEdit,
    download: TextEdit,
}

type Engine = Arc<Mutex<Option<Arc<Downloader>>>>;

/// The dialog that is open.
enum Ask {
    /// With the texts in [`Downloads::limits`].
    Speed,
    Cancel(u64),
    CancelAll,
    /// Going on would replace what another program wrote.
    Overwrite(u64),
    /// The game's archive from the wiki, and which version it has.
    P4k(Option<String>),
}

impl Downloads {
    /// How many are being worked on, for the badge in the title bar.
    pub fn running(&self) -> usize {
        let stats = Stats::of(&self.tasks);
        stats.num_active + stats.num_waiting
    }

    /// Whether an unfinished download writes a file of this name.
    pub fn is_downloading(&self, name: &str) -> bool {
        self.tasks.iter().any(|task| task.status != Status::Finished && task.name == name)
    }
}

impl Main {
    /// Goes on with the downloads of the last run, the v3 app's included. Once,
    /// after the settings were read.
    pub fn resume_downloads(&mut self) {
        let waiting = || state_folder().is_some_and(|state| download::is_waiting(&state, v3_folder().as_deref()));
        self.run(waiting, |app, waiting, _| {
            if waiting {
                app.with_downloader(
                    |downloader| Ok((downloader.held(), downloader.changed())),
                    |app, stopped, _| match stopped {
                        Ok((true, _)) => app.notice = Some(t::launcher::running().into()),
                        Ok((_, true)) => app.notice = Some(t::downloads::changed_paused().into()),
                        other => app.tell(other.map(drop)),
                    },
                );
            }
        });
    }

    /// Does `work` with the engine on a thread of its own, starting it if need
    /// be, then `done` with the result here.
    pub fn with_downloader<T: Send + 'static>(
        &mut self,
        work: impl FnOnce(&Downloader) -> download::Result<T> + Send + 'static,
        done: impl FnOnce(&mut Main, download::Result<T>, &mut Tx) + Send + 'static,
    ) {
        let (engine, limits) = (self.downloads.engine.clone(), self.limits());
        let Some(handle) = self.handle.clone() else { return };
        let work = move || {
            let (downloader, new) = started(&engine, limits)?;
            if new {
                let watched = Arc::downgrade(&downloader);
                std::thread::spawn(move || {
                    let mut last = None;
                    while let Some(downloader) = watched.upgrade() {
                        let tasks = downloader.tasks();
                        drop(downloader);
                        if last.as_ref() != Some(&tasks) {
                            last = Some(tasks.clone());
                            handle.update(move |app, _| app.show_tasks(tasks));
                        }
                        std::thread::sleep(LOOK);
                    }
                });
            }
            let result = work(&downloader)?;
            Ok((result, downloader.tasks()))
        };
        self.run(work, |app, result: download::Result<(T, Vec<Task>)>, tx| {
            let result = result.map(|(result, tasks)| {
                app.show_tasks(tasks);
                result
            });
            done(app, result, tx);
        });
    }

    /// Saves where every download is. For the end of the program: it takes a
    /// second or two.
    pub fn stop_downloads(&mut self) {
        let engine = self.downloads.engine.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(engine) = engine {
            engine.stop();
        }
    }

    fn show_tasks(&mut self, tasks: Vec<Task>) {
        self.downloads.menus.retain(|id, _| tasks.iter().any(|task| task.id == *id));
        if let Some(id) = self.downloads.counted {
            let ended = match tasks.iter().find(|task| task.id == id).map(|task| &task.status) {
                Some(Status::Finished) => Some(Outcome::Success),
                Some(Status::Error) => Some(Outcome::Failure("download_error")),
                Some(_) => None,
                None => Some(Outcome::Cancelled),
            };
            if let Some(ended) = ended {
                self.usage.count("p4k_download", ended, None);
                self.downloads.counted = None;
            }
        }
        self.downloads.tasks = tasks;
        self.downloads.started = true;
    }

    fn limits(&self) -> Limits {
        let Some(config) = &self.config else { return Limits::default() };
        let limit = |bytes: u64| (bytes > 0).then_some(bytes);
        Limits { upload: limit(config.downloads.upload_limit), download: limit(config.downloads.download_limit) }
    }

    /// Something to do with the list that has no answer but an error.
    fn order(&mut self, work: impl FnOnce(&Downloader) -> download::Result<()> + Send + 'static) {
        self.notice = None;
        self.with_downloader(work, |app, result, _| app.tell(result));
    }

    /// [`Main::order`] for going on with tasks. The game's archive waits until
    /// the RSI Launcher is closed: both would write it.
    fn go_on(
        &mut self,
        which: impl Fn(&Task) -> bool,
        work: impl FnOnce(&Downloader) -> download::Result<()> + Send + 'static,
    ) {
        self.notice = None;
        let game = self.downloads.tasks.iter().any(|task| which(task) && is_game_file(&task.name));
        let work = move |downloader: &Downloader| unless(|| game && launcher::is_running(), || work(downloader));
        self.with_downloader(work, |app, result, _| match result {
            Ok(false) => app.notice = Some(t::launcher::running().into()),
            Err(Error::Changed(id)) => app.downloads.dialog = Some(Ask::Overwrite(id)),
            other => app.tell(other.map(drop)),
        });
    }

    fn overwrite(&mut self, id: u64) {
        self.downloads.dialog = None;
        self.go_on(
            |task| task.id == id,
            move |downloader| with_access(&Elevator::default(), || downloader.overwrite(id)),
        );
    }

    fn tell(&mut self, result: download::Result<()>) {
        if let Err(error) = result {
            tracing::error!("download: {error:#}");
            self.notice = Some(explain(&error));
        }
    }

    fn open_speed(&mut self) {
        let config = self.config.as_ref().map(|config| config.downloads.clone()).unwrap_or_default();
        let field = |bytes| TextEdit::new(limit_text(bytes));
        self.downloads.limits =
            LimitTexts { upload: field(config.upload_limit), download: field(config.download_limit) };
        self.downloads.dialog = Some(Ask::Speed);
    }

    fn save_speed(&mut self) {
        self.downloads.dialog = None;
        let typed = std::mem::take(&mut self.downloads.limits);
        self.change_config(|config| {
            config.downloads.upload_limit = parse_limit(&typed.upload.text);
            config.downloads.download_limit = parse_limit(&typed.download.text);
        });
        // Otherwise it starts with them.
        if self.downloads.started {
            let limits = self.limits();
            self.order(move |downloader| {
                downloader.set_limits(limits);
                Ok(())
            });
        }
    }

    fn cancel_downloads(&mut self, which: impl Fn(&Task) -> bool) {
        self.downloads.dialog = None;
        let ids: Vec<u64> = self.downloads.tasks.iter().filter(|task| which(task)).map(|task| task.id).collect();
        // What came stays on disk, as the question says.
        self.order(move |downloader| ids.into_iter().try_for_each(|id| downloader.remove(id, false)));
    }
}

/// Does `work`, such as going on with a download. Where that is denied the
/// game's folder, the folder is opened as administrator, which asks the player,
/// and it is tried once more.
fn with_access<T>(elevator: &impl Run, work: impl Fn() -> download::Result<T>) -> download::Result<T> {
    let error = match work() {
        Err(error) => error,
        done => return done,
    };
    let game = match &error {
        Error::AccessDenied(path) => installation(path),
        _ => None,
    };
    let Some(game) = game else { return Err(error) };
    match elevator.run(&[Operation::GrantGameAccess { game }]) {
        Ok(_) => work(),
        Err(failed) => {
            tracing::warn!("no access to the game's folder: {failed}");
            Err(error)
        }
    }
}

/// Does `work` unless something is in its way; whether it did.
fn unless(blocked: impl FnOnce() -> bool, work: impl FnOnce() -> download::Result<()>) -> download::Result<bool> {
    if blocked() { Ok(false) } else { work().map(|()| true) }
}

fn is_game_file(name: &str) -> bool {
    name.eq_ignore_ascii_case(p4k::NAME)
}

/// The installation `path` is in, as [`Operation::GrantGameAccess`] wants it:
/// nobody should be asked for what is refused afterwards.
fn installation(path: &Path) -> Option<PathBuf> {
    let found = path.ancestors().find(|folder| {
        let library = folder.parent().and_then(Path::file_name);
        library.is_some_and(|name| name.eq_ignore_ascii_case("StarCitizen"))
    })?;
    let complete = ["Data.p4k", "Bin64/StarCitizen.exe"].iter().all(|file| found.join(file).is_file());
    complete.then(|| found.to_owned())
}

/// An error in the player's words.
pub fn explain(error: &Error) -> String {
    match error {
        Error::AccessDenied(path) => {
            let path = path.display().to_string();
            t::downloads::no_permission(&path)
        }
        Error::NotWritable(path, error) => {
            let (path, error) = (path.display().to_string(), error.to_string());
            t::downloads::write_failed(&path, &error)
        }
        other => t::downloads::failed_because(format!("{other:#}")),
    }
}

/// The engine, and whether it was started by this call.
fn started(engine: &Engine, limits: Limits) -> download::Result<(Arc<Downloader>, bool)> {
    let mut engine = engine.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(running) = &*engine {
        return Ok((running.clone(), false));
    }
    let state = state_folder().ok_or_else(|| anyhow::anyhow!("no folder for this user's data"))?;
    let folder = default_folder().unwrap_or_else(|| state.join("files"));
    // Both would write the archive.
    let hold = launcher::is_running().then_some(is_game_file as fn(&str) -> bool);
    let user_agent = edition::user_agent();
    let downloader = Arc::new(Downloader::start(Options { state, folder, limits, hold, user_agent, offline: false })?);
    if let Some(v3) = v3_folder() {
        // Old downloads nobody can read must not keep new ones from starting.
        match downloader.import_v3(&v3) {
            Ok(count) => tracing::info!(count, "downloads of the old version taken over"),
            Err(error) => tracing::error!("downloads of the old version: {error:#}"),
        }
    }
    *engine = Some(downloader.clone());
    Ok((downloader, true))
}

fn state_folder() -> Option<PathBuf> {
    Some(settings::folder()?.join("downloads"))
}

/// For downloads nobody chose a folder for.
fn default_folder() -> Option<PathBuf> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })?;
    Some(PathBuf::from(home).join("Downloads").join("SCToolBox"))
}

/// Where v3 keeps its downloads' progress: beside its `db` folder.
fn v3_folder() -> Option<PathBuf> {
    Some(settings::old_box()?.parent()?.parent()?.join("downloader"))
}

/// A limit as [`parse_limit`] reads it; empty for none.
fn limit_text(bytes: u64) -> String {
    match bytes {
        0 => String::new(),
        _ if bytes.is_multiple_of(1 << 20) => format!("{}m", bytes >> 20),
        _ if bytes.is_multiple_of(1 << 10) => format!("{}k", bytes >> 10),
        _ => bytes.to_string(),
    }
}

fn is_limit(text: &str) -> bool {
    let text = text.trim().to_lowercase();
    let number = text.strip_suffix(['k', 'm']).unwrap_or(&text);
    text.is_empty() || (!number.is_empty() && number.bytes().all(|digit| digit.is_ascii_digit()))
}

pub fn page(app: &Main, page: &mut Page) -> El {
    let tasks = &app.downloads.tasks;
    let groups: [(&str, &str, &[Status]); 4] = [
        ("live", t::downloads::group_running(), &[Status::Live]),
        ("waiting", t::downloads::group_waiting(), &[Status::Checking, Status::Paused]),
        ("finished", t::downloads::group_ended(), &[Status::Finished]),
        ("failed", t::downloads::failed(), &[Status::Error]),
    ];
    let mut list = Vec::new();
    for (key, title, which) in groups {
        let mut group = tasks.iter().filter(|task| which.contains(&task.status)).peekable();
        if group.peek().is_some() {
            let space = if list.is_empty() { 4.0 } else { 13.0 };
            let title = line(title, theme::bold(24.0, 36.0), theme::ink()).role("heading");
            list.push(title.key(key).px(12.0).mt(space).mb(22.0));
            list.extend(group.map(|task| card(app, page, task).mb(12.0)));
        }
    }
    let content = if list.is_empty() {
        let none = styled(t::downloads::none(), BODY, theme::ink());
        el().key("none").w_full().grow(1.0).center().child(none)
    } else {
        col().key("list").w_full().grow(1.0).min_h(0.0).scroll(ScrollSpec::default()).px(12.0).children(list)
    };
    if let Some(dialog) = dialog(app, page) {
        page.layer.push(dialog);
    }
    col().child(tools(app, page)).child(content).child(footer(app))
}

/// What can be done with all of them.
fn tools(app: &Main, page: &Page) -> El {
    let any = |which: &[Status]| app.downloads.tasks.iter().any(|task| which.contains(&task.status));
    let (live, waiting) = (any(&[Status::Live]), any(&[Status::Paused, Status::Checking]));
    let archive = Action::new("p4k", t::downloads::p4k(), |app: &mut Main, _| app.ask_p4k());
    let speed = Action::new("speed", t::downloads::speed_limits(), |app: &mut Main, _| app.open_speed());
    let pause = Action::new("pause-all", t::downloads::pause_all(), |app: &mut Main, _| {
        app.order(Downloader::pause_all);
    });
    let resume = Action::new("resume-all", t::downloads::resume_all(), |app: &mut Main, _| {
        app.go_on(|task| matches!(task.status, Status::Paused | Status::Checking), Downloader::resume_all);
    });
    let cancel = Action::new("cancel-all", t::downloads::cancel_all(), |app: &mut Main, _| {
        app.downloads.dialog = Some(Ask::CancelAll);
    });
    let clear = Action::new("clear", t::downloads::clear_ended(), |app: &mut Main, _| {
        app.cancel_downloads(|task| matches!(task.status, Status::Finished | Status::Error));
    });
    let buttons = [
        (true, archive.icon(&icons::DOWNLOAD)),
        (true, speed.icon(&icons::SETTINGS)),
        (live, pause.icon(&icons::PAUSE)),
        (waiting, resume.icon(&icons::DOWNLOAD)),
        (live || waiting, cancel.icon(&icons::STOP)),
        (any(&[Status::Finished, Status::Error]), clear.icon(&icons::DELETE)),
    ];
    let buttons = buttons.into_iter().filter(|(shown, _)| *shown).map(|(_, button)| button.build(page.k));
    row().key("tools").w_full().flex_wrap().justify_end().px(18.0).pt(12.0).pb(4.0).gap(12.0).children(buttons)
}

fn card(app: &Main, page: &mut Page, task: &Task) -> El {
    let total = t::downloads::total_size(size(task.total_bytes));
    let facts = row()
        .key("facts")
        .w_full()
        .gap(12.0)
        .child(fact(total))
        .child(fact(state(task)))
        .children(eta(task).map(|eta| fact(eta).key("eta").ml(12.0)))
        .children(task.error.as_ref().map(|error| line(error, BODY, theme::muted()).key("error")));
    let about = col()
        .key("about")
        .grow(1.0)
        .min_w(0.0)
        .gap(4.0)
        .child(line(&task.name, theme::bold(18.0, 26.0), theme::ink()).key("name"))
        .child(facts);
    let (up, down) = (size(task.uploaded_bytes), size(task.downloaded_bytes));
    let down = match task.status {
        Status::Checking => t::downloads::checked(&down),
        _ => t::downloads::downloaded(&down),
    };
    let bytes = col().key("bytes").child(fact(t::downloads::uploaded(&up))).child(fact(down));
    let (up, down) = (size(task.upload_speed), size(task.download_speed));
    let speeds = col()
        .key("speeds")
        .ml(20.0)
        .child(fact(t::downloads::upload_rate(&up)))
        .child(fact(t::downloads::download_rate(&down)));
    let card = row_card(format!("task{}", task.id)).w_full().min_h(76.0).pl(12.0).pr(24.0).py(10.0).center_y();
    card.child(about).child(bytes).child(speeds).child(options(app, page, task).ml(32.0))
}

fn fact(content: impl Into<String>) -> El {
    line(content, BODY, theme::ink())
}

fn state(task: &Task) -> String {
    let part = |digits| format!("{:.digits$}", task.progress * 100.0);
    let state = match task.status {
        Status::Live => return t::downloads::downloading(part(2)),
        Status::Checking => return t::downloads::checking(part(1)),
        Status::Paused => t::downloads::paused(),
        Status::Finished => t::downloads::complete(),
        Status::Error => t::downloads::failed(),
    };
    t::downloads::status(state)
}

/// When it will be done at this speed.
fn eta(task: &Task) -> Option<String> {
    if task.status != Status::Live || task.download_speed == 0 {
        return None;
    }
    let left = Duration::from_secs(task.total_bytes.saturating_sub(task.downloaded_bytes) / task.download_speed);
    let end = (SystemTime::now() + left).duration_since(SystemTime::UNIX_EPOCH).ok()?;
    let at = LocalTime::at(i64::try_from(end.as_millis()).ok()?);
    let (day, time) = ((at.year, at.month, at.day), (at.hour, at.minute, at.second));
    let time = format!("{}-{:02}-{:02} {:02}:{:02}:{:02}", day.0, day.1, day.2, time.0, time.1, time.2);
    Some(t::downloads::eta(&time))
}

fn options(app: &Main, page: &mut Page, task: &Task) -> El {
    static CLOSED: MenuState = MenuState::new();
    let (id, folder) = (task.id, task.output_folder.clone());
    let label = t::downloads::options();
    let trigger = Button::new(label)
        .control_size(ControlSize::Large)
        .trailing_with(|color| icon(&icons::SEGOE_CHEVRON_DOWN, 12.0).color(color))
        .build(page.k);
    let item = |key: &str, label: &str, glyph| MenuItem::new(label).key(key).icon(glyph);
    let menu = Menu::new(format!("options{id}"))
        .label(label)
        .trigger(trigger)
        .placement(Placement::BottomEnd)
        .open_state(app.downloads.menus.get(&id).unwrap_or(&CLOSED), move |app: &mut Main| {
            app.downloads.menus.entry(id).or_default()
        });
    let resume = |label| {
        item("resume", label, &icons::DOWNLOAD).on_select(move |app: &mut Main| {
            app.go_on(
                |task| task.id == id,
                move |downloader| with_access(&Elevator::default(), || downloader.resume(id)),
            )
        })
    };
    let menu = match task.status {
        Status::Live => menu
            .item(
                item("pause", t::downloads::pause(), &icons::PAUSE)
                    .on_select(move |app: &mut Main| app.order(move |downloader| downloader.pause(id))),
            )
            .separator(),
        Status::Paused => menu.item(resume(t::downloads::resume())).separator(),
        // v3 could only remove it. Missing rights are now a usual reason.
        Status::Error => menu.item(resume(t::common::retry())).separator(),
        Status::Checking | Status::Finished => menu,
    };
    let end = match task.status {
        Status::Finished | Status::Error => item("remove", t::downloads::remove(), &icons::DELETE)
            .on_select(move |app: &mut Main| app.cancel_downloads(|task| task.id == id)),
        _ => item("cancel", t::downloads::cancel(), &icons::STOP)
            .on_select(move |app: &mut Main| app.downloads.dialog = Some(Ask::Cancel(id))),
    };
    let open = item("open", t::downloads::open_folder(), &icons::FOLDER_OPEN).on_select_tx(
        move |app: &mut Main, tx: &mut Tx| {
            if let Err(error) = tx.open_path(&folder) {
                let error = error.to_string();
                app.notice = Some(t::downloads::open_folder_failed(&error));
            }
        },
    );
    menu.item(end).item(open).build(page.k, &mut page.layer).border(1.0, theme::edge())
}

fn footer(app: &Main) -> El {
    let stats = Stats::of(&app.downloads.tasks);
    let (up, down) = (size(stats.upload_speed), size(stats.download_speed));
    let light = if app.downloads.started { theme::good() } else { theme::ink() };
    row()
        .key("footer")
        .w_full()
        .px(12.0)
        .py(3.0)
        .center_y()
        .fill(theme::card())
        .child(el().key("light").size(8.0, 8.0).radius(4.0).fill(light).mr(12.0))
        .child(fact(t::downloads::total_download(&down)))
        .child(fact(t::downloads::total_upload(&up)).ml(13.0))
}

fn dialog(app: &Main, page: &Page) -> Option<El> {
    fn close(app: &mut Main) {
        app.downloads.dialog = None;
    }
    let cancel = Action::new("cancel", t::common::cancel(), |app: &mut Main, _| close(app)).build(page.k);
    let ask = app.downloads.dialog.as_ref()?;
    let (title, yes) = match ask {
        Ask::Speed => {
            return Some(speed_dialog(page, &app.downloads.limits).action(cancel).build(page.window, close));
        }
        Ask::P4k(version) => {
            return Some(p4k::dialog(page, version.as_deref()).action(cancel).build(page.window, close));
        }
        Ask::Cancel(id) => {
            let id = *id;
            let yes = Action::new("confirm", t::common::ok(), move |app: &mut Main, _| {
                app.cancel_downloads(|task| task.id == id);
            });
            (t::downloads::cancel_question(), yes)
        }
        Ask::CancelAll => {
            let yes = Action::new("confirm", t::common::ok(), |app: &mut Main, _| {
                app.cancel_downloads(|task| !matches!(task.status, Status::Finished | Status::Error));
            });
            (t::downloads::cancel_all_question(), yes)
        }
        Ask::Overwrite(id) => {
            let id = *id;
            let name = app.downloads.tasks.iter().find(|task| task.id == id).map_or("", |task| &task.name);
            let yes = Action::new("confirm", t::downloads::overwrite(), move |app: &mut Main, _| app.overwrite(id));
            let dialog = Dialog::new("overwrite-download", t::downloads::changed_question(), 492.0);
            let dialog = dialog.child(body(t::downloads::changed_about(name)));
            return Some(dialog.action(yes.build(page.k)).action(cancel).build(page.window, close));
        }
    };
    let text = t::downloads::files_kept();
    let dialog = Dialog::new("cancel-download", title, 492.0).child(body(text));
    Some(dialog.action(yes.primary().build(page.k)).action(cancel).build(page.window, close))
}

fn speed_dialog(page: &Page, typed: &LimitTexts) -> Dialog {
    let field = |key: &'static str, label: &str, edit: &TextEdit, find: fn(&mut Main) -> &mut TextEdit| {
        let input = TextInput::new(edit)
            .label(label)
            .placeholder("1、100k、10m、0")
            .width(None)
            .invalid(!is_limit(&edit.text))
            .on_edit(find);
        col().key(key).w_full().gap(6.0).mb(12.0).child(body(label)).child(widgets::field(page.k, input).w_full())
    };
    let save = Action::new("confirm", t::common::ok(), |app: &mut Main, _| app.save_speed())
        .primary()
        .disabled(!is_limit(&typed.upload.text) || !is_limit(&typed.download.text));
    Dialog::new("speed-limits", t::downloads::speed_limits(), 492.0)
        .child(note(t::downloads::p2p_note()).font(BODY).mb(24.0))
        .child(body(t::downloads::speed_format()).mb(10.0))
        .child(field("upload", t::downloads::upload_limit(), &typed.upload, |app| &mut app.downloads.limits.upload))
        .child(field("download", t::downloads::download_limit(), &typed.download, |app| {
            &mut app.downloads.limits.download
        }))
        .action(save.build(page.k))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_games_archive_waits_for_the_launcher() {
        assert!(is_game_file("data.P4K") && !is_game_file("Data.p4k.torrent"));
        assert!(!unless(|| true, || panic!("nothing may be written")).unwrap());
        let mut done = false;
        let work = || {
            done = true;
            Ok(())
        };
        assert!(unless(|| false, work).unwrap() && done);
    }

    #[test]
    fn limits_read_back_what_they_show() {
        for (bytes, text) in [(0, ""), (1, "1"), (1025, "1025"), (100 << 10, "100k"), (10 << 20, "10m")] {
            assert_eq!(limit_text(bytes), text);
            assert_eq!(parse_limit(text), bytes);
            assert!(is_limit(text));
        }
        assert!(is_limit("0") && is_limit(" 10M "));
        assert!(!is_limit("k") && !is_limit("1g") && !is_limit("-1") && !is_limit("1.5m"));
    }

    #[test]
    fn only_a_complete_installation_is_opened() {
        let folder = std::env::temp_dir().join(format!("sctoolbox-downloads-{}", std::process::id()));
        let game = folder.join("StarCitizen/LIVE");
        std::fs::create_dir_all(game.join("Bin64")).unwrap();
        std::fs::write(game.join("Data.p4k"), "").unwrap();
        let before = installation(&game.join("Data.p4k"));
        std::fs::write(game.join("Bin64/StarCitizen.exe"), "").unwrap();
        let found = [installation(&game), installation(&game.join("Data.p4k"))];
        let elsewhere = installation(&folder.join("Other/Data.p4k"));
        std::fs::remove_dir_all(&folder).unwrap();
        assert_eq!((before, elsewhere), (None, None));
        assert_eq!(found, [Some(game.clone()), Some(game)]);
    }
}
