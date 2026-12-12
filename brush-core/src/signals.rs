//! Signals sent to a shell, which it receives here rather than from the operating system.
//!
//! They come from `kill` naming the shell's own `$$` or `$BASHPID`, or a background job,
//! and from a host passing on what reaches its process: Windows' console Ctrl events, or
//! the system's signals ([`SignalTarget::receive_process_signals`]). The top-level shell is
//! known by its process ID. A subshell runs in the same process, so it
//! gets a pseudo process ID: an odd number above Linux's highest PID, never a real process's
//! on Linux (PIDs end at 2^22) or Windows (PIDs are multiples of 4).
//!
//! A signal acts as its disposition in the receiving shell says, as in bash:
//!
//! * trapped: it is pending until the shell's next check, after the pipeline running ends,
//!   where its trap runs; `wait` returns early for it with 128+n, except for `CHLD`
//!   outside POSIX mode;
//! * ignored (`trap '' SIG`): nothing;
//! * neither: its default. Most end the shell with status 128+n: at its next check, or at
//!   once if it is waiting, and its `EXIT` trap still runs. A few (`CHLD`, `WINCH`, ...)
//!   do nothing. Interactive shells ignore `QUIT` and `TERM`; `INT` ends the current
//!   command list and returns to the prompt. The stop signals
//!   are refused: an in-process shell cannot be stopped.

use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use crate::{error, sys};

/// What a signal does to a shell that neither traps nor ignores it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DefaultAction {
    /// Ends the shell, with status 128+n.
    Terminate,
    /// Nothing.
    Ignore,
    /// Stops the shell, which an in-process shell cannot do.
    Stop,
}

/// What a shell does with a signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposition {
    /// The signal's default action.
    Default,
    /// Its trap runs.
    Trapped,
    /// Nothing (`trap '' SIG`).
    Ignored,
}

/// The first pseudo process ID: odd, and above Linux's `PID_MAX_LIMIT` (2^22).
const FIRST_PSEUDO_PID: i32 = (1 << 22) + 1;

/// Pseudo process IDs handed out so far.
static PSEUDO_PIDS: AtomicU32 = AtomicU32::new(0);

/// Background jobs' shells, for `kill` to find one that has left the job table (`disown`).
/// A finished job's entry goes at the next registration.
static JOB_SHELLS: Mutex<Vec<Weak<SignalTarget>>> = Mutex::new(Vec::new());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A fresh pseudo process ID; they start over after `i32::MAX`.
fn pseudo_pid() -> sys::process::ProcessId {
    const COUNT: u32 = (i32::MAX - FIRST_PSEUDO_PID).cast_unsigned() / 2;
    let n = PSEUDO_PIDS.fetch_add(1, Ordering::Relaxed) % COUNT;
    FIRST_PSEUDO_PID + (2 * n).cast_signed()
}

/// The bit of a signal in a set.
fn bit(signal: sys::signal::Signal) -> u64 {
    u32::try_from(signal as i32)
        .ok()
        .and_then(|n| 1u64.checked_shl(n))
        .unwrap_or(0)
}

/// What the process does with the system's signals, once a shell takes them in
/// ([`SignalTarget::receive_process_signals`]).
#[derive(Default)]
struct ProcessSignals {
    /// Passed on to the shell: once listened for, a signal stays so for the process's life.
    forwarded: u64,
    /// Ignored by the process, and by the programs it starts.
    ignored: u64,
    /// Group sends awaiting delivery to the real shell process.
    group_sends: Vec<(sys::signal::Signal, tokio::sync::oneshot::Sender<()>)>,
}

#[derive(Default)]
struct State {
    /// Trapped signals received and not yet acted on.
    pending: u64,
    /// Unlike ordinary signals, a CHLD trap runs once per child, in a batch.
    children: usize,
    /// An asynchronous pipeline's wrapper is not itself a child of the script.
    background_pipeline: bool,
    /// A foreground stage shares the interactive shell's terminal, not its process.
    foreground_stage: bool,
    trapped: u64,
    ignored: u64,
    /// Ignores inherited on entry that this shell cannot change.
    ignored_on_entry: u64,
    /// A signal that ends the shell, not yet acted on.
    fatal: Option<sys::signal::Signal>,
    /// The signal that ended the shell, once acted on.
    ended_by: Option<sys::signal::Signal>,
}

