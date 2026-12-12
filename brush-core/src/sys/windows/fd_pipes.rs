//! `/dev/fd/N` arguments of a program, on Windows.
//!
//! A process substitution (`cmd <(list)`, `cmd >(list)`) expands to `/dev/fd/N`,
//! with the shell's end of a pipe at descriptor `N`. A Windows program can neither
//! open that path nor inherit descriptors past the standard three, so each such
//! argument naming a pipe end becomes a named pipe, `\\.\pipe\rush-p-<pid>-<n>`, that
//! a relay task joins to the shell's end, streaming as bash's pipe would. The
//! substituted list runs from the start, as in bash; only the relay waits for the
//! program to open the pipe.
//!
//! Many programs open a path once to look at it (`stat`) before they open it to
//! read or write, so the pipe always has a spare instance listening, and a client
//! that goes without reading (or writing) anything loses no data: the next one gets
//! it. A client that reads the first block is the reader; once it has everything, or
//! goes, the relay ends. A client that writes is the writer; the relay ends once it
//! goes.
//!
//! Relays wait for clients without blocking a thread (overlapped connects on tokio's
//! runtime). Once the program has exited, a relay still waiting for one stops: its
//! pipe closes, and so does its end of the substitution, so the list sees a closed
//! pipe as it would in bash.

use std::convert::Infallible;
use std::io::{Read as _, Write as _};
use std::os::windows::io::{AsHandle as _, AsRawHandle as _};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::oneshot;

use crate::{ShellFd, openfiles::OpenFile, processes::LaunchRequest};

/// The most a relay holds at a time.
const CHUNK: usize = 64 * 1024;

/// Stops, when dropped, the relays of a process's pipes that are waiting for a client.
pub(crate) struct FdPipes {
    _stop: Vec<oneshot::Sender<Infallible>>,
}

/// Turns the arguments of `request` that name a pipe end the shell has open
/// (`/dev/fd/N`) into named pipes relayed to it, and drops every pipe end past the
/// standard streams from the process's descriptors: a Windows program can't take
/// them. Returns what to keep until the process exits, if anything.
///
/// # Arguments
///
/// * `request` - The process to start.
pub(crate) fn map_fd_args(request: &mut LaunchRequest) -> std::io::Result<Option<FdPipes>> {
    let mut stop = Vec::new();
    for arg in &mut request.args {
        let Some(fd) = fd_path(arg) else {
            continue;
        };
        let (stop_tx, stop_rx) = oneshot::channel();
        let name = pipe_name();
        match request.open_files.try_fd(fd) {
            Some(OpenFile::PipeReader(reader)) => {
                let listener = Listener::new(name.clone(), false)?;
                tokio::spawn(feed(listener, Arc::clone(reader), stop_rx));
            }
            Some(OpenFile::PipeWriter(writer)) => {
                let listener = Listener::new(name.clone(), true)?;
                tokio::spawn(drain(listener, Arc::clone(writer), stop_rx));
            }
            Some(
                OpenFile::Stdin(_)
                | OpenFile::Stdout(_)
                | OpenFile::Stderr(_)
                | OpenFile::File(_)
                | OpenFile::Output(_)
                | OpenFile::Stream(_),
            )
            | None => continue,
        }
        stop.push(stop_tx);
        *arg = name;
    }

    let pipe_fds: Vec<ShellFd> = request
        .open_files
        .iter_fds()
        .filter(|(fd, file)| {
            *fd > 2 && matches!(file, OpenFile::PipeReader(_) | OpenFile::PipeWriter(_))
        })
        .map(|(fd, _)| fd)
        .collect();
    for fd in pipe_fds {
        request.open_files.remove_fd(fd);
    }

    Ok((!stop.is_empty()).then_some(FdPipes { _stop: stop }))
}

/// The descriptor `arg` names, if it's a `/dev/fd/N` path past the standard streams.
fn fd_path(arg: &str) -> Option<ShellFd> {
    let fd: ShellFd = arg.strip_prefix("/dev/fd/")?.parse().ok()?;
    (fd > 2).then_some(fd)
}

/// A pipe name no other pipe has: this process's ID and a count.
fn pipe_name() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    std::format!(r"\\.\pipe\rush-p-{}-{n}", std::process::id())
}

/// The server side of a named pipe: two instances listening, so that a client is
/// never turned away while the relay deals with the one before it.
struct Listener {
    name: String,
    /// Whether clients write (rather than read).
    inbound: bool,
    instances: [NamedPipeServer; 2],
}

