//! A plugin's script as WebAssembly, for pages that want the speed of native
//! code. It speaks with the app as the JavaScript one does: what happened goes
//! in as JSON, the changes of the page come out, and what it asks of the app
//! has to be among its rights.
//!
//! The module sees nothing but the functions of [`HOST`]: no files, no network.
//! It exports
//!
//! - `memory`
//! - `sct_alloc(length) -> address`: room for a text the app gives it, which the
//!   next call takes over
//! - `sct_start(address, length)`: once, with `{info, language}`
//! - `sct_turn(address, length) -> address << 32 | length`: with an array of
//!   events; the answer stays until the next call

use crate::drawing::Drawing;
use crate::locale;
use crate::session::Stop;
use psychoscript::thread_clock::ThreadClock;
use serde_json::Value as Json;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::thread::Thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
pub(crate) use wasmtime::Module;
use wasmtime::{Caller, Config, Engine, Linker, Memory, ResourceLimiter, Store, TypedFunc, UpdateDeadline};

/// The module that what a script imports has to come from.
const HOST: &str = "sct";
/// How often a running script is looked at.
const TICK: Duration = Duration::from_millis(20);
const MAX_TEXT: usize = 4 << 20;
/// Compiled modules that are kept for the next time a page opens, and how much
/// machine code they have together. The last one always stays.
const KEPT: usize = 4;
const KEPT_BYTES: usize = 64 << 20;
const PLURALS: [&str; 6] = ["zero", "one", "two", "few", "many", "other"];

/// What a script can ask for, apart from its rights.
pub(crate) struct Host {
    /// A call of the app: its number, name and arguments.
    pub call: Box<dyn Fn(u64, String, Json) + Send>,
    pub log: Box<dyn Fn(String) + Send>,
    /// A worker's run ended, with its error or an empty text.
    pub finished: Box<dyn Fn(String) + Send>,
    pub drawing: Drawing,
    pub stopped: Arc<AtomicBool>,
    pub turn: Option<Duration>,
    pub memory: usize,
}

struct Inside {
    host: Host,
    memory: Option<Memory>,
    /// What [`locale::format`] made, until the script takes it.
    reply: String,
    /// Computing time at the start of the turn.
    began: Duration,
    /// More memory than it may have was asked for.
    refused: bool,
    last_words: String,
}

impl ResourceLimiter for Inside {
    fn memory_growing(&mut self, _now: usize, wanted: usize, _most: Option<usize>) -> wasmtime::Result<bool> {
        self.refused |= wanted > self.host.memory;
        Ok(wanted <= self.host.memory)
    }

    fn table_growing(&mut self, _now: usize, wanted: usize, _most: Option<usize>) -> wasmtime::Result<bool> {
        Ok(wanted <= 100_000)
    }

    // The limits above are of each.
    fn memories(&self) -> usize {
        1
    }

    fn tables(&self) -> usize {
        4
    }
}

pub(crate) struct Script {
    store: Store<Inside>,
    memory: Memory,
    alloc: TypedFunc<u32, u32>,
    turn: TypedFunc<(u32, u32), u64>,
}

/// What ended a turn from outside.
#[derive(Debug)]
struct TooLong;

impl std::fmt::Display for TooLong {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("the turn took too long")
    }
}

impl std::error::Error for TooLong {}

static ENGINE: LazyLock<Engine> = LazyLock::new(|| {
    let mut config = Config::new();
    config.epoch_interruption(true);
    Engine::new(&config).unwrap_or_default()
});
/// Scripts that compute right now. Only then does the clock tick.
static RUNNING: AtomicUsize = AtomicUsize::new(0);
static TICKER: LazyLock<Option<Thread>> = LazyLock::new(|| {
    let ticker = std::thread::Builder::new().name("plugin-clock".into()).spawn(|| {
        loop {
            if RUNNING.load(Ordering::Acquire) == 0 {
                std::thread::park();
            } else {
                std::thread::sleep(TICK);
                ENGINE.increment_epoch();
            }
        }
    });
    ticker.ok().map(|ticker| ticker.thread().clone())
});

struct Ticking;

impl Ticking {
    fn start() -> Self {
        RUNNING.fetch_add(1, Ordering::AcqRel);
        if let Some(ticker) = &*TICKER {
            ticker.unpark();
        }
        Self
    }
}

impl Drop for Ticking {
    fn drop(&mut self) {
        RUNNING.fetch_sub(1, Ordering::AcqRel);
    }
}

