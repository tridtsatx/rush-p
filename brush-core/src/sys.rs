//! Platform abstraction facilities

#![allow(unused)]

#[cfg(unix)]
pub(crate) mod unix;
#[cfg(unix)]
pub(crate) use unix as platform;

#[cfg(windows)]
pub(crate) mod windows;
#[cfg(windows)]
pub(crate) use windows as platform;

#[cfg(target_family = "wasm")]
pub(crate) mod wasm;
#[cfg(target_family = "wasm")]
pub(crate) use wasm as platform;

#[cfg(not(unix))]
pub(crate) mod stubs;

#[cfg(any(unix, windows))]
pub(crate) mod hostname;
#[cfg(any(unix, windows))]
pub(crate) mod os_pipes;
#[cfg(any(unix, windows))]
pub mod tokio_process;
#[cfg(any(unix, windows))]
pub(crate) mod tokio_tasks;

pub mod fs;

pub use platform::async_pipe;
#[cfg(any(unix, windows))]
pub(crate) use platform::commands;
pub(crate) use platform::env;
pub use platform::fd;
pub use platform::input;
pub(crate) use platform::network;
pub(crate) use platform::pipes;
pub use platform::poll;
pub use platform::process;
pub use platform::resource;
pub use platform::signal;
pub(crate) use platform::tasks;
pub use platform::terminal;
pub(crate) use platform::users;

pub use platform::PlatformError;

#[cfg(windows)]
pub(crate) use windows::fd_pipes::map_fd_args;

/// Elsewhere than on Windows, a process takes the shell's descriptors as they are,
/// and its `/dev/fd/N` arguments name them.
#[cfg(not(windows))]
#[allow(
    clippy::unnecessary_wraps,
    clippy::needless_pass_by_ref_mut,
    reason = "matches the signature of the Windows version, which maps and can fail"
)]
pub(crate) const fn map_fd_args(
    _request: &mut crate::processes::LaunchRequest,
) -> std::io::Result<Option<()>> {
    Ok(None)
}
