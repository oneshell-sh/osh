#![forbid(unsafe_code)]

//! Build script exporting Bash loadable symbols (`strmatch`) from the `osh` binary.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    match target_os.as_str() {
        "linux" | "freebsd" | "netbsd" | "openbsd" | "dragonfly" => {
            println!("cargo:rustc-link-arg-bin=osh=-Wl,--export-dynamic-symbol=strmatch");
        }
        "macos" | "ios" => {
            println!("cargo:rustc-link-arg-bin=osh=-Wl,-exported_symbol,_strmatch");
        }
        _ => {}
    }
}
