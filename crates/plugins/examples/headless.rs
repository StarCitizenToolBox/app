//! Runs a built plugin without a window and prints its page:
//!
//! ```text
//! cargo run -p sctoolbox-plugins --features testing --example headless -- \
//!     <dist/plugin> [--locale zh-CN] [--game <folder>] [--press <label>]..
//! ```

use sctoolbox_plugins::State;
use sctoolbox_plugins::testing::{FakeApp, Page};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

fn main() -> Result<(), String> {
    let (mut folder, mut press, mut app) = (None, Vec::new(), FakeApp::default());
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--press" => press.push(value()?),
            "--locale" => app.locale = value()?.into(),
            "--game" => app.game = Some(PathBuf::from(value()?)),
            "--shaders" => app.shaders = Some(PathBuf::from(value()?)),
            _ => folder = Some(PathBuf::from(&arg)),
        }
    }
    let app = Arc::new(app);
    let data = std::env::temp_dir().join("sctoolbox-plugin-headless");
    let page = Page::open(&folder.ok_or("which folder?")?, app.clone(), &data, |modules| modules)?;
    page.wait(|_| true)?;
    for label in [None].into_iter().chain(press.iter().map(Some)) {
        if let Some(label) = label {
            page.press(label)?;
        }
        std::thread::sleep(Duration::from_millis(500));
        println!("--- {}", label.map_or("start", String::as_str));
        print!("{}", page.session.page().map(|page| page.outline()).unwrap_or_default());
    }
    app.asked().iter().chain(&page.session.log()).for_each(|line| println!("> {line}"));
    match page.session.state() {
        State::Stopped(stop) => Err(format!("{stop:?}")),
        _ => Ok(()),
    }
}
