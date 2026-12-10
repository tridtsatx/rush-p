//! Definition of shell behavior traits and defaults.

use std::borrow::Cow;
use std::path::Path;

use crate::{
    CommandArg, Shell, error, extensions, openfiles,
    processes::{ChildProcess, LaunchRequest},
    sys,
    tasks::TaskHandle,
};

/// Trait for static shell extensions. Collects all associated types needed to
/// instantiate a shell into a single containing struct.
pub trait ShellExtensions: Clone + Default + Send + Sync + 'static {
    /// Type of the error behavior implementation.
    type ErrorFormatter: ErrorFormatter;
    /// Type of the process launcher implementation.
    type ProcessLauncher: ProcessLauncher;
    /// Type of the task spawner implementation.
    type TaskSpawner: TaskSpawner;
    /// Type of the path mapper implementation.
    type PathMapper: PathMapper;
    /// Type of the process signaler implementation.
    type ProcessSignaler: ProcessSignaler;
    /// Type of the command policy implementation.
    type CommandPolicy: CommandPolicy;
}

/// Shell extensions implementation constructed from component types.
#[derive(Clone, Default)]
pub struct ShellExtensionsImpl<
    EF: ErrorFormatter = DefaultErrorFormatter,
    PL: ProcessLauncher = DefaultProcessLauncher,
    TS: TaskSpawner = DefaultTaskSpawner,
    PM: PathMapper = DefaultPathMapper,
    PS: ProcessSignaler = DefaultProcessSignaler,
    CP: CommandPolicy = DefaultCommandPolicy,
> {
    _marker: std::marker::PhantomData<(EF, PL, TS, PM, PS, CP)>,
}

impl<
    EF: ErrorFormatter,
    PL: ProcessLauncher,
    TS: TaskSpawner,
    PM: PathMapper,
    PS: ProcessSignaler,
    CP: CommandPolicy,
> ShellExtensions for ShellExtensionsImpl<EF, PL, TS, PM, PS, CP>
{
    type ErrorFormatter = EF;
    type ProcessLauncher = PL;
    type TaskSpawner = TS;
    type PathMapper = PM;
    type ProcessSignaler = PS;
    type CommandPolicy = CP;
}

/// Default shell extensions implementation.
/// This is a type alias for the most common shell configuration.
pub type DefaultShellExtensions = ShellExtensionsImpl;

/// Trait for defining shell error behaviors.
pub trait ErrorFormatter: Clone + Default + Send + Sync + 'static {
    /// Format the given error for display within the context of the provided shell.
    ///
    /// # Arguments
    ///
    /// * `error` - The error to format
    /// * `shell` - The shell context in which the error occurred.
    fn format_error(
        &self,
        error: &error::Error,
        shell: &Shell<impl extensions::ShellExtensions>,
    ) -> String {
        let _ = shell;
        std::format!("error: {error:#}\n")
    }
}

/// Default shell error behavior implementation.
#[derive(Clone, Default)]
pub struct DefaultErrorFormatter;

impl ErrorFormatter for DefaultErrorFormatter {}

