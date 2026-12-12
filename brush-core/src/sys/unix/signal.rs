//! Signal processing utilities

use crate::{error, sys, traps};

pub use nix::sys::signal::Signal;

/// The signal raised when one of the shell's children exits.
pub const CHILD_SIGNAL: Option<Signal> = Some(Signal::SIGCHLD);

/// The signal raised when a builtin writes to a closed pipe.
pub(crate) const PIPE_SIGNAL: Option<Signal> = Some(Signal::SIGPIPE);

/// Native shell startup enables protection before any command can race a PIPE listener.
static PROTECT_PIPE_WRITES: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Keeps a synchronous write's PIPE local to its command, not the host's signal listener.
pub(crate) fn without_sigpipe<T>(
    write: impl FnOnce() -> std::io::Result<T>,
    short_write: impl FnOnce(&T) -> bool,
) -> std::io::Result<T> {
    use nix::sys::signal::{SigSet, SigmaskHow, pthread_sigmask};

    struct RestoreMask(SigSet);

    impl Drop for RestoreMask {
        fn drop(&mut self) {
            let _ = pthread_sigmask(SigmaskHow::SIG_SETMASK, Some(&self.0), None);
        }
    }

    fn pipe_pending() -> std::io::Result<bool> {
        let mut pending = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
        // SAFETY: sigpending initializes the provided signal set on success.
        if unsafe { libc::sigpending(pending.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: sigpending succeeded and SIGPIPE is a valid signal number.
        Ok(unsafe { libc::sigismember(pending.as_ptr(), libc::SIGPIPE) } == 1)
    }

    if !PROTECT_PIPE_WRITES.load(std::sync::atomic::Ordering::Acquire) {
        return write();
    }

    let mut pipe = SigSet::empty();
    pipe.add(Signal::SIGPIPE);
    let mut previous = SigSet::empty();
    pthread_sigmask(SigmaskHow::SIG_BLOCK, Some(&pipe), Some(&mut previous))?;
    let _restore = RestoreMask(previous);
    let pending = pipe_pending()?;
    let result = write();
    // A reader can close midway through a large write. Linux then raises PIPE
    // but returns a byte count; only the next write reports EPIPE.
    let broken = match &result {
        Err(error) => error.raw_os_error() == Some(libc::EPIPE),
        Ok(value) => short_write(value),
    };
    if broken && !pending {
        // Preserve a PIPE already pending before this write (e.g. an external kill).
        #[cfg(not(target_vendor = "apple"))]
        {
            let timeout = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            loop {
                // SAFETY: the set and timeout are initialized; no siginfo is requested.
                let waited = unsafe {
                    libc::sigtimedwait(pipe.as_ref(), std::ptr::null_mut(), &raw const timeout)
                };
                match nix::errno::Errno::result(waited) {
                    Ok(_) | Err(nix::errno::Errno::EAGAIN) => break,
                    Err(nix::errno::Errno::EINTR) => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
        // Darwin lacks sigtimedwait. Only wait after a native EPIPE with PIPE pending.
        #[cfg(target_vendor = "apple")]
        if result.is_err() && pipe_pending()? {
            pipe.wait()?;
        }
    }
    result
}

pub(crate) fn continue_process(pid: sys::process::ProcessId) -> Result<(), error::Error> {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), nix::sys::signal::SIGCONT)
        .map_err(|_errno| error::ErrorKind::FailedToSendSignal)?;
    Ok(())
}

/// Continues every process in a process group.
///
/// # Arguments
/// * `pgid` - The process group's ID.
pub(crate) fn continue_process_group(pgid: sys::process::ProcessId) -> Result<(), error::Error> {
    nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid), nix::sys::signal::SIGCONT)
        .map_err(|_errno| error::ErrorKind::FailedToSendSignal)?;
    Ok(())
}

/// Sends a signal to a specific process.
///
/// # Arguments
/// * `pid` - The process ID to send the signal to
/// * `signal` - The signal to send (must be a real signal, not a trap signal)
pub fn kill_process(
    pid: sys::process::ProcessId,
    signal: traps::TrapSignal,
) -> Result<(), error::Error> {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), real_signal(signal)?)
        .map_err(signal_error)?;

    Ok(())
}

