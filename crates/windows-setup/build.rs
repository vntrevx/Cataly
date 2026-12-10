//! Embed the checkout's bootstrap verbatim; a separate build may use a local signed fixture.

use std::{env, fs, io, path::PathBuf};

fn main() -> io::Result<()> {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return Ok(());
    }
    println!("cargo:rerun-if-env-changed=CATALY_SETUP_FIXTURE_BOOTSTRAP");
    let script = env::var_os("CATALY_SETUP_FIXTURE_BOOTSTRAP")
        .map_or_else(|| PathBuf::from("../../install.ps1"), PathBuf::from);
    println!("cargo:rerun-if-changed={}", script.display());
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
        );
    }
    let out = env::var_os("OUT_DIR").ok_or_else(|| io::Error::other("OUT_DIR is missing"))?;
    fs::copy(script, PathBuf::from(out).join("install.ps1"))?;
    Ok(())
}
