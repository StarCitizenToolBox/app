//! Large packages and modules, made here. The measurements:
//! `cargo test --release -p sctoolbox-plugins --features testing --test large -- --ignored --nocapture`.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used)]

use sctoolbox_plugins::Channel;
use sctoolbox_plugins::modules::Modules;
use sctoolbox_plugins::native::Web;
use sctoolbox_plugins::package::{Package, Refusal};
use sctoolbox_plugins::places::NoElevation;
use sctoolbox_plugins::signing::{Keys, MAX_PACKAGE, Subject};
use sctoolbox_plugins::store::{Config, Plugins};
use sctoolbox_plugins::testing::{FakeApp, Page, TestKey, archive, test_keys};
use sctoolbox_plugins::{State, Stop};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

static KEY: LazyLock<TestKey> = LazyLock::new(|| TestKey::new(1));
static KEYS: LazyLock<Keys> = LazyLock::new(|| test_keys(&KEY, &TestKey::new(2)));

/// What counts memory is alone.
fn alone() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Nothing that could be packed.
fn noise(length: usize) -> Vec<u8> {
    let mut state = 88_172_645_463_325_252_u64;
    let mut bytes = Vec::with_capacity(length + 8);
    while bytes.len() < length {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        bytes.extend(state.to_le_bytes());
    }
    bytes.truncate(length);
    bytes
}

/// In megabytes.
fn resident() -> f64 {
    // SAFETY: gives free memory back, and nothing else.
    unsafe { libc::malloc_trim(0) };
    let pages = std::fs::read_to_string("/proc/self/statm").unwrap();
    pages.split(' ').nth(1).unwrap().parse::<f64>().unwrap() * 4096.0 / 1e6
}

/// A signed package with one asset.
fn write(path: &Path, main: (&str, &[u8]), asset: &[u8]) {
    let text = serde_json::json!({ "en": "Test" });
    let manifest = serde_json::json!({ "id": "test", "name": text, "description": text, "version": "1.0.0",
        "api": "1.0", "icon": "puzzle", "author": "test", "main": main.0, "channel": "stable" });
    let content = archive(&[("manifest.json", manifest.to_string().as_bytes()), main, ("assets/a.bin", asset)]);
    let subject = Subject::Plugin { id: "test".into(), version: "1.0.0".parse().unwrap(), channel: Channel::Stable };
    std::fs::write(path, KEY.sign(subject, &content)).unwrap();
}

fn open(path: &Path) -> Result<Package, Refusal> {
    Package::open(path, &KEYS, &Modules::default()).map_err(|error| error.refusal)
}

#[test]
fn a_package_has_100_mb_and_costs_no_memory() {
    let _alone = alone();
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("large.sctplug");
    // What is around the asset: signatures, heads, and what gzip adds.
    let asset = noise(MAX_PACKAGE as usize - (200 << 10));
    write(&path, ("main.js", b"1"), &asset);
    let size = std::fs::metadata(&path).unwrap().len();
    assert!(size <= MAX_PACKAGE && size > MAX_PACKAGE - (200 << 10), "{size}");

    let before = resident();
    let package = Arc::new(open(&path).unwrap());
    let stays = resident() - before;
    assert!(stays < 10.0, "{stays} MB");
    assert_eq!(package.asset_size("a.bin"), Some(asset.len() as u64));
    // Any part, also over the end of a block, and all of it.
    let mut reader = package.asset_reader("a.bin").unwrap();
    for at in [0, (1 << 20) - 3, 77_777_777, asset.len() - 10] {
        let mut part = [0; 10];
        reader.seek(SeekFrom::Start(at as u64)).unwrap();
        reader.read_exact(&mut part).unwrap();
        assert!(part == asset[at..at + 10], "{at}");
    }
    assert_eq!(reader.read(&mut [0; 10]).unwrap(), 0);
    assert!(package.asset("a.bin").unwrap() == asset);

    // One byte more than there may be: refused before it is read.
    std::fs::OpenOptions::new().append(true).open(&path).unwrap().set_len(MAX_PACKAGE + 1).unwrap();
    assert_eq!(open(&path).unwrap_err(), Refusal::TooLarge);
}

