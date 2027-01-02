//! What Windows shows of the program's file: its icon, its name and version,
//! and that it asks for no more rights than the user has.

fn main() {
    println!("cargo:rerun-if-changed=../../packaging/windows");
    #[cfg(windows)]
    {
        let mut file = winresource::WindowsResource::new();
        file.set_icon("../../packaging/windows/app.ico")
            .set_manifest_file("../../packaging/windows/program.manifest")
            .set("ProductName", "SCToolBox")
            .set("FileDescription", "SCToolBox")
            .set("CompanyName", "xkeyC Studio")
            .set("LegalCopyright", "GPL-3.0-only")
            .set("OriginalFilename", "SCToolBox.exe");
        file.compile().expect("rc.exe of the Windows SDK is needed");
    }
}
