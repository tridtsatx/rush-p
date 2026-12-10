//! Async pipe reading utilities for non-Unix platforms.
//!
//! Uses `spawn_blocking` internally for the I/O operation only,
//! not for the entire subshell execution.

use std::io::{self, Read};

pub(crate) struct AsyncPipeReader {
    inner: Option<std::io::PipeReader>,
}

impl AsyncPipeReader {
    pub(crate) fn new(fd: std::io::PipeReader) -> io::Result<Self> {
        Ok(Self { inner: Some(fd) })
    }

    /// Reads until all writers have closed the pipe, or `limit` bytes; then closes
    /// it.
    pub(crate) async fn read_to_end(mut self, limit: u64) -> io::Result<Vec<u8>> {
        let Some(reader) = self.inner.take() else {
            return Ok(Vec::new());
        };

        tokio::task::spawn_blocking(move || {
            let mut bytes = Vec::new();
            reader.take(limit).read_to_end(&mut bytes)?;
            Ok(bytes)
        })
        .await
        .map_err(io::Error::other)?
    }
}
