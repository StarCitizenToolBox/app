//! Whose packages are accepted: NIST's vectors, files signed by OpenSSL, and
//! what an attacker might try.

#![allow(clippy::unwrap_used)]

use sctoolbox_plugins::Channel;
use sctoolbox_plugins::modules::Modules;
use sctoolbox_plugins::native::{AppEvents, modules};
use sctoolbox_plugins::package::{Package, PackageError, Refusal};
use sctoolbox_plugins::places::NoElevation;
use sctoolbox_plugins::signing::{Keys, Subject, verify};
use sctoolbox_plugins::testing::{FakeApp, FakeWeb, TestKey, archive, raw_archive, test_keys};
use serde::Deserialize;
use serde_json::json;
use std::io::{Read, Write};
use std::sync::{Arc, LazyLock};

static STABLE: LazyLock<TestKey> = LazyLock::new(|| TestKey::new(1));
static BETA: LazyLock<TestKey> = LazyLock::new(|| TestKey::new(2));
static OTHER: LazyLock<TestKey> = LazyLock::new(|| TestKey::new(3));
static KEYS: LazyLock<Keys> = LazyLock::new(|| test_keys(&STABLE, &BETA));

const PLUGIN: &[u8] = b"sctoolbox-plugin-v1";
const INDEX: &[u8] = b"sctoolbox-index-v1";

fn all_modules() -> Modules {
    let app = Arc::new(FakeApp::default());
    modules(
        &(app as _),
        std::path::Path::new("unused"),
        Arc::new(FakeWeb::default()),
        Arc::new(NoElevation),
        &AppEvents::default(),
    )
}

fn manifest(version: &str, channel: &str) -> String {
    let text = json!({ "en": "Test" });
    json!({ "id": "test", "name": text, "description": text, "version": version, "api": "1.0", "icon": "puzzle", "author": "test",
        "main": "main.js", "channel": channel })
    .to_string()
}

fn subject(version: &str, channel: Channel) -> Subject {
    Subject::Plugin { id: "test".into(), version: version.parse().unwrap(), channel }
}

fn stable() -> Vec<u8> {
    archive(&[("manifest.json", manifest("1.0.0", "stable").as_bytes()), ("main.js", b"var __plugin = {}")])
}

fn refusal(file: &[u8]) -> Option<Refusal> {
    open(file, &KEYS).err().map(|error| error.refusal)
}

fn open(file: &[u8], keys: &Keys) -> Result<Package, PackageError> {
    let mut path = tempfile::NamedTempFile::new().unwrap();
    path.write_all(file).unwrap();
    Package::open(path.path(), keys, &all_modules())
}

#[test]
fn nist_vectors() {
    #[derive(Deserialize)]
    struct Vectors {
        cases: Vec<Case>,
    }
    #[derive(Deserialize)]
    struct Case {
        algorithm: String,
        id: u32,
        pk: String,
        message: String,
        context: String,
        signature: String,
        valid: bool,
        reason: String,
    }
    let mut json = String::new();
    let packed: &[u8] = include_bytes!("fixtures/acvp-sigver.json.gz");
    flate2::read::GzDecoder::new(packed).read_to_string(&mut json).unwrap();
    let hex = |text: &str| -> Vec<u8> {
        (0..text.len()).step_by(2).map(|at| u8::from_str_radix(&text[at..at + 2], 16).unwrap()).collect()
    };
    let cases = serde_json::from_str::<Vectors>(&json).unwrap().cases;
    for algorithm in ["ML-DSA-87", "SLH-DSA-SHA2-256s"] {
        let own: Vec<_> = cases.iter().filter(|case| case.algorithm == algorithm).collect();
        assert!(own.iter().any(|case| case.valid) && own.iter().any(|case| !case.valid));
        for case in own {
            let (key, message) = (hex(&case.pk), hex(&case.message));
            let result = verify(algorithm, &key, &message, &hex(&case.context), &hex(&case.signature));
            assert_eq!(result, case.valid, "{algorithm} {}: {}", case.id, case.reason);
        }
    }
}

