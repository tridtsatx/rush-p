//! Command output follows the destination, not the descriptor number. Only the
//! host's original output streams are tagged; a pipe or file opened by the shell
//! is ordinary data, even when it occupies descriptor 1 or 2.

use std::collections::HashMap;
use std::io::{self, Write};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::oneshot;

use super::{OpenFile, OpenFiles};
use crate::{extensions::TaskSpawner, sys, tasks::TaskHandle};

/// A host output stream with a byte budget shared by all its aliases in one command.
#[derive(Clone)]
pub struct OutputSink {
    pub(super) file: OpenFile,
    limit: usize,
    // None once the marker has been written; Some(0) is an exact fit.
    remaining: Arc<Mutex<Option<usize>>>,
}

impl OutputSink {
    fn new(file: OpenFile, limit: usize) -> Self {
        Self {
            file,
            limit,
            remaining: Arc::new(Mutex::new(Some(limit))),
        }
    }
}

impl Write for OutputSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut budget = self
            .remaining
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(left) = *budget {
            let keep = left.min(buf.len());
            self.file.write_all(&buf[..keep])?;
            if keep < buf.len() {
                writeln!(
                    self.file,
                    "\n[command output truncated at {} bytes]",
                    self.limit
                )?;
                *budget = None;
            } else {
                *budget = Some(left - keep);
            }
        }
        // Truncation is not a broken pipe. The producer must finish normally.
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl OpenFiles {
    pub(crate) fn limit_output(&mut self, limit: usize) {
        for fd in [Self::STDOUT_FD, Self::STDERR_FD] {
            if let Some(file) = self.remove_fd(fd) {
                self.set_fd(fd, OpenFile::Output(Box::new(OutputSink::new(file, limit))));
            }
        }
    }

    /// Renew the budget even for destinations inherited from a function or `exec N>&1`.
    pub(crate) fn start_command(&mut self, inherited: &Self) {
        let mut budgets = HashMap::new();
        let mut renew = |sink: &mut OutputSink| {
            let budget = budgets
                .entry(Arc::as_ptr(&sink.remaining))
                .or_insert_with(|| Arc::new(Mutex::new(Some(sink.limit))));
            sink.remaining = Arc::clone(budget);
        };
        for file in self.files.values_mut().flatten() {
            if let OpenFile::Output(sink) = file {
                renew(sink);
            }
        }
        for (fd, file) in inherited.iter_fds() {
            if let OpenFile::Output(sink) = file
                && !self.contains_fd(fd)
            {
                let mut sink = sink.clone();
                renew(&mut sink);
                self.set_fd(fd, OpenFile::Output(sink));
            }
        }
    }

    /// Native children need real descriptors. Give all aliases of one destination
    /// the same pipe, preserving write order (in particular for `2>&1`).
    pub(crate) fn pipe_outputs(
        &mut self,
        spawner: &impl TaskSpawner,
    ) -> io::Result<Vec<OutputDrain>> {
        let mut drains = Vec::new();
        let mut writers = HashMap::<_, OpenFile>::new();
        for file in self.files.values_mut().flatten() {
            let OpenFile::Output(sink) = file else {
                continue;
            };
            let key = Arc::as_ptr(&sink.remaining);
            if let Some(writer) = writers.get(&key) {
                *file = writer.clone();
                continue;
            }
            let (reader, writer) = sys::pipes::pipe()?;
            let writer = OpenFile::from(writer);
            writers.insert(key, writer.clone());
            let sink = std::mem::replace(file, writer);
            let (stop, done) = oneshot::channel();
            drains.push(OutputDrain {
                stop,
                task: spawner.spawn(drain(reader.into(), sink, done)),
            });
        }
        Ok(drains)
    }
}

pub(crate) struct OutputDrain {
    stop: oneshot::Sender<()>,
    task: TaskHandle<io::Result<()>>,
}

impl OutputDrain {
    pub(crate) async fn finish(self) -> io::Result<()> {
        drop(self.stop);
        self.task.await.map_err(io::Error::other)?
    }
}

/// Keep draining past the cap. On exit, consume data already in the pipe but
/// don't wait for EOF from a grandchild that inherited the writer.
async fn drain(
    mut reader: OpenFile,
    mut sink: OpenFile,
    mut done: oneshot::Receiver<()>,
) -> io::Result<()> {
    let mut buffer = [0; 8192];
    loop {
        let exited = !matches!(done.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        match sys::poll::read_ready(&mut reader, &mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                sink.write_all(&buffer[..n])?;
                if exited
                    && let OpenFile::Output(out) = &sink
                    && out
                        .remaining
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .is_none()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                if exited {
                    break;
                }
                tokio::select! {
                    _ = &mut done => (),
                    ready = sys::poll::wait_for_input(&reader, None) => ready?,
                }
            }
            Err(err) => return Err(err),
        }
    }
    sink.flush()
}

#[cfg(test)]
#[path = "sinks_tests.rs"]
#[allow(clippy::panic_in_result_fn, reason = "assertions in fallible tests")]
mod tests;