/// Where a background job's shell reports the process ID of the program its command started.
pub(crate) type StartReport = tokio::sync::oneshot::Sender<Option<sys::process::ProcessId>>;

/// Where the signals sent to one shell (or subshell) arrive.
pub struct SignalTarget {
    pid: sys::process::ProcessId,
    /// For a background job's shell, until its command starts: takes the process ID of the
    /// program it started, or nothing if it runs something else (see `$!`).
    start_report: Mutex<Option<StartReport>>,
    /// The process ID reported through `start_report`, if any.
    started_pid: Mutex<Option<sys::process::ProcessId>>,
    /// The shell this one is a subshell of: `kill $$` in a subshell reaches it.
    parent: Option<Arc<Self>>,
    /// Zero for the shell's original group, otherwise the ID of an in-process job group.
    group: AtomicI32,
    /// Only on the root: the shells and programs that share this host, not other hosts.
    members: Mutex<Vec<Weak<Self>>>,
    programs: Mutex<Vec<(i32, i32)>>,
    state: Mutex<State>,
    /// An interactive shell's: `INT`, `QUIT` and `TERM` don't end it.
    interactive: AtomicBool,
    /// Whether the shell has an `EXIT` trap, for [`Self::receive_process_signals`].
    exit_trapped: AtomicBool,
    /// Once the shell takes in the process's signals: what the process does with them.
    process: Mutex<Option<ProcessSignals>>,
    /// Whether there is anything to act on: checked after every pipeline, without a lock.
    news: AtomicBool,
    notify: tokio::sync::Notify,
}

impl SignalTarget {
    fn new(pid: sys::process::ProcessId, parent: Option<Arc<Self>>, state: State) -> Arc<Self> {
        Arc::new(Self {
            pid,
            start_report: Mutex::new(None),
            started_pid: Mutex::new(None),
            group: AtomicI32::new(parent.as_ref().map_or(0, |p| p.group_id())),
            parent,
            members: Mutex::default(),
            programs: Mutex::default(),
            state: Mutex::new(state),
            interactive: AtomicBool::new(false),
            exit_trapped: AtomicBool::new(false),
            process: Mutex::new(None),
            news: AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
        })
    }

    /// The target of a top-level shell: the process's own ID.
    pub(crate) fn for_process() -> Arc<Self> {
        let pid = sys::process::ProcessId::try_from(sys::process::id()).unwrap_or(i32::MAX);
        Self::new(pid, None, State::default())
    }

    /// The target of a subshell of `parent`'s shell, with a pseudo process ID. Signals the
    /// parent ignores stay ignored; its traps are not the subshell's.
    pub(crate) fn for_subshell(parent: &Arc<Self>) -> Arc<Self> {
        let state = {
            let parent_state = lock(&parent.state);
            State {
                ignored: parent_state.ignored | parent_state.ignored_on_entry,
                foreground_stage: parent_state.foreground_stage,
                ignored_on_entry: parent_state.ignored_on_entry,
                ..State::default()
            }
        };
        let child = Self::new(pseudo_pid(), Some(parent.clone()), state);
        let mut members = lock(&parent.root().members);
        members.retain(|member| member.strong_count() > 0);
        members.push(Arc::downgrade(&child));
        drop(members);
        child
    }

    /// The shell's process ID (`$BASHPID`): real for a top-level shell, a pseudo one for a
    /// subshell.
    pub const fn pid(&self) -> sys::process::ProcessId {
        self.pid
    }

    /// Makes the shell report how its command starts ([`Self::report_start`]).
    pub(crate) fn expect_start_report(&self, report: StartReport) {
        *lock(&self.start_report) = Some(report);
    }

    /// Reports how a background job's command started, once: the process ID of the program
    /// it started, or `None` if it runs something else.
    pub(crate) fn report_start(&self, pid: Option<sys::process::ProcessId>) {
        let report = lock(&self.start_report).take();
        if let Some(report) = report {
            *lock(&self.started_pid) = pid;
            let _ = report.send(pid);
        }
    }

    /// The process ID of the program a background job's command started, if it did.
    pub(crate) fn started_pid(&self) -> Option<sys::process::ProcessId> {
        *lock(&self.started_pid)
    }