impl Listener {
    fn new(name: String, inbound: bool) -> std::io::Result<Self> {
        let first = create(&name, inbound, true)?;
        let second = create(&name, inbound, false)?;
        Ok(Self {
            name,
            inbound,
            instances: [first, second],
        })
    }

    /// The next client, unless told to stop first (or the pipe fails); a new instance
    /// listens in its place.
    async fn accept(
        &mut self,
        stop: &mut oneshot::Receiver<Infallible>,
    ) -> Option<NamedPipeServer> {
        let [first, second] = &self.instances;
        let index = tokio::select! {
            connected = first.connect() => connected.ok().map(|()| 0),
            connected = second.connect() => connected.ok().map(|()| 1),
            _ = stop => None,
        }?;
        let fresh = create(&self.name, self.inbound, false).ok()?;
        self.instances
            .get_mut(index)
            .map(|instance| std::mem::replace(instance, fresh))
    }
}

/// A new instance of pipe `name`; `first` fails if another process has it already.
fn create(name: &str, inbound: bool, first: bool) -> std::io::Result<NamedPipeServer> {
    ServerOptions::new()
        .first_pipe_instance(first)
        .access_inbound(inbound)
        .access_outbound(!inbound)
        .create(name)
}

/// Waits until `client` has read everything written to it; false if it went first.
async fn read_all(client: &NamedPipeServer) -> bool {
    let Ok(handle) = client.as_handle().try_clone_to_owned() else {
        return false;
    };
    tokio::task::spawn_blocking(move || {
        // SAFETY: the handle is a pipe's, open until the closure returns.
        unsafe {
            windows_sys::Win32::Storage::FileSystem::FlushFileBuffers(handle.as_raw_handle()) != 0
        }
    })
    .await
    .unwrap_or(false)
}

/// Copies what `reader` gives to the client that reads it, until either is done.
async fn feed(
    mut listener: Listener,
    reader: Arc<std::io::PipeReader>,
    mut stop: oneshot::Receiver<Infallible>,
) {
    let mut block = vec![0u8; CHUNK];
    // What `block` holds that no client has taken yet.
    let mut held = 0;
    let mut at_end = false;
    let mut reading_client = false;
    while let Some(mut client) = listener.accept(&mut stop).await {
        loop {
            if held == 0 && !at_end {
                let reader = Arc::clone(&reader);
                let Ok((read, returned)) = tokio::task::spawn_blocking(move || {
                    let read = reader.as_ref().read(&mut block);
                    (read, block)
                })
                .await
                else {
                    return;
                };
                block = returned;
                match read {
                    Ok(0) | Err(_) => at_end = true,
                    Ok(read) => held = read,
                }
            }
            let Some(data) = block.get(..held).filter(|data| !data.is_empty()) else {
                // Everything is out: the reader is done, and any other client (one that
                // looks before it reads) finds the pipe empty.
                if reading_client {
                    return;
                }
                break;
            };
            let delivered =
                client.write_all(data).await.is_ok() && (reading_client || read_all(&client).await);
            if !delivered {
                if reading_client {
                    return;
                }
                // It went without reading: the block waits for the next client.
                break;
            }
            reading_client = true;
            held = 0;
        }
    }
}

/// Copies what the client that writes to the pipe writes to `writer`, until either
/// is done.
async fn drain(
    mut listener: Listener,
    writer: Arc<std::io::PipeWriter>,
    mut stop: oneshot::Receiver<Infallible>,
) {
    let mut block = vec![0u8; CHUNK];
    while let Some(mut client) = listener.accept(&mut stop).await {
        let mut wrote = false;
        loop {
            let read = match client.read(&mut block).await {
                Ok(0) | Err(_) => break,
                Ok(read) => read,
            };
            wrote = true;
            let writer = Arc::clone(&writer);
            let Ok((written, returned)) = tokio::task::spawn_blocking(move || {
                let written = block
                    .get(..read)
                    .map_or(Ok(()), |data| writer.as_ref().write_all(data));
                (written, block)
            })
            .await
            else {
                return;
            };
            block = returned;
            if written.is_err() {
                return;
            }
        }
        // A client that wrote nothing only looked: the writer is yet to come.
        if wrote {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fd_path() {
        assert_eq!(fd_path("/dev/fd/63"), Some(63));
        assert_eq!(fd_path("/dev/fd/3"), Some(3));
        assert_eq!(fd_path("/dev/fd/1"), None);
        assert_eq!(fd_path("/dev/fd/x"), None);
        assert_eq!(fd_path("/dev/fd/63/"), None);
        assert_eq!(fd_path("x/dev/fd/63"), None);
    }

    #[test]
    fn test_pipe_names_differ() {
        assert_ne!(pipe_name(), pipe_name());
    }
}
