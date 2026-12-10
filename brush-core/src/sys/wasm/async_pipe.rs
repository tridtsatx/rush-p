//! Async pipe reading utilities for WASM.

use std::io::{self, Read};

use super::pipes::PipeReader;

pub(crate) struct AsyncPipeReader {
    inner: PipeReader,
}

impl AsyncPipeReader {
    #[allow(
        clippy::unnecessary_wraps,
        clippy::missing_const_for_fn,
        reason = "matches the signature on other platforms"
    )]
    pub(crate) fn new(reader: PipeReader) -> io::Result<Self> {
        Ok(Self { inner: reader })
    }

    /// Reads until all writers have closed the pipe, or `limit` bytes, yielding to
    /// other tasks (e.g., the one writing to the pipe) whenever the pipe is empty;
    /// then closes it.
    pub(crate) async fn read_to_end(mut self, limit: u64) -> io::Result<Vec<u8>> {
        let mut bytes = vec![];
        loop {
            let read = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
            match (&mut self.inner)
                .take(limit.saturating_sub(read))
                .read_to_end(&mut bytes)
            {
                Ok(_) => break,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    tokio::task::yield_now().await;
                }
                Err(err) => return Err(err),
            }
        }

        Ok(bytes)
    }
}