    /// Whether `signal` was ignored on process entry and cannot be trapped or reset.
    ///
    /// Recorded by [`Self::receive_process_signals`], and kept by subshells.
    pub fn ignored_on_entry(&self, signal: sys::signal::Signal) -> bool {
        lock(&self.state).ignored_on_entry & bit(signal) != 0
    }

    /// Records what the shell does with `signal`; the process follows, once the shell takes
    /// in its signals. Returns false for an ignore inherited on entry, which cannot change.
    pub(crate) fn set_disposition(
        self: &Arc<Self>,
        signal: sys::signal::Signal,
        disposition: Disposition,
    ) -> bool {
        let bit = bit(signal);
        let mut state = lock(&self.state);
        if state.ignored_on_entry & bit != 0 {
            // Bash's `trap - INT` restores interruption in this shell only. The
            // inherited ignore still prints and still applies to child programs.
            if signal as i32 == 2 && disposition == Disposition::Default {
                state.ignored &= !bit;
            }
            return false;
        }
        state.trapped &= !bit;
        state.ignored &= !bit;
        if Some(signal) == sys::signal::CHILD_SIGNAL {
            state.children = 0;
            state.pending &= !bit;
        }
        match disposition {
            Disposition::Default => {}
            Disposition::Trapped => state.trapped |= bit,
            Disposition::Ignored => state.ignored |= bit,
        }
        drop(state);
        self.follow_in_process(signal, disposition);
        true
    }

    /// Dispositions for a program run by this shell, independent of host listeners.
    pub(crate) fn program_dispositions(self: &Arc<Self>) -> (u64, u64) {
        let ignored = {
            let state = lock(&self.state);
            state.ignored | state.ignored_on_entry
        };
        let host_ignored = lock(&self.root().process).as_ref().map_or(0, |p| p.ignored);
        (ignored, host_ignored & !ignored)
    }

    /// Background commands without job control ignore INT and QUIT. Substitutions
    /// with job control ignore terminal stops instead.
    pub(crate) fn prepare_child(&self, background: bool, job_control: bool) {
        let mut state = lock(&self.state);
        if background {
            state.foreground_stage = false;
        }
        if background && !job_control {
            state.ignored |= (1 << 2) | (1 << 3);
        } else if job_control {
            state.ignored |= sys::signal::terminal_stop_signals();
        }
    }

    pub(crate) fn mark_foreground_stage(&self) {
        lock(&self.state).foreground_stage = true;
    }

    /// Marks the shell as interactive or not: an interactive one outlives `INT`, `QUIT` and
    /// `TERM` that it doesn't trap, as bash does.
    pub(crate) fn set_interactive(&self, interactive: bool) {
        self.interactive.store(interactive, Ordering::Relaxed);
    }

    /// Makes the signals the process receives from the system reach this shell as its
    /// dispositions call for, as they reach bash: a trapped one runs its trap, an ignored
    /// one is ignored by the process and the programs it starts, and one whose trap is reset
    /// acts as its default here. One the shell never traps or ignores keeps the system's
    /// default. For the top-level shell of a shell program; a host that embeds the shell
    /// passes on what it chooses through [`Self::send`] instead. Nothing on Windows, which
    /// has no signals.
    ///
    /// Ignores inherited on entry cannot be trapped or reset. Interactive shells instead
    /// restore defaults for those signals, except `INT`, `QUIT` and `TERM`.
    pub fn receive_process_signals(self: &Arc<Self>) {
        let mut process = lock(&self.process);
        if process.is_some() {
            return;
        }

        let mut ignored_on_entry = sys::signal::inherited_ignored();
        if self.interactive.load(Ordering::Relaxed) {
            // Interactive startup resets inherited ignores except its own special signals.
            for number in 1..64 {
                let bit = 1u64 << number;
                if ignored_on_entry & bit != 0
                    && !matches!(number, 2 | 3 | 15)
                    && let Ok(signal) = sys::signal::Signal::try_from(number)
                    && sys::signal::set_ignored(signal, false)
                {
                    ignored_on_entry &= !bit;
                }
            }
        }
        {
            let mut state = lock(&self.state);
            state.ignored_on_entry = ignored_on_entry;
            state.ignored |= ignored_on_entry;
            state.trapped &= !ignored_on_entry;
        }
        let mut forwarding = ProcessSignals {
            ignored: ignored_on_entry,
            ..ProcessSignals::default()
        };
        if self.interactive.load(Ordering::Relaxed)
            && let Ok(interrupt) = sys::signal::Signal::try_from(2)
            && ignored_on_entry & bit(interrupt) == 0
            && sys::signal::forward(interrupt, Arc::downgrade(self))
        {
            forwarding.forwarded |= bit(interrupt);
        }
        *process = Some(forwarding);
        drop(process);

        if self.exit_trapped.load(Ordering::Relaxed) {
            self.follow_exit_trap();
        }
        let state = lock(&self.state);
        let (trapped, ignored) = (state.trapped, state.ignored);
        drop(state);
        for (set, disposition) in [
            (trapped, Disposition::Trapped),
            (ignored, Disposition::Ignored),
        ] {
            for number in (0..64).filter(|n| set & (1u64 << n) != 0) {
                if let Ok(signal) = sys::signal::Signal::try_from(number) {
                    self.follow_in_process(signal, disposition);
                }
            }
        }
    }

