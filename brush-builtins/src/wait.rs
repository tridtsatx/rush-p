use std::io::Write;

use brush_core::{ExecutionExitCode, ExecutionResult, builtins, env, error, variables};

/// Wait for jobs to terminate.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct WaitCommand {
    /// Wait for specified job to terminate (instead of change status).
    #[arg(short = 'f')]
    wait_for_terminate: bool,

    /// Wait for a single job to change status; if jobs are specified, waits for
    /// the first to change status, and otherwise waits for the next change.
    #[arg(short = 'n')]
    wait_for_first_or_next: bool,

    /// Name of variable to receive the job ID of the job whose status is indicated.
    #[arg(short = 'p', value_name = "VAR_NAME")]
    variable_to_receive_id: Option<String>,

    /// Process IDs or job specs to wait for.
    #[arg(positional)]
    ids: Vec<String>,
}

brush_winnow_args_adapter::impl_parse_args!(WaitCommand);

/// Status of `wait` for an operand that is no job of this shell's, and of `wait -n` with no
/// jobs.
const NOT_A_CHILD: u8 = 127;

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for WaitCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        mut context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        // Without job control a job is only ever waited for until it ends, which is what
        // `-f` asks for; with it, a stopped job would end the wait.
        if self.wait_for_terminate && context.shell.options().enable_job_control {
            return error::unimp("wait -f with job control enabled");
        }

        // A trapped signal ends the wait, with status 128+n; its trap runs once `wait`
        // returns. A signal that ends the shell ends it here too. Polled first: a signal
        // that arrived as the job ended (the job sent it, then exited) still ends the wait.
        let signals = context.shell.signals().clone();

        // The jobs named, in order; operands that name none are reported.
        let (named, mut result) = self.named_jobs(&mut context)?;

        if self.wait_for_first_or_next {
            // One that has ended already is the first.
            if let Some(&Waited::Ended(pid, status)) = named
                .iter()
                .find(|waited| matches!(waited, Waited::Ended(..)))
            {
                name_in(
                    &mut context,
                    self.variable_to_receive_id.as_deref(),
                    pid.to_string(),
                )?;
                return Ok(ExecutionResult::new(status));
            }
            let candidates: Vec<usize> = if self.ids.is_empty() {
                context.shell.jobs().jobs.iter().map(|job| job.id).collect()
            } else {
                named
                    .iter()
                    .filter_map(|waited| match waited {
                        Waited::Job(id) => Some(*id),
                        Waited::Ended(..) => None,
                    })
                    .collect()
            };
            let first = tokio::select! {
                biased;
                interruption = interrupted(&signals) => return Ok(interruption),
                first = context.shell.jobs_mut().wait_any(&candidates) => first,
            };
            let Some((id, outcome)) = first else {
                return Ok(ExecutionResult::new(NOT_A_CHILD));
            };
            return finish(
                &mut context,
                id,
                outcome,
                self.variable_to_receive_id.as_deref(),
            );
        }

        if !self.ids.is_empty() {
            for waited in named {
                let id = match waited {
                    Waited::Job(id) => id,
                    Waited::Ended(pid, status) => {
                        name_in(
                            &mut context,
                            self.variable_to_receive_id.as_deref(),
                            pid.to_string(),
                        )?;
                        result = ExecutionResult::new(status);
                        continue;
                    }
                };
                let outcome = tokio::select! {
                    biased;
                    interruption = interrupted(&signals) => return Ok(interruption),
                    outcome = wait_for(&mut context, id) => outcome,
                };
                result = finish(
                    &mut context,
                    id,
                    outcome,
                    self.variable_to_receive_id.as_deref(),
                )?;
            }
            return Ok(result);
        }

        // Wait for all jobs.
        let jobs = tokio::select! {
            biased;
            interruption = interrupted(&signals) => return Ok(interruption),
            jobs = context.shell.jobs_mut().wait_all() => jobs?,
        };

        if context.shell.options().enable_job_control {
            for job in jobs {
                writeln!(context.stdout(), "{job}")?;
            }
        }

        Ok(ExecutionResult::success())
    }
}