/// Sends a signal to every process in a process group.
///
/// # Arguments
/// * `pgid` - The process group's ID.
/// * `signal` - The signal to send (must be a real signal, not a trap signal)
pub(crate) fn kill_process_group(
    pgid: sys::process::ProcessId,
    signal: traps::TrapSignal,
) -> Result<(), error::Error> {
    nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid), real_signal(signal)?)
        .map_err(|_errno| error::ErrorKind::FailedToSendSignal)?;

    Ok(())
}

/// Returns whether a stopped process sent the given signal must be continued for it to act on
/// it, as bash continues a stopped job sent SIGTERM or SIGHUP: some systems leave those pending
/// until then.
pub(crate) const fn continue_stopped_on(signal: traps::TrapSignal) -> bool {
    matches!(
        signal,
        traps::TrapSignal::Signal(Signal::SIGTERM | Signal::SIGHUP)
    )
}

fn real_signal(signal: traps::TrapSignal) -> Result<Signal, error::Error> {
    match signal {
        traps::TrapSignal::Signal(signal) => Ok(signal),
        traps::TrapSignal::Debug
        | traps::TrapSignal::Err
        | traps::TrapSignal::Exit
        | traps::TrapSignal::Return => {
            Err(error::ErrorKind::InvalidSignal(signal.to_string()).into())
        }
    }
}

/// Checks whether a specific process exists and can be signaled.
///
/// # Arguments
/// * `pid` - The process ID to signal-zero check.
pub fn check_signalable(pid: sys::process::ProcessId) -> Result<(), error::Error> {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).map_err(signal_error)?;
    Ok(())
}

/// Checks whether a process group exists and can be signaled.
///
/// # Arguments
/// * `pgid` - The process group's ID.
pub(crate) fn check_process_group_signalable(
    pgid: sys::process::ProcessId,
) -> Result<(), error::Error> {
    nix::sys::signal::killpg(nix::unistd::Pid::from_raw(pgid), None).map_err(signal_error)?;
    Ok(())
}

const fn signal_error(errno: nix::errno::Errno) -> error::ErrorKind {
    match errno {
        nix::errno::Errno::ESRCH => error::ErrorKind::NoSuchProcess,
        nix::errno::Errno::EPERM => error::ErrorKind::PermissionDenied,
        _ => error::ErrorKind::FailedToSendSignal,
    }
}

pub(crate) fn lead_new_process_group() -> Result<(), error::Error> {
    nix::unistd::setpgid(nix::unistd::Pid::from_raw(0), nix::unistd::Pid::from_raw(0))?;
    Ok(())
}

pub(crate) fn tstp_signal_listener() -> Result<tokio::signal::unix::Signal, error::Error> {
    let signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::from_raw(
        nix::libc::SIGTSTP,
    ))?;
    Ok(signal)
}

pub(crate) fn chld_signal_listener() -> Result<tokio::signal::unix::Signal, error::Error> {
    let signal = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())?;
    Ok(signal)
}

/// Waits for Ctrl-C without replacing an ignored SIGINT with Tokio's handler.
pub async fn await_ctrl_c() -> std::io::Result<()> {
    if is_ignored(Signal::SIGINT) {
        std::future::pending().await
    } else {
        tokio::signal::ctrl_c().await
    }
}

fn is_ignored(signal: Signal) -> bool {
    let mut action = std::mem::MaybeUninit::<nix::libc::sigaction>::uninit();
    // SAFETY: a null new action only queries the disposition, writing into `action`.
    if unsafe { nix::libc::sigaction(signal as i32, std::ptr::null(), action.as_mut_ptr()) } != 0 {
        return false;
    }
    // SAFETY: a successful sigaction query initialized `action`.
    unsafe { action.assume_init() }.sa_sigaction == nix::libc::SIG_IGN
}

/// The runtime ignores SIGPIPE before `main`. Remember the incoming disposition
/// without changing it, so a real inherited ignore is distinct from Rust's.
static PIPE_IGNORED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

