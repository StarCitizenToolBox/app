use super::*;
use crate::sound::SoundForm;
use std::collections::BTreeSet;
use std::io::Write;
use std::sync::atomic::AtomicBool;

static RUN: AtomicBool = AtomicBool::new(false);

/// 2025-12-`day` 10:20:30.
fn december(number: u32) -> u32 {
    u32::from(day(2025, 12, number).unwrap()) << 16 | 10 << 11 | 20 << 5 | 15
}

/// A P4K is a ZIP with backslashes: writes one with some files deflated.
fn write_archive(path: &Path, files: &[(&str, u32, &[u8])]) {
    let (mut body, mut directory) = (Vec::new(), Vec::new());
    for (index, (name, modified, data)) in files.iter().enumerate() {
        let (method, packed) = if index % 2 == 0 {
            (0u16, data.to_vec())
        } else {
            let mut deflate = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
            deflate.write_all(data).unwrap();
            (8, deflate.finish().unwrap())
        };
        let mut common = Vec::new();
        common.extend(method.to_le_bytes());
        for value in [*modified, crc32fast::hash(data), packed.len() as u32, data.len() as u32, name.len() as u32] {
            common.extend(value.to_le_bytes());
        }
        let offset = body.len() as u32;
        body.extend([b'P', b'K', 3, 4, 45, 0, 0, 0]);
        body.extend(&common);
        body.extend(name.as_bytes());
        body.extend(packed);
        directory.extend([b'P', b'K', 1, 2, 45, 0, 45, 0, 0, 0]);
        directory.extend(&common);
        directory.extend([0; 10]);
        directory.extend(offset.to_le_bytes());
        directory.extend(name.as_bytes());
    }
    let (start, len, count) = (body.len() as u32, directory.len() as u32, files.len() as u16);
    body.extend(directory);
    body.extend([b'P', b'K', 5, 6, 0, 0, 0, 0]);
    body.extend([count.to_le_bytes(), count.to_le_bytes()].concat());
    body.extend(
        [start.to_le_bytes(), len.to_le_bytes()].map(u32::from_le_bytes).iter().rev().flat_map(|v| v.to_le_bytes()),
    );
    body.extend([0, 0]);
    std::fs::write(path, body).unwrap();
}

/// `<Root name="Gladius"/>` in the game's binary XML.
fn cryxml() -> Vec<u8> {
    let strings = b"Root\0name\0Gladius\0";
    let mut data = b"CryXmlB\0".to_vec();
    let nodes = 44;
    let attributes = nodes + 28;
    let children = attributes + 8;
    for value in [0, nodes, 1, attributes, 1, children, 0, children, strings.len() as u32] {
        data.extend(value.to_le_bytes());
    }
    data.extend([0u32, 0].iter().flat_map(|v| v.to_le_bytes()));
    data.extend([1u16, 0].iter().flat_map(|v| v.to_le_bytes()));
    data.extend([-1i32, 0, 0, 0].iter().flat_map(|v| v.to_le_bytes()));
    data.extend([5u32, 10].iter().flat_map(|v| v.to_le_bytes()));
    data.extend(strings);
    data
}

