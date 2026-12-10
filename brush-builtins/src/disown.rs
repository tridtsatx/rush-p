use std::io::Write;

use brush_core::{ExecutionResult, builtins, jobs};

/// Remove jobs from the job table, leaving them running.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct DisownCommand {
    /// Keep the jobs in the table, only marked not to be sent SIGHUP when the shell exits.
    /// This shell sends its jobs no SIGHUP when it exits, so they are left as they are.
    #[arg(short = 'h')]
    no_hangup: bool,

    /// All jobs, when none are named.
    #[arg(short = 'a')]
    all: bool,

    /// Only running jobs, when none are named.
    #[arg(short = 'r')]
    running_only: bool,

    /// Job specs or process IDs of the jobs.
    #[arg(positional)]
    jobs: Vec<String>,
}

brush_winnow_args_adapter::impl_parse_args!(DisownCommand);

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for DisownCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        let mut result = ExecutionResult::success();
        let mut unknown = Vec::new();
        let mut ids = Vec::new();
        let table = context.shell.jobs_mut();
        if !self.jobs.is_empty() {
            for operand in &self.jobs {
                let job = if operand.starts_with('%') {
                    table.resolve_job_spec(operand)
                } else {
                    operand.parse().ok().and_then(|pid| table.job_by_pid(pid))
                };
                match job {
                    Some(job) => ids.push(job.id),
                    None => unknown.push(operand.as_str()),
                }
            }
        } else if self.all || self.running_only {
            ids.extend(
                table
                    .jobs
                    .iter()
                    .filter(|job| {
                        !self.running_only || matches!(job.state, jobs::JobState::Running)
                    })
                    .map(|job| job.id),
            );
        } else if let Some(job) = table.current_job() {
            ids.push(job.id);
        } else {
            unknown.push("current");
        }
        for operand in unknown {
            writeln!(
                context.stderr(),
                "{}: {operand}: no such job",
                context.command_name
            )?;
            result = ExecutionResult::general_error();
        }

        if !self.no_hangup {
            for id in ids {
                // The job runs on; nothing waits for it any more.
                drop(context.shell.jobs_mut().remove(id));
            }
        }
        Ok(result)
    }
}
