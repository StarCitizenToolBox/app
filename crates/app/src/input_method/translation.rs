//! The same line in English below the codes, translated on this computer.

use super::Step;
use crate::downloads;
use crate::state::{Main, Tab, connect};
use anyhow::{Context, Result};
use rune::Tx;
use sctoolbox_core::settings;
use sctoolbox_download::{Downloader, Status};
use sctoolbox_translate::{Model, NAME, is_complete};
use sctoolbox_ui::i18n::t;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// A line is not translated while it is still typed.
const PAUSE: Duration = Duration::from_millis(400);

#[derive(Default)]
pub struct Translation {
    pub engine: Arc<Engine>,
    /// Something is translated, or the model's download prepared.
    pub working: bool,
    pub ask: Option<Ask>,
    /// What came of it, beside the switch.
    pub message: Option<String>,
}

/// The question that is open.
pub enum Ask {
    Download,
    /// Our model can't be loaded: delete it?
    Delete(String),
    /// The Flutter app's can't, which stays as it is: get another?
    Again(String),
}

/// The loaded model. Only for worker threads, but for [`Engine::want`].
#[derive(Default)]
pub struct Engine {
    wanted: AtomicBool,
    loaded: Mutex<Option<Loaded>>,
}

struct Loaded {
    model: Model,
    place: Place,
    xnnpack: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct Place {
    folder: PathBuf,
    ours: bool,
}

impl Engine {
    /// What loads stays until it is not wanted any more.
    fn want(&self, wanted: bool) {
        self.wanted.store(wanted, SeqCst);
    }

    /// The line in English. Loads the model first if need be.
    pub fn translate(&self, xnnpack: bool, line: &str) -> Result<String> {
        let mut loaded = self.ready(xnnpack)?;
        let text = loaded.as_mut().context("no model")?.model.translate(line);
        self.release(&mut loaded);
        text
    }

    fn ready(&self, xnnpack: bool) -> Result<MutexGuard<'_, Option<Loaded>>> {
        let mut loaded = self.loaded.lock().unwrap_or_else(PoisonError::into_inner);
        let place = find().context("the model is not there")?;
        if !loaded.as_ref().is_some_and(|loaded| loaded.place == place && loaded.xnnpack == xnnpack) {
            // Never two of them in memory.
            *loaded = None;
            let model = Model::load(&place.folder, xnnpack)?;
            *loaded = Some(Loaded { model, place, xnnpack });
        }
        Ok(loaded)
    }

    /// The player may have gone while it was loading.
    fn release(&self, loaded: &mut Option<Loaded>) {
        if !self.wanted.load(SeqCst) {
            *loaded = None;
        }
    }
}

/// Where we put a model.
fn our_folder() -> Option<PathBuf> {
    Some(settings::folder()?.join("models").join(NAME))
}

/// Our model, or the one the Flutter app downloaded, which is only read.
fn find() -> Option<Place> {
    let ours = our_folder().map(|folder| Place { folder, ours: true });
    let old = settings::old_folder().map(|old| Place { folder: old.join("onnx_models").join(NAME), ours: false });
    ours.into_iter().chain(old).find(|place| is_complete(&place.folder))
}

impl Main {
    pub fn translates(&self) -> bool {
        self.config.as_ref().is_some_and(|config| config.input_method.translate)
    }

    pub fn uses_xnnpack(&self) -> bool {
        self.config.as_ref().is_none_or(|config| !config.input_method.without_xnnpack)
    }

    /// Loads the model ahead of the first line while somebody may write one,
    /// and frees it afterwards.
    pub fn follow_translation(&mut self) {
        let open = self.input_method.step != Step::Closed;
        let wanted = self.translates() && (open || self.input_method.quick.is_on());
        let (engine, xnnpack) = (self.input_method.translation.engine.clone(), self.uses_xnnpack());
        engine.want(wanted);
        let work = move || {
            if !wanted {
                engine.release(&mut engine.loaded.lock().unwrap_or_else(PoisonError::into_inner));
                return Ok(());
            }
            let mut loaded = engine.ready(xnnpack)?;
            engine.release(&mut loaded);
            Ok(())
        };
        self.run(work, |app, loaded: Result<()>, _| {
            let Err(error) = loaded else { return };
            tracing::error!("translation: {error:#}");
            app.broken_model(&error);
        });
    }

    fn broken_model(&mut self, error: &anyhow::Error) {
        // Nobody to ask; the popup tells when a line is not translated.
        if self.input_method.step == Step::Closed {
            return;
        }
        self.input_method.translation.ask = find().map(|place| {
            let error = format!("{error:#}");
            if place.ours { Ask::Delete(error) } else { Ask::Again(error) }
        });
        // Gone since it was switched on.
        if self.input_method.translation.ask.is_none() {
            self.set_translation(false);
        }
    }

    fn set_translation(&mut self, on: bool) {
        self.change_config(|config| config.input_method.translate = on);
        self.follow_translation();
    }

