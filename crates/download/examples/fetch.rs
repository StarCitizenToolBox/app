//! Downloads the first megabytes of a torrent or a file with the real engine
//! and shows how it goes: `fetch <file.torrent | address> <new folder> <MB>`.

use sctoolbox_download::{Downloader, Limits, Options, Status};
use std::path::Path;
use std::time::{Duration, Instant};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [source, folder, megabytes] = &args[..] else { return Err("three arguments".into()) };
    let (folder, enough) = (Path::new(folder), megabytes.parse::<u64>()? << 20);
    std::fs::create_dir(folder)?;
    let options = Options {
        state: folder.join("state"),
        folder: folder.join("files"),
        limits: Limits::default(),
        hold: None,
        user_agent: "SCToolBox".into(),
        offline: false,
    };
    let downloader = Downloader::start(options)?;
    if source.starts_with("http") {
        downloader.add_file(source, None, "")?;
    } else {
        downloader.add_torrent(&std::fs::read(source)?, None, &[])?;
    }
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(40) {
        std::thread::sleep(Duration::from_secs(2));
        let tasks = downloader.tasks();
        let Some(task) = tasks.first() else { break };
        println!("{:>4.0?} {task:?}", start.elapsed());
        if task.downloaded_bytes >= enough || matches!(task.status, Status::Finished | Status::Error) {
            break;
        }
    }
    downloader.stop();
    Ok(())
}
