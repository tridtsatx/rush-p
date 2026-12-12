//! Signals on Windows, which has none of its own.
//!
//! The names and numbers a script uses are Linux's, so that `trap`, `kill -l` and
//! `kill -s` know them. Delivering one is the shell's own business (see
//! [`crate::signals`]) or its host's ([`crate::extensions::ProcessSignaler`]); there is
//! nothing to send them with here.

// Everything but the signals themselves is the stubs': nothing can be sent with them.
pub(crate) use crate::sys::stubs::signal::*;
pub use crate::sys::stubs::signal::{check_signalable, kill_process};
pub use tokio::signal::ctrl_c as await_ctrl_c;

use crate::error;
use crate::signals::DefaultAction;

macro_rules! signals {
    ($($name:ident = $number:literal,)*) => {
        /// A signal, by Linux's name and number.
        #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, PartialOrd, Ord)]
        #[repr(i32)]
        #[allow(
            clippy::upper_case_acronyms,
            clippy::enum_variant_names,
            reason = "the names scripts use, as nix names them on Unix"
        )]
        pub enum Signal {
            $(
                #[doc = concat!("`", stringify!($name), "`")]
                $name = $number,
            )*
        }

        const ALL: &[Signal] = &[$(Signal::$name,)*];

        impl Signal {
            /// Returns an iterator over all signals, in order of their numbers.
            pub fn iterator() -> impl Iterator<Item = Self> {
                ALL.iter().copied()
            }

            /// Returns the signal's name (`SIGTERM`).
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$name => stringify!($name),)*
                }
            }
        }
    };
}

signals! {
    SIGHUP = 1,
    SIGINT = 2,
    SIGQUIT = 3,
    SIGILL = 4,
    SIGTRAP = 5,
    SIGABRT = 6,
    SIGBUS = 7,
    SIGFPE = 8,
    SIGKILL = 9,
    SIGUSR1 = 10,
    SIGSEGV = 11,
    SIGUSR2 = 12,
    SIGPIPE = 13,
    SIGALRM = 14,
    SIGTERM = 15,
    SIGSTKFLT = 16,
    SIGCHLD = 17,
    SIGCONT = 18,
    SIGSTOP = 19,
    SIGTSTP = 20,
    SIGTTIN = 21,
    SIGTTOU = 22,
    SIGURG = 23,
    SIGXCPU = 24,
    SIGXFSZ = 25,
    SIGVTALRM = 26,
    SIGPROF = 27,
    SIGWINCH = 28,
    SIGIO = 29,
    SIGPWR = 30,
    SIGSYS = 31,
}

/// The signal raised when one of the shell's children exits.
pub const CHILD_SIGNAL: Option<Signal> = Some(Signal::SIGCHLD);

/// The signal raised when a builtin writes to a closed pipe.
pub(crate) const PIPE_SIGNAL: Option<Signal> = Some(Signal::SIGPIPE);

impl std::str::FromStr for Signal {
    type Err = error::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::iterator()
            .find(|signal| signal.as_str() == s)
            .ok_or_else(|| error::ErrorKind::InvalidSignal(s.into()).into())
    }
}

impl TryFrom<i32> for Signal {
    type Error = error::Error;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        Self::iterator()
            .find(|signal| *signal as i32 == value)
            .ok_or_else(|| error::ErrorKind::InvalidSignal(value.to_string()).into())
    }
}

/// What a signal does to a shell that neither traps nor ignores it.
pub(crate) const fn default_action(signal: Signal) -> DefaultAction {
    match signal {
        Signal::SIGCHLD | Signal::SIGCONT | Signal::SIGURG | Signal::SIGWINCH => {
            DefaultAction::Ignore
        }
        Signal::SIGSTOP | Signal::SIGTSTP | Signal::SIGTTIN | Signal::SIGTTOU => {
            DefaultAction::Stop
        }
        Signal::SIGHUP
        | Signal::SIGINT
        | Signal::SIGQUIT
        | Signal::SIGILL
        | Signal::SIGTRAP
        | Signal::SIGABRT
        | Signal::SIGBUS
        | Signal::SIGFPE
        | Signal::SIGKILL
        | Signal::SIGUSR1
        | Signal::SIGSEGV
        | Signal::SIGUSR2
        | Signal::SIGPIPE
        | Signal::SIGALRM
        | Signal::SIGTERM
        | Signal::SIGSTKFLT
        | Signal::SIGXCPU
        | Signal::SIGXFSZ
        | Signal::SIGVTALRM
        | Signal::SIGPROF
        | Signal::SIGIO
        | Signal::SIGPWR
        | Signal::SIGSYS => DefaultAction::Terminate,
    }
}

/// Whether the signal can be neither trapped nor ignored.
pub(crate) const fn is_uncatchable(signal: Signal) -> bool {
    matches!(signal, Signal::SIGKILL | Signal::SIGSTOP)
}

/// Passes the signals the process receives on to a shell: Windows has none to pass (a host
/// passes on its console's Ctrl events itself).
pub(crate) fn forward(
    _signal: Signal,
    _target: std::sync::Weak<crate::signals::SignalTarget>,
) -> bool {
    false
}

/// The signals listened for once a shell has an `EXIT` trap: Windows has none.
pub(crate) const ENDING_SIGNALS: &[Signal] = &[];

/// Makes the process ignore a signal: Windows has none to ignore.
pub(crate) const fn set_ignored(_signal: Signal, _ignored: bool) -> bool {
    false
}

/// Ends the process by a signal: Windows has none, so the shell's status (128+n) stands.
pub(crate) const fn die_by(_signal: Signal) {}