impl WaitCommand {
    /// What the operands name, in order, and the status for those that name nothing (which
    /// are reported).
    fn named_jobs(
        &self,
        context: &mut brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
    ) -> Result<(Vec<Waited>, ExecutionResult), brush_core::Error> {
        let mut result = ExecutionResult::success();
        let mut named = Vec::with_capacity(self.ids.len());
        for id in &self.ids {
            if let Some(job) = find_job(context, id) {
                named.push(Waited::Job(job));
            } else if id.starts_with('%') {
                context.report_error(format_args!("{id}: no such job"))?;
                result = ExecutionResult::new(NOT_A_CHILD);
            } else if let Ok(pid) = id.parse::<i32>() {
                // A job that ended and left the table before this `wait` keeps its status.
                if let Some(status) = context.shell.jobs().finished_status(pid) {
                    named.push(Waited::Ended(pid, status));
                } else {
                    context.report_error(format_args!("pid {id} is not a child of this shell"))?;
                    result = ExecutionResult::new(NOT_A_CHILD);
                }
            } else {
                context.report_error(format_args!("`{id}': not a pid or valid job spec"))?;
                result = ExecutionExitCode::InvalidUsage.into();
            }
        }
        Ok((named, result))
    }
}

/// Waits until a signal interrupts `wait`; returns `wait`'s status then, 128+n.
async fn interrupted(signals: &brush_core::signals::SignalTarget) -> ExecutionResult {
    let signal = signals.interrupted().await;
    ExecutionResult::new(u8::try_from(128 + signal as i32).unwrap_or(u8::MAX))
}

/// The ID of the job an operand names: a job spec (`%1`) or a job's process ID (`$!`).
fn find_job(
    context: &mut brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
    operand: &str,
) -> Option<usize> {
    let jobs = context.shell.jobs_mut();
    if operand.starts_with('%') {
        return jobs.resolve_job_spec(operand).map(|job| job.id);
    }
    let pid = operand.parse().ok()?;
    jobs.job_by_pid(pid).map(|job| job.id)
}

/// What an operand of `wait` names.
enum Waited {
    /// A job in the table, by its ID.
    Job(usize),
    /// A job that ended and left the table unwaited for: its process ID and status.
    Ended(i32, u8),
}

/// With `-p`, names the job whose status `wait` returns in `variable`.
fn name_in(
    context: &mut brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
    variable: Option<&str>,
    name: String,
) -> Result<(), brush_core::Error> {
    if let Some(variable) = variable {
        context.shell.env_mut().update_or_add(
            variable,
            variables::ShellValueLiteral::Scalar(name),
            |_| Ok(()),
            env::EnvironmentLookup::Anywhere,
            env::EnvironmentScope::Global,
        )?;
    }
    Ok(())
}

/// Waits for the job with the given ID.
async fn wait_for(
    context: &mut brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
    id: usize,
) -> Result<ExecutionResult, brush_core::Error> {
    match context
        .shell
        .jobs_mut()
        .jobs
        .iter_mut()
        .find(|job| job.id == id)
    {
        Some(job) => job.wait().await,
        None => Ok(ExecutionResult::new(NOT_A_CHILD)),
    }
}

/// Takes a finished job out of the table, keeping its status for a later `wait PID` as bash
/// does, and returns the status; with `-p`, names it in `variable` (by process ID, or job
/// ID if it has none).
fn finish(
    context: &mut brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
    id: usize,
    outcome: Result<ExecutionResult, brush_core::Error>,
    variable: Option<&str>,
) -> Result<ExecutionResult, brush_core::Error> {
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            context.shell.jobs_mut().remove(id);
            return Err(error);
        }
    };
    let job = context
        .shell
        .jobs_mut()
        .remove_waited(id, u8::from(outcome.exit_code));
    let name = job
        .as_ref()
        .and_then(brush_core::jobs::Job::representative_pid)
        .map_or_else(|| id.to_string(), |pid| pid.to_string());
    name_in(context, variable, name)?;
    // Take the job's status, but not its control flow: an `exit` in a background job ends
    // only that job.
    Ok(outcome.exit_code.into())
}
