//! Optional, one connection, one serving generation. No business-tool execution here.
mod frame;
mod protocol;
mod relay;
mod store;
#[cfg(windows)]
mod windows;
mod worker;

use std::{env, ffi::OsString, path::Path};

use anyhow::{bail, Context, Result};

fn main() -> Result<()> {
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [flag] if flag == "--version" => {
            println!("fastsh-mcp-shim {}", env!("CARGO_PKG_VERSION"));
        }
        [flag, path, cmd, version, digest, source] if flag == "--store" && cmd == "stage" => {
            let store = store::Store::open(Path::new(path), true)?;
            let record = store.stage(
                version.to_str().context("invalid version")?,
                digest.to_str().context("invalid SHA-256")?,
                Path::new(source),
            )?;
            println!(
                "staged fastsh {} revision {}",
                record.version, record.revision
            );
        }
        [flag, path, cmd, rest @ ..]
            if flag == "--store"
                && cmd == "mcp"
                && (rest.is_empty() || matches!(rest, [name, _] if name == "--root")) =>
        {
            let store = store::Store::open(Path::new(path), false)?;
            relay::serve(store, rest)?;
        }
        _ => bail!(
            "usage: fastsh-mcp-shim --store ABS_DIR stage VERSION SHA256 ABS_FASTSH_BINARY\n\
             or: fastsh-mcp-shim --store ABS_DIR mcp [--root PATH]"
        ),
    }
    Ok(())
}
