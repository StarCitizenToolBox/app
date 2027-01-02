//! What a video costs, without drawing it: `measure <file> <seconds> [level]`.

use sctoolbox_video::{Film, Play};
use std::time::{Duration, Instant};

fn seconds_used() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let fields: Vec<&str> = stat.rsplit(')').next().unwrap_or_default().split_whitespace().collect();
    fields
        .get(11..13)
        .map_or(0.0, |times| times.iter().filter_map(|time| time.parse::<f64>().ok()).sum::<f64>() / 100.0)
}

fn memory() -> String {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    status.lines().filter(|line| line.starts_with("VmRSS") || line.starts_with("VmHWM")).collect::<Vec<_>>().join(", ")
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let arguments: Vec<String> = std::env::args().collect();
    let [_, file, seconds, level @ ..] = &arguments[..] else { return Err("measure <file> <seconds> [level]".into()) };
    let level = level.first().map_or(Ok(0.0), |level| level.parse())?;
    println!("before: {}", memory());
    let began = Instant::now();
    let play = Play { playing: true, looping: true, level };
    let film = Film::open(std::fs::File::open(file)?, play, move |event| {
        println!("{:.0} ms: {event:?}", began.elapsed().as_secs_f64() * 1e3);
    });
    std::thread::sleep(Duration::from_millis(500));
    let (from, since, shown) = (seconds_used(), Instant::now(), film.now());
    std::thread::sleep(Duration::from_secs_f64(seconds.parse()?));
    let share = (seconds_used() - from) / since.elapsed().as_secs_f64() * 100.0;
    println!(
        "{share:.1} % of a core, {:.2} s of film in {:.2} s; {}",
        film.now() - shown,
        since.elapsed().as_secs_f64(),
        memory()
    );
    film.set(Play { playing: false, ..play });
    std::thread::sleep(Duration::from_millis(200));
    let from = seconds_used();
    std::thread::sleep(Duration::from_secs(7));
    println!("paused: {:.1} % of a core; {}", (seconds_used() - from) / 7.0 * 100.0, memory());
    Ok(())
}
