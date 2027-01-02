use super::*;
use serde_json::{Value, json};
use std::io::Cursor;

const OURS: &str = "const SC_TOOLBOX_ENABLED_LOCALIZATION = \"zh_CN\";\n页面";
const SCRIPT: &str = "app/launcher/static/js/index.b2243dcc.js";

/// Packs as Electron's tools do. `None` is a file beside the archive.
fn pack(files: &[(&str, Option<&str>)]) -> Vec<u8> {
    let (mut tree, mut contents) = (json!({"files": {}}), String::new());
    for (path, content) in files {
        let mut folder = &mut tree;
        for name in path.split('/') {
            folder = &mut folder["files"][name];
        }
        *folder = match content {
            Some(text) => json!({"size": text.len(), "offset": contents.len().to_string(), "executable": true}),
            None => json!({"size": 7, "unpacked": true}),
        };
        contents += content.unwrap_or_default();
    }
    with_header(&tree.to_string(), contents.as_bytes())
}

fn with_header(header: &str, contents: &[u8]) -> Vec<u8> {
    let padded = header.len().next_multiple_of(4);
    let sizes = [4, padded + 8, padded + 4, header.len()].map(|size| (size as u32).to_le_bytes());
    let mut archive = sizes.concat();
    archive.extend(header.as_bytes());
    archive.resize(16 + padded, 0);
    archive.extend(contents);
    archive
}

/// The launcher's, in small.
fn launcher() -> Vec<u8> {
    pack(&[
        ("package.json", Some("{}")),
        ("app/launcher/static/js/index.b2243dcc.js", Some("original")),
        ("app/launcher/static/js/vendor.js", Some("vendor")),
        ("app/overlay/static/js/index.1e614767.js", Some("overlay")),
        ("lib/main.js", Some("main")),
        ("node_modules/koffi/koffi.node", None),
    ])
}

fn open(archive: &[u8]) -> Archive<Cursor<&[u8]>> {
    Archive::open(Cursor::new(archive)).unwrap()
}

fn patch(archive: &[u8], script: &str) -> Vec<u8> {
    let mut new = Cursor::new(Vec::new());
    open(archive).patch(script, &mut new).unwrap();
    new.into_inner()
}

fn restore(archive: &[u8]) -> Vec<u8> {
    let mut new = Cursor::new(Vec::new());
    open(archive).restore(&mut new).unwrap();
    new.into_inner()
}

fn tree(archive: &[u8]) -> Value {
    serde_json::from_str(&open(archive).header).unwrap()
}

/// Any file, as Electron reads it.
fn read<'a>(archive: &'a [u8], path: &str) -> &'a str {
    let mut entry = &tree(archive);
    for name in path.split('/') {
        entry = &entry["files"][name];
    }
    let start = open(archive).start as usize + entry["offset"].as_str().unwrap().parse::<usize>().unwrap();
    std::str::from_utf8(&archive[start..start + entry["size"].as_u64().unwrap() as usize]).unwrap()
}

#[test]
fn only_the_page_changes_and_comes_back() {
    let before = launcher();
    let after = patch(&before, OURS);
    assert_eq!((open(&after).version(), open(&after).script().unwrap().as_str()), ("b2243dcc", OURS));
    for path in ["package.json", "app/launcher/static/js/vendor.js", "app/overlay/static/js/index.1e614767.js"] {
        assert_eq!(read(&after, path), read(&before, path));
    }
    // All of the tree but the page's folder, so also what is unpacked.
    let [mut old, mut new] = [tree(&before), tree(&after)];
    for tree in [&mut old, &mut new] {
        tree["files"]["app"]["files"]["launcher"] = Value::Null;
    }
    assert_eq!(old, new);
    assert!(!open(&before).has_original() && open(&after).has_original());
    assert_eq!(restore(&after), before);
}

#[test]
fn a_second_change_takes_the_place_of_the_first() {
    let before = launcher();
    let first = patch(&before, &OURS.repeat(3));
    assert_eq!(patch(&first, OURS), patch(&before, OURS));
    assert_eq!(restore(&patch(&first, OURS)), before);
}

#[test]
fn a_change_by_v3_has_no_way_back() {
    let old = pack(&[(SCRIPT, Some("const SC_TOOLBOX_ENABLED_LOCALIZATION = \"en\";")), ("z.js", Some("z"))]);
    let after = patch(&old, OURS);
    assert!(!open(&after).has_original());
    assert!(open(&after).restore(&mut Cursor::new(Vec::new())).is_err());
    assert_eq!((open(&after).script().unwrap().as_str(), read(&after, "z.js")), (OURS, "z"));
    // Changing it again doesn't make it grow.
    assert_eq!(patch(&after, OURS), after);
}

