//! Safe `rustix`-backed compatibility shim replacing legacy `xattr v0.2.3`
//! (transitively required by `gpui v0.2.2 -> gpui_http_client -> zed-async-tar`),
//! whose 2019 source referenced the removed Linux `libc::ENOATTR` alias.

#![forbid(unsafe_code)]

use std::{ffi::OsStr, io, path::Path};

/// Sets an extended filesystem attribute on `path` without following symlinks.
#[cfg(target_os = "linux")]
pub fn set<N, P>(path: P, name: N, value: &[u8]) -> io::Result<()>
where
    P: AsRef<Path>,
    N: AsRef<OsStr>,
{
    rustix::fs::lsetxattr(
        path.as_ref(),
        name.as_ref(),
        value,
        rustix::fs::XattrFlags::empty(),
    )
    .map_err(io::Error::from)
}

/// Windows stub matching `xattr` `unsupported` feature behavior.
#[cfg(target_os = "windows")]
pub fn set<N, P>(_path: P, _name: N, _value: &[u8]) -> io::Result<()>
where
    P: AsRef<Path>,
    N: AsRef<OsStr>,
{
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "POSIX xattrs are not supported on Windows",
    ))
}