    pub fn switch_translation(&mut self) {
        let page = &mut self.input_method.translation;
        if page.working {
            return;
        }
        page.message = None;
        if self.translates() {
            self.set_translation(false);
        } else if self.downloads.is_downloading(NAME) {
            self.input_method.translation.message = Some(t::input_method::translate_downloading().into());
        } else if find().is_none() {
            self.input_method.translation.ask = Some(Ask::Download);
        } else {
            self.set_translation(true);
            self.translate_typed();
        }
    }

    /// Translates what was typed, once nothing more comes.
    pub fn translate_typed(&mut self) {
        let page = &mut self.input_method;
        page.translation.working = false;
        page.translation.message = None;
        if page.encoded.text.is_empty() {
            return;
        }
        page.translation.working = true;
        let (edit, line) = (page.edits, page.typed.text.clone());
        self.run(
            || std::thread::sleep(PAUSE),
            move |app, (), _| {
                if app.input_method.edits != edit {
                    return;
                }
                let (engine, xnnpack) = (app.input_method.translation.engine.clone(), app.uses_xnnpack());
                app.run(
                    move || engine.translate(xnnpack, &line),
                    move |app, english, tx| {
                        if app.input_method.edits == edit {
                            app.show_translation(english, tx);
                        }
                    },
                );
            },
        );
    }

    fn show_translation(&mut self, english: Result<String>, tx: &mut Tx) {
        let page = &mut self.input_method;
        page.translation.working = false;
        match english {
            Ok(english) => {
                let both = with_english(&page.encoded.text, &english);
                page.encoded.replace_text(both);
                if self.config.as_ref().is_some_and(|config| config.input_method.auto_copy) {
                    self.input_method.copy(tx);
                }
                if std::mem::take(&mut self.input_method.leaves) {
                    self.back_to_game(tx);
                }
            }
            Err(error) => {
                tracing::error!("translation: {error:#}");
                page.leaves = false;
                page.translation.message = Some(t::input_method::translate_failed(format!("{error:#}")));
            }
        }
    }

    /// Puts the model into the list of downloads, and shows it there.
    pub fn download_model(&mut self) {
        let page = &mut self.input_method.translation;
        (page.ask, page.working) = (None, true);
        let (api, dns) = (self.api.clone(), self.internal_dns());
        let work = move || {
            let api = connect(&api, dns);
            let offered = api.torrents()?.into_iter().find(|torrent| torrent.name == NAME);
            let torrent = api.torrent(&offered.context("the service has no model")?)?;
            // They only help.
            Ok((torrent, api.trackers().unwrap_or_default()))
        };
        self.run(work, |app, found: Result<(Vec<u8>, Vec<String>)>, _| {
            let Some((torrent, trackers)) = app.model_step(found.map_err(|error| format!("{error:#}"))) else { return };
            let add = move |downloader: &Downloader| {
                // Its files are gone or damaged, or we wouldn't be here.
                forget(downloader)?;
                let folder = our_folder().context("no folder for this user's data")?;
                downloader.add_torrent(&torrent, Some(&folder), &trackers)
            };
            app.with_downloader(add, |app, added, _| {
                if app.model_step(added.map_err(|error| downloads::explain(&error))).is_some() {
                    app.input_method.translation.working = false;
                    app.close_input_method();
                    app.open(Tab::Downloads);
                    app.notice = Some(t::input_method::translate_started().into());
                }
            });
        });
    }

    fn model_step<T>(&mut self, result: Result<T, String>) -> Option<T> {
        result
            .map_err(|error| {
                tracing::error!("model: {error}");
                let page = &mut self.input_method.translation;
                (page.working, page.message) = (false, Some(t::downloads::failed_because(error)));
            })
            .ok()
    }

    /// Only ever our own.
    pub fn delete_model(&mut self) {
        let page = &mut self.input_method.translation;
        (page.ask, page.working) = (None, true);
        self.set_translation(false);
        let delete = |downloader: &Downloader| {
            // It may still be giving the files to others.
            forget(downloader)?;
            let folder = our_folder().context("no folder for this user's data")?;
            match std::fs::remove_dir_all(&folder) {
                Err(error) if error.kind() != ErrorKind::NotFound => {
                    Err(anyhow::Error::from(error).context(format!("deleting {}", folder.display())).into())
                }
                _ => Ok(()),
            }
        };
        self.with_downloader(delete, |app, deleted, _| {
            if app.model_step(deleted.map_err(|error| downloads::explain(&error))).is_some() {
                app.input_method.translation.working = false;
            }
        });
    }
}

/// Takes ended downloads of the model off the list.
fn forget(downloader: &Downloader) -> sctoolbox_download::Result<()> {
    let ended = |status| matches!(status, Status::Finished | Status::Error);
    let mut tasks = downloader.tasks().into_iter().filter(|task| task.name == NAME && ended(task.status));
    tasks.try_for_each(|task| downloader.remove(task.id, false))
}

/// For the chat: the codes, then the English.
pub fn with_english(codes: &str, english: &str) -> String {
    format!("{codes} \n[en] {english}")
}
