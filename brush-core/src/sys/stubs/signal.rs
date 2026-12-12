//! Signal processing utilities

use crate::{error, sys, traps};

/// A stub enum representing system signals on unsupported platforms.
#[allow(unnameable_types)]
#[cfg_attr(windows, allow(dead_code, reason = "Windows has its own signals"))]
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Signal {}

/// No child signal on platforms without signals.
#[cfg(not(windows))]
pub const CHILD_SIGNAL: Option<Signal> = None;

/// No pipe signal on platforms without signals.
#[cfg(not(windows))]
pub(crate) const PIPE_SIGNAL: Option<Signal> = None;

/// Writes have no native signal to suppress on this platform.
pub(crate) fn without_sigpipe<T>(
    write: impl FnOnce() -> std::io::Result<T>,
    _short_write: impl FnOnce(&T) -> bool,
) -> std::io::Result<T> {
    write()
}

#[cfg_attr(windows, allow(dead_code, reason = "Windows has its own signals"))]
impl Signal {
    /// Returns an iterator over all possible signals.
    pub fn iterator() -> impl Iterator<Item = Self> {
        std::iter::empty()
    }

    /// Converts the signal into its corresponding name as a `&'static str`.
    pub const fn as_str(self) -> &'static str {
        ""
    }

    /// Creates a `Signal` from a string representation.
    pub fn from_str(s: &str) -> Result<Self, error::Error> {
        Err(error::ErrorKind::InvalidSignal(s.into()).into())
    }
}

impl TryFrom<i32> for Signal {
    type Error = error::Error;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        Err(error::ErrorKind::InvalidSignal(std::format!("{value}")).into())
    }
}

pub(crate) fn continue_process(_pid: sys::process::ProcessId) -> Result<(), error::Error> {
    Err(error::ErrorKind::NotSupportedOnThisPlatform("continuing process").into())
}

pub(crate) fn continue_process_group(_pgid: sys::process::ProcessId) -> Result<(), error::Error> {
    Err(error::ErrorKind::NotSupportedOnThisPlatform("continuing process group").into())
}

/// Checks whether a specific process exists and can be signaled.
///
/// This is a stub implementation that returns an error.
pub fn check_signalable(_pid: sys::process::ProcessId) -> Result<(), error::Error> {
    Err(error::ErrorKind::NotSupportedOnThisPlatform("checking process").into())
}

/// Sends a signal to a specific process.
///
/// This is a stub implementation that returns an error.
pub fn kill_process(
    _pid: sys::process::ProcessId,
    _signal: traps::TrapSignal,
) -> Result<(), error::Error> {
    Err(error::ErrorKind::NotSupportedOnThisPlatform("killing process").into())
}

pub(crate) fn check_process_group_signalable(
    _pgid: sys::process::ProcessId,
) -> Result<(), error::Error> {
    Err(error::ErrorKind::NotSupportedOnThisPlatform("checking process group").into())
}

pub(crate) fn kill_process_group(
    _pgid: sys::process::ProcessId,
    _signal: traps::TrapSignal,
) -> Result<(), error::Error> {
    Err(error::ErrorKind::NotSupportedOnThisPlatform("killing process group").into())
}

pub(crate) const fn continue_stopped_on(_signal: traps::TrapSignal) -> bool {
    false
}

pub(crate) fn lead_new_process_group() -> Result<(), error::Error> {
    Ok(())
}

pub(crate) struct FakeSignal {}

impl FakeSignal {
    fn new() -> Self {
        Self {}
    }

    pub async fn recv(&self) {
        futures::future::pending::<()>().await;
    }
}

pub(crate) fn tstp_signal_listener() -> Result<FakeSignal, error::Error> {
    Ok(FakeSignal::new())
}

pub(crate) fn chld_signal_listener() -> Result<FakeSignal, error::Error> {
    Ok(FakeSignal::new())
}

/// Waits for Ctrl-C; on this platform, it never arrives.
pub async fn await_ctrl_c() -> std::io::Result<()> {
    FakeSignal::new().recv().await;
    Ok(())
}

pub(crate) fn mask_sigttou() -> Result<(), error::Error> {
    Ok(())
}

pub(crate) fn poll_for_stopped_children(
    _pid: sys::process::ProcessId,
) -> Result<bool, error::Error> {
    Ok(false)
}

pub(crate) fn poll_for_stopped_child(_pid: sys::process::ProcessId) -> Result<bool, error::Error> {
    Ok(false)
}

/// Passes the signals the process receives on to a shell: there are none here.
#[allow(dead_code, reason = "unused where the platform has its own signals")]
pub(crate) fn forward(
    signal: Signal,
    _target: std::sync::Weak<crate::signals::SignalTarget>,
) -> bool {
    match signal {}
}

pub(crate) const fn terminal_stop_signals() -> u64 {
    0
}

/// Signals ignored on process entry: this platform has none.
pub(crate) const fn inherited_ignored() -> u64 {
    0
}

/// The signals listened for once a shell has an `EXIT` trap: there are none here.
#[allow(dead_code, reason = "unused where the platform has its own signals")]
pub(crate) const ENDING_SIGNALS: &[Signal] = &[];

/// Makes the process ignore a signal: there are none here.
#[allow(dead_code, reason = "unused where the platform has its own signals")]
pub(crate) const fn set_ignored(signal: Signal, _ignored: bool) -> bool {
    match signal {}
}

/// Ends the process by a signal: there are none here.
#[allow(dead_code, reason = "unused where the platform has its own signals")]
pub(crate) const fn die_by(signal: Signal) {
    match signal {}
}

/// What a signal does to a shell that neither traps nor ignores it.
#[allow(dead_code, reason = "unused where the platform has its own signals")]
pub(crate) const fn default_action(signal: Signal) -> crate::signals::DefaultAction {
    match signal {}
}

/// Whether the signal can be neither trapped nor ignored.
#[allow(dead_code, reason = "unused where the platform has its own signals")]
pub(crate) const fn is_uncatchable(signal: Signal) -> bool {
    match signal {}
}
