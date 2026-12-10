pub use crate::sys::stubs::async_pipe;
pub(crate) mod commands;
pub(crate) mod env;
pub(crate) mod fd_pipes;
pub use crate::sys::stubs::fd;
pub(crate) mod fs;
pub(crate) use crate::sys::os_pipes as pipes;
pub use crate::sys::stubs::input;
pub(crate) mod network;
pub use crate::sys::stubs::poll;
pub use crate::sys::stubs::resource;

pub mod signal;

pub mod terminal;
pub use crate::sys::tokio_process as process;
pub(crate) use crate::sys::tokio_tasks as tasks;
pub(crate) mod users;

/// Platform-specific errors.
#[derive(Debug, thiserror::Error)]
pub enum PlatformError {}
