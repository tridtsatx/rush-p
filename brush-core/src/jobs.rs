//! Job management

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt::Display;
use std::sync::Arc;

use futures::FutureExt;

use crate::ExecutionResult;
use crate::error;
use crate::processes;
use crate::signals;
use crate::sys;
use crate::tasks;
use crate::trace_categories;
use crate::traps;

pub(crate) type JobResult = (Job, Result<ExecutionResult, error::Error>);

/// Manages the jobs that are currently managed by the shell.
#[derive(Default)]
pub struct JobManager {
    /// The jobs that are currently managed by the shell.
    pub jobs: Vec<Job>,

    /// Process substitutions can be waited for by PID, but aren't listed or numbered jobs.
    process_substitutions: Vec<Job>,

    /// In a subshell, its parent's jobs as they were when it started: `jobs` lists them, as
    /// bash's does in `$(jobs -p)` or `jobs | wc -l`, though the subshell can't wait for them.
    pub parent_jobs: Arc<Vec<JobListing>>,

    /// The process ID of the last background job started (`$!`), kept once the job is gone.
    last_background_pid: Option<sys::process::ProcessId>,

    /// The statuses of jobs that ended and left the table, by process ID: a later `wait PID`
    /// still reports one, again and again, as bash's does. Oldest first, at most
    /// [`FINISHED_STATUSES`].
    finished: std::collections::VecDeque<(sys::process::ProcessId, u8)>,
}

/// How many ended jobs' statuses are kept for `wait`; bash keeps about as many (`CHILD_MAX`).
const FINISHED_STATUSES: usize = 1024;

/// A job as `jobs` lists it, without the job itself.
#[derive(Clone, Debug)]
pub struct JobListing {
    /// The line `jobs` prints.
    pub line: String,
    /// The line `jobs -l` prints.
    pub long_line: String,
    /// The job's process ID, if known.
    pub pid: Option<sys::process::ProcessId>,
}

/// Jobs kept before finished ones that nobody waited for are let go.
const MAX_JOBS: usize = 1024;

/// Represents a task that is part of a job.
pub enum JobTask {
    /// An external process.
    External(processes::ChildProcess),
    /// An internal asynchronous task.
    Internal(tasks::TaskHandle<Result<ExecutionResult, error::Error>>),
}

/// Represents the result of waiting on a job task.
pub enum JobTaskWaitResult {
    /// The task has completed.
    Completed(ExecutionResult),
    /// The task was stopped.
    Stopped,
}

impl JobTask {
    /// Returns whether the task is an external process.
    pub const fn is_external(&self) -> bool {
        matches!(self, Self::External(_))
    }

    /// Waits for the task to complete. Returns the result of the wait.
    pub async fn wait(&mut self) -> Result<JobTaskWaitResult, error::Error> {
        match self {
            Self::External(process) => {
                let wait_result = process.wait().await?;
                match wait_result {
                    processes::ProcessWaitResult::Completed(result) => {
                        Ok(JobTaskWaitResult::Completed(result))
                    }
                    processes::ProcessWaitResult::Stopped => Ok(JobTaskWaitResult::Stopped),
                }
            }
            Self::Internal(handle) => Ok(JobTaskWaitResult::Completed(handle.await??)),
        }
    }

    /// Polls the task for completion. Returns `Some(result)` if the task has completed,
    /// or `None` if it is still running. The result is the execution result of the task.
    /// Behaves in a best-effort manner; if an internal error occurs during polling,
    /// it will return `None`.
    fn poll(&mut self) -> Option<Result<ExecutionResult, error::Error>> {
        match self {
            Self::External(process) => process.poll(),
            Self::Internal(handle) => {
                let checkable_handle = handle;
                checkable_handle.now_or_never().and_then(|r| r.ok())
            }
        }
    }
}

