fn main() {
    // screencapturekit's Swift code references @rpath/libswift_Concurrency.dylib,
    // which on macOS 13+ ships with the OS in /usr/lib/swift. The app adds this
    // rpath in src-tauri/build.rs; this does the same for this crate's own test
    // binaries, which otherwise abort at load ("Library not loaded").
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift");
    }
}
