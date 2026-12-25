//! Embed assets/app.ico as resource ID 1 (Gemini fix §5).
//! gnu target only: x86_64-w64-mingw32-windres -O coff assets/app.rc
//! -o OUT_DIR/app.res.o, linked directly via cargo:rustc-link-arg-bins
//! (the .o itself, never a .a archive).

use std::path::PathBuf;
use std::process::Command;

fn main() {
    let target = std::env::var("TARGET").unwrap_or_default();
    if !target.ends_with("windows-gnu") {
        return; // Linux tests / other targets: no resource embedding
    }
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let rc = manifest.join("assets").join("app.rc");
    let ico = manifest.join("assets").join("app.ico");
    println!("cargo:rerun-if-changed={}", rc.display());
    println!("cargo:rerun-if-changed={}", ico.display());
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("app.res.o");
    let status = Command::new("x86_64-w64-mingw32-windres")
        .args(["-O", "coff"])
        .arg(&rc)
        .arg("-o")
        .arg(&out)
        // windres resolves "app.ico" relative to the .rc location via -I
        .arg(format!("-I{}", manifest.join("assets").display()))
        .status()
        .expect("run x86_64-w64-mingw32-windres (Gemini fix §5)");
    assert!(status.success(), "windres failed embedding app.ico");
    println!("cargo:rustc-link-arg-bins={}", out.display());
}