impl JobManager {
    /// Returns a new job manager.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a job to the job manager and marks it as the current job;
    /// returns a reference to the job.
    ///
    /// # Arguments
    ///
    /// * `job` - The job to add.
    #[allow(
        clippy::missing_panics_doc,
        reason = "push() guarantees the vector length is >= 1"
    )]
    pub fn add_as_current(&mut self, mut job: Job) -> &mut Job {
        // A script that starts jobs and never waits for them keeps a bounded table: as
        // bash forgets old statuses, the finished jobs go once there are too many.
        if self.jobs.len() >= MAX_JOBS {
            let _ = self.poll();
        }

        for j in &mut self.jobs {
            if matches!(j.annotation, JobAnnotation::Previous) {
                j.annotation = JobAnnotation::None;
            }
        }
        for j in &mut self.jobs {
            if matches!(j.annotation, JobAnnotation::Current) {
                j.annotation = JobAnnotation::Previous;
                break;
            }
        }

        // Numbers start over once the table is empty, as in bash; never reused while taken.
        let id = self.jobs.iter().map(|j| j.id).max().unwrap_or(0) + 1;
        job.id = id;
        job.annotation = JobAnnotation::Current;
        self.jobs.push(job);

        #[allow(clippy::unwrap_used, reason = "we just pushed an element")]
        self.jobs.last_mut().unwrap()
    }

    /// Tracks a process substitution without changing the numbered jobs or their annotations.
    pub(crate) fn add_process_substitution(&mut self, mut job: Job) {
        // Reap on every start, including in scripts that never run `jobs` or `wait`.
        let _ = self.poll_substitutions();
        // Internal wait IDs count down, independently of the visible job numbers.
        job.id = self
            .process_substitutions
            .last()
            .map_or(usize::MAX, |previous| previous.id - 1);
        self.last_background_pid = job.representative_pid();
        self.process_substitutions.push(job);
    }

    /// The IDs eligible for `wait`: all numbered jobs, and all process substitutions for
    /// `wait -n`, otherwise only the substitution that still supplies `$!`.
    ///
    /// # Arguments
    ///
    /// * `next` - Whether this is `wait -n`.
    pub fn wait_candidates(&mut self, next: bool) -> Vec<usize> {
        // Bare `wait -n` only considers substitutions still running when it starts.
        if next {
            let _ = self.poll_substitutions();
        }
        self.jobs
            .iter()
            .chain(
                self.process_substitutions
                    .iter()
                    .filter(|job| next || job.representative_pid() == self.last_background_pid),
            )
            .map(|job| job.id)
            .collect()
    }

    /// The internal wait ID of a child, including a process substitution.
    ///
    /// # Arguments
    ///
    /// * `pid` - The child's process ID.
    pub fn wait_id_by_pid(&self, pid: sys::process::ProcessId) -> Option<usize> {
        self.jobs
            .iter()
            .chain(&self.process_substitutions)
            .find(|job| job.representative_pid() == Some(pid))
            .map(|job| job.id)
    }

    /// The jobs as a subshell of this shell lists them (see [`Self::parent_jobs`]).
    #[must_use]
    pub fn for_subshell(&self) -> Self {
        let parent_jobs = if self.jobs.is_empty() {
            self.parent_jobs.clone()
        } else {
            Arc::new(self.jobs.iter().map(Job::listing).collect())
        };
        Self {
            jobs: Vec::new(),
            process_substitutions: Vec::new(),
            parent_jobs,
            last_background_pid: self.last_background_pid,
            finished: std::collections::VecDeque::new(),
        }
    }

    /// The status of a job that ended and left the table, by its process ID (`$!`), as
    /// `wait PID` reports it.
    pub fn finished_status(&self, pid: sys::process::ProcessId) -> Option<u8> {
        self.finished
            .iter()
            .rev()
            .find(|(ended, _)| *ended == pid)
            .map(|(_, status)| *status)
    }

    /// Keeps the status of a job leaving the table, for [`Self::finished_status`].
    fn remember(&mut self, pid: Option<sys::process::ProcessId>, status: u8) {
        let Some(pid) = pid else {
            return;
        };
        if self.finished.len() == FINISHED_STATUSES {
            self.finished.pop_front();
        }
        self.finished.push_back((pid, status));
    }

    /// Removes a job `wait` has reported, keeping its status for a later `wait PID`.
    ///
    /// # Arguments
    ///
    /// * `id` - The job's ID.
    /// * `status` - Its status.
    pub fn remove_waited(&mut self, id: usize, status: u8) -> Option<Job> {
        let job = self.remove(id)?;
        self.remember(job.representative_pid(), status);
        Some(job)
    }

    /// The process ID of the last background job started (`$!`), if any.
    pub const fn last_background_pid(&self) -> Option<sys::process::ProcessId> {
        self.last_background_pid
    }

    /// Records the process ID of a background job just started.
    pub(crate) const fn set_last_background_pid(&mut self, pid: Option<sys::process::ProcessId>) {
        self.last_background_pid = pid;
    }

    /// Returns the job with the given process ID (`$!` of the job), if any.
    ///
    /// # Arguments
    ///
    /// * `pid` - The process ID.
    pub fn job_by_pid(&mut self, pid: sys::process::ProcessId) -> Option<&mut Job> {
        self.jobs
            .iter_mut()
            .find(|j| j.representative_pid() == Some(pid))
    }

    /// Removes the job with the given ID from the table, without ending it; the most recent
    /// jobs left become the current and previous ones.
    ///
    /// # Arguments
    ///
    /// * `id` - The job's ID.
    pub fn remove(&mut self, id: usize) -> Option<Job> {
        if let Some(index) = self.jobs.iter().position(|j| j.id == id) {
            let job = self.jobs.remove(index);
            self.reannotate();
            Some(job)
        } else {
            let index = self.process_substitutions.iter().position(|j| j.id == id)?;
            Some(self.process_substitutions.remove(index))
        }
    }

    /// Makes the most recent job the current one and the one before it the previous one.
    fn reannotate(&mut self) {
        let count = self.jobs.len();
        for (index, job) in self.jobs.iter_mut().enumerate() {
            job.annotation = if index + 1 == count {
                JobAnnotation::Current
            } else if index + 2 == count {
                JobAnnotation::Previous
            } else {
                JobAnnotation::None
            };
        }
    }

    /// Returns the current job, if there is one.
    pub fn current_job(&self) -> Option<&Job> {
        self.jobs
            .iter()
            .find(|j| matches!(j.annotation, JobAnnotation::Current))
    }

    /// Returns a mutable reference to the current job, if there is one.
    pub fn current_job_mut(&mut self) -> Option<&mut Job> {
        self.jobs
            .iter_mut()
            .find(|j| matches!(j.annotation, JobAnnotation::Current))
    }

    /// Returns the previous job, if there is one.
    pub fn prev_job(&self) -> Option<&Job> {
        self.jobs
            .iter()
            .find(|j| matches!(j.annotation, JobAnnotation::Previous))
    }

    /// Returns a mutable reference to the previous job, if there is one.
    pub fn prev_job_mut(&mut self) -> Option<&mut Job> {
        self.jobs
            .iter_mut()
            .find(|j| matches!(j.annotation, JobAnnotation::Previous))
    }

    /// Tries to resolve the given job specification to a job.
    ///
    /// # Arguments
    ///
    /// * `job_spec` - The job specification to resolve.
    pub fn resolve_job_spec(&mut self, job_spec: &str) -> Option<&mut Job> {
        let remainder = job_spec.strip_prefix('%')?;

        match remainder {
            "%" | "+" => self.current_job_mut(),
            "-" => self.prev_job_mut(),
            s if s.chars().all(char::is_numeric) => {
                let id = s.parse::<usize>().ok()?;
                self.jobs.iter_mut().find(|j| j.id == id)
            }
            _ => {
                tracing::warn!(target: trace_categories::UNIMPLEMENTED, "unimplemented: job spec naming command: '{job_spec}'");
                None
            }
        }
    }

    /// Waits for all numbered jobs and the process substitution still supplying `$!`.
    pub async fn wait_all(&mut self) -> Result<Vec<Job>, error::Error> {
        for job in &mut self.jobs {
            // The caller wants the jobs, not their statuses: `wait` with no operands returns 0
            // whatever they were.
            let _ = job.wait().await?;
        }
        if let Some(index) = self
            .process_substitutions
            .iter()
            .position(|job| job.representative_pid() == self.last_background_pid)
        {
            let _ = self.process_substitutions[index].wait().await?;
            self.process_substitutions.remove(index);
        }
        // As bash's, it forgets every status kept for a later `wait PID` too.
        self.forget_finished();

        Ok(self.sweep_completed_jobs())
    }

    /// Discards the statuses kept for `wait PID` after a successful `wait` with no operands.
    pub fn forget_finished(&mut self) {
        let _ = self.poll_substitutions();
        self.finished.clear();
    }

    /// Waits for the first of the jobs with the given IDs to finish (`wait -n`); returns its
    /// ID and result, leaving it in the table. `None` if none of them is in the table.
    ///
    /// # Arguments
    ///
    /// * `ids` - The jobs' IDs.
    pub async fn wait_any(
        &mut self,
        ids: &[usize],
    ) -> Option<(usize, Result<ExecutionResult, error::Error>)> {
        if let &[id] = ids {
            let job = self
                .jobs
                .iter_mut()
                .chain(&mut self.process_substitutions)
                .find(|job| job.id == id)?;
            return Some((id, job.wait().await));
        }
        let waits: Vec<_> = self
            .jobs
            .iter_mut()
            .chain(&mut self.process_substitutions)
            .filter(|job| ids.contains(&job.id))
            .map(|job| {
                Box::pin(async move {
                    let id = job.id;
                    (id, job.wait().await)
                })
            })
            .collect();
        if waits.is_empty() {
            return None;
        }
        let (first, _, _) = futures::future::select_all(waits).await;
        Some(first)
    }

    /// Polls all managed jobs for completion.
    pub fn poll(&mut self) -> Result<Vec<JobResult>, error::Error> {
        self.poll_substitutions()?;
        let mut results = Vec::with_capacity(self.jobs.len());

        let mut i = 0;
        while i != self.jobs.len() {
            let pid = self.jobs[i].representative_pid();
            if let Some(result) = self.jobs[i].poll_done()? {
                let job = self.jobs.remove(i);
                if let Ok(result) = &result {
                    self.remember(pid, u8::from(result.exit_code));
                }
                results.push((job, result));
            } else if matches!(self.jobs[i].state, JobState::Done) {
                // TODO(jobs): This is a workaround to remove jobs that are done but for which we
                // don't know what happened.
                results.push((self.jobs.remove(i), Ok(ExecutionResult::success())));
            } else {
                i += 1;
            }
        }

        if !results.is_empty() {
            self.reannotate();
        }
        Ok(results)
    }

    /// Reaps hidden children without reporting them as numbered jobs.
    fn poll_substitutions(&mut self) -> Result<(), error::Error> {
        let mut index = 0;
        while index < self.process_substitutions.len() {
            if let Some(result) = self.process_substitutions[index].poll_done()? {
                let job = self.process_substitutions.remove(index);
                if let Ok(result) = result {
                    self.remember(job.representative_pid(), result.exit_code.into());
                }
            } else {
                index += 1;
            }
        }
        Ok(())
    }

    fn sweep_completed_jobs(&mut self) -> Vec<Job> {
        let mut completed_jobs = vec![];

        let mut i = 0;
        while i != self.jobs.len() {
            if self.jobs[i].tasks.is_empty() {
                completed_jobs.push(self.jobs.remove(i));
            } else {
                i += 1;
            }
        }

        if !completed_jobs.is_empty() {
            self.reannotate();
        }
        completed_jobs
    }
}