/// Trait for launching the processes a shell runs.
///
/// These are the external programs that commands resolve to, once the shell has
/// set up everything they start with. A host provides its own launcher to launch
/// them some other way (e.g., in a sandbox, or where the platform can't start
/// processes).
///
/// # Limitations
///
/// Only processes the [`DefaultProcessLauncher`] starts (including for a host's
/// launcher that hands a request on to it) are native children of the shell.
/// Those a host's launcher makes itself, with [`ChildProcess::from_future`],
/// have no process ID, and so take no part in job control:
///
/// * `$!` expands to nothing for them, and `jobs -p` has no ID to list.
/// * `kill` can't signal them, and they can't be stopped (e.g., with Ctrl-Z) or
///   continued. The shell can only drop them, if [`LaunchRequest::kill_on_drop`]
///   asks it to.
/// * The shell doesn't forward signals to them: Ctrl-C reaches one only if it's
///   in the terminal's foreground process group. Waiting for one ends only when
///   its future does.
/// * They have no process group for others to join: under job control, each
///   pipeline stage after the first is asked to run in the shell's group
///   ([`ProcessGroup::Inherit`](crate::processes::ProcessGroup::Inherit)), not
///   the first stage's.
pub trait ProcessLauncher: Clone + Default + Send + Sync + 'static {
    /// Starts a process.
    ///
    /// The error starting it decides what the shell reports: one of kind
    /// [`std::io::ErrorKind::NotFound`] means the command could not be found
    /// (status 127); any other, that it could not be executed (status 126).
    ///
    /// Once started, the process's result is that of the future it was made
    /// from. If that future fails, the shell reports the error as it would any
    /// error running a command, and the command's status is 1.
    ///
    /// # Arguments
    ///
    /// * `request` - The process to start.
    fn spawn(&self, request: LaunchRequest) -> Result<ChildProcess, std::io::Error>;

    /// Replaces the shell's process with a new one, for `exec`. Returns only if
    /// that fails, with the reason why.
    ///
    /// By default, it fails as unsupported.
    ///
    /// # Arguments
    ///
    /// * `request` - The process to replace the shell's with.
    fn exec(&self, request: LaunchRequest) -> std::io::Error {
        let _ = request;
        std::io::ErrorKind::Unsupported.into()
    }

    /// Returns the launcher a background job's shell starts its processes with, so that
    /// [`Self::stop`] can end them together if a signal ends the job (e.g., `kill $!`).
    ///
    /// By default, this one.
    #[must_use]
    fn for_background_job(&self) -> Self {
        self.clone()
    }

    /// Ends the processes this launcher (one from [`Self::for_background_job`]) started
    /// that are still running, because `signal` ended their job's shell. The job ends when
    /// this does. Then, as in bash, the program a lone command (`prog &`) started gets the
    /// signal (through the [`ProcessSignaler`]); other processes of a job that runs shell
    /// code are left running, as bash leaves a subshell's children.
    ///
    /// By default, nothing is done here.
    ///
    /// # Arguments
    ///
    /// * `signal` - The signal that ended the job.
    fn stop(&self, signal: crate::traps::TrapSignal) -> impl Future<Output = ()> + Send {
        let _ = signal;
        std::future::ready(())
    }
}

/// Trait for sending signals to processes that are neither the shell's own nor its jobs':
/// `kill PID` for a process the shell knows nothing of.
///
/// A host whose platform has no signals provides one that does what it can: for example,
/// on Windows, ends the process for a signal that would end it, and refuses the others.
pub trait ProcessSignaler: Clone + Default + Send + Sync + 'static {
    /// Sends `signal` to process `pid`.
    ///
    /// By default, as the platform sends signals, where it has them.
    ///
    /// # Arguments
    ///
    /// * `pid` - The process ID.
    /// * `signal` - The signal to send.
    fn signal_process(
        &self,
        pid: sys::process::ProcessId,
        signal: crate::traps::TrapSignal,
    ) -> Result<(), error::Error> {
        sys::signal::kill_process(pid, signal)
    }

    /// Checks that process `pid` exists and could be sent a signal (`kill -0`).
    ///
    /// By default, as the platform checks, where it has signals.
    ///
    /// # Arguments
    ///
    /// * `pid` - The process ID.
    fn check_process(&self, pid: sys::process::ProcessId) -> Result<(), error::Error> {
        sys::signal::check_signalable(pid)
    }
}

/// Default process signaler implementation: the platform's signals.
#[derive(Clone, Default)]
pub struct DefaultProcessSignaler;

impl ProcessSignaler for DefaultProcessSignaler {}

/// Default process launcher implementation: launches native processes, where
/// the platform can start them. Elsewhere (e.g., on wasm), every launch fails as
/// unsupported.
#[derive(Clone, Default)]
pub struct DefaultProcessLauncher;

impl ProcessLauncher for DefaultProcessLauncher {
    fn spawn(&self, request: LaunchRequest) -> Result<ChildProcess, std::io::Error> {
        sys::process::spawn(request)
    }

    fn exec(&self, request: LaunchRequest) -> std::io::Error {
        sys::process::exec(request)
    }
}