#[test]
fn what_changes_on_disk_later_is_refused() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("test.sctplug");
    let asset = noise(3 << 20);
    write(&path, ("main.js", b"1"), &asset);
    let package = open(&path).unwrap();
    // In place, far from the first part.
    let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    let middle = std::fs::metadata(&path).unwrap().len() - (1 << 20);
    file.seek(SeekFrom::Start(middle)).unwrap();
    file.write_all(b"altered").unwrap();
    assert_eq!(package.asset("a.bin").unwrap_err().kind(), std::io::ErrorKind::InvalidData);
    let package = Arc::new(package);
    let mut first = [0; 10];
    package.asset_reader("a.bin").unwrap().read_exact(&mut first).unwrap();
    assert!(first == asset[..10]);
    // Cut off.
    file.set_len(middle / 2).unwrap();
    assert!(package.asset("a.bin").is_err());

    // An update that puts another file in its place is nothing to this one.
    write(&path, ("main.js", b"1"), &asset);
    let package = open(&path).unwrap();
    let new = folder.path().join("new");
    std::fs::write(&new, "another").unwrap();
    std::fs::rename(new, &path).unwrap();
    assert!(package.asset("a.bin").unwrap() == asset);
}

#[test]
fn a_script_reads_its_own_assets_in_parts() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("test.sctplug");
    // Three bytes each, so that one lies across the end of a part.
    let text = "\u{feff}".to_string() + &"船".repeat(500_000);
    let main = "const say = (ask) => ask.then((got) => console.log(JSON.stringify(got)), (error) => console.log(error.kind));
        const read = (more) => sct.call('assets.read', { asset: 'a.bin', ...more });
        say((async () => {
            const size = await sct.call('assets.size', { asset: 'a.bin' });
            let text = '', parts = 0;
            for (let at = 0; at < size; parts++) { const part = await read({ offset: at, text: true }); text += part.data; at = part.end }
            return ['all', size, parts, text.length, /^船+$/.test(text)];
        })());
        say(read({ offset: 3, length: 3 }));
        say(read({ offset: 4, length: 1, text: true }));
        say(read({ offset: 1e9 }));
        say(sct.call('assets.size', { asset: '../main.js' }));
        var __plugin = { default: () => 'here' };";
    write(&path, ("main.js", main.as_bytes()), text.as_bytes());
    let page = Page::of(Arc::new(open(&path).unwrap()), &Modules::default()).unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    while page.session.log().len() < 5 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut log = page.session.log();
    log.sort();
    let wanted = [
        r#"["all",1500003,2,500000,true]"#,
        "failed",
        "missing",
        r#"{"data":"","end":1500003}"#,
        r#"{"data":"6Ii5","end":6}"#,
    ];
    assert_eq!(log, wanted);
}