/// Represents the current execution state of a job.
#[derive(Clone)]
pub enum JobState {
    /// Unknown state.
    Unknown,
    /// The job is running.
    Running,
    /// The job is stopped.
    Stopped,
    /// The job has completed.
    Done,
}

impl Display for JobState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown => write!(f, "Unknown"),
            Self::Running => write!(f, "Running"),
            Self::Stopped => write!(f, "Stopped"),
            Self::Done => write!(f, "Done"),
        }
    }
}

/// Represents an annotation for a job.
#[derive(Clone)]
pub enum JobAnnotation {
    /// No annotation.
    None,
    /// The job is the current job.
    Current,
    /// The job is the previous job.
    Previous,
}

impl Display for JobAnnotation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => write!(f, ""),
            Self::Current => write!(f, "+"),
            Self::Previous => write!(f, "-"),
        }
    }
}

/// Encapsulates a set of processes managed by the shell as a single unit.
pub struct Job {
    /// The tasks that make up the job.
    tasks: VecDeque<JobTask>,

    /// The annotation of the job (e.g., current, previous).
    annotation: JobAnnotation,

    /// The shell-internal ID of the job.
    pub id: usize,

    /// The command line of the job.
    pub command_line: String,

    /// The current operational state of the job.
    pub state: JobState,