/// Trait for starting the tasks a shell runs concurrently with itself (e.g.,
/// pipeline stages, asynchronous lists, and command and process substitutions).
///
/// By default, they run on tokio's runtime with [`tokio::spawn`], which needs
/// tokio to be driving the thread. A host provides its own spawner when
/// something else drives it: for example, a WASI 0.3 component, whose async
/// imports only make progress under the component's own executor, can start the
/// shell's tasks with [`tokio::task::spawn_local`] on a
/// [`tokio::task::LocalSet`] it drives from that executor.
pub trait TaskSpawner: Clone + Default + Send + Sync + 'static {
    /// Starts running a future concurrently with the caller.
    ///
    /// # Arguments
    ///
    /// * `future` - The future to run.
    fn spawn<F>(&self, future: F) -> TaskHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static;

    /// Starts running a future that may block the thread it runs on (e.g., with
    /// synchronous I/O), so that it doesn't hold up the caller where it can be
    /// avoided. The returned future yields the task's handle once the caller may
    /// go on: right away if the task runs elsewhere, or once it has finished if
    /// it can only run on the caller's thread.
    ///
    /// # Arguments
    ///
    /// * `future` - The future to run.
    fn spawn_blocking<F>(
        &self,
        future: F,
    ) -> impl Future<Output = TaskHandle<F::Output>> + Send + use<Self, F>
    where
        F: Future + Send + 'static,
        F::Output: Send + Sync + 'static;
}

/// Default task spawner implementation: runs tasks on tokio's runtime, with
/// blocking tasks on threads of their own where the platform has them.
#[derive(Clone, Default)]
pub struct DefaultTaskSpawner;

impl TaskSpawner for DefaultTaskSpawner {
    fn spawn<F>(&self, future: F) -> TaskHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        sys::tasks::spawn(future)
    }

    fn spawn_blocking<F>(
        &self,
        future: F,
    ) -> impl Future<Output = TaskHandle<F::Output>> + Send + use<F>
    where
        F: Future + Send + 'static,
        F::Output: Send + Sync + 'static,
    {
        sys::tasks::spawn_blocking(future)
    }
}

/// Trait for mapping the paths a script names to the host's own.
///
/// The shell asks it about every path it resolves itself: the target of `cd`, of a
/// redirection, of `source`, of a file test (`test -e`), and a command name that is a
/// path. A host whose file system lacks paths that scripts take for granted maps them:
/// for example, on Windows, `/tmp` to the user's temporary directory, and `/dev/zero`
/// to a [`Device`] the shell emulates.
///
/// Paths the shell handles itself are never mapped: `/dev/stdin`, `/dev/stdout`,
/// `/dev/stderr` and `/dev/fd/N`, while the descriptor is open in the shell. Nor are
/// the arguments of external commands and builtins: those are the host's to map, if it
/// wants to, in its launcher and its own builtins.
pub trait PathMapper: Clone + Default + Send + Sync + 'static {
    /// Maps a path as the script wrote it, before a relative one is made absolute
    /// against the working directory.
    ///
    /// By default, every path is left as it is.
    ///
    /// # Arguments
    ///
    /// * `path` - The path, as the script wrote it.
    fn map_path<'a>(&self, path: &'a Path) -> MappedPath<'a> {
        MappedPath::Path(Cow::Borrowed(path))
    }
}

/// What a [`PathMapper`] maps a path to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MappedPath<'a> {
    /// A path in the host's file system; a relative one is relative to the working
    /// directory.
    Path(Cow<'a, Path>),
    /// A device the host has no file for, which the shell emulates.
    Device(Device),
}

/// A character device the shell emulates for a host that has no file for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Device {
    /// Discards what is written; reads end at once (`/dev/null`).
    Null,
    /// Reads as endless zero bytes; discards what is written (`/dev/zero`).
    Zero,
    /// Reads as endless random bytes; discards what is written (`/dev/urandom`).
    Random,
}

