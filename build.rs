//! Embed the versioned OMP bridge (IR req. 6). Raw Deflate has no file names or timestamps.

use std::io::Write;
use std::path::PathBuf;

use flate2::{Compression, write::DeflateEncoder};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo::rerun-if-changed=extension/cataly.ts");
    let source = include_str!("extension/cataly.ts");
    let (before, after) = source
        .split_once("const VERSION = \"0.0.0-source\";")
        .ok_or("missing OMP bridge version declaration")?;
    let out = PathBuf::from(std::env::var_os("OUT_DIR").ok_or("missing OUT_DIR")?);
    let file = std::fs::File::create(out.join("cataly.ts.deflate"))?;
    let mut bridge = DeflateEncoder::new(file, Compression::best());
    write!(
        bridge,
        "{before}const VERSION = \"{}\";{after}",
        env!("CARGO_PKG_VERSION")
    )?;
    bridge.finish()?;
    Ok(())
}