#[test]
fn a_canvas_takes_png_jpeg_and_webp() {
    use base64::Engine as _;
    use sctoolbox_plugins::canvas::image_size;
    let of = |text: &str| image_size(&base64::engine::general_purpose::STANDARD.decode(text).unwrap());
    let png = [b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".as_slice(), &[0, 0, 2, 0, 0, 0, 1, 0, 8, 6, 0, 0, 0]].concat();
    assert_eq!(image_size(&png), Some((512, 256)));
    // Lossless and not, one pixel each.
    assert_eq!(of("UklGRh4AAABXRUJQVlA4TBEAAAAvAAAAAAfQ//73v/+BiOh/AAA="), Some((1, 1)));
    assert_eq!(of("UklGRiIAAABXRUJQVlA4IBYAAAAwAQCdASoBAAEADsD+JaQAA3AAAAAA"), Some((1, 1)));
    // A baseline picture of 300 by 200, and the same turned by its EXIF.
    let frame = [0xff, 0xc0, 0, 11, 8, 0, 200, 1, 44, 1, 1, 0x11, 0];
    let turned = b"\xff\xe1\0\x22Exif\0\0II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
    let end = [0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0];
    let start = [0xff, 0xd8];
    assert_eq!(image_size(&[&start[..], &frame, &end].concat()), Some((300, 200)));
    assert_eq!(image_size(&[&start[..], turned, &frame, &end].concat()), Some((200, 300)));
    for other in [b"GIF89a\x01\0\x01\0\0\0\0".as_slice(), b"<svg/>", b""] {
        assert_eq!(image_size(other), None);
    }
}

/// Its page is there at the end, and was never said to compute.
#[test]
fn compiling_is_not_the_scripts_time() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("test.sctplug");
    let module = large_module(4 << 20);
    write(&path, ("main.wasm", &module), b"");
    let page = Page::of(Arc::new(open(&path).unwrap()), &Modules::default()).unwrap();
    let end = Instant::now() + Duration::from_secs(60);
    loop {
        match page.session.state() {
            State::Starting => std::thread::sleep(Duration::from_millis(1)),
            State::Running => break,
            other => panic!("{other:?}"),
        }
        assert!(Instant::now() < end);
    }
    // Broken code is said to be that.
    write(&path, ("main.wasm", &module[..module.len() / 2]), b"");
    let page = Page::of(Arc::new(open(&path).unwrap()), &Modules::default()).unwrap();
    while page.session.state() == State::Starting && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(matches!(page.session.state(), State::Stopped(Stop::Failed(_))), "{:?}", page.session.state());
}

#[test]
#[ignore = "a measurement"]
fn opening() {
    let _alone = alone();
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("test.sctplug");
    for megabytes in [1, 9, 30, 99] {
        write(&path, ("main.js", b"1"), &noise(megabytes << 20));
        let (start, before) = (Instant::now(), resident());
        let package = open(&path).unwrap();
        let took = start.elapsed();
        eprintln!("{megabytes} MB: {took:?}, {:.1} MB stay", resident() - before);
        let start = Instant::now();
        package.asset("a.bin").unwrap();
        eprintln!("    all of its asset: {:?}", start.elapsed());
    }
    // The whole store, as the app opens it at its start, with the last of them.
    let start = Instant::now();
    let plugins = Plugins::open(Config {
        folder: folder.path().join("state"),
        bundled: Some(folder.path().into()),
        app: Arc::new(FakeApp::default()),
        http: Arc::new(Web::default()),
        elevate: Arc::new(NoElevation),
        keys: test_keys(&KEY, &TestKey::new(2)),
        base: "https://example.org".into(),
        only: None,
        extend: Box::new(|modules| modules),
        changed: Arc::new(|| {}),
    });
    eprintln!("the store with it: {:?}", start.elapsed());
    assert_eq!(plugins.list().len(), 1);
}

fn leb(mut value: u64, into: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        into.push(if value == 0 { byte } else { byte | 0x80 });
        if value == 0 {
            return;
        }
    }
}

