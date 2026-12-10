use std::io::Write;

use brush_core::{ExecutionResult, builtins, error, jobs};

/// Manage jobs.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct JobsCommand {
    /// Also show process IDs.
    #[arg(short = 'l')]
    also_show_pids: bool,

    /// List only jobs that have changed status since the last notification.
    #[arg(short = 'n')]
    list_changed_only: bool,

    /// Show only process IDs.
    #[arg(short = 'p')]
    show_pids_only: bool,

    /// Show only running jobs.
    #[arg(short = 'r')]
    running_jobs_only: bool,

    /// Show only stopped jobs.
    #[arg(short = 's')]
    stopped_jobs_only: bool,

    /// Job specs to list.
    // TODO(jobs): Add -x option
    #[arg(positional)]
    job_specs: Vec<String>,
}

brush_winnow_args_adapter::impl_parse_args!(JobsCommand);

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for JobsCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<brush_core::ExecutionResult, Self::Error> {
        if self.list_changed_only {
            return error::unimp("jobs -n");
        }

        // A subshell lists its parent's jobs, as they were when it started.
        if context.shell.jobs().jobs.is_empty() && !context.shell.jobs().parent_jobs.is_empty() {
            if !self.job_specs.is_empty() {
                return error::unimp("jobs with job specs in a subshell");
            }
            for job in context.shell.jobs().parent_jobs.iter() {
                if self.show_pids_only {
                    if let Some(pid) = job.pid {
                        writeln!(context.stdout(), "{pid}")?;
                    }
                } else if self.also_show_pids {
                    writeln!(context.stdout(), "{}", job.long_line)?;
                } else {
                    writeln!(context.stdout(), "{}", job.line)?;
                }
            }
            return Ok(ExecutionResult::success());
        }

        // Which jobs to list: all, or those named.
        let mut ids = Vec::new();
        let mut result = ExecutionResult::success();
        if self.job_specs.is_empty() {
            ids.extend(context.shell.jobs().jobs.iter().map(|job| job.id));
        } else {
            for spec in &self.job_specs {
                let id = context
                    .shell
                    .jobs_mut()
                    .resolve_job_spec(spec)
                    .map(|job| job.id);
                if let Some(id) = id {
                    ids.push(id);
                } else {
                    context.report_error(format_args!("{spec}: no such job"))?;
                    result = ExecutionResult::general_error();
                }
            }
        }

        // As bash does, a finished job is listed once, with its outcome, and then forgotten.
        let mut finished = Vec::new();
        for id in ids {
            let jobs = context.shell.jobs_mut();
            let Some(job) = jobs.jobs.iter_mut().find(|job| job.id == id) else {
                continue;
            };
            let outcome = job.poll_done()?;
            let line = match &outcome {
                Some(outcome) => {
                    let status = outcome.as_ref().map_or(1, |r| r.exit_code.into());
                    finished.push((id, status));
                    self.line_for(job, Some(&outcome_text(status)))
                }
                None => self.line_for(job, None),
            };
            if let Some(line) = line {
                writeln!(context.stdout(), "{line}")?;
            }
        }
        // Its status is kept for a later `wait PID`.
        for (id, status) in finished {
            context.shell.jobs_mut().remove_waited(id, status);
        }

        Ok(result)
    }
}

impl JobsCommand {
    /// The line listing `job`, if the options keep it; `state` is a finished job's outcome.
    fn line_for(&self, job: &jobs::Job, state: Option<&str>) -> Option<String> {
        let running = state.is_none() && matches!(job.state, jobs::JobState::Running);
        let stopped = state.is_none() && matches!(job.state, jobs::JobState::Stopped);
        if (self.running_jobs_only && !running) || (self.stopped_jobs_only && !stopped) {
            return None;
        }
        if self.show_pids_only {
            return job.representative_pid().map(|pid| pid.to_string());
        }
        Some(match state {
            Some(state) => job.to_string_with_state(state, self.also_show_pids),
            None if self.also_show_pids => job.to_long_string(),
            None => job.to_string(),
        })
    }
}

/// A finished job's outcome as `jobs` shows it: `Done`, `Exit 3`, or the signal that ended
/// it (`Terminated`).
fn outcome_text(status: u8) -> String {
    let by_signal = match status {
        129 => Some("Hangup"),
        130 => Some("Interrupt"),
        131 => Some("Quit"),
        134 => Some("Aborted"),
        137 => Some("Killed"),
        138 => Some("User defined signal 1"),
        140 => Some("User defined signal 2"),
        141 => Some("Broken pipe"),
        142 => Some("Alarm clock"),
        143 => Some("Terminated"),
        _ => None,
    };
    match (status, by_signal) {
        (0, _) => "Done".to_owned(),
        (_, Some(text)) => text.to_owned(),
        (status, None) => format!("Exit {status}"),
    }
}