fn computed() -> Duration {
    ThreadClock::current_now().unwrap_or_default()
}

/// Takes a tenth of a second for each megabyte of code.
pub(crate) fn compile(bytes: &[u8]) -> Result<Module, String> {
    type Compiled = VecDeque<(String, Module)>;
    static COMPILED: Mutex<Compiled> = Mutex::new(VecDeque::new());
    let hash = crate::signing::sha512(bytes);
    let lock = || COMPILED.lock().unwrap_or_else(PoisonError::into_inner);
    {
        let mut compiled = lock();
        if let Some(at) = compiled.iter().position(|(known, _)| *known == hash) {
            // The one used last goes last.
            let found = compiled.remove(at);
            compiled.extend(found.clone());
            return found.map(|(_, module)| module).ok_or_else(String::new);
        }
    }
    // What the compiler needs for each thread stays with the program: with four
    // it is half as much as with sixteen, for 60 ms more.
    let few = rayon::ThreadPoolBuilder::new().num_threads(4).thread_name(|_| "plugin-compiler".into());
    let few = few.build().map_err(|error| error.to_string())?;
    let module = few.install(|| Module::from_binary(&ENGINE, bytes)).map_err(|error| format!("{error:#}"))?;
    let size = |module: &Module| module.image_range().end as usize - module.image_range().start as usize;
    tracing::debug!(code = bytes.len(), compiled = size(&module), "a plugin's module");
    let mut compiled = lock();
    compiled.push_back((hash, module.clone()));
    let all = |compiled: &Compiled| compiled.iter().map(|(_, module)| size(module)).sum::<usize>();
    while compiled.len() > KEPT || compiled.len() > 1 && all(&compiled) > KEPT_BYTES {
        compiled.pop_front();
    }
    Ok(module)
}

fn memory<'a>(caller: &'a mut Caller<Inside>) -> wasmtime::Result<(&'a mut [u8], &'a mut Inside)> {
    let memory = caller.data().memory.ok_or_else(|| wasmtime::Error::msg("called too early"))?;
    Ok(memory.data_and_store_mut(caller))
}

fn part(memory: &[u8], at: u32, length: u32) -> wasmtime::Result<&[u8]> {
    let (at, length) = (at as usize, length as usize);
    let bytes = at.checked_add(length).filter(|_| length <= MAX_TEXT).and_then(|end| memory.get(at..end));
    bytes.ok_or_else(|| wasmtime::Error::msg("something outside of the script's memory, or too long"))
}

fn read(memory: &[u8], at: u32, length: u32) -> wasmtime::Result<&str> {
    Ok(std::str::from_utf8(part(memory, at, length)?)?)
}

fn write(memory: &mut [u8], at: u32, bytes: &[u8]) -> wasmtime::Result<()> {
    let room = (at as usize).checked_add(bytes.len()).and_then(|end| memory.get_mut(at as usize..end));
    room.ok_or_else(|| wasmtime::Error::msg("something outside of the script's memory"))?.copy_from_slice(bytes);
    Ok(())
}

/// What a canvas is called for the app.
fn canvas(number: u32) -> String {
    format!("canvas{number}")
}