    /// The job's process ID, when the shell gave it one: a background job's (`$!`).
    pid: Option<sys::process::ProcessId>,

    /// The shell a background job runs in, which `kill` signals.
    shell: Option<Arc<signals::SignalTarget>>,
}

impl Display for Job {
    /// As `jobs` lists it: `[1]+  Running                    sleep 9 &`.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.fmt_listing(f, None, None)
    }
}

impl Job {
    /// Returns a new job object.
    ///
    /// # Arguments
    ///
    /// * `children` - The job's known child processes.
    /// * `command_line` - The command line of the job.
    /// * `state` - The current operational state of the job.
    pub(crate) fn new<I>(tasks: I, command_line: String, state: JobState) -> Self
    where
        I: IntoIterator<Item = JobTask>,
    {
        Self {
            id: 0,
            tasks: tasks.into_iter().collect(),
            annotation: JobAnnotation::None,
            command_line,
            state,
            pid: None,
            shell: None,
        }
    }

    /// Makes this the job of a background shell: it has that shell's process ID, until
    /// [`Self::set_pid`] gives it its program's, and `kill` signals that shell.
    #[must_use]
    pub(crate) fn in_shell(mut self, shell: Arc<signals::SignalTarget>) -> Self {
        self.pid = Some(shell.pid());
        self.shell = Some(shell);
        self
    }