/// v3 packs everything again: in another order, without our mark.
#[test]
fn the_original_survives_v3() {
    let original = format!("{SCRIPT}{ORIGINAL}");
    for files in [[(SCRIPT, "SC_TOOLBOX"), (&original, "original")], [(&original, "original"), (SCRIPT, "SC_TOOLBOX")]]
    {
        let back = restore(&pack(&files.map(|(path, text)| (path, Some(text)))));
        assert_eq!(open(&back).script().unwrap(), "original");
        assert!(!open(&back).has_original());
    }
    let first = with_header(
        &format!(
            r#"{{"files":{{"app":{{"files":{{"static":{{"files":{{"js":{{"files":{{"main.abc.js{ORIGINAL}":{{"size":1,"offset":"1"}},"main.abc.js":{{"size":1,"offset":"0"}}}}}}}}}}}}}}}}}}"#
        ),
        b"no",
    );
    assert_eq!(open(&restore(&first)).script().unwrap(), "o");
}

#[test]
fn hashes_are_those_electron_checks() {
    let script = format!("{OURS}{}", "a".repeat(BLOCK));
    let after = patch(&launcher(), &script);
    let integrity = &tree(&after)["files"]["app"]["files"]["launcher"]["files"]["static"]["files"]["js"]["files"]["index.b2243dcc.js"]
        ["integrity"];
    let hash = |bytes: &[u8]| Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect::<String>();
    let blocks = [hash(&script.as_bytes()[..BLOCK]), hash(&script.as_bytes()[BLOCK..])];
    let expected =
        json!({"algorithm": "SHA256", "hash": hash(script.as_bytes()), "blockSize": BLOCK, "blocks": blocks});
    assert_eq!(*integrity, expected);
}

#[test]
fn the_newest_page_is_the_one() {
    let [index, main, old] =
        ["app/launcher/static/js/index.01.js", "app/launcher/static/js/main.02.js", "app/static/js/main.03.js"]
            .map(|path| (path, Some("x")));
    let version = |files: &[(&str, Option<&str>)]| open(&pack(files)).version().to_owned();
    assert_eq!(version(&[old, main, index]), "01");
    assert_eq!(version(&[old, main]), "02");
    assert_eq!(version(&[old]), "03");
    for other in
        ["app/loader/static/js/index.01.js", "app/static/js/main.xyz.js", "app/static/js/main..js", "main.01.js"]
    {
        assert!(Archive::open(Cursor::new(pack(&[(other, Some("x"))]))).is_err(), "{other}");
    }
}

#[test]
fn what_is_no_script_is_refused() {
    for script in ["<html>", ""] {
        assert!(open(&launcher()).patch(script, &mut Cursor::new(Vec::new())).is_err());
    }
}

#[test]
fn damaged_archives_are_errors() {
    let good = launcher();
    let refused = |archive: &[u8]| Archive::open(Cursor::new(archive)).is_err();
    let start = open(&good).start as usize;
    for length in [0, 15, 16, 40, start - 1, start, start + 5] {
        assert!(refused(&good[..length]), "{length}");
    }
    for (at, size) in [(0, 5), (4, u32::MAX), (4, 0), (8, u32::MAX), (12, u32::MAX), (12, 40)] {
        let mut archive = good.clone();
        archive[at..at + 4].copy_from_slice(&size.to_le_bytes());
        assert!(refused(&archive), "{size} at {at}");
    }
    let entry = |entry: &str| {
        let header = format!(
            r#"{{"files":{{"app":{{"files":{{"static":{{"files":{{"js":{{"files":{{"main.abc.js":{entry}}}}}}}}}}}}}}}}}"#
        );
        refused(&with_header(&header, b"12345678"))
    };
    assert!(!entry(r#"{"size":8,"offset":"0"}"#));
    for bad in [
        r#"{"size":9,"offset":"0"}"#,
        r#"{"size":1,"offset":"8"}"#,
        r#"{"size":1,"offset":"18446744073709551615"}"#,
        r#"{"size":99999999999,"offset":"0"}"#,
        r#"{"size":-1,"offset":"0"}"#,
        r#"{"size":8,"offset":"-1"}"#,
        r#"{"size":8,"offset":0}"#,
        r#"{"size":8,"unpacked":true}"#,
        r#"{"link":"app/main.js"}"#,
        r#"{"files":{}}"#,
        "null",
    ] {
        assert!(entry(bad), "{bad}");
    }
    assert!(refused(&with_header("{", b"")) && refused(&with_header("[]", b"")) && refused(&with_header("{}", b"")));
    assert!(refused(&with_header(&"[".repeat(100_000), b"")), "too deep");
}