/// A module with about so many bytes of code, in functions of about 400, as a
/// compiler leaves them: arithmetic, memory, branches, calls.
fn large_module(bytes: usize) -> Vec<u8> {
    fn section(id: u8, content: &[u8], into: &mut Vec<u8>) {
        into.push(id);
        leb(content.len() as u64, into);
        into.extend(content);
    }
    let body = |seed: u32| {
        let mut code = vec![1, 2, 0x7f]; // two locals
        for step in 0..14_u32 {
            let number = (seed.wrapping_mul(31) + step * 7) & 63;
            let other = (step & 1) as u8 + 1;
            // local = ((a * number) ^ load(a & 0xfff8)) + b
            code.extend([0x20, 0, 0x41, number as u8, 0x6c, 0x20, 0, 0x41, 0xf8, 0xff, 0x03, 0x71, 0x28, 2, 0]);
            code.extend([0x73, 0x20, 3 - other, 0x6a, 0x21, other]);
            // if (local & 1) { store(number * 8, local); a = a + 1 }
            code.extend([0x20, other, 0x41, 1, 0x71, 0x04, 0x40, 0x41, number as u8, 0x20, other, 0x36, 2, 0]);
            code.extend([0x20, 0, 0x41, 1, 0x6a, 0x21, 0, 0x0b]);
        }
        // Another function, never in a circle.
        if seed > 8 {
            code.extend([0x20, 1, 0x10]);
            leb(u64::from(seed - 1 - seed % 7), &mut code);
            code.extend([0x21, 1]);
        }
        code.extend([0x20, 1, 0x20, 2, 0x6a, 0x0b]);
        code
    };
    let count = bytes / body(100).len();
    let mut module = b"\0asm\x01\0\0\0".to_vec();
    // i32 -> i32; i32 i32 -> ; i32 i32 -> i64
    section(1, &[3, 0x60, 1, 0x7f, 1, 0x7f, 0x60, 2, 0x7f, 0x7f, 0, 0x60, 2, 0x7f, 0x7f, 1, 0x7e], &mut module);
    let mut functions = Vec::new();
    leb(count as u64 + 3, &mut functions);
    functions.extend(std::iter::repeat_n(0, count + 1));
    functions.extend([1, 2]);
    section(3, &functions, &mut module);
    section(5, &[1, 0, 2], &mut module);
    let mut exports = vec![4];
    for (name, kind, index) in
        [("memory", 2, 0), ("sct_alloc", 0, count), ("sct_start", 0, count + 1), ("sct_turn", 0, count + 2)]
    {
        exports.push(name.len() as u8);
        exports.extend(name.bytes());
        exports.push(kind);
        leb(index as u64, &mut exports);
    }
    section(7, &exports, &mut module);
    let mut code = Vec::new();
    leb(count as u64 + 3, &mut code);
    let rest = [vec![0, 0x41, 0x80, 0x80, 4, 0x0b], vec![0, 0x0b], vec![0, 0x42, 0, 0x0b]];
    for body in (0..count as u32).map(body).chain(rest) {
        leb(body.len() as u64, &mut code);
        code.extend(body);
    }
    section(10, &code, &mut module);
    module
}

/// The most that was resident since the last call.
fn peak() -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|line| line.starts_with("VmHWM")).unwrap();
    let peak = line.split_whitespace().nth(1).unwrap().parse::<f64>().unwrap() / 1e3;
    std::fs::write("/proc/self/clear_refs", "5").unwrap();
    peak
}

#[test]
#[ignore = "a measurement"]
fn compiling() {
    let _alone = alone();
    for megabytes in [1, 5, 20] {
        let module = large_module(megabytes << 20);
        let manifest = serde_json::json!({ "id": "test", "name": { "en": "Test" }, "description": { "en": "Test" },
            "version": "1.0.0", "api": "1.0", "author": "Test", "icon": "puzzle", "main": "main.wasm" });
        let before = resident();
        peak();
        let start = Instant::now();
        let page = Page::wasm(&module, manifest, &Modules::default()).unwrap();
        while page.session.state() == State::Starting {
            std::thread::sleep(Duration::from_millis(2));
        }
        let took = start.elapsed();
        let most = peak() - before;
        eprintln!("{megabytes} MB of code: {took:?}, {most:.0} MB at most, {:.0} MB stay", resident() - before);
        assert_eq!(page.session.state(), State::Running);
        drop(page);
        std::thread::sleep(Duration::from_millis(200));
        eprintln!("    {:.0} MB without the page", resident() - before);
    }
}