    /// The process ID of the program a background job runs on its own (`prog &`), if it
    /// is that kind of job.
    pub fn program_pid(&self) -> Option<sys::process::ProcessId> {
        let shell = self.shell.as_ref()?;
        self.pid.filter(|pid| *pid != shell.pid())
    }

    /// Gives the job the process ID of the program its shell started.
    pub(crate) const fn set_pid(&mut self, pid: sys::process::ProcessId) {
        self.pid = Some(pid);
    }

    /// Lists the job as `jobs` does, with `pid` (`jobs -l`) or without, and with `state`
    /// in place of the job's own (a finished job's outcome).
    fn fmt_listing(
        &self,
        f: &mut impl std::fmt::Write,
        pid: Option<sys::process::ProcessId>,
        state: Option<&str>,
    ) -> std::fmt::Result {
        let mark = match self.annotation {
            JobAnnotation::Current => '+',
            JobAnnotation::Previous => '-',
            JobAnnotation::None => ' ',
        };
        let running = state.is_none() && matches!(self.state, JobState::Running);
        let state = state.map_or_else(|| self.state.to_string(), str::to_owned);
        let ampersand = if running && self.shell.is_some() {
            " &"
        } else {
            ""
        };
        match pid {
            Some(pid) => write!(f, "[{}]{mark} {pid} ", self.id)?,
            None => write!(f, "[{}]{mark}  ", self.id)?,
        }
        write!(f, "{state:<27}{}{ampersand}", self.command_line)
    }