/// Made by the plugin repository's `scripts/sign.mjs` with OpenSSL 3.5.9 and
/// keys that were thrown away.
#[test]
fn what_openssl_signed_is_accepted() {
    let keys = Keys::from_json(include_str!("fixtures/openssl-keys.json")).unwrap();
    let file = include_bytes!("fixtures/openssl-signed-1.0.0.sctplug");
    let package = open(file, &keys).unwrap();
    assert_eq!(package.manifest.id, "openssl-signed");
    // In three parts, as the repository's `archive.mjs` packs it.
    assert_eq!(package.asset("large.txt").unwrap(), b"0123456789abcdef".repeat(150_000));
    let (subject, _) = keys.open(include_bytes!("fixtures/index.sctindex")).unwrap();
    assert!(matches!(subject, Subject::Index { channel: Channel::Stable, .. }));
    assert_eq!(refusal(file), Some(Refusal::UnknownKey));
}

#[test]
fn a_good_package_is_accepted() {
    assert_eq!(refusal(&STABLE.sign(subject("1.0.0", Channel::Stable), &stable())), None);
}

#[test]
fn a_changed_byte_is_refused_wherever_it_is() {
    let file = STABLE.sign(subject("1.0.0", Channel::Stable), &stable());
    let statement = 12 + u32::from_le_bytes(file[8..12].try_into().unwrap()) as usize;
    let content = statement + 4627 + 29_792;
    let places =
        [0, 9, 20, statement - 1, statement, statement + 4626, statement + 4627, content - 1, content, file.len() - 1];
    for at in places {
        let mut changed = file.clone();
        changed[at] ^= 1;
        assert!(refusal(&changed).is_some(), "byte {at}");
    }
    assert!(refusal(&file[..file.len() - 1]).is_some());
    assert!(refusal(&[file.as_slice(), b"x"].concat()).is_some());
    assert!(refusal(&[]).is_some());
}

#[test]
fn a_changed_manifest_is_refused() {
    let file = STABLE.sign(subject("1.0.0", Channel::Stable), &stable());
    let altered = manifest("1.0.0", "stable").replace("\"test\"", "\"evil\"");
    let content = archive(&[("manifest.json", altered.as_bytes()), ("main.js", b"var __plugin = {}")]);
    let forged = [&file[..file.len() - stable().len()], &content].concat();
    assert_eq!(refusal(&forged), Some(Refusal::BadSignature));
}

#[test]
fn both_signatures_have_to_hold() {
    let content = stable();
    let statement = serde_json::to_vec(&STABLE.statement(subject("1.0.0", Channel::Stable), &content)).unwrap();
    let good = STABLE.signatures(&statement, PLUGIN);
    let bad = OTHER.signatures(&statement, PLUGIN);
    let file = |lattice: &[u8], hash: &[u8]| {
        let length = (statement.len() as u32).to_le_bytes();
        [b"SCTSIGN1", &length[..], &statement, lattice, hash, &content].concat()
    };
    assert_eq!(refusal(&file(&good[0], &good[1])), None);
    assert_eq!(refusal(&file(&good[0], &bad[1])), Some(Refusal::BadSignature));
    assert_eq!(refusal(&file(&bad[0], &good[1])), Some(Refusal::BadSignature));
    assert_eq!(refusal(&file(&good[0], &[0; 29_792])), Some(Refusal::BadSignature));
    assert!(refusal(&file(&good[0], &[])).is_some());
}

#[test]
fn a_file_cant_choose_its_algorithms() {
    let content = stable();
    let sign = |change: &dyn Fn(&mut Vec<sctoolbox_plugins::signing::Signer>)| {
        let mut statement = STABLE.statement(subject("1.0.0", Channel::Stable), &content);
        change(&mut statement.signatures);
        STABLE.sign_raw(&serde_json::to_vec(&statement).unwrap(), PLUGIN, &content)
    };
    assert_eq!(refusal(&sign(&|_| {})), None);
    assert!(refusal(&sign(&|list| drop(list.pop()))).is_some());
    assert!(refusal(&sign(&|list| list.reverse())).is_some());
    assert!(refusal(&sign(&|list| list[1].algorithm = "Ed25519".into())).is_some());
    assert!(refusal(&sign(&|list| list[1] = list[0].clone())).is_some());
    assert!(refusal(&sign(&|list| list.push(list[0].clone()))).is_some());
}

