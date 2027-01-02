//! A real window with a page from this computer, which tells what became of it.

#![allow(clippy::unwrap_used)]

use sctoolbox_web::{Go, Open, Order, Report, Rule, Texts, tell};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

/// Once its words are replaced, it goes on to another address without loading
/// a page, as the game's site does, and waits for the words of that.
const PAGE: &str = r#"<!DOCTYPE html><meta charset="UTF-8"><title>Page</title>
<h1> Home </h1><script>const kept = 'Home'</script><input placeholder="Search"><p id="later"></p><b>Members</b>
<script src="/kept.js"></script><script src="/ajax-link-tracker.js"></script>
<script>
  // From another site, as those of advertisers are.
  for (const path of ['ajax-link-tracker.js?frame', 'ajax-link-tracker.js?frame#again', 'frame']) {
    const frame = document.createElement('iframe')
    frame.src = `http://localhost:${location.port}/${path}`
    document.body.append(frame)
  }
  setTimeout(() => { later.textContent = 'Empty' }, 800)
  setTimeout(() => { later.firstChild.data = 'Ships' }, 2000)
  let step = 0
  setInterval(() => {
    const now = [document.querySelector('h1').textContent, document.querySelector('input').placeholder,
      later.textContent, document.querySelector('script').textContent.includes('Home')].join('|')
    if (step === 0 && now === ' 首页 |搜索|飞船|true') {
      step = 1
      history.pushState({}, '', '/en/orgs/TEST')
    }
    const members = document.querySelector('b').textContent
    if (step === 1 && members === '成员') { step = 2; fetch('/done') }
    if (step < 2) fetch('/state?' + encodeURIComponent(`${step} ${now} ${members}`))
  }, 250)
</script>"#;

/// In one of the frames.
const FRAME: &str = r#"<script src="/kept.js?inside"></script><script src="/ajax-link-tracker.js?inside"></script>"#;

/// Its address, and the paths it is asked for.
fn serve() -> (String, Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let (asked, paths) = channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let (mut stream, asked) = (stream.unwrap(), asked.clone());
            std::thread::spawn(move || {
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines().map_while(Result::ok);
                let Some(first) = lines.next() else { return };
                lines.take_while(|line| !line.is_empty()).for_each(drop);
                let path = first.split(' ').nth(1).unwrap_or_default();
                let page = if path == "/frame" { FRAME } else { PAGE };
                let _ = asked.send(path.to_owned());
                let head = format!("Content-Type: text/html\r\nContent-Length: {}\r\nConnection: close", page.len());
                let _ = write!(stream, "HTTP/1.1 200 OK\r\n{head}\r\n\r\n{page}");
            });
        }
    });
    (address, paths)
}

fn rule(paths: &[&str], words: &[(&str, &str)]) -> Rule {
    Rule {
        host: "127.0.0.1".into(),
        paths: paths.iter().map(|path| path.to_string()).collect(),
        except: Vec::new(),
        words: words.iter().map(|(word, meaning)| (word.to_string(), meaning.to_string())).collect::<BTreeMap<_, _>>(),
    }
}

#[test]
fn a_page_is_shown_with_other_words_and_without_trackers() {
    let screen =
        ["WAYLAND_DISPLAY", "DISPLAY"].iter().any(|name| std::env::var_os(name).is_some_and(|it| !it.is_empty()));
    if cfg!(not(windows)) && !screen {
        return eprintln!("skipped: there is no screen");
    }
    let (address, paths) = serve();
    let data = tempfile::tempdir().unwrap();
    let mut program =
        Command::new(env!("CARGO_BIN_EXE_sctoolbox-web")).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut orders = program.stdin.take().unwrap();
    let mut reports = BufReader::new(program.stdout.take().unwrap()).lines();
    let open = Open { id: "a".into(), title: "A page".into(), texts: Texts::default(), data: data.path().join("web") };
    tell(&mut orders, &Order::Open(open)).unwrap();
    let shown = reports.next().expect("it says something").unwrap();
    assert_eq!(serde_json::from_str::<Report>(&shown).unwrap(), Report::Shown("a".into()));
    let rules = vec![
        rule(&[], &[("home", "首页"), ("search", "搜索"), ("ships", "飞船")]),
        rule(&["/orgs"], &[("members", "成员")]),
    ];
    tell(&mut orders, &Order::Go(Go { id: "a".into(), url: address, rules })).unwrap();
    let (mut last, mut kept) = (String::from("nothing was asked for"), 0);
    loop {
        match paths.recv_timeout(Duration::from_secs(45)) {
            Ok(path) if path == "/done" => break,
            Ok(path) if path.contains("tracker") => panic!("{path} is let through"),
            Ok(path) if path.starts_with("/kept.js") => kept += 1,
            Ok(path) if path.len() > 400 || last.matches('\n').count() > 400 => panic!("it stays so: {last}"),
            Ok(path) => last = format!("{last}\n{path}"),
            Err(_) => panic!("no more from the page: {last}"),
        }
    }
    assert_eq!(kept, 2, "{last}");
    // Nobody is left to tell it anything.
    drop(orders);
    assert!(program.wait().unwrap().success());
}