    /// Lists the job as `jobs -l` does, with its process ID.
    pub fn to_long_string(&self) -> String {
        let mut line = String::new();
        let _ = self.fmt_listing(&mut line, self.representative_pid().or(Some(0)), None);
        line
    }

    /// Lists the job as `jobs` does, with `state` in place of its own: a finished job's
    /// outcome (`Done`, `Exit 3`, `Terminated`).
    ///
    /// # Arguments
    ///
    /// * `state` - The state to show.
    /// * `long` - Whether to show the process ID too (`jobs -l`).
    pub fn to_string_with_state(&self, state: &str, long: bool) -> String {
        let pid = long.then(|| self.representative_pid().unwrap_or(0));
        let mut line = String::new();
        let _ = self.fmt_listing(&mut line, pid, Some(state));
        line
    }

    /// The job as a subshell's `jobs` lists it.
    fn listing(&self) -> JobListing {
        JobListing {
            line: self.to_string(),
            long_line: self.to_long_string(),
            pid: self.representative_pid(),
        }
    }

    /// Returns a pid-style string for the job.
    pub fn to_pid_style_string(&self) -> String {
        let display_pid = self
            .representative_pid()
            .map_or(Cow::Borrowed("<pid unknown>"), |pid| {
                Cow::Owned(pid.to_string())
            });
        std::format!("[{}]{}\t{}", self.id, self.annotation, display_pid)
    }

    /// Returns the annotation of the job.
    pub fn annotation(&self) -> JobAnnotation {
        self.annotation.clone()
    }

    /// Returns the command name of the job.
    pub fn command_name(&self) -> &str {
        self.command_line
            .split_ascii_whitespace()
            .next()
            .unwrap_or_default()
    }

    /// Returns whether the job is the current job.
    pub const fn is_current(&self) -> bool {
        matches!(self.annotation, JobAnnotation::Current)
    }

    /// Returns whether the job is the previous job.
    pub const fn is_prev(&self) -> bool {
        matches!(self.annotation, JobAnnotation::Previous)
    }

    /// Polls whether the job has completed.
    pub fn poll_done(
        &mut self,
    ) -> Result<Option<Result<ExecutionResult, error::Error>>, error::Error> {
        let mut result: Option<Result<ExecutionResult, error::Error>> = None;

        tracing::debug!(target: trace_categories::JOBS, "Polling job {} for completion...", self.id);

        while !self.tasks.is_empty() {
            let task = &mut self.tasks[0];
            match task.poll() {
                Some(r) => {
                    self.tasks.remove(0);
                    result = Some(r);
                }
                None => {
                    return Ok(None);
                }
            }
        }

        tracing::debug!(target: trace_categories::JOBS, "Job {} has completed.", self.id);

        self.state = JobState::Done;

        Ok(result)
    }

    /// Waits for the job to complete.
    pub async fn wait(&mut self) -> Result<ExecutionResult, error::Error> {
        let mut result = ExecutionResult::success();

        while let Some(task) = self.tasks.back_mut() {
            match task.wait().await? {
                JobTaskWaitResult::Completed(execution_result) => {
                    result = execution_result;
                    self.tasks.pop_back();
                }
                JobTaskWaitResult::Stopped => {
                    self.state = JobState::Stopped;
                    return Ok(ExecutionResult::stopped());
                }
            }
        }

        self.state = JobState::Done;

        Ok(result)
    }

    /// Moves the job to execute in the background.
    pub fn move_to_background(&mut self) -> Result<(), error::Error> {
        self.continue_job()
    }

    /// Moves the job to execute in the foreground.
    pub fn move_to_foreground(&mut self) -> Result<(), error::Error> {
        // The job gets the terminal before it's continued, so that it doesn't find itself in the
        // background and stop again on reading from the terminal. (Without a terminal, as in a
        // script that enables job control, there's none to give it, and it's continued anyway.)
        if let Some(pgid) = self.own_process_group()
            && let Err(err) = sys::terminal::move_to_foreground(pgid)
        {
            tracing::debug!(target: trace_categories::JOBS, "not giving job {} the terminal: {err}", self.id);
        }

        self.continue_job()
    }