fn dds_header(width: u32, height: u32, levels: u32) -> Vec<u8> {
    let mut dds = vec![0; 128];
    dds[..4].copy_from_slice(b"DDS ");
    let mut set = |offset: usize, value: u32| dds[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    for (offset, value) in [(4, 124), (8, 0x21007), (12, height), (16, width), (28, levels), (76, 32), (108, 0x1000)] {
        set(offset, value);
    }
    dds
}

/// A level of a DXT1 texture in one RGB565 colour.
fn dxt1(side: usize, colour: u16) -> Vec<u8> {
    let block = [colour.to_le_bytes(), colour.to_le_bytes(), [0, 0], [0, 0]].concat();
    block.repeat(side.div_ceil(4).pow(2))
}

const RED: u16 = 0xF800;
const GREEN: u16 = 0x07E0;

fn fixture() -> (tempfile::TempDir, Archive) {
    let mut split = dds_header(16, 16, 3);
    split[80..84].copy_from_slice(&4u32.to_le_bytes());
    split[84..88].copy_from_slice(b"DXT1");
    split.extend(dxt1(4, GREEN));
    let (half, full) = (dxt1(8, GREEN), dxt1(16, RED));
    let binary = cryxml();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Data.p4k");
    write_archive(
        &path,
        &[
            (r"Data\Libs\Config\Mappings\layout_b.xml", december(3), b"<b/>"),
            (r"Data\Libs\Config\defaultProfile.xml", december(9), &binary),
            (r"data\libs\config\DEFAULTPROFILE.xml", december(8), b"a duplicate"),
            (r"Data\Libs\Config Extra\readme.txt", december(1), b"\xEF\xBB\xBFhello"),
            (r"Data\Textures\hull.dds", december(5), &split),
            (r"Data\Textures\hull.dds.1", december(5), &half),
            (r"Data\Textures\hull.dds.2", december(5), &full),
            (r"Data\Textures\hull_ddna.dds", december(5), b"x"),
            (r"Data\..\..\evil.txt", december(4), b"evil"),
            (r"Data\libs\config\Big.cfg", december(9), &[b'#'; 2000]),
            (r"top.ini", december(2), b"a=b"),
        ],
    );
    let archive = Archive::open(&path).unwrap();
    (dir, archive)
}

fn dir(archive: &Archive, path: &str) -> Dir {
    match archive.find(path) {
        Some(Item::Dir(dir)) => dir,
        other => panic!("{path} is {other:?}"),
    }
}

fn file(archive: &Archive, path: &str) -> u32 {
    match archive.find(path) {
        Some(Item::File(file)) => file,
        other => panic!("{path} is {other:?}"),
    }
}

fn names<'a>(archive: &'a Archive, items: &[Item]) -> Vec<&'a str> {
    items.iter().map(|&item| archive.name(item)).collect()
}