// SAFETY: the loader calls this C function once before main. It only queries
// sigaction and stores the result in a statically initialized atomic.
#[used]
#[cfg_attr(
    target_vendor = "apple",
    unsafe(link_section = "__DATA,__mod_init_func")
)]
#[cfg_attr(not(target_vendor = "apple"), unsafe(link_section = ".init_array"))]
static CAPTURE_PIPE: extern "C" fn() = {
    extern "C" fn capture() {
        PIPE_IGNORED.store(
            is_ignored(Signal::SIGPIPE),
            std::sync::atomic::Ordering::Relaxed,
        );
    }
    capture
};

pub(crate) const fn terminal_stop_signals() -> u64 {
    (1 << Signal::SIGTSTP as i32) | (1 << Signal::SIGTTIN as i32) | (1 << Signal::SIGTTOU as i32)
}

/// Applies the shell's dispositions immediately before exec, in the child only.
pub(crate) fn set_child_dispositions((ignored, reset): (u64, u64)) -> std::io::Result<()> {
    for (mut mask, disposition) in [(ignored, libc::SIG_IGN), (reset, libc::SIG_DFL)] {
        while mask != 0 {
            let number = mask.trailing_zeros().cast_signed();
            mask &= mask - 1;
            if matches!(number, libc::SIGKILL | libc::SIGSTOP) {
                continue;
            }
            // SAFETY: SIG_IGN and SIG_DFL install no custom signal handler.
            if unsafe { libc::signal(number, disposition) } == libc::SIG_ERR {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

/// Signals ignored before the shell installs its own listeners.
pub(crate) fn inherited_ignored() -> u64 {
    PROTECT_PIPE_WRITES.store(true, std::sync::atomic::Ordering::Release);
    let mut ignored = 0;
    for signal in Signal::iterator() {
        let inherited = if signal == Signal::SIGPIPE {
            PIPE_IGNORED.load(std::sync::atomic::Ordering::Relaxed)
        } else {
            is_ignored(signal)
        };
        if inherited {
            ignored |= 1u64 << signal as i32;
        }
    }
    ignored
}

/// Passes every `signal` the process receives on to `target`, as long as the target is
/// there. `false` if the signal cannot be listened for (outside a runtime, or one the
/// system keeps for itself), and for `SIGCHLD`: every program here is a child of the one
/// process, subshells' included, so the system's says nothing about which shell's child
/// ended.
pub(crate) fn forward(
    signal: Signal,
    target: std::sync::Weak<crate::signals::SignalTarget>,
) -> bool {
    if signal == Signal::SIGCHLD {
        return false;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return false;
    };
    let kind = tokio::signal::unix::SignalKind::from_raw(signal as i32);
    let Ok(mut arrivals) = tokio::signal::unix::signal(kind) else {
        return false;
    };
    runtime.spawn(async move {
        while arrivals.recv().await.is_some() {
            let Some(target) = target.upgrade() else {
                break;
            };
            // A stop signal is refused: the process goes on, as an in-process shell must.
            target.receive(signal);
        }
    });
    true
}

/// The signals that end a shell whose `EXIT` trap bash still runs as they do: listened for
/// once a shell that takes in the process's signals has one.
pub(crate) const ENDING_SIGNALS: &[Signal] = &[
    Signal::SIGHUP,
    Signal::SIGTERM,
    Signal::SIGUSR1,
    Signal::SIGUSR2,
    Signal::SIGALRM,
];

/// Makes the process ignore `signal`, as the programs it starts then do too, or take the
/// signal's default action again. `false` if it cannot: `SIGCHLD` is never ignored, which
/// would lose the statuses of the shell's children.
pub(crate) fn set_ignored(signal: Signal, ignored: bool) -> bool {
    if signal == Signal::SIGCHLD {
        return false;
    }
    let handler = if ignored {
        nix::sys::signal::SigHandler::SigIgn
    } else {
        nix::sys::signal::SigHandler::SigDfl
    };
    // SAFETY: ignoring a signal or restoring its default action installs no handler.
    unsafe { nix::sys::signal::signal(signal, handler) }.is_ok()
}

/// Ends this process by `signal` with the signal's default action, so that its parent sees
/// the signal. Returns if that action doesn't end the process.
pub(crate) fn die_by(signal: Signal) {
    let default = nix::sys::signal::SigAction::new(
        nix::sys::signal::SigHandler::SigDfl,
        nix::sys::signal::SaFlags::empty(),
        nix::sys::signal::SigSet::empty(),
    );

    // SAFETY: restoring a signal's default action installs no handler. It fails for KILL
    // and STOP, whose action is always the default.
    let _ = unsafe { nix::sys::signal::sigaction(signal, &default) };
    let mut blocked = nix::sys::signal::SigSet::empty();
    blocked.add(signal);
    let _ = blocked.thread_unblock();
    let _ = nix::sys::signal::raise(signal);
}

pub(crate) fn mask_sigttou() -> Result<(), error::Error> {
    let ignore = nix::sys::signal::SigAction::new(
        nix::sys::signal::SigHandler::SigIgn,
        nix::sys::signal::SaFlags::empty(),
        nix::sys::signal::SigSet::empty(),
    );

    // SAFETY:
    // Setting the signal action should be safe here. The unsafe concerns
    // for calling `sigaction` are primarily around ensuring that any provided
    // signal handler functions are only performing operations that are
    // safe to do in a signal handler context. Here we are not providing
    // a custom handler, just asking the OS to ignore the signal.
    unsafe { nix::sys::signal::sigaction(nix::sys::signal::Signal::SIGTTOU, &ignore) }?;

    Ok(())
}

/// Returns whether the given child process has stopped, consuming its stop status, and leaving
/// other children's stops to whoever waits on them. On NetBSD and OpenBSD, where one child
/// can't be looked at (see `waitid_one`), any child's stop counts, as before.
///
/// # Arguments
///
/// * `pid` - The child's process ID.
pub(crate) fn poll_for_stopped_children(
    pid: sys::process::ProcessId,
) -> Result<bool, error::Error> {
    let mut found_stopped = false;

    loop {
        let wait_status = waitid_for(
            pid,
            nix::sys::wait::WaitPidFlag::WUNTRACED | nix::sys::wait::WaitPidFlag::WNOHANG,
        );
        match wait_status {
            Ok(nix::sys::wait::WaitStatus::Stopped(_stopped_pid, _signal)) => {
                found_stopped = true;
            }
            Ok(_) => break,
            Err(nix::errno::Errno::ECHILD) => break,
            Err(e) => return Err(e.into()),
        }
    }

    Ok(found_stopped)
}

/// Returns whether the given child process has stopped since that was last
/// reported. Doesn't reap the child if it has exited.
///
/// # Arguments
///
/// * `pid` - The child's process ID.
pub(crate) fn poll_for_stopped_child(pid: sys::process::ProcessId) -> Result<bool, error::Error> {
    let flags = nix::sys::wait::WaitPidFlag::WUNTRACED | nix::sys::wait::WaitPidFlag::WNOHANG;
    match waitid_one(pid, flags) {
        Ok(nix::sys::wait::WaitStatus::Stopped(..)) => Ok(true),
        Ok(_) | Err(nix::errno::Errno::ECHILD) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

#[cfg(not(any(target_os = "netbsd", target_os = "openbsd")))]
fn waitid_for(
    pid: sys::process::ProcessId,
    flags: nix::sys::wait::WaitPidFlag,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    waitid_one(pid, flags)
}

// There's no looking at one child on NetBSD/OpenBSD (see `waitid_one`), so look at any
// child, as before.
#[cfg(any(target_os = "netbsd", target_os = "openbsd"))]
fn waitid_for(
    _pid: sys::process::ProcessId,
    flags: nix::sys::wait::WaitPidFlag,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    waitid_all(flags)
}

#[cfg(not(any(target_os = "macos", target_os = "netbsd", target_os = "openbsd")))]
fn waitid_one(
    pid: sys::process::ProcessId,
    flags: nix::sys::wait::WaitPidFlag,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    nix::sys::wait::waitid(
        nix::sys::wait::Id::Pid(nix::unistd::Pid::from_raw(pid)),
        flags,
    )
}

// nix does not expose `waitid` on NetBSD/OpenBSD, and `waitpid` would reap a child
// that has exited, so don't look.
#[cfg(any(target_os = "netbsd", target_os = "openbsd"))]
#[allow(clippy::unnecessary_wraps, reason = "matches other platforms")]
const fn waitid_one(
    _pid: sys::process::ProcessId,
    _flags: nix::sys::wait::WaitPidFlag,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    Ok(nix::sys::wait::WaitStatus::StillAlive)
}

// nix does not expose `waitid` on NetBSD/OpenBSD; `waitpid` for any child is
// equivalent for the flags used here.
#[cfg(any(target_os = "netbsd", target_os = "openbsd"))]
fn waitid_all(
    flags: nix::sys::wait::WaitPidFlag,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    nix::sys::wait::waitpid(None, Some(flags))
}

//
// N.B. These functions were mostly copied from nix::sys::wait (https://github.com/nix-rust/nix, MIT license)
// to enable use of the `waitid` call on macOS. Ideally nix would expose it on macOS and we would
// remove this code.
//

#[cfg(target_os = "macos")]
fn waitid_one(
    pid: sys::process::ProcessId,
    flags: nix::sys::wait::WaitPidFlag,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    #[expect(clippy::cast_sign_loss, reason = "process IDs are positive")]
    waitid_macos(nix::libc::P_PID, pid as nix::libc::id_t, flags)
}

#[cfg(target_os = "macos")]
fn waitid_macos(
    idtype: nix::libc::idtype_t,
    id: nix::libc::id_t,
    flags: nix::sys::wait::WaitPidFlag,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    // SAFETY:
    // Code copied from nix::sys::wait implementation of waitid for other platforms.
    // The siginfo structure is valid when filled with zeroes. Memory is zeroed
    // rather than uninitialized, as not all platforms initialize the memory in
    // the StillAlive case.
    let mut siginfo: nix::libc::siginfo_t = unsafe { std::mem::zeroed() };

    // SAFETY:
    // Code copied from nix::sys::wait implementation of waitid for other platforms.
    nix::errno::Errno::result(unsafe {
        nix::libc::waitid(idtype, id, &raw mut siginfo, flags.bits())
    })?;

    siginfo_to_wait_status(siginfo)
}

#[cfg(target_os = "macos")]
fn siginfo_to_wait_status(
    siginfo: nix::libc::siginfo_t,
) -> Result<nix::sys::wait::WaitStatus, nix::errno::Errno> {
    // SAFETY:
    // Code copied from nix::sys::wait implementation of waitid for other platforms.
    let si_pid = unsafe { siginfo.si_pid() };
    if si_pid == 0 {
        return Ok(nix::sys::wait::WaitStatus::StillAlive);
    }

    let pid = nix::unistd::Pid::from_raw(si_pid);

    // SAFETY:
    // Code copied from nix::sys::wait implementation of waitid for other platforms.
    let si_status = unsafe { siginfo.si_status() };

    let status = match siginfo.si_code {
        nix::libc::CLD_EXITED => nix::sys::wait::WaitStatus::Exited(pid, si_status),
        nix::libc::CLD_KILLED | nix::libc::CLD_DUMPED => nix::sys::wait::WaitStatus::Signaled(
            pid,
            nix::sys::signal::Signal::try_from(si_status)?,
            siginfo.si_code == nix::libc::CLD_DUMPED,
        ),
        nix::libc::CLD_STOPPED => {
            nix::sys::wait::WaitStatus::Stopped(pid, nix::sys::signal::Signal::try_from(si_status)?)
        }
        nix::libc::CLD_CONTINUED => nix::sys::wait::WaitStatus::Continued(pid),
        _ => return Err(nix::errno::Errno::EINVAL),
    };

    Ok(status)
}

/// What a signal does to a shell that neither traps nor ignores it.
pub(crate) const fn default_action(signal: Signal) -> crate::signals::DefaultAction {
    use crate::signals::DefaultAction;
    match signal {
        Signal::SIGCHLD | Signal::SIGCONT | Signal::SIGURG | Signal::SIGWINCH => {
            DefaultAction::Ignore
        }
        Signal::SIGSTOP | Signal::SIGTSTP | Signal::SIGTTIN | Signal::SIGTTOU => {
            DefaultAction::Stop
        }
        _ => DefaultAction::Terminate,
    }
}

/// Whether the signal can be neither trapped nor ignored.
pub(crate) const fn is_uncatchable(signal: Signal) -> bool {
    matches!(signal, Signal::SIGKILL | Signal::SIGSTOP)
}