    /// Continues the job, and records it running.
    fn continue_job(&mut self) -> Result<(), error::Error> {
        if matches!(self.state, JobState::Stopped) {
            self.continue_processes()?;
            self.state = JobState::Running;
        } else {
            // As bash does for `fg`, continue it anyway: it may have been stopped without the
            // shell noticing yet (e.g., by reading from the terminal in the background).
            let _ = self.continue_processes();
        }

        Ok(())
    }

    /// Continues the job's stopped processes: all of its process group, if it has one.
    fn continue_processes(&self) -> Result<(), error::Error> {
        if let Some(pgid) = self.own_process_group() {
            sys::signal::continue_process_group(pgid)
        } else if let Some(pid) = self.representative_pid() {
            sys::signal::continue_process(pid)
        } else {
            Err(error::ErrorKind::FailedToSendSignal.into())
        }
    }

    /// Checks whether the job can be signaled.
    pub fn check_signalable(&self) -> Result<(), error::Error> {
        // Until it is waited for, a background job is there to signal, as a process is
        // until it is reaped.
        if self.shell.is_some() {
            return Ok(());
        }

        if let Some(pgid) = self.own_process_group() {
            sys::signal::check_process_group_signalable(pgid)
        } else if let Some(pid) = self.representative_pid() {
            sys::signal::check_signalable(pid)
        } else {
            Err(error::ErrorKind::FailedToSendSignal.into())
        }
    }

    /// Kills the job: sends the signal to all of its process group, if it has one. A job sent
    /// SIGTERM or SIGHUP is also continued, so that it acts on it if it's stopped.
    ///
    /// # Arguments
    ///
    /// * `signal` - The signal to send to the job.
    /// * `signaler` - Sends the signal to a background job's program (see below).
    ///
    /// A background job that runs a program of its own (`prog &`, whose `$!` is the
    /// program's) passes the signal to the program, which may trap it, as in bash; the job
    /// ends when the program does. Any other background job's shell takes the signal (a
    /// shell running in-process), and its processes go with it if it ends.
    pub fn kill(
        &mut self,
        signal: traps::TrapSignal,
        signaler: &impl crate::extensions::ProcessSignaler,
    ) -> Result<(), error::Error> {
        if let Some(pid) = self.program_pid() {
            return signaler.signal_process(pid, signal);
        }
        if let Some(shell) = &self.shell {
            let traps::TrapSignal::Signal(signal) = signal else {
                return Err(error::ErrorKind::InvalidSignal(signal.to_string()).into());
            };
            return shell.send(signal);
        }

        if let Some(pgid) = self.own_process_group() {
            sys::signal::kill_process_group(pgid, signal)?;
        } else if let Some(pid) = self.representative_pid() {
            sys::signal::kill_process(pid, signal)?;
        } else {
            return Err(error::ErrorKind::FailedToSendSignal.into());
        }

        // As bash does, continue a stopped job sent SIGTERM or SIGHUP, so that it acts on it;
        // and one not known to be stopped, which may have stopped without the shell's noticing.
        if sys::signal::continue_stopped_on(signal) {
            self.continue_job()?;
        }

        Ok(())
    }

    /// Tries to retrieve a "representative" pid for the job.
    pub fn representative_pid(&self) -> Option<sys::process::ProcessId> {
        if self.pid.is_some() {
            return self.pid;
        }
        for task in &self.tasks {
            match task {
                JobTask::External(p) => {
                    if let Some(pid) = p.pid() {
                        return Some(pid);
                    }
                }
                JobTask::Internal(_) => (),
            }
        }
        None
    }

    /// Tries to retrieve the process group ID (PGID) of the job: that of its own process group,
    /// if it has one, or else its representative pid.
    pub fn process_group_id(&self) -> Option<sys::process::ProcessId> {
        self.own_process_group()
            .or_else(|| self.representative_pid())
    }