fn linker() -> wasmtime::Result<Linker<Inside>> {
    use wasmtime::Result;
    let mut linker = Linker::new(&ENGINE);
    linker.func_wrap(
        HOST,
        "call",
        |mut caller: Caller<Inside>, id: u32, op: u32, op_len: u32, at: u32, len: u32| {
            let (memory, inside) = memory(&mut caller)?;
            let args = serde_json::from_slice(part(memory, at, len)?)?;
            (inside.host.call)(id.into(), read(memory, op, op_len)?.into(), args);
            Result::Ok(())
        },
    )?;
    linker.func_wrap(HOST, "log", |mut caller: Caller<Inside>, at: u32, len: u32| {
        let (memory, inside) = memory(&mut caller)?;
        let line = read(memory, at, len)?;
        inside.last_words = line.into();
        (inside.host.log)(line.into());
        Result::Ok(())
    })?;
    linker.func_wrap(HOST, "finished", |mut caller: Caller<Inside>, at: u32, len: u32| {
        let (memory, inside) = memory(&mut caller)?;
        (inside.host.finished)(read(memory, at, len)?.into());
        Result::Ok(())
    })?;
    // Which of `PLURALS` a number takes in a language.
    linker.func_wrap(HOST, "plural", |mut caller: Caller<Inside>, at: u32, len: u32, number: f64| {
        let form = locale::plural(read(memory(&mut caller)?.0, at, len)?, number);
        let place = PLURALS.iter().position(|name| *name == form).unwrap_or(PLURALS.len() - 1);
        Result::Ok(u32::try_from(place)?)
    })?;
    // `locale\nkind\noptions`; the length of what `take` then copies.
    linker.func_wrap(HOST, "format", |mut caller: Caller<Inside>, at: u32, len: u32, number: f64| {
        let (memory, inside) = memory(&mut caller)?;
        let mut parts = read(memory, at, len)?.splitn(3, '\n');
        let (locale, kind) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
        let options = serde_json::from_str(parts.next().unwrap_or("{}"))?;
        inside.reply = locale::format(locale, kind, number, &options);
        Result::Ok(u32::try_from(inside.reply.len())?)
    })?;
    linker.func_wrap(HOST, "take", |mut caller: Caller<Inside>, at: u32| {
        let (memory, inside) = memory(&mut caller)?;
        write(memory, at, std::mem::take(&mut inside.reply).as_bytes())
    })?;
    // Milliseconds since 1970.
    linker.func_wrap(HOST, "now", || {
        SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |since| since.as_secs_f64() * 1000.0)
    })?;
    linker.func_wrap(HOST, "random", |mut caller: Caller<Inside>, at: u32, len: u32| {
        let mut bytes = vec![0; (len as usize).min(MAX_TEXT)];
        getrandom::fill(&mut bytes)?;
        write(memory(&mut caller)?.0, at, &bytes)
    })?;
    draws(&mut linker)?;
    Ok(linker)
}

/// What a canvas needs: see [`Drawing`].
fn draws(linker: &mut Linker<Inside>) -> wasmtime::Result<()> {
    use wasmtime::Result;
    let wrong = |inside: &Inside, error: String| (inside.host.log)(format!("canvas: {error}"));
    linker.func_wrap(HOST, "animate", |caller: Caller<Inside>| caller.data().host.drawing.animate())?;
    linker.func_wrap(
        HOST,
        "picture",
        move |mut caller: Caller<Inside>, id: u32, at: u32, words: u32, texts: u32, len: u32| {
            let (memory, inside) = memory(&mut caller)?;
            let (words, texts) = (part(memory, at, words.saturating_mul(4))?, read(memory, texts, len)?);
            inside.host.drawing.picture(&canvas(id), words, texts).unwrap_or_else(|error| wrong(inside, error));
            Result::Ok(())
        },
    )?;
    linker.func_wrap(HOST, "picture_gone", |caller: Caller<Inside>, id: u32| {
        caller.data().host.drawing.picture_gone(&canvas(id));
    })?;
    linker.func_wrap(
        HOST,
        "path",
        move |mut caller: Caller<Inside>, id: u32, path: u32, at: u32, words: u32, first: u32| {
            let (memory, inside) = memory(&mut caller)?;
            let words = part(memory, at, words.saturating_mul(4))?;
            let made = inside.host.drawing.path(&canvas(id), path, words, first != 0);
            made.unwrap_or_else(|error| wrong(inside, error));
            Result::Ok(())
        },
    )?;
    linker.func_wrap(
        HOST,
        "measure",
        |mut caller: Caller<Inside>, at: u32, len: u32, size: f32, bold: u32, letters: f64, into: u32| {
            let (memory, inside) = memory(&mut caller)?;
            let made = inside.host.drawing.measure(read(memory, at, len)?, size, bold != 0, letters);
            write(memory, into, &made.map(f32::to_le_bytes).concat())
        },
    )?;
    linker.func_wrap(HOST, "font", |mut caller: Caller<Inside>, at: u32, len: u32| {
        let (memory, inside) = memory(&mut caller)?;
        Result::Ok(inside.host.drawing.font(read(memory, at, len)?))
    })?;
    // `width << 32 | height`; 0 if there is none.
    linker.func_wrap(HOST, "image", |mut caller: Caller<Inside>, id: u32, at: u32, len: u32| {
        let (memory, inside) = memory(&mut caller)?;
        let size = inside.host.drawing.image(id, read(memory, at, len)?);
        Result::Ok(size.map_or(0, |(width, height)| u64::from(width) << 32 | u64::from(height)))
    })?;
    // 1 if it worked.
    linker.func_wrap(HOST, "bitmap", move |caller: Caller<Inside>, id: u32, width: u32, height: u32| {
        let inside = caller.data();
        let made = inside.host.drawing.bitmap(id, width, height).map_err(|error| wrong(inside, error));
        u32::from(made.is_ok())
    })?;
    linker.func_wrap(HOST, "bitmap_write", move |mut caller: Caller<Inside>, id: u32, at: u32, len: u32| {
        let (memory, inside) = memory(&mut caller)?;
        let pixels = (at as usize).checked_add(len as usize).and_then(|end| memory.get(at as usize..end));
        let pixels = pixels.ok_or_else(|| wasmtime::Error::msg("pixels outside of the script's memory"))?;
        let written = inside.host.drawing.write(id, pixels).map_err(|error| wrong(inside, error));
        Result::Ok(u32::from(written.is_ok()))
    })?;
    linker.func_wrap(HOST, "image_gone", |caller: Caller<Inside>, id: u32| {
        caller.data().host.drawing.image_gone(id);
    })?;
    Ok(())
}