    /// Listens for the signals that end the shell, once it has an `EXIT` trap, if it takes in
    /// the process's signals: bash runs the trap as one of them ends it (`HUP`, `TERM`,
    /// `USR1`, ...), where the system's default would end the process without it.
    pub(crate) fn follow_exit_trap(self: &Arc<Self>) {
        self.exit_trapped.store(true, Ordering::Relaxed);
        let mut guard = lock(&self.process);
        if let Some(process) = guard.as_mut() {
            for &signal in sys::signal::ENDING_SIGNALS {
                let bit = bit(signal);
                if (process.forwarded | process.ignored) & bit == 0
                    && sys::signal::forward(signal, Arc::downgrade(self))
                {
                    process.forwarded |= bit;
                }
            }
        }
        drop(guard);
    }

    /// Has the process treat `signal` as `disposition` says, if the shell takes in the
    /// process's signals: listened for once trapped, ignored by the process while ignored
    /// and not listened for, the system's default again once reset unless listened for.
    fn follow_in_process(self: &Arc<Self>, signal: sys::signal::Signal, disposition: Disposition) {
        let mut guard = lock(&self.process);
        let Some(process) = guard.as_mut() else {
            return;
        };
        let bit = bit(signal);
        match disposition {
            Disposition::Trapped => {
                if process.forwarded & bit == 0 {
                    if process.ignored & bit != 0 && sys::signal::set_ignored(signal, false) {
                        process.ignored &= !bit;
                    }
                    if sys::signal::forward(signal, Arc::downgrade(self)) {
                        process.forwarded |= bit;
                    }
                }
            }
            Disposition::Ignored => {
                if (process.forwarded | process.ignored) & bit == 0
                    && sys::signal::set_ignored(signal, true)
                {
                    process.ignored |= bit;
                }
            }
            Disposition::Default => {
                if process.ignored & bit != 0 && sys::signal::set_ignored(signal, false) {
                    process.ignored &= !bit;
                }
            }
        }
        drop(guard);
    }

    /// Reports one logical child, never a process-wide SIGCHLD. Children of the trap
    /// itself join the next batch rather than recursively calling the trap.
    pub(crate) fn child_completed(&self, in_handler: bool) {
        let Some(signal) = sys::signal::CHILD_SIGNAL else {
            return;
        };
        let mut state = lock(&self.state);
        let bit = bit(signal);
        if state.trapped & bit == 0 {
            return;
        }
        state.children += 1;
        if !in_handler {
            state.pending |= bit;
            drop(state);
            self.news.store(true, Ordering::Release);
            self.notify.notify_waiters();
        }
    }

    /// Takes the whole batch before running the first handler.
    pub(crate) fn take_children(&self) -> usize {
        let mut state = lock(&self.state);
        if let Some(signal) = sys::signal::CHILD_SIGNAL {
            state.pending &= !bit(signal);
        }
        let count = std::mem::take(&mut state.children);
        self.update_news(&state);
        drop(state);
        count
    }