#[test]
fn lists_folders_then_files() {
    let (_dir, archive) = fixture();
    assert_eq!(archive.index(), 10);
    assert_eq!(names(&archive, &archive.list(ROOT)), ["Data", "top.ini"]);
    assert_eq!(names(&archive, &archive.list(dir(&archive, "data/LIBS"))), ["Config", "Config Extra"]);
    let config = dir(&archive, r"\data\libs\config\");
    assert_eq!(names(&archive, &archive.list(config)), ["Mappings", "Big.cfg", "defaultProfile.xml"]);
    assert_eq!(archive.path(Item::Dir(archive.parent(Item::Dir(config)))), r"Data\Libs");
    assert_eq!(archive.parent(archive.find(r"Data\libs\config\big.cfg").unwrap()), config);
    assert_eq!(archive.parent(Item::Dir(ROOT)), ROOT);
    assert_eq!(archive.find("data/nothing"), None);
    assert_eq!(archive.find(" / "), Some(Item::Dir(ROOT)));
}

#[test]
fn an_empty_archive_has_a_root() {
    let archive = Archive::in_memory(Vec::new(), HashMap::new());
    assert_eq!((archive.index(), archive.list(ROOT)), (0, vec![]));
    assert_eq!(archive.find("a"), None);
    assert_eq!(archive.search("a", ROOT, &RUN), Some(vec![]));
}

#[test]
fn the_first_of_two_files_wins() {
    let (_dir, archive) = fixture();
    assert_eq!(file(&archive, "DATA/libs/config/defaultprofile.XML"), 1);
    let text = String::from_utf8(archive.read("data/libs/config/DEFAULTPROFILE.xml").unwrap()).unwrap();
    assert!(text.contains(r#"<Root name="Gladius""#), "{text}");
}

#[test]
fn names_are_lower_case() {
    let (_dir, archive) = fixture();
    let wanted = |name: &&str| name.contains(r"libs\config\mappings\") && name.ends_with(".xml");
    assert_eq!(archive.names().count(), 11);
    assert_eq!(archive.names().filter(wanted).collect::<Vec<_>>(), [r"data\libs\config\mappings\layout_b.xml"]);
}

#[test]
fn sorts_and_filters() {
    let (_dir, archive) = fixture();
    let config = archive.list(dir(&archive, "data/libs/config"));
    let shown = |filter: &Filter, sort| names(&archive, &archive.arrange(&config, filter, sort, false));
    let all = Filter::default();
    assert_eq!(shown(&all, Sort::Newest), ["Big.cfg", "defaultProfile.xml", "Mappings"]);
    assert_eq!(shown(&all, Sort::Smallest), ["Mappings", "defaultProfile.xml", "Big.cfg"]);
    assert_eq!(shown(&all, Sort::Largest), ["Mappings", "Big.cfg", "defaultProfile.xml"]);

    assert_eq!(archive.suffixes(&config), BTreeSet::from([".cfg".to_owned(), ".xml".to_owned()]));
    let filter = Filter { suffixes: [".xml".to_owned()].into(), ..all.clone() };
    assert_eq!(shown(&filter, Sort::Largest), ["Mappings", "defaultProfile.xml"]);
    let filter = Filter { size: Some(2000..=u64::MAX), ..all.clone() };
    assert_eq!(shown(&filter, Sort::Largest), ["Mappings", "Big.cfg"]);
    let ninth = day(2025, 12, 9).unwrap();
    let filter = Filter { days: Some(0..=ninth - 1), ..all.clone() };
    assert_eq!(shown(&filter, Sort::OldestDate), ["Mappings"]);
    let filter = Filter { days: Some(ninth..=ninth), ..all };
    assert_eq!(shown(&filter, Sort::NewestDate).len(), 3);
}

#[test]
fn searches_names_and_paths() {
    let (_dir, archive) = fixture();
    let found = |query, within| names(&archive, &archive.search(query, within, &RUN).unwrap());
    assert_eq!(found("config", ROOT), ["Config", "Config Extra"]);
    assert_eq!(found(r"^hull\.dds\.\d$", ROOT), ["hull.dds.1", "hull.dds.2"]);
    assert_eq!(found("README", dir(&archive, "data/libs")), ["readme.txt"]);
    assert_eq!(found("readme", dir(&archive, "data/libs/config")), [""; 0]);
    // Not a regular expression: a piece of the path.
    assert_eq!(found(r"libs\config\m", ROOT), ["Mappings", "layout_b.xml"]);
    assert_eq!(archive.search("config", ROOT, &AtomicBool::new(true)), None);

    let top = archive.search("config|profile", ROOT, &RUN).unwrap();
    let top = archive.arrange(&top, &Filter::default(), Sort::Newest, true);
    assert_eq!(names(&archive, &top), ["Config", "Config Extra", "defaultProfile.xml"]);
}

#[test]
fn unpacks_below_the_target_only() {
    let (_dir, archive) = fixture();
    let out = tempfile::tempdir().unwrap();
    let target = out.path().join("a/b");
    let libs = Item::Dir(dir(&archive, "data/libs"));
    let profile = Item::File(file(&archive, "data/libs/config/defaultprofile.xml"));
    let mut seen = Vec::new();
    let result = archive.extract(&[profile, libs], &target, false, &RUN, |p| seen.push((p.done, p.total))).unwrap();
    assert_eq!((result.written, result.failed.len(), result.cancelled), (4, 0, false));
    assert_eq!(seen, [(0, 4), (1, 4), (2, 4), (3, 4)]);
    assert_eq!(std::fs::read(target.join("Data/Libs/Config/defaultProfile.xml")).unwrap(), cryxml());

    let result = archive.extract(&[Item::Dir(ROOT)], &target, false, &RUN, |_| ()).unwrap();
    assert_eq!((result.written, result.failed.len()), (9, 1));
    assert!(result.failed[0].0.ends_with("evil.txt"));
    assert_eq!(std::fs::read_dir(out.path()).unwrap().count(), 1);

    let cancel = AtomicBool::new(false);
    let stop = |_: Progress| cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    let result = archive.extract(&[libs], &target, false, &cancel, stop).unwrap();
    assert_eq!((result.written, result.cancelled), (1, true));
}

#[cfg(unix)]
#[test]
fn a_denied_target_stops_at_once() {
    use std::os::unix::fs::PermissionsExt;
    let (_dir, archive) = fixture();
    let out = tempfile::tempdir().unwrap();
    std::fs::set_permissions(out.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    let mut tries = 0;
    let error = archive.extract(&[Item::Dir(ROOT)], out.path(), false, &RUN, |_| tries += 1).unwrap_err();
    assert_eq!(error.downcast_ref::<std::io::Error>().unwrap().kind(), std::io::ErrorKind::PermissionDenied);
    assert!(tries <= 2);
    let error = Archive::open(Path::new("/nowhere/Data.p4k")).err().unwrap();
    assert_eq!(error.downcast_ref::<std::io::Error>().unwrap().kind(), std::io::ErrorKind::NotFound);
}

#[test]
fn file_names_cannot_leave_the_target() {
    for path in [r"a\..\b", r"\a", r"a\\b", "..", "a/../../b", "", r"a\."] {
        assert!(extract::relative(path).is_err(), "{path}");
    }
    assert_eq!(extract::relative(r"C:\a\b:c?.txt").unwrap(), Path::new("C_/a/b_c_.txt"));
    // What Windows keeps for devices, and what it would cut off.
    assert_eq!(
        extract::relative(r"a. \Aux.dds\com1\COM10\console").unwrap(),
        Path::new("a. _/Aux.dds_/com1_/COM10/console")
    );
}

#[test]
fn previews_text() {
    let (_dir, archive) = fixture();
    let text = |path| match archive.preview(file(&archive, path)).unwrap() {
        Preview::Text(text) => text,
        Preview::Image { .. } => panic!("{path} is a picture"),
    };
    assert_eq!(text("data/libs/config extra/readme.txt"), "hello");
    assert!(text("data/libs/config/defaultprofile.xml").contains("Gladius"));
    assert!(archive.preview(file(&archive, "data/textures/hull_ddna.dds")).is_err());
    assert_eq!(Kind::of(r"Data\Game2.DCB"), Kind::DataCore);
    assert_eq!(Kind::of(r"Data\a.dds.old"), Kind::Other);
    assert_eq!(Kind::of(r"Data.xml\a"), Kind::Other);
}

#[test]
fn joins_split_textures() {
    let (_dir, archive) = fixture();
    for path in ["data/textures/hull.dds", "data/textures/hull.dds.1"] {
        let image = archive.image(file(&archive, path)).unwrap();
        assert_eq!(image.dimensions(), (16, 16));
        assert!(image.pixels().all(|p| p.0 == [255, 0, 0, 255]), "{path}: {:?}", image.get_pixel(0, 0));
    }
    let out = tempfile::tempdir().unwrap();
    let png = out.path().join("hull.png");
    std::fs::write(&png, archive.png(file(&archive, "data/textures/hull.dds")).unwrap()).unwrap();
    assert_eq!(image::open(&png).unwrap().into_rgba8().dimensions(), (16, 16));
    archive.save(file(&archive, "top.ini"), &png).unwrap();
    assert_eq!(std::fs::read(&png).unwrap(), b"a=b");
}

#[test]
fn converts_what_other_programs_do_not_open() {
    let names = [
        r"Data\a.xml",
        r"Data\b.DDS",
        r"Data\b.dds.1",
        r"Data\b.dds.2",
        r"Data\b.tif",
        r"Data\c.png",
        r"Data\d.wem",
        r"Data\e.cga",
        r"Data\e.cgam",
        r"Data\f.cgf",
    ];
    let entries = names.map(|name| Entry {
        name: name.to_owned(),
        compressed_size: 1,
        uncompressed_size: 1,
        compression_method: 0,
        is_encrypted: false,
        offset: 0,
        crc32: 0,
        last_modified: 0,
        has_local_header: true,
    });
    let contents = (0..names.len()).map(|at| (at as u32, b"own".to_vec())).collect();
    let archive = Archive::in_memory(entries.into(), contents);
    assert_eq!(archive.usual_name(file(&archive, "data/b.dds.2"), SoundForm::Wav).as_deref(), Some("b.png"));
    let sound = [SoundForm::Wav, SoundForm::Ogg].map(|form| archive.usual_name(file(&archive, "data/d.wem"), form));
    assert_eq!(sound.map(Option::unwrap), ["d.wav", "d.ogg"]);
    assert_eq!(archive.usual_name(file(&archive, "data/f.cgf"), SoundForm::Wav), None, "it has no shape");

    let out = tempfile::tempdir().unwrap();
    let all = [Item::Dir(ROOT)];
    let convert = |_| Ok(Some(b"made".to_vec()));
    let result = archive
        .extract_converted(&all, out.path(), Converted { flat: false, ..Converted::default() }, &RUN, convert, |_| ())
        .unwrap();
    assert_eq!((result.written, result.failed.len(), result.cancelled), (8, 0, false));
    let mut written: Vec<(String, String)> = std::fs::read_dir(out.path().join("Data"))
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            (path.file_name().unwrap().to_str().unwrap().into(), std::fs::read_to_string(&path).unwrap())
        })
        .collect();
    written.sort();
    let made = ["b.png", "b.tif.png", "d.wav", "e.glb"];
    let own = ["a.xml", "c.png", "e.cgam", "f.cgf"];
    for (name, content) in &written {
        assert!(if content == "made" { made.contains(&name.as_str()) } else { own.contains(&name.as_str()) }, "{name}");
    }
    assert_eq!(written.len(), 8);
    // All in one folder: `b.dds` and `b.tif` stay two pictures.
    let one = tempfile::tempdir().unwrap();
    let result = archive
        .extract_converted(&all, one.path(), Converted { flat: true, ..Converted::default() }, &RUN, convert, |_| ())
        .unwrap();
    assert_eq!((result.written, std::fs::read_dir(one.path()).unwrap().count()), (8, 8));
    assert!(one.path().join("b.tif.png").is_file());
    // Stopped within a file.
    let result = archive
        .extract_converted(
            &all,
            out.path(),
            Converted { flat: false, ..Converted::default() },
            &RUN,
            |_| Ok(None),
            |_| (),
        )
        .unwrap();
    assert!(result.cancelled);
}

#[test]
fn decodes_textures_without_compression() {
    let mut dds = dds_header(2, 1, 1);
    for (offset, value) in [(80, 0x41), (88, 32), (92, 0xFF0000), (96, 0xFF00), (100, 0xFF), (104, 0xFF000000u32)] {
        dds[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    dds.extend([1, 2, 3, 255, 10, 20, 30, 128]);
    let entry = |name: &str| Entry {
        name: name.to_owned(),
        compressed_size: 0,
        uncompressed_size: 0,
        compression_method: 0,
        is_encrypted: false,
        offset: 0,
        crc32: 0,
        last_modified: 0,
        has_local_header: true,
    };
    let cut = dds[..130].to_vec();
    let archive = Archive::in_memory(vec![entry("a.dds"), entry("b.dds")], HashMap::from([(0, dds), (1, cut)]));
    assert_eq!(archive.image(0).unwrap().into_raw(), [3, 2, 1, 255, 30, 20, 10, 128]);
    assert!(archive.image(1).is_err());
}

#[test]
fn dates() {
    assert_eq!(day(2025, 2, 29), None);
    assert_eq!(day(1979, 1, 1), None);
    assert!(day(2024, 2, 29) < day(2024, 3, 1));
    let (_dir, archive) = fixture();
    assert_eq!(modified(archive.entry(0)), "2025-12-03 10:20:30");
}

/// `cargo test -p sctoolbox-core million --config profile.dev.package.sctoolbox-core.opt-level=3 -- --ignored --nocapture`
#[test]
#[ignore = "a measurement"]
fn a_million_files() {
    let (folders, each) = (60_000, 23);
    let mut entries = Vec::with_capacity(folders * each);
    for folder in 0..folders {
        for file in 0..each {
            let suffix = ["dds", "dds.1", "cgf", "xml", "mtl", "wem"][file % 6];
            let (ship, part) = (folder / 40, folder % 40);
            entries.push(Entry {
                name: format!(r"Data\Objects\Spaceships\Ships\Maker{}\ship_{ship:04}\Part{part:02}\ship_{ship:04}_part_{part:02}_{file:03}.{suffix}", ship % 20),
                compressed_size: 1,
                uncompressed_size: (folder * 7919 + file * 104_729) as u64 % 50_000_000,
                compression_method: 0,
                is_encrypted: false,
                offset: 0,
                crc32: 0,
                last_modified: december(1 + (folder % 28) as u32),
                has_local_header: true,
            });
        }
    }
    let count = entries.len();
    let names: usize = entries.iter().map(|e| e.name.len()).sum();
    let archive = Archive::in_memory(entries, HashMap::new());
    fn timed<T>(what: &str, run: impl FnOnce() -> T) -> T {
        let start = std::time::Instant::now();
        let result = run();
        println!("{what}: {:.1} ms", start.elapsed().as_secs_f64() * 1000.0);
        result
    }
    assert_eq!(timed("index", || archive.index()), count);
    println!("{count} files, {} MB of names, {} MB of index", names >> 20, archive.tree().bytes() >> 20);
    let all = timed("search everything", || archive.search(".", ROOT, &RUN).unwrap());
    timed("search a name", || archive.search("ship_0042.*dds$", ROOT, &RUN).unwrap());
    timed("search a path", || archive.search(r"maker3\", ROOT, &RUN).unwrap());
    timed("sort everything", || archive.arrange(&all, &Filter::default(), Sort::Newest, true));
    timed("find", || archive.find("data/objects/spaceships/ships/maker2/ship_0042/part01"));
    timed("suffixes", || archive.suffixes(&all));
    let cancel = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let search = scope.spawn(|| archive.search("(a|b|c)*x$", ROOT, &cancel));
        std::thread::sleep(std::time::Duration::from_millis(3));
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        timed("cancel", || search.join().unwrap());
    });
}

#[test]
fn an_empty_archive_is_an_error() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("Data.p4k");
    for length in [0, 3, 21, 22, 100] {
        std::fs::write(&path, vec![0; length]).unwrap();
        assert!(Archive::open(&path).is_err(), "{length}");
    }
}

#[test]
fn equal_names_in_one_folder_get_numbers() {
    let paths = [r"Data\a\x.dds.1", r"Data\b\X.dds.1", r"Data\c\x.dds.1", r"Data\.cfg", r"Data\d\.cfg"];
    let jobs = paths.iter().zip(0..).map(|(path, file)| (file, path.to_string())).collect();
    let names: Vec<_> = super::extract::flattened(jobs).into_iter().map(|(_, name)| name).collect();
    assert_eq!(names, ["x.dds.1", "X (2).dds.1", "x (3).dds.1", ".cfg", ".cfg (2)"]);
}
