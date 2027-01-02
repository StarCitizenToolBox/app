//! The names of a frame's fields, from the SDK's schemas. Needs `protoc`, as
//! the SDK does.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=sdk/sc");
    println!("cargo:rerun-if-env-changed=PROTOC");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets it")).join("telemetry.bin");
    let protoc = std::env::var_os("PROTOC").unwrap_or_else(|| "protoc".into());
    let done = Command::new(protoc)
        .args(["--include_imports", "--include_source_info", "-Isdk", "sc/game/telemetry/v1/api.proto"])
        .arg(format!("--descriptor_set_out={}", out.display()))
        .status();
    assert!(done.is_ok_and(|status| status.success()), "protoc is needed: install it, or name it in PROTOC");
}
