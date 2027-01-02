//! Showing a model: made away from the page's calls, one at a time, and given
//! up as soon as it isn't wanted any more.

use crate::archive::Opened;
use crate::module::{careful, failed};
use crate::shelf::lock;
use sctoolbox_model::{Model, Stop, gently};
use sctoolbox_plugins::kept::Content;
use sctoolbox_plugins::module::{ErrorKind, HostError};
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Of a model in the archive. The game's largest has 187 MB; making one takes
/// up to four times as much.
const MOST_READ: u64 = 256 << 20;
/// Of one that is ready.
const MOST_KEPT: usize = 256 << 20;
/// How soon a stop is noticed.
const LOOK: Duration = Duration::from_millis(20);

#[derive(Default)]
pub struct Models {
    /// What each page waits for.
    wanted: Mutex<BTreeMap<u64, Arc<AtomicBool>>>,
    /// Held while one is made: two at once would take twice the memory.
    making: Arc<Mutex<()>>,
}

enum News {
    Step(f32),
    /// Without a model when there is nothing to see of it.
    Done(Result<Option<Arc<Model>>, HostError>),
}

fn cancelled() -> HostError {
    HostError::new(ErrorKind::Cancelled, "no longer wanted")
}

fn too_large(bytes: u64, most: u64) -> HostError {
    HostError::new(ErrorKind::Limit, format!("the model is too large: {} MB of at most {}", bytes >> 20, most >> 20))
}

impl Models {
    /// Held while a model is made, also for a file.
    pub fn making(&self) -> &Arc<Mutex<()>> {
        &self.making
    }

    /// The page wants something else, or nothing.
    pub fn stop(&self, session: u64) {
        if let Some(stop) = lock(&self.wanted).remove(&session) {
            stop.store(true, Relaxed);
        }
    }

    pub fn show(
        &self,
        session: u64,
        opened: &Arc<Opened>,
        file: u32,
        progress: &dyn Fn(Json),
        keep: &dyn Fn(Content) -> String,
    ) -> Result<Json, HostError> {
        let nothing = json!({ "type": "none" });
        let Some(size) = opened.archive.model_size(file) else { return Ok(nothing) };
        if size > MOST_READ {
            return Err(too_large(size, MOST_READ));
        }
        let opened = opened.clone();
        let made = self.make(session, progress, move |stop, news| {
            let glb = careful(|| gently(|| opened.archive.model(file)))?;
            if stop.load(Relaxed) {
                return Err(cancelled());
            }
            let step = |share: f32| {
                _ = news.send(News::Step(share));
                !stop.load(Relaxed)
            };
            let model = std::panic::AssertUnwindSafe(|| Ok(Model::of_glb(&glb, MOST_KEPT, &step)));
            match careful(model)? {
                Ok(model) => Ok(Some(model)),
                Err(Stop::Empty) => Ok(None),
                Err(Stop::Cancelled) => Err(cancelled()),
                Err(Stop::TooLarge(bytes)) => Err(too_large(bytes as u64, MOST_KEPT as u64)),
                Err(Stop::Failed(error)) => Err(failed(error)),
            }
        })?;
        let Some(model) = made else { return Ok(nothing) };
        let triangles = model.triangles();
        let source = keep(Content::Model(model));
        Ok(json!({ "type": "model", "source": source, "triangles": triangles }))
    }

    /// Runs `make` on a thread and waits for it, but not once the page is done
    /// with it. What was begun then ends by itself, before the next begins.
    fn make(
        &self,
        session: u64,
        progress: &dyn Fn(Json),
        make: impl FnOnce(&AtomicBool, &Sender<News>) -> Result<Option<Model>, HostError> + Send + 'static,
    ) -> Result<Option<Arc<Model>>, HostError> {
        self.stop(session);
        let stop = Arc::new(AtomicBool::new(false));
        lock(&self.wanted).insert(session, stop.clone());
        let (news, heard) = channel();
        let (making, own) = (self.making.clone(), stop.clone());
        let work = move || {
            let making = lock(&making);
            let made =
                if own.load(Relaxed) { Err(cancelled()) } else { make(&own, &news).map(|model| model.map(Arc::new)) };
            drop(making);
            _ = news.send(News::Done(made));
        };
        std::thread::Builder::new().name("model".into()).spawn(work).map_err(|error| failed(error.into()))?;
        progress(json!({ "stage": "read", "done": 0 }));
        loop {
            if stop.load(Relaxed) {
                return Err(cancelled());
            }
            match heard.recv_timeout(LOOK) {
                Ok(News::Step(share)) => progress(json!({ "stage": "prepare", "done": share })),
                Ok(News::Done(made)) => {
                    let mut wanted = lock(&self.wanted);
                    if wanted.get(&session).is_some_and(|other| Arc::ptr_eq(other, &stop)) {
                        wanted.remove(&session);
                    }
                    return made;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(HostError::new(ErrorKind::Failed, "the model was lost"));
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    #[test]
    fn one_at_a_time_and_the_newest_wins() {
        let models = Arc::new(Models::default());
        static RUNNING: AtomicUsize = AtomicUsize::new(0);
        static BEGUN: AtomicUsize = AtomicUsize::new(0);
        // Like the exporter: it doesn't hear a stop.
        let slow = |_: &AtomicBool, _: &Sender<News>| {
            BEGUN.fetch_add(1, Relaxed);
            assert_eq!(RUNNING.fetch_add(1, Relaxed), 0);
            std::thread::sleep(Duration::from_millis(400));
            RUNNING.fetch_sub(1, Relaxed);
            Ok(Some(Model::default()))
        };
        std::thread::scope(|scope| {
            let ask = || {
                let asked = models.clone();
                let asked = scope.spawn(move || {
                    let start = Instant::now();
                    (asked.make(1, &|_| (), slow).map_err(|error| error.kind).map(|_| ()), start.elapsed())
                });
                std::thread::sleep(Duration::from_millis(60));
                asked
            };
            let [first, second, third] = [(); 3].map(|()| ask());
            for given_up in [first, second] {
                let (result, after) = given_up.join().unwrap();
                assert_eq!(result, Err(ErrorKind::Cancelled));
                assert!(after < Duration::from_millis(300), "{after:?}");
            }
            assert_eq!(third.join().unwrap().0, Ok(()));
        });
        // The second was never begun.
        assert_eq!(BEGUN.load(Relaxed), 2);
        assert!(lock(&models.wanted).is_empty());
    }

    #[test]
    fn says_how_far_it_is_and_what_went_wrong() {
        let (models, told) = (Models::default(), Mutex::new(vec![]));
        let made = models.make(1, &|news| lock(&told).push(news), |_, news| {
            news.send(News::Step(0.5)).unwrap();
            Err(too_large(300 << 20, MOST_READ))
        });
        let error = made.unwrap_err();
        assert_eq!((error.kind, &*error.message), (ErrorKind::Limit, "the model is too large: 300 MB of at most 256"));
        assert_eq!(*lock(&told), [json!({ "stage": "read", "done": 0 }), json!({ "stage": "prepare", "done": 0.5 })]);
        // Even one whose thread fell over ends.
        let lost = models.make(1, &|_| (), |_, _| panic!("on purpose"));
        assert_eq!(lost.unwrap_err().kind, ErrorKind::Failed);
        assert!(models.make(1, &|_| (), |_, _| Ok(Some(Model::default()))).is_ok());
    }
}
