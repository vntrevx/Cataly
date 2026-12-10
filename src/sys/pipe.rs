//! The Windows control transport. Its name is local, and its first instance is created with
//! an owner-only DACL before any peer can open it.

use std::io;
use std::os::windows::ffi::OsStrExt as _;
use std::path::Path;

use interprocess::os::windows::named_pipe::{PipeListenerOptions, pipe_mode::Bytes, tokio};
use interprocess::os::windows::security_descriptor::SecurityDescriptor;
use widestring::U16CString;

pub(crate) type Stream = tokio::PipeStream<Bytes, Bytes>;
pub(crate) type Listener = tokio::PipeListener<Bytes, Bytes>;
pub(crate) type Client = ::tokio::net::windows::named_pipe::NamedPipeClient;

fn name(path: &Path) -> io::Result<String> {
    let dir = path
        .parent()
        .ok_or_else(|| io::Error::other("the pipe path has no directory"))?;
    let prefix = super::fs::canonical_private_directory(dir)?;
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    hash.update(super::fs::owner_sid()?.as_bytes());
    hash.update(&[0]);
    for unit in prefix
        .join(path.file_name().unwrap_or_default())
        .as_os_str()
        .encode_wide()
    {
        hash.update(&unit.to_le_bytes());
    }
    Ok(format!(
        r"\\.\pipe\cataly-{}",
        super::hex(hash.finish().as_ref())
    ))
}

pub(crate) fn bind(path: &Path) -> io::Result<Listener> {
    let owner = super::fs::owner_sid()?;
    let sddl =
        U16CString::from_str(format!("O:{owner}D:P(A;;GA;;;{owner})")).map_err(io::Error::other)?;
    let descriptor = SecurityDescriptor::deserialize(&sddl)?;
    PipeListenerOptions::new()
        .path(name(path)?)
        .security_descriptor(Some(descriptor))
        .create_tokio_duplex::<Bytes>()
}

pub(crate) async fn connect(path: &Path) -> io::Result<Client> {
    use ::tokio::net::windows::named_pipe::ClientOptions;

    // The server may query caller identity, but cannot impersonate the connecting account.
    const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
    const PIPE_BUSY: i32 = 231;
    let name = name(path)?;
    let mut options = ClientOptions::new();
    options.security_qos_flags(SECURITY_IDENTIFICATION);
    let pipe = loop {
        match options.open(&name) {
            Err(e) if e.raw_os_error() == Some(PIPE_BUSY) => {
                ::tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            result => break result?,
        }
    };
    super::fs::check_private_handle(&pipe)?;
    Ok(pipe)
}

/// Gives the Windows OMP extension the same authenticated client as the CLI. The ready byte is
/// written only after the connected server's owner was checked. No launch proof is sent before it.
pub(crate) async fn bridge(path: &Path) -> io::Result<()> {
    use ::tokio::io::AsyncWriteExt as _;

    let pipe = ::tokio::time::timeout(std::time::Duration::from_secs(1), connect(path)).await??;
    let (mut input, mut output) = (::tokio::io::stdin(), ::tokio::io::stdout());
    let (mut read, mut write) = ::tokio::io::split(pipe);
    output.write_all(b"\n").await?;
    output.flush().await?;
    // Either side ending disposes of the pipe. The caller terminates the helper on close.
    ::tokio::select! {
        result = ::tokio::io::copy(&mut read, &mut output) => result.map(drop),
        result = ::tokio::io::copy(&mut input, &mut write) => result.map(drop),
    }
}
