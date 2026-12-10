//! Polling for input on Windows, for `read -t`.

use std::os::windows::io::AsRawHandle;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_CHAR, FILE_TYPE_PIPE, GetFileType};
use windows_sys::Win32::System::Console::GetConsoleMode;
use windows_sys::Win32::System::Pipes::PeekNamedPipe;
use windows_sys::Win32::System::Threading::WaitForSingleObject;

use crate::openfiles::OpenFile;

/// How often a pipe is checked for input while a read waits on it.
const PIPE_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Polls an open file for input with a timeout: `Ok(true)` once input (or the end of it) is
/// there, `Ok(false)` when the timeout elapses first. With a zero timeout it checks once.
///
/// Like on Unix, a regular file is always ready; so is the null device and anything that
/// isn't a pipe or a console.
///
/// # Arguments
///
/// * `file` - The open file to poll.
/// * `timeout` - Maximum time to wait.
pub fn poll_for_input(file: &OpenFile, timeout: Duration) -> std::io::Result<bool> {
    let handle: HANDLE = match file {
        OpenFile::Stdin(f) => f.as_raw_handle(),
        OpenFile::File(f) => f.as_raw_handle(),
        OpenFile::PipeReader(f) => f.as_raw_handle(),
        // A read from these doesn't wait on anything.
        OpenFile::Stdout(_)
        | OpenFile::Stderr(_)
        | OpenFile::PipeWriter(_)
        | OpenFile::Stream(_) => return Ok(true),
    };

    // SAFETY: `handle` stays open while `file` is borrowed.
    let file_type = unsafe { GetFileType(handle) };
    match file_type {
        FILE_TYPE_PIPE => Ok(poll_pipe(handle, timeout)),
        FILE_TYPE_CHAR if is_console(handle) => Ok(wait_for_console(handle, timeout)),
        _ => Ok(true),
    }
}

/// Waits for bytes in a pipe; a pipe whose writer is gone is ready too, its read gives EOF.
fn poll_pipe(handle: HANDLE, timeout: Duration) -> bool {
    let deadline = Instant::now().checked_add(timeout);
    loop {
        let mut available: u32 = 0;
        // SAFETY: `handle` is an open pipe; only the count of available bytes is asked for.
        let peeked = unsafe {
            PeekNamedPipe(
                handle,
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                &raw mut available,
                std::ptr::null_mut(),
            )
        };
        // A failed peek is a closed pipe, or an error the read itself reports.
        if peeked == 0 || available > 0 {
            return true;
        }

        let remaining = deadline.map_or(PIPE_POLL_INTERVAL, |deadline| {
            deadline.saturating_duration_since(Instant::now())
        });
        if remaining.is_zero() {
            return false;
        }

        // HACK: an anonymous pipe has no readiness notification on Windows (no overlapped I/O),
        // so a waiting read peeks at it every few milliseconds, only while it waits. Drop this
        // if the shell's pipes become overlapped named pipes: then wait on an event instead.
        std::thread::sleep(remaining.min(PIPE_POLL_INTERVAL));
    }
}

/// Whether `handle` is a console (rather than another character device, such as NUL).
fn is_console(handle: HANDLE) -> bool {
    let mut mode = 0;
    // SAFETY: `handle` is open; the call only writes the console mode.
    unsafe { GetConsoleMode(handle, &raw mut mode) != 0 }
}

/// Waits for console input. Any input event counts, as the read itself skips the rest.
fn wait_for_console(handle: HANDLE, timeout: Duration) -> bool {
    let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
    // SAFETY: `handle` is an open console input handle.
    unsafe { WaitForSingleObject(handle, millis) == WAIT_OBJECT_0 }
}
