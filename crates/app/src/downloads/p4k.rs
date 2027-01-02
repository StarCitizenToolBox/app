//! The game's archive from the Chinese wiki, for those the official launcher
//! serves badly, or to repair the one they have.

use super::{Ask, explain, with_access};
use crate::home::open_link;
use crate::state::{Main, Page, connect};
use rune::{FileDialogOptions, FileDialogResult, Tx};
use sctoolbox_core::launcher;
use sctoolbox_core::usage::Outcome;
use sctoolbox_download::{self as download, Downloader};
use sctoolbox_elevate::Elevator;
use sctoolbox_ui::i18n::t;
use sctoolbox_ui::widgets::{Action, Dialog, body, note};
use std::path::PathBuf;

pub const NAME: &str = "Data.p4k";
const GUIDE: &str = "https://support.citizenwiki.cn/d/8";

enum Blocked {
    Launcher,
    /// The service has none now.
    Unavailable,
}

impl Main {
    pub fn ask_p4k(&mut self) {
        self.notice = None;
        if self.downloads.is_downloading(NAME) {
            self.notice = Some(t::downloads::p4k_running().into());
            return;
        }
        self.downloads.dialog = Some(Ask::P4k(None));
        let (api, dns) = (self.api.clone(), self.internal_dns());
        // Good to know before, and asked for again then.
        let offered = move || connect(&api, dns).torrents();
        self.run(offered, |app, offered, _| {
            let Some(Ask::P4k(version)) = &mut app.downloads.dialog else { return };
            match offered {
                Ok(torrents) => *version = torrents.into_iter().find(|torrent| torrent.name == NAME).map(|t| t.info),
                Err(error) => tracing::warn!("version of the game's archive: {error:#}"),
            }
        });
    }

    fn choose_p4k_folder(&mut self, tx: &mut Tx) {
        let game = Some(PathBuf::from(&self.install)).filter(|folder| folder.is_dir());
        let options =
            FileDialogOptions { title: t::downloads::p4k_choose().into(), directory: game, ..Default::default() };
        tx.open_folder(options, |app: &mut Main, answer: FileDialogResult, _: &mut Tx| {
            if let Ok(Some(folder)) = answer {
                app.download_p4k(folder);
            }
        });
    }

    fn download_p4k(&mut self, folder: PathBuf) {
        self.downloads.dialog = None;
        let (api, dns) = (self.api.clone(), self.internal_dns());
        let add = move |downloader: &Downloader| -> download::Result<Result<u64, Blocked>> {
            // Both would write the archive.
            if launcher::is_running() {
                return Ok(Err(Blocked::Launcher));
            }
            let api = connect(&api, dns);
            let Some(offered) = api.torrents()?.into_iter().find(|torrent| torrent.name == NAME) else {
                return Ok(Err(Blocked::Unavailable));
            };
            let torrent = api.torrent(&offered)?;
            // They only help.
            let trackers = api.trackers().unwrap_or_default();
            with_access(&Elevator::default(), || downloader.add_torrent(&torrent, Some(&folder), &trackers)).map(Ok)
        };
        self.with_downloader(add, |app, added, _| {
            app.notice = match added {
                Ok(Ok(id)) => {
                    app.usage.count("p4k_download", Outcome::Begun, None);
                    app.downloads.counted = Some(id);
                    None
                }
                Ok(Err(Blocked::Launcher)) => Some(t::launcher::running().into()),
                Ok(Err(Blocked::Unavailable)) => Some(t::downloads::p4k_unavailable().into()),
                Err(error) => {
                    tracing::error!("the game's archive: {error:#}");
                    Some(explain(&error))
                }
            };
        });
    }
}

pub fn dialog(page: &Page, version: Option<&str>) -> Dialog {
    let choose = Action::new("choose", t::downloads::p4k_choose(), |app: &mut Main, tx| app.choose_p4k_folder(tx));
    let guide = Action::new("guide", t::downloads::p4k_help(), |_: &mut Main, tx| open_link(tx, GUIDE));
    Dialog::new("p4k", t::downloads::p4k(), 560.0)
        .child(body(t::downloads::p4k_about()).mb(10.0))
        .child(body(t::downloads::p4k_repair()).mb(10.0))
        // Its line is there before the answer is.
        .child(match version {
            Some(version) => note(t::downloads::p4k_version(version)).key("version"),
            None => note(" "),
        })
        .action(choose.primary().build(page.k))
        .action(guide.build(page.k))
}