    /// Sends `signal` to the shell. A stop signal is refused: there is no stopping a shell
    /// that runs in the same process as others.
    pub fn send(&self, signal: sys::signal::Signal) -> Result<(), error::Error> {
        // A CHLD without a child status to reap does not run a trap.
        if Some(signal) == sys::signal::CHILD_SIGNAL {
            return Ok(());
        }
        let bit = bit(signal);
        let catchable = !sys::signal::is_uncatchable(signal);
        let mut state = lock(&self.state);
        if catchable && state.ignored & bit != 0 {
            return Ok(());
        }
        if catchable && state.trapped & bit != 0 {
            state.pending |= bit;
        } else {
            match sys::signal::default_action(signal) {
                DefaultAction::Ignore => return Ok(()),
                DefaultAction::Stop => {
                    return Err(error::ErrorKind::NotSupportedOnThisPlatform(
                        "stopping a shell that runs in-process",
                    )
                    .into());
                }
                // Interactive INT unwinds the command list, not the shell (see `until_ended`).
                DefaultAction::Terminate
                    if self.interactive.load(Ordering::Relaxed)
                        && matches!(signal as i32, 3 | 15) =>
                {
                    return Ok(());
                }
                DefaultAction::Terminate => {
                    state.fatal.get_or_insert(signal);
                }
            }
        }
        drop(state);
        self.news.store(true, Ordering::Release);
        self.notify.notify_waiters();
        Ok(())
    }

    /// Whether a signal has arrived that the shell has not acted on.
    pub(crate) fn has_news(&self) -> bool {
        self.news.load(Ordering::Acquire)
    }

    fn update_news(&self, state: &State) {
        self.news.store(
            state.pending != 0 || state.fatal.is_some(),
            Ordering::Release,
        );
    }

    /// Takes the signal that ends the shell, if one has arrived.
    pub(crate) fn take_fatal(&self) -> Option<sys::signal::Signal> {
        let mut state = lock(&self.state);
        let fatal = state.fatal.take();
        if fatal.is_some() {
            state.ended_by = fatal;
        }
        self.update_news(&state);
        drop(state);
        fatal
    }

    /// The signal that ended the shell, if one did.
    pub(crate) fn ended_by(&self) -> Option<sys::signal::Signal> {
        lock(&self.state).ended_by
    }

    /// Ends the process by the signal that ended this shell, if one did, as bash ends itself:
    /// its parent then sees the signal rather than status 128+n. For a shell binary on its
    /// way out. Returns if no signal ended the shell, where signals are only emulated
    /// (Windows), or if the signal's default action doesn't end the process.
    pub fn end_process_as_killed(&self) {
        if let Some(signal) = self.ended_by() {
            sys::signal::die_by(signal);
        }
    }

    /// Takes the lowest-numbered trapped signal that has arrived and that `ready` accepts,
    /// if any; one it refuses stays pending.
    pub(crate) fn take_pending(
        &self,
        ready: impl Fn(sys::signal::Signal) -> bool,
    ) -> Option<sys::signal::Signal> {
        let mut state = lock(&self.state);
        let mut found = None;
        let mut left = state.pending;
        while left != 0 && found.is_none() {
            let number = left.trailing_zeros();
            left &= !(1u64 << number);
            match i32::try_from(number)
                .ok()
                .and_then(|n| sys::signal::Signal::try_from(n).ok())
            {
                Some(signal) if !ready(signal) => {}
                signal => {
                    state.pending &= !(1u64 << number);
                    found = signal;
                }
            }
        }
        self.update_news(&state);
        drop(state);
        found
    }

    /// The signal that would interrupt a wait now: one that ends the shell, or else the
    /// lowest-numbered pending one.
    fn interruption(&self, mask: u64) -> Option<sys::signal::Signal> {
        let state = lock(&self.state);
        if let Some(fatal) = state.fatal {
            return Some(fatal);
        }
        let pending = state.pending & mask;
        drop(state);
        if pending == 0 {
            return None;
        }
        i32::try_from(pending.trailing_zeros())
            .ok()
            .and_then(|n| sys::signal::Signal::try_from(n).ok())
    }

    async fn wait_for(&self, mask: u64) -> sys::signal::Signal {
        loop {
            let notified = self.notify.notified();
            let mut notified = std::pin::pin!(notified);
            // Registered before looking, so a signal sent in between still wakes it.
            notified.as_mut().enable();
            if let Some(signal) = self.interruption(mask) {
                return signal;
            }
            notified.await;
        }
    }

