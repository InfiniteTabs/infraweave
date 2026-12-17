use std::path::{Path, PathBuf};

fn main() {
    let ver = std::env::var("VERSION").unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string());
    println!("cargo:rustc-env=APP_VERSION={}", ver);

    embed_vscode_extension();
}

/// Bakes the VS Code extension into the binary when it has been built. Without one the CLI still
/// builds: a Rust build must not depend on an npm build.
fn embed_vscode_extension() {
    println!("cargo:rerun-if-env-changed=INFRAWEAVE_VSIX");

    let candidate = std::env::var("INFRAWEAVE_VSIX")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../infraweave-frontend/vscode/infraweave.vsix")
        });

    let out = PathBuf::from(std::env::var("OUT_DIR").expect("cargo sets OUT_DIR"));
    if candidate.is_file() {
        println!("cargo:rerun-if-changed={}", candidate.display());
        std::fs::copy(&candidate, out.join("extension.vsix")).expect("could not copy the vsix");
        println!("cargo:rustc-cfg=has_vsix");
    }
}