impl Device {
    /// Opens the device, to be written (every device then discards what it gets) or
    /// read. Reading an endless one goes through a pipe that a thread keeps full until
    /// the last reader closes it; the thread blocks while nobody reads.
    pub fn open(self, for_writing: bool) -> Result<openfiles::OpenFile, std::io::Error> {
        if for_writing || self == Self::Null {
            return sys::fs::open_null().map_err(std::io::Error::other);
        }
        let fill: fn(&mut [u8]) = match self {
            Self::Null | Self::Zero => |_| (),
            Self::Random => rand::fill::<u8>,
        };
        let (reader, mut writer) = sys::pipes::pipe()?;
        std::thread::Builder::new()
            .name("rush-p device".into())
            .spawn(move || {
                use std::io::Write as _;
                let mut block = [0u8; 4096];
                // Ends with an error once the last reader is gone.
                loop {
                    fill(&mut block);
                    if writer.write_all(&block).is_err() {
                        break;
                    }
                }
            })?;
        Ok(reader.into())
    }
}

/// Default path mapper implementation: leaves every path as it is.
#[derive(Clone, Default)]
pub struct DefaultPathMapper;

impl PathMapper for DefaultPathMapper {}

/// Trait for judging what a script runs, before it runs.
///
/// The shell asks it about every simple command once its words are expanded, just
/// before the command runs, whether it's a builtin, a shell function, or an external
/// program; and about every file a redirection opens, before the file is opened (and so
/// before `>` truncates it). A host that runs scripts it doesn't fully trust (e.g., a
/// coding agent's) judges there what the script's text alone can't show: the value of
/// `rm -rf "$dir"`'s operand, or of `> "$log"`'s file.
///
/// A denied command or redirection doesn't run. The shell reports it as it reports any
/// failure ([`ErrorKind::DeniedByPolicy`](crate::ErrorKind::DeniedByPolicy), through the
/// [`ErrorFormatter`]): a denied command's status is 126, a denied redirection's 1, and
/// the script goes on as after any failed command (`set -e` ends it).
///
/// By default, everything is allowed.
pub trait CommandPolicy: Clone + Default + Send + Sync + 'static {
    /// Judges a simple command about to run.
    ///
    /// # Arguments
    ///
    /// * `command` - The command.
    fn check_command(&self, command: &PolicyCommand<'_>) -> Result<(), PolicyDenial> {
        let _ = command;
        Ok(())
    }

    /// Judges a file a redirection is about to open.
    ///
    /// # Arguments
    ///
    /// * `redirect` - The redirection.
    fn check_redirect(&self, redirect: &PolicyRedirect<'_>) -> Result<(), PolicyDenial> {
        let _ = redirect;
        Ok(())
    }
}

/// A simple command a [`CommandPolicy`] judges.
#[derive(Debug)]
#[non_exhaustive]
pub struct PolicyCommand<'a> {
    /// The command's words, expanded, its name first. A declaration builtin's
    /// assignments (`local x=1`) are [`CommandArg::Assignment`]s.
    pub args: &'a [CommandArg],
    /// The working directory the command runs in.
    pub working_dir: &'a Path,
}

/// A redirection a [`CommandPolicy`] judges.
#[derive(Debug)]
#[non_exhaustive]
pub struct PolicyRedirect<'a> {
    /// The file, expanded, as the script names it (before any [`PathMapper`] maps it).
    pub path: &'a Path,
    /// Whether the file is opened to be written (`>`, `>>`, `>|`, `<>`, `&>`), not only
    /// read (`<`).
    pub writes: bool,
    /// Whether opening the file empties it (`>`, `>|`, `&>`).
    pub truncates: bool,
    /// The working directory a relative path is relative to.
    pub working_dir: &'a Path,
}

/// Why a [`CommandPolicy`] denied a command or a redirection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyDenial {
    /// The reason, as the shell reports it after the command's name or the file's
    /// (`rm: denied by policy: <reason>`).
    pub reason: String,
}

impl PolicyDenial {
    /// Returns a denial for the given reason.
    ///
    /// # Arguments
    ///
    /// * `reason` - Why.
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

/// Default command policy implementation: allows everything.
#[derive(Clone, Default)]
pub struct DefaultCommandPolicy;

impl CommandPolicy for DefaultCommandPolicy {}

/// Trait for placeholder behavior (stub for future extension).
pub trait PlaceholderBehavior: Clone + Default + Send + Sync + 'static {}

/// Default placeholder implementation.
#[derive(Clone, Default)]
pub struct DefaultPlaceholder;

impl PlaceholderBehavior for DefaultPlaceholder {}