    /// Waits until a signal arrives that ends the shell; leaves it to be taken.
    pub async fn terminated(&self) -> sys::signal::Signal {
        self.wait_for(0).await
    }

    /// A signal already waiting to interrupt a builtin, without consuming it.
    pub fn pending_interrupt(&self) -> Option<sys::signal::Signal> {
        self.interruption(u64::MAX)
    }

    /// Waits until a signal arrives that the shell acts on (a trapped one, or one that ends
    /// it), as bash's `wait` does; leaves it to be taken.
    pub async fn interrupted(&self) -> sys::signal::Signal {
        self.wait_for(u64::MAX).await
    }

    /// Like [`Self::interrupted`], but a CHLD trap waits until input has been assigned.
    pub async fn input_interrupted(&self) -> sys::signal::Signal {
        let pending = self.wait_for(!sys::signal::CHILD_SIGNAL.map_or(0, bit));
        // Tokio's Ctrl-C listener survives a previous program wait. While input
        // blocks, it must not swallow an untrapped interrupt.
        if let Ok(interrupt) = sys::signal::Signal::try_from(2)
            && lock(&self.process)
                .as_ref()
                .is_some_and(|p| (p.forwarded | p.ignored) & bit(interrupt) == 0)
        {
            tokio::select! {
                signal = pending => signal,
                Ok(()) = sys::signal::await_ctrl_c() => {
                    let _ = self.send(interrupt);
                    interrupt
                }
            }
        } else {
            pending.await
        }
    }

    fn root(self: &Arc<Self>) -> &Arc<Self> {
        let mut root = self;
        while let Some(parent) = &root.parent {
            root = parent;
        }
        root
    }

    fn group_id(&self) -> i32 {
        self.group.load(Ordering::Relaxed)
    }

    /// Starts or joins the virtual process group of a job under job control.
    pub(crate) fn join_group(&self, group: i32) {
        self.group.store(group, Ordering::Relaxed);
    }

    /// Track programs individually when a kernel broadcast would hit an embedding
    /// host, or there is no native group (Windows and in-process job groups).
    pub(crate) fn track_program(
        self: &Arc<Self>,
        child: crate::processes::ChildProcess,
    ) -> crate::processes::ChildProcess {
        let Some(pid) = child.pid() else {
            return child;
        };
        let root = self.root();
        let native = sys::terminal::get_process_group_id().is_some();
        if !native && self.group_id() != 0 && lock(&self.start_report).is_some() {
            // A lone job is known as its program's PID, including as `-PGID`.
            self.join_group(pid);
        }
        let group = self.group_id();
        if group == 0 && native && lock(&root.process).is_some() {
            return child;
        }
        lock(&root.programs).push((group, pid));
        child.keep_until_exit(GroupProgram {
            shell: self.clone(),
            pid,
        })
    }

    /// Sends to the calling shell's group (`0`) or a named group (`-PGID`).
    /// With no signal, only checks the group. In an embedded shell, the host
    /// process and other embedded shells are never part of the broadcast.
    pub async fn signal_group(
        self: &Arc<Self>,
        operand: i32,
        signal: Option<sys::signal::Signal>,
        signaler: &impl crate::extensions::ProcessSignaler,
    ) -> Result<(), error::Error> {
        let root = self.root();
        let native = sys::terminal::get_process_group_id();
        let group = if operand == 0 {
            self.group_id()
        } else if operand.checked_neg() == Some(native.unwrap_or(root.pid)) {
            0
        } else {
            operand
                .checked_neg()
                .ok_or(error::ErrorKind::NoSuchProcess)?
        };

        // Take a snapshot before sending: a recipient may immediately leave the group.
        let members: Vec<_> = lock(&root.members)
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|target| target.group_id() == group)
            .collect();
        if group != 0 && members.is_empty() {
            return match signal {
                Some(signal) => {
                    signaler.signal_process(operand, crate::traps::TrapSignal::Signal(signal))
                }
                None => signaler.check_process(operand),
            };
        }
        let Some(signal) = signal else {
            return Ok(());
        };