#[test]
fn another_key_is_refused() {
    let file = OTHER.sign(subject("1.0.0", Channel::Stable), &stable());
    assert_eq!(refusal(&file), Some(Refusal::UnknownKey));
    // Also under the name of a known one.
    let mut statement = OTHER.statement(subject("1.0.0", Channel::Stable), &stable());
    statement.signatures.iter_mut().for_each(|signer| signer.key = STABLE.id.clone());
    let forged = OTHER.sign_raw(&serde_json::to_vec(&statement).unwrap(), PLUGIN, &stable());
    assert_eq!(refusal(&forged), Some(Refusal::BadSignature));
}

#[test]
fn a_beta_cant_pose_as_stable() {
    // The beta's key signs a stable package.
    assert_eq!(refusal(&BETA.sign(subject("1.0.0", Channel::Stable), &stable())), Some(Refusal::UnknownKey));
    // The statement says beta, the manifest stable, and the other way round.
    let posing = BETA.sign(subject("1.0.0-beta.1", Channel::Beta), &stable());
    assert_eq!(refusal(&posing), Some(Refusal::BadManifest));
    let beta = archive(&[("manifest.json", manifest("1.0.0-beta.1", "beta").as_bytes()), ("main.js", b"")]);
    assert_eq!(refusal(&BETA.sign(subject("1.0.0-beta.1", Channel::Beta), &beta)), None);
    assert_eq!(refusal(&STABLE.sign(subject("1.0.0", Channel::Stable), &beta)), Some(Refusal::BadManifest));
    // A version that is not the channel's.
    let odd = archive(&[("manifest.json", manifest("1.0.0-beta.1", "stable").as_bytes()), ("main.js", b"")]);
    assert_eq!(refusal(&STABLE.sign(subject("1.0.0-beta.1", Channel::Stable), &odd)), Some(Refusal::BadManifest));
}

#[test]
fn signatures_are_for_one_kind_of_file() {
    let content = stable();
    let statement = serde_json::to_vec(&STABLE.statement(subject("1.0.0", Channel::Stable), &content)).unwrap();
    assert_eq!(refusal(&STABLE.sign_raw(&statement, INDEX, &content)), Some(Refusal::BadSignature));
    let index = STABLE.sign(Subject::Index { channel: Channel::Stable, serial: 1, expires: u64::MAX }, &content);
    assert_eq!(refusal(&index), Some(Refusal::Malformed));
}

#[test]
fn a_statement_has_one_form() {
    let content = stable();
    let plain = serde_json::to_string(&STABLE.statement(subject("1.0.0", Channel::Stable), &content)).unwrap();
    for odd in [plain.replacen('{', "{ ", 1), plain.replacen('{', "{\"note\":1,", 1)] {
        assert_eq!(refusal(&STABLE.sign_raw(odd.as_bytes(), PLUGIN, &content)), Some(Refusal::Malformed));
    }
}

#[test]
fn archives_hold_plain_files_of_a_sane_size() {
    let manifest = manifest("1.0.0", "stable");
    let with = |extra: &[(&str, &[u8])]| {
        let files = [&[("manifest.json", manifest.as_bytes()), ("main.js", b"".as_slice())], extra].concat();
        refusal(&STABLE.sign(subject("1.0.0", Channel::Stable), &archive(&files)))
    };
    assert_eq!(with(&[("assets/a.svg", b"")]), None);
    for name in ["../evil.js", "/etc/evil", "a/../../evil", "C:\\evil", "a//b", ".hidden", "a b"] {
        assert_eq!(with(&[(name, b"")]), Some(Refusal::BadFile), "{name}");
    }
    assert_eq!(with(&[("main.js", b"again")]), Some(Refusal::BadFile));
    // 401 MB of zeros pack into 2 MB.
    let zeros = vec![0; 401 << 20];
    assert_eq!(with(&[("assets/zeros", &zeros)]), Some(Refusal::TooLarge));
    assert_eq!(with(&[("locales/en.json", &zeros[..9 << 20])]), Some(Refusal::TooLarge));
    let names: Vec<_> = (0..5_001).map(|i| format!("assets/{i}")).collect();
    let many: Vec<_> = names.iter().map(|name| (name.as_str(), b"".as_slice())).collect();
    assert_eq!(with(&many), Some(Refusal::TooLarge));
    assert_eq!(refusal(&STABLE.sign(subject("1.0.0", Channel::Stable), &archive(&[]))), Some(Refusal::BadManifest));
}

