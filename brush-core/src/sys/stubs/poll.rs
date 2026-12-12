//! Stub file descriptor polling utilities for platforms without poll support.

use std::time::{Duration, Instant};

use crate::openfiles::OpenFile;

/// Reads a platform stream, whose implementation must return `WouldBlock` when empty.
pub fn read_ready(file: &mut OpenFile, buf: &mut [u8]) -> std::io::Result<usize> {
    std::io::Read::read(file, buf)
}

/// Lets a task feeding a nonblocking stream run before the next read attempt.
pub async fn wait_for_input(_file: &OpenFile, _deadline: Option<Instant>) -> std::io::Result<()> {
    tokio::task::yield_now().await;
    Ok(())
}

/// Stub implementation that always returns an unsupported error.
///
/// Timeout-based reading is not supported on this platform.
pub fn poll_for_input(_file: &OpenFile, _timeout: Duration) -> std::io::Result<bool> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "poll-based timeout is not supported on this platform",
    ))
}