        if group == 0 && native.is_some() && lock(&root.process).is_some() {
            root.broadcast_native(signal).await?;
        } else {
            let programs: Vec<_> = lock(&root.programs)
                .iter()
                .filter_map(|&(pgid, pid)| (pgid == group).then_some(pid))
                .collect();
            for pid in programs {
                // A group send succeeds if any member receives it, even if a program
                // has just exited or the host cannot send it that particular signal.
                let _ = signaler.signal_process(pid, crate::traps::TrapSignal::Signal(signal));
            }
            if group == 0 {
                root.send(signal)?;
            }
        }
        for member in members {
            // A program or pipeline replaces its job's shell. Its waiter must
            // survive to report what each stage actually did with the signal.
            if member.started_pid().is_none() && member.background_pipeline_owner().is_none() {
                member.send(signal)?;
            }
        }
        Ok(())
    }

    /// The kernel includes us in a real group send. Wait for our own listener
    /// before returning from `kill`, rather than emulating a second delivery.
    async fn broadcast_native(
        self: &Arc<Self>,
        signal: sys::signal::Signal,
    ) -> Result<(), error::Error> {
        let receipt = {
            let mut guard = lock(&self.process);
            let Some(process) = guard.as_mut() else {
                return Ok(());
            };
            if self.interactive.load(Ordering::Relaxed)
                && matches!(signal as i32, 2 | 3 | 15)
                && (process.forwarded | process.ignored) & bit(signal) == 0
                && sys::signal::forward(signal, Arc::downgrade(self))
            {
                process.forwarded |= bit(signal);
            }
            sys::signal::kill_process(0, crate::traps::TrapSignal::Signal(signal))?;
            let receipt = (process.forwarded & bit(signal) != 0).then(|| {
                let (tx, rx) = tokio::sync::oneshot::channel();
                process.group_sends.push((signal, tx));
                rx
            });
            drop(guard);
            receipt
        };
        if let Some(receipt) = receipt {
            let _ = receipt.await;
        } else {
            self.send(signal)?;
        }
        Ok(())
    }

    /// Acknowledge all waiting sends of this signal: the kernel may coalesce them.
    #[allow(dead_code, reason = "only Unix forwards process signals")]
    pub(crate) fn receive(&self, signal: sys::signal::Signal) {
        let mut process = lock(&self.process);
        if signal as i32 == 2 && self.interactive.load(Ordering::Relaxed) {
            for stage in lock(&self.members).iter().filter_map(Weak::upgrade) {
                if lock(&stage.state).foreground_stage {
                    let _ = stage.send(signal);
                }
            }
        }
        let _ = self.send(signal);
        if let Some(process) = process.as_mut() {
            for (_, tx) in process.group_sends.extract_if(.., |(s, _)| *s == signal) {
                let _ = tx.send(());
            }
        }
    }

    /// This shell's target or that of a shell it is a subshell of, by process ID.
    pub fn in_lineage(self: &Arc<Self>, pid: sys::process::ProcessId) -> Option<Arc<Self>> {
        let mut target = Some(self);
        while let Some(current) = target {
            if current.pid == pid {
                return Some(current.clone());
            }
            target = current.parent.as_ref();
        }
        None
    }

    /// The script owns each stage of `a | b &`, not the task waiting for them.
    pub(crate) fn background_pipeline_owner(&self) -> Option<&Self> {
        if lock(&self.state).background_pipeline {
            self.parent.as_deref()
        } else {
            None
        }
    }

    /// Registers a background job's shell, for [`Self::job_shell`].
    pub(crate) fn register_job_shell(self: &Arc<Self>, pipeline: bool) {
        lock(&self.state).background_pipeline = pipeline;
        let mut shells = lock(&JOB_SHELLS);
        shells.retain(|shell| shell.strong_count() > 0);
        shells.push(Arc::downgrade(self));
    }

    /// The shell of a running background job, by process ID, wherever its job is listed
    /// (or not, once disowned).
    pub fn job_shell(pid: sys::process::ProcessId) -> Option<Arc<Self>> {
        lock(&JOB_SHELLS)
            .iter()
            .filter_map(Weak::upgrade)
            .find(|shell| shell.pid == pid)
    }
}

/// Registration lasts only until the process exits or its wait is cancelled.
struct GroupProgram {
    shell: Arc<SignalTarget>,
    pid: i32,
}

impl Drop for GroupProgram {
    fn drop(&mut self) {
        lock(&self.shell.root().programs).retain(|&(_, pid)| pid != self.pid);
    }
}