    /// Returns the job's own process group, if it has one: under job control, its processes
    /// run in a group of their own, which needn't be led by the first of them.
    fn own_process_group(&self) -> Option<sys::process::ProcessId> {
        self.tasks.iter().find_map(|task| match task {
            JobTask::External(child) => child.pgid(),
            JobTask::Internal(_) => None,
        })
    }
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn, reason = "assertions in fallible tests")]
mod tests {
    use super::*;

    fn completed_substitution(
        owner: &Arc<signals::SignalTarget>,
    ) -> (Job, sys::process::ProcessId) {
        let target = signals::SignalTarget::for_subshell(owner);
        let pid = target.pid();
        let handle =
            tasks::TaskHandle::from_future(std::future::ready(Ok(Ok(ExecutionResult::new(5)))));
        let job = Job::new(
            [JobTask::Internal(handle)],
            String::new(),
            JobState::Running,
        )
        .in_shell(target);
        (job, pid)
    }

    #[test]
    fn bare_wait_next_ignores_finished_substitutions_but_named_wait_keeps_their_status() {
        let owner = signals::SignalTarget::for_process();
        let mut jobs = JobManager::new();
        let (job, pid) = completed_substitution(&owner);
        jobs.add_process_substitution(job);

        assert!(jobs.wait_id_by_pid(pid).is_some());
        assert!(jobs.jobs.is_empty());
        assert_eq!(jobs.wait_candidates(true), Vec::<usize>::new());
        assert_eq!(jobs.finished_status(pid), Some(5));
        assert_eq!(jobs.last_background_pid(), Some(pid));

        jobs.forget_finished();
        assert_eq!(jobs.finished_status(pid), None);
    }

    #[test]
    fn starting_substitutions_reaps_old_tasks_and_bounds_retained_statuses() {
        let owner = signals::SignalTarget::for_process();
        let mut jobs = JobManager::new();
        let (first, first_pid) = completed_substitution(&owner);
        jobs.add_process_substitution(first);
        let mut last_pid = first_pid;

        for _ in 0..=FINISHED_STATUSES {
            let (job, pid) = completed_substitution(&owner);
            jobs.add_process_substitution(job);
            last_pid = pid;
        }

        assert_eq!(jobs.finished_status(first_pid), None);
        assert_eq!(jobs.wait_candidates(true), Vec::<usize>::new());
        assert!(jobs.process_substitutions.is_empty());
        assert_eq!(jobs.finished_status(last_pid), Some(5));
        assert_eq!(jobs.finished.len(), FINISHED_STATUSES);
    }

    #[tokio::test]
    async fn wait_all_only_waits_for_the_latest_substitution() -> anyhow::Result<()> {
        let owner = signals::SignalTarget::for_process();
        let older = signals::SignalTarget::for_subshell(&owner);
        let older_pid = older.pid();
        let pending = Job::new(
            [JobTask::Internal(tasks::TaskHandle::from_future(
                std::future::pending(),
            ))],
            String::new(),
            JobState::Running,
        )
        .in_shell(older);
        let mut jobs = JobManager::new();
        jobs.add_process_substitution(pending);
        let (latest, latest_pid) = completed_substitution(&owner);
        jobs.add_process_substitution(latest);

        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), jobs.wait_all()).await??;

        assert!(jobs.wait_id_by_pid(older_pid).is_some());
        assert_eq!(jobs.wait_id_by_pid(latest_pid), None);
        assert_eq!(jobs.finished_status(latest_pid), None);
        Ok(())
    }

    #[test]
    fn wait_all_forgets_finished_substitutions_that_were_never_selected() {
        let owner = signals::SignalTarget::for_process();
        let mut jobs = JobManager::new();
        let (job, pid) = completed_substitution(&owner);
        jobs.add_process_substitution(job);

        jobs.forget_finished();

        assert_eq!(jobs.wait_id_by_pid(pid), None);
        assert_eq!(jobs.finished_status(pid), None);
    }
}
