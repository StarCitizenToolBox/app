//! What a WebAssembly script can do, and what stops it.

#![allow(clippy::unwrap_used)]

use sctoolbox_plugins::native::{AppEvents, modules};
use sctoolbox_plugins::places::NoElevation;
use sctoolbox_plugins::testing::{FakeApp, FakeWeb, Page};
use sctoolbox_plugins::{State, Stop};
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A module whose turn is `turn`, with the texts at their places.
fn script(data: &[(u32, &str)], turn: &str) -> Vec<u8> {
    let data: String = data.iter().map(|(at, text)| format!("(data (i32.const {at}) {text:?})")).collect();
    let module = format!(
        r#"(module
            (import "sct" "call" (func $call (param i32 i32 i32 i32 i32)))
            (import "sct" "log" (func $log (param i32 i32)))
            (memory (export "memory") 2)
            {data}
            (global $turns (mut i32) (i32.const 0))
            (func (export "sct_alloc") (param i32) (result i32) (i32.const 65536))
            (func (export "sct_start") (param i32 i32))
            (func (export "sct_turn") (param $at i32) (param $length i32) (result i64)
                (global.set $turns (i32.add (global.get $turns) (i32.const 1)))
                {turn}))"#
    );
    wat::parse_str(module).unwrap()
}

/// What a turn gives back: a text by its place.
fn answer(at: u64, text: &str) -> String {
    format!("(i64.const {})", at << 32 | text.len() as u64)
}

fn page(module: &[u8]) -> Page {
    let data = tempfile::tempdir().unwrap();
    let app = Arc::new(FakeApp::default());
    let modules =
        modules(&(app as _), data.path(), Arc::new(FakeWeb::default()), Arc::new(NoElevation), &AppEvents::default());
    let manifest = json!({
        "id": "test", "name": { "en": "Test" }, "description": { "en": "Test" }, "version": "1.0.0", "api": "1.0",
        "author": "Test", "icon": "fa_file_zipper", "main": "main.wasm",
    });
    Page::wasm(module, manifest, &modules).unwrap()
}

fn ends(module: &[u8]) -> (Stop, Duration) {
    let began = Instant::now();
    let page = page(module);
    loop {
        if let State::Stopped(stop) = page.session.state() {
            return (stop, began.elapsed());
        }
        assert!(began.elapsed() < Duration::from_secs(30), "it goes on");
        std::thread::sleep(Duration::from_millis(5));
    }
}

const PAGE: &str = r#"[["n",1,"text",{"value":"from wasm"},""],["k",0,[1]]]"#;

#[test]
fn draws_and_calls_within_its_rights() {
    let (op, args) = ("clipboard.write", r#"{"text":"x"}"#);
    // The answer to the call is an event, which the second turn shows.
    let turn = format!(
        r#"(if (i32.eq (global.get $turns) (i32.const 1)) (then
                (call $call (i32.const 7) (i32.const 1000) (i32.const {}) (i32.const 2000) (i32.const {}))
                (return {})))
            (call $log (local.get $at) (local.get $length))
            (i64.const 0)"#,
        op.len(),
        args.len(),
        answer(0, PAGE),
    );
    let page = page(&script(&[(0, PAGE), (1000, op), (2000, args)], &turn));
    page.wait_text("from wasm").unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    while page.session.log().is_empty() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(5));
    }
    let log = page.session.log().join("\n");
    assert!(log.contains(r#""id":7"#) && log.contains(r#""kind":"denied""#), "{log}");
}

#[test]
fn closing_ends_a_turn_that_runs() {
    let page = page(&script(&[], "(loop $on (br $on)) (i64.const 0)"));
    // Longer than a turn of what lasts may take.
    std::thread::sleep(Duration::from_millis(2_500));
    assert!(page.session.is_computing() && page.session.state() == State::Running);
    page.session.close();
    assert_eq!(page.session.state(), State::Stopped(Stop::Closed));
    let end = Instant::now() + Duration::from_secs(2);
    while page.session.is_computing() {
        assert!(Instant::now() < end, "its thread goes on");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn memory_has_an_end() {
    // Until growing fails, as an allocator does; then a trap, as a panic does.
    let turn = "(loop $on (br_if $on (i32.ne (memory.grow (i32.const 64)) (i32.const -1)))) unreachable";
    assert_eq!(ends(&script(&[], turn)).0, Stop::TooMuchMemory);
}

#[test]
fn broken_scripts_say_why() {
    let outside = ends(&script(&[], "(i64.const 0x7fffffff00000100)")).0;
    assert!(matches!(&outside, Stop::Failed(why) if why.contains("outside")), "{outside:?}");
    let panic = ends(&script(&[(0, "it broke")], "(call $log (i32.const 0) (i32.const 8)) unreachable")).0;
    assert_eq!(panic, Stop::Failed("it broke".into()));
    let other = wat::parse_str(r#"(module (import "env" "open" (func)) (memory (export "memory") 1))"#).unwrap();
    assert!(matches!(ends(&other).0, Stop::Failed(why) if why.contains("open")));
    assert!(matches!(ends(b"no module").0, Stop::Failed(_)));
}
