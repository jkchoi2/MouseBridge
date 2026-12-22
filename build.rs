// The program's version, with a fourth number Cargo's own version can't hold, for the code
// (MB_VERSION) and for the file's Properties in Windows (Details tab).

/// The fourth number of the version: raise it for a release that changes only a little.
const REVISION: u64 = 1;

fn main() {
    let part = |n: &str| std::env::var(n).unwrap().parse::<u64>().unwrap();
    let (major, minor, patch) = (part("CARGO_PKG_VERSION_MAJOR"), part("CARGO_PKG_VERSION_MINOR"), part("CARGO_PKG_VERSION_PATCH"));
    let version = format!("{major}.{minor}.{patch}.{REVISION}");
    println!("cargo:rustc-env=MB_VERSION={version}");
    println!("cargo:rerun-if-changed=build.rs");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        use winresource::{VersionInfo, WindowsResource};
        let packed = (major << 48) | (minor << 32) | (patch << 16) | REVISION;
        let mut res = WindowsResource::new();
        res.set("FileVersion", &version)
            .set("ProductVersion", &version)
            .set("FileDescription", "Mouse Bridge")
            .set("ProductName", "Mouse Bridge")
            .set("InternalName", "MouseBridge")
            .set("OriginalFilename", "MouseBridge.exe")
            .set("LegalCopyright", "MIT License")
            .set("Comments", "One mouse and keyboard for several Windows PCs")
            .set_version_info(VersionInfo::FILEVERSION, packed)
            .set_version_info(VersionInfo::PRODUCTVERSION, packed);
        if let Err(e) = res.compile() {
            panic!("Could not add the version to the program (is the Windows SDK installed?): {e}");
        }
    }
}