/// What stands in for the blocks of a file, which are where its size comes from.
#[test]
fn files_are_cut_as_they_should_be() {
    let gzip = |size: usize| {
        let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gzip.write_all(&vec![7; size]).unwrap();
        gzip.finish().unwrap()
    };
    let manifest = manifest("1.0.0", "stable");
    let with = |extra: &[(&str, Vec<u8>)]| {
        let own = raw_archive(Vec::new()).len();
        let mut files = archive(&[("manifest.json", manifest.as_bytes()), ("main.js", b"")]);
        files.truncate(files.len() - own);
        files.extend(raw_archive(extra.iter().map(|(name, data)| (name.to_string(), data.clone())).collect()));
        open(&STABLE.sign(subject("1.0.0", Channel::Stable), &files), &KEYS)
    };
    let (full, rest) = (gzip(1 << 20), gzip(5));
    // More in it than it says, and less: found when it is read.
    let says = |packed: &[u8], size: u32| [&packed[..packed.len() - 4], &size.to_le_bytes()].concat();
    let package = with(&[
        ("assets/a", full.clone()),
        ("assets/a/1", full.clone()),
        ("assets/a/2", rest.clone()),
        ("assets/less", says(&rest, 6)),
        ("assets/more", says(&rest, 4)),
        ("assets/much-more", says(&full, 5)),
    ])
    .unwrap();
    assert_eq!(package.asset_size("a"), Some((2 << 20) + 5));
    assert!(package.asset("a").unwrap() == vec![7; (2 << 20) + 5]);
    assert_eq!(package.asset("b").unwrap_err().kind(), std::io::ErrorKind::NotFound);
    for lies in ["less", "more", "much-more"] {
        assert!(package.asset(lies).is_err(), "{lies}");
    }
    // A block that is larger than one, and no gzip at all.
    assert_eq!(with(&[("assets/a", gzip((1 << 20) + 1))]).unwrap_err().refusal, Refusal::BadFile);
    assert_eq!(with(&[("assets/a", b"short".to_vec())]).unwrap_err().refusal, Refusal::BadFile);
}

#[test]
fn links_in_an_archive_are_refused() {
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_ustar();
    header.set_entry_type(tar::EntryType::Symlink);
    header.set_size(0);
    tar.append_link(&mut header, "assets/link", "/etc/passwd").unwrap();
    let file = STABLE.sign(subject("1.0.0", Channel::Stable), &tar.into_inner().unwrap());
    assert_eq!(refusal(&file), Some(Refusal::BadFile));
}

#[test]
fn the_app_has_the_keys_of_both_channels() {
    assert!(!Keys::built_in().is_empty());
    let keys: serde_json::Value = serde_json::from_str(include_str!("../keys.json")).unwrap();
    for channel in ["beta", "stable"] {
        for algorithm in ["ML-DSA-87", "SLH-DSA-SHA2-256s"] {
            assert!(keys[channel][algorithm].as_object().is_some_and(|keys| !keys.is_empty()), "{channel} {algorithm}");
        }
    }
}

/// After a change of keys: `SIGNED="index.sctindex a.sctplug" cargo test -p
/// sctoolbox-plugins --features testing --test signing -- --ignored`, with
/// files the plugins repository has published.
#[test]
#[ignore = "needs published files"]
fn what_is_published_opens_with_the_apps_keys() {
    for path in std::env::var("SIGNED").unwrap().split(' ') {
        let (subject, content) =
            Keys::built_in().open(&std::fs::read(path).unwrap()).map(|(s, c)| (s, c.len())).unwrap();
        println!("{path}: {subject:?}, {content} bytes");
    }
}