/// Whether a running script may go on.
fn look(inside: &Inside) -> wasmtime::Result<UpdateDeadline> {
    if inside.host.stopped.load(Ordering::Relaxed)
        || inside.host.turn.is_some_and(|turn| computed().saturating_sub(inside.began) > turn)
    {
        return Err(wasmtime::Error::new(TooLong));
    }
    Ok(UpdateDeadline::Continue(1))
}

impl Script {
    /// `about`: `{info, language}`, for `sct_start`.
    pub fn start(module: &Module, host: Host, about: &Json) -> Result<Self, Stop> {
        let failed = |error: wasmtime::Error| Stop::Failed(format!("{error:#}"));
        let inside = Inside {
            host,
            memory: None,
            reply: String::new(),
            began: computed(),
            refused: false,
            last_words: String::new(),
        };
        let mut store = Store::new(&ENGINE, inside);
        store.limiter(|inside| inside);
        store.epoch_deadline_callback(|context| look(context.data()));
        store.set_epoch_deadline(1);
        let ticking = Ticking::start();
        let instance = linker().and_then(|linker| linker.instantiate(&mut store, module));
        let instance = instance.map_err(|error| stop(&store, &error))?;
        let missing = || Stop::Failed("the script exports no memory".into());
        let memory = instance.get_memory(&mut store, "memory").ok_or_else(missing)?;
        store.data_mut().memory = Some(memory);
        let alloc = instance.get_typed_func(&mut store, "sct_alloc").map_err(failed)?;
        let turn = instance.get_typed_func(&mut store, "sct_turn").map_err(failed)?;
        let start = instance.get_typed_func::<(u32, u32), ()>(&mut store, "sct_start").map_err(failed)?;
        let mut script = Self { store, memory, alloc, turn };
        let given = script.give(&about.to_string())?;
        start.call(&mut script.store, given).map_err(|error| stop(&script.store, &error))?;
        drop(ticking);
        Ok(script)
    }

    fn give(&mut self, text: &str) -> Result<(u32, u32), Stop> {
        let length = u32::try_from(text.len()).map_err(|_| Stop::TooMuchMemory)?;
        let at = self.alloc.call(&mut self.store, length).map_err(|error| stop(&self.store, &error))?;
        let written = self.memory.write(&mut self.store, at as usize, text.as_bytes());
        written.map_err(|_| Stop::Failed("sct_alloc gave no room".into()))?;
        Ok((at, length))
    }

    /// What happened goes in, the changes of the page come out.
    pub fn turn(&mut self, batch: &str) -> Result<String, Stop> {
        let _ticking = Ticking::start();
        self.store.data_mut().began = computed();
        self.store.set_epoch_deadline(1);
        let given = self.give(batch)?;
        let answer = self.turn.call(&mut self.store, given).map_err(|error| stop(&self.store, &error))?;
        let (at, length) = ((answer >> 32) as u32, answer as u32);
        read(self.memory.data(&self.store), at, length)
            .map(Into::into)
            .map_err(|error| Stop::Failed(format!("{error:#}")))
    }
}

/// What a script that failed can't go on from.
fn stop(store: &Store<Inside>, error: &wasmtime::Error) -> Stop {
    let inside = store.data();
    if error.is::<TooLong>() {
        Stop::TooLong
    } else if inside.refused {
        Stop::TooMuchMemory
    } else if inside.last_words.is_empty() {
        Stop::Failed(format!("{error:#}"))
    } else {
        // What a panic said; the trap after it says nothing.
        Stop::Failed(inside.last_words.clone())
    }
}