/// Runs `body`, a shell's commands, until they end or a signal ends the shell.
///
/// A signal that ends the shell (`target`'s) ends `body` at once, at the await it waits at,
/// with status 128+n. A program it waits for is left running, as bash leaves one.
///
/// # Arguments
///
/// * `target` - Where the shell's signals arrive ([`crate::Shell::signals`]).
/// * `body` - The commands.
pub async fn until_ended(
    target: &SignalTarget,
    body: impl Future<Output = Result<crate::ExecutionResult, error::Error>>,
) -> Result<crate::ExecutionResult, error::Error> {
    let result = tokio::select! {
        biased;
        result = body => result,
        signal = target.terminated() => {
            let _ = target.take_fatal();
            Ok(killed_by(signal))
        }
    };
    if target.interactive.load(Ordering::Relaxed) {
        let mut state = lock(&target.state);
        if state.ended_by.is_some_and(|signal| signal as i32 == 2) {
            state.ended_by = None;
            drop(state);
            return Ok(crate::ExecutionExitCode::Interrupted.into());
        }
    }
    result
}

/// The result of a shell that a signal ended: status 128+n, leaving the shell.
pub fn killed_by(signal: sys::signal::Signal) -> crate::ExecutionResult {
    let code = u8::try_from(128 + signal as i32).unwrap_or(u8::MAX);
    let mut result = crate::ExecutionResult::new(code);
    result.next_control_flow = crate::results::ExecutionControlFlow::ExitShell;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signal(name: &str) -> sys::signal::Signal {
        name.parse().unwrap()
    }

    #[test]
    fn a_trapped_signal_waits_for_its_trap() {
        let target = SignalTarget::for_process();
        target.set_disposition(signal("SIGTERM"), Disposition::Trapped);
        target.send(signal("SIGTERM")).unwrap();
        assert!(target.has_news());
        assert_eq!(target.take_fatal(), None);
        assert_eq!(target.take_pending(|_| true), Some(signal("SIGTERM")));
        assert!(!target.has_news());
    }

    #[test]
    fn an_ignored_signal_does_nothing_and_kill_ignores_dispositions() {
        let target = SignalTarget::for_process();
        target.set_disposition(signal("SIGTERM"), Disposition::Ignored);
        target.set_disposition(signal("SIGKILL"), Disposition::Ignored);
        target.send(signal("SIGTERM")).unwrap();
        assert!(!target.has_news());
        target.send(signal("SIGKILL")).unwrap();
        assert_eq!(target.take_fatal(), Some(signal("SIGKILL")));
    }

    #[test]
    fn defaults_end_ignore_or_refuse() {
        let target = SignalTarget::for_process();
        target.send(signal("SIGCHLD")).unwrap();
        assert!(!target.has_news());
        assert!(target.send(signal("SIGSTOP")).is_err());
        target.send(signal("SIGUSR1")).unwrap();
        target.send(signal("SIGTERM")).unwrap();
        assert_eq!(target.take_fatal(), Some(signal("SIGUSR1")));
    }

    #[test]
    fn subshells_keep_ignored_signals_and_find_their_parents() {
        let parent = SignalTarget::for_process();
        parent.set_disposition(signal("SIGINT"), Disposition::Ignored);
        parent.set_disposition(signal("SIGTERM"), Disposition::Trapped);
        let child = SignalTarget::for_subshell(&parent);
        assert_ne!(child.pid(), parent.pid());
        assert_eq!(child.pid() % 2, 1);
        assert!(child.pid() > 1 << 22);
        child.send(signal("SIGINT")).unwrap();
        assert!(!child.has_news());
        child.send(signal("SIGTERM")).unwrap();
        assert_eq!(child.take_fatal(), Some(signal("SIGTERM")));
        let found = child.in_lineage(parent.pid()).unwrap();
        assert!(Arc::ptr_eq(&found, &parent));
    }

    #[tokio::test]
    async fn waits_end_when_a_signal_arrives() {
        let target = SignalTarget::for_process();
        target.set_disposition(signal("SIGHUP"), Disposition::Trapped);
        let sender = target.clone();
        let waiter = tokio::spawn(async move { target.interrupted().await });
        tokio::task::yield_now().await;
        sender.send(signal("SIGHUP")).unwrap();
        assert_eq!(waiter.await.unwrap(), signal("SIGHUP"));
    }
}
