//! The page with the tasks of `demo/downloads.json`.

use super::Ask;
use crate::state::{Main, Tab};
use rune_kit::MenuState;
use sctoolbox_download::Task;
use serde::Deserialize;

#[derive(Deserialize)]
struct Content {
    tasks: Vec<Task>,
    completed: Vec<Task>,
}

pub fn list(app: &mut Main) {
    let json = include_str!("../../../../demo/downloads.json");
    let content: Content = serde_json::from_str(json).expect("demo/downloads.json is a list of downloads");
    app.show_tasks(content.tasks.into_iter().chain(content.completed).collect());
    app.tab = Tab::Downloads;
}

pub fn empty(app: &mut Main) {
    app.tab = Tab::Downloads;
}

pub fn speed(app: &mut Main) {
    list(app);
    app.downloads.dialog = Some(Ask::Speed);
}

/// The RSI Launcher updated the game while the download was paused.
pub fn overwrite(app: &mut Main) {
    list(app);
    app.downloads.dialog = app.downloads.tasks.first().map(|task| Ask::Overwrite(task.id));
}

pub fn cancel(app: &mut Main) {
    list(app);
    app.downloads.dialog = Some(Ask::CancelAll);
}

pub fn menu(app: &mut Main) {
    list(app);
    app.downloads.menus.insert(1, MenuState::with_open(true));
}

/// A game folder nobody may write in.
pub fn failed(app: &mut Main) {
    list(app);
    app.downloads.tasks.retain(|task| task.id == 5);
    app.downloads.tasks[0].error = Some("no permission to write to D:\\Downloads\\Demo_Archive_2025".into());
    app.notice = Some(super::explain(&sctoolbox_download::Error::AccessDenied("D:\\Downloads".into())));
}

pub fn p4k(app: &mut Main) {
    list(app);
    app.downloads.dialog = Some(Ask::P4k(Some("5.0.0-live.13486822".into())));
}
