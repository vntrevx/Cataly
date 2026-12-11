//! Embed the Windows icon and the checkout's bootstrap (or a local signed fixture).

use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::Command,
};

fn add_icon(out: &Path) -> io::Result<()> {
    let script = "setup.rc";
    println!("cargo:rerun-if-changed={script}");
    println!("cargo:rerun-if-changed=assets/cataly.ico");
    let (mut compiler, resource) = if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let target = env::var("TARGET").map_err(io::Error::other)?;
        let mut compiler = find_msvc_tools::find(&target, "rc.exe")
            .ok_or_else(|| io::Error::other("Cannot find rc.exe in the Windows SDK"))?;
        let resource = out.join("setup.res");
        compiler.args(["/nologo", "/fo"]).arg(&resource).arg(script);
        (compiler, resource)
    } else {
        let tool = if cfg!(windows) {
            "windres"
        } else {
            "x86_64-w64-mingw32-windres"
        };
        let mut compiler = Command::new(tool);
        let resource = out.join("setup.o");
        compiler
            .args(["--input", script, "--output-format=coff", "--output"])
            .arg(&resource);
        (compiler, resource)
    };
    let status = compiler.status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "Compiling {script} failed: {status}"
        )));
    }
    println!("cargo:rustc-link-arg={}", resource.display());
    Ok(())
}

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
    let out = PathBuf::from(out);
    fs::copy(script, out.join("install.ps1"))?;
    add_icon(&out)
}
