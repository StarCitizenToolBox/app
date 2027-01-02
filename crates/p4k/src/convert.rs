//! Files as other programs open them: pictures as PNG, models as GLB, sounds as
//! WAV or Ogg Vorbis.

use crate::archive::Opened;
use crate::shelf::lock;
use anyhow::{Result, anyhow};
use sctoolbox_core::p4k::Kind;
use sctoolbox_core::sound::{self, Pcm, SoundForm};
use sctoolbox_model::gently;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How soon a stop is noticed.
const LOOK: Duration = Duration::from_millis(20);

/// Makes it on a thread, as a model takes seconds and can't be stopped: once it
/// is cancelled this gives `None`, and what was begun ends by itself. `making` is
/// held for a model, as two at once would take twice the memory.
pub fn convert(
    opened: &Arc<Opened>,
    file: u32,
    sounds: SoundForm,
    making: &Arc<Mutex<()>>,
    cancel: &AtomicBool,
) -> Result<Option<Vec<u8>>> {
    let (opened, making, stop) = (opened.clone(), making.clone(), Arc::new(AtomicBool::new(false)));
    let (send, made) = channel();
    let own = stop.clone();
    let work = move || {
        let decode = || made_of(&opened, file, sounds, &making, &own);
        let made = catch_unwind(AssertUnwindSafe(decode));
        _ = send.send(made.unwrap_or_else(|_| Err(anyhow!("the decoder failed"))));
    };
    std::thread::Builder::new().name("convert".into()).spawn(work)?;
    loop {
        if cancel.load(Relaxed) {
            stop.store(true, Relaxed);
            return Ok(None);
        }
        match made.recv_timeout(LOOK) {
            Ok(made) => return made,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err(anyhow!("the file was lost")),
        }
    }
}

fn made_of(
    opened: &Opened,
    file: u32,
    sounds: SoundForm,
    making: &Mutex<()>,
    stop: &AtomicBool,
) -> Result<Option<Vec<u8>>> {
    let archive = &opened.archive;
    match Kind::of(&archive.entry(file).name) {
        Kind::Image => archive.png(file).map(Some),
        Kind::Model => {
            let _making = lock(making);
            if stop.load(Relaxed) { Ok(None) } else { gently(|| archive.model(file)).map(Some) }
        }
        Kind::Audio if sounds == SoundForm::Ogg => sound::ogg(&archive.read_raw(file)?).map(Some),
        Kind::Audio => Ok(Pcm::of(&archive.read_raw(file)?, stop)?.map(|sound| sound.wav())),
        _ => archive.read_raw(file).map(Some),
    }
}
