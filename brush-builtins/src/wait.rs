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
        // returns. A signal that ends the shell ends it here too.
        let signals = context.shell.signals().clone();

        // The jobs named, in order; operands that name none are reported.
        let mut result = ExecutionResult::success();
        let mut named = Vec::with_capacity(self.ids.len());
        for id in &self.ids {
            match find_job(&mut context, id) {
                Some(job) => named.push(job),
                None => {
                    if id.starts_with('%') {
                        writeln!(
                            context.stderr(),
                            "{}: {id}: no such job",
                            context.command_name
                        )?;
                    } else if id.parse::<i32>().is_ok() {
                        writeln!(
                            context.stderr(),
                            "{}: pid {id} is not a child of this shell",
                            context.command_name
                        )?;
                    } else {
                        writeln!(
                            context.stderr(),
                            "{}: `{id}': not a pid or valid job spec",
                            context.command_name
                        )?;
                        result = ExecutionExitCode::InvalidUsage.into();
                        continue;
                    }
                    result = ExecutionResult::new(NOT_A_CHILD);
                }
            }
        }

        if self.wait_for_first_or_next {
            let candidates: Vec<usize> = if self.ids.is_empty() {
                context.shell.jobs().jobs.iter().map(|job| job.id).collect()
            } else {
                named
            };
            let first = tokio::select! {
                biased;
                first = context.shell.jobs_mut().wait_any(&candidates) => first,
                interruption = interrupted(&signals) => return Ok(interruption),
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
            for id in named {
                let outcome = tokio::select! {
                    biased;
                    outcome = wait_for(&mut context, id) => outcome,
                    interruption = interrupted(&signals) => return Ok(interruption),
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
            jobs = context.shell.jobs_mut().wait_all() => jobs?,
            interruption = interrupted(&signals) => return Ok(interruption),
        };

        if context.shell.options().enable_job_control {
            for job in jobs {
                writeln!(context.stdout(), "{job}")?;
            }
        }

        Ok(ExecutionResult::success())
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

/// Takes a finished job out of the table, as bash forgets a job once `wait` has reported
/// it, and returns its status; with `-p`, names it in `variable` (by process ID, or job ID
/// if it has none).
fn finish(
    context: &mut brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
    id: usize,
    outcome: Result<ExecutionResult, brush_core::Error>,
    variable: Option<&str>,
) -> Result<ExecutionResult, brush_core::Error> {
    let job = context.shell.jobs_mut().remove(id);
    if let Some(variable) = variable {
        let name = job
            .as_ref()
            .and_then(brush_core::jobs::Job::representative_pid)
            .map_or_else(|| id.to_string(), |pid| pid.to_string());
        context.shell.env_mut().update_or_add(
            variable,
            variables::ShellValueLiteral::Scalar(name),
            |_| Ok(()),
            env::EnvironmentLookup::Anywhere,
            env::EnvironmentScope::Global,
        )?;
    }
    // Take the job's status, but not its control flow: an `exit` in a background job ends
    // only that job.
    Ok(outcome?.exit_code.into())
}
