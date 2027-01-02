//! The lists of advertisers, packed, and what Windows shows of the program's
//! file.

use flate2::{Compression, write::DeflateEncoder};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Write;
use std::path::Path;

/// Tells rules for what a page shows from those for what it loads.
const LOOKS: [&str; 4] = ["##", "#@#", "#?#", "#$#"];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=filters");
    println!("cargo:rerun-if-changed=build.rs");
    let mut rules = String::new();
    for name in ["easylist", "easyprivacy"] {
        let list = std::fs::read_to_string(format!("filters/{name}.txt"))?;
        let other = |line: &&str| line.starts_with(['!', '[']) || LOOKS.iter().any(|look| line.contains(look));
        for line in list.lines().filter(|line| !other(line)) {
            rules.push_str(line);
            rules.push('\n');
        }
    }
    let mut hash = DefaultHasher::new();
    rules.hash(&mut hash);
    println!("cargo:rustc-env=FILTERS={:016x}", hash.finish());
    let mut packed = DeflateEncoder::new(Vec::new(), Compression::best());
    packed.write_all(rules.as_bytes())?;
    std::fs::write(Path::new(&std::env::var("OUT_DIR")?).join("filters"), packed.finish()?)?;

    println!("cargo:rerun-if-changed=../../packaging/windows");
    #[cfg(windows)]
    {
        let mut file = winresource::WindowsResource::new();
        file.set_icon("../../packaging/windows/app.ico")
            .set_manifest_file("../../packaging/windows/program.manifest")
            .set("ProductName", "SCToolBox")
            .set("FileDescription", "SCToolBox web pages")
            .set("CompanyName", "xkeyC Studio")
            .set("LegalCopyright", "GPL-3.0-only")
            .set("OriginalFilename", "sctoolbox-web.exe");
        file.compile().expect("rc.exe of the Windows SDK is needed");
    }
    Ok(())
}
