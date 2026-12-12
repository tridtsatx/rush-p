use std::ops::ControlFlow;

use brush_core::{ExecutionResult, builtins, env, error, variables};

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

        if let Some(name) = &self.variable_to_receive_id {
            context.shell.env_mut().unset(name)?;
        }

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
                context.shell.jobs_mut().wait_candidates(true)
            } else {
                named
                    .iter()
                    .filter_map(|waited| match waited {
                        Waited::Job(id) => Some(*id),
                        Waited::Ended(..) => None,
                    })
                    .collect()
            };
            let (ControlFlow::Break(result) | ControlFlow::Continue(result)) = wait_for(
                &mut context,
                &candidates,
                self.variable_to_receive_id.as_deref(),
            )
            .await?;
            return Ok(result);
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
                match wait_for(&mut context, &[id], self.variable_to_receive_id.as_deref()).await? {
                    ControlFlow::Break(interruption) => return Ok(interruption),
                    ControlFlow::Continue(status) => result = status,
                }
            }
            return Ok(result);
        }

        // Keep completed statuses until the entire wait succeeds: a signal can
        // interrupt it after any child, leaving its status for a later `wait PID`.
        for id in context.shell.jobs_mut().wait_candidates(false) {
            if let ControlFlow::Break(interruption) = wait_for(&mut context, &[id], None).await? {
                return Ok(interruption);
            }
        }
        context.shell.jobs_mut().forget_finished();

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
                result = ExecutionResult::general_error();
            }
        }
        Ok((named, result))
    }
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
    jobs.wait_id_by_pid(pid)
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

/// A trapped signal interrupts `wait`, except that outside POSIX mode a CHLD
/// trap runs during the wait and the wait continues.
async fn wait_for(
    context: &mut brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
    ids: &[usize],
    variable: Option<&str>,
) -> Result<ControlFlow<ExecutionResult, ExecutionResult>, brush_core::Error> {
    let signals = context.shell.signals().clone();
    loop {
        // A job can send a signal and finish in the same poll. Check again
        // before reporting its status or assigning the `-p` variable.
        let completed = tokio::select! {
            biased;
            _ = signals.interrupted() => None,
            result = context.shell.jobs_mut().wait_any(ids) => {
                let Some(job) = result else {
                    return Ok(ControlFlow::Continue(ExecutionResult::new(NOT_A_CHILD)));
                };
                Some(job)
            }
        };
        if let Some(signal) = signals.pending_interrupt() {
            if Some(signal) != brush_core::sys::signal::CHILD_SIGNAL
                || context.shell.options().posix_mode
            {
                if let Some((id, outcome)) = completed {
                    let _ = finish(context, id, outcome, None)?;
                }
                let status = u8::try_from(128 + signal as i32).unwrap_or(u8::MAX);
                return Ok(ControlFlow::Break(ExecutionResult::new(status)));
            }
            if let Some(leave) = context.shell.act_on_signals(&context.params).await? {
                return Ok(ControlFlow::Break(leave));
            }
        }
        if let Some((id, outcome)) = completed {
            return finish(context, id, outcome, variable).map(ControlFlow::Continue);
        }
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

#[cfg(test)]
// ast-grep-ignore: platform-cfg-outside-sys
#[cfg(all(
    any(unix, windows),
    feature = "builtin.colon",
    feature = "builtin.echo",
    feature = "builtin.exec",
    feature = "builtin.exit",
    feature = "builtin.jobs",
    feature = "builtin.read",
    feature = "builtin.trap"
))]
#[allow(clippy::panic_in_result_fn, reason = "assertions in fallible tests")]
mod tests {
    use std::io::{Read as _, Seek as _, Write as _};
    use std::task::Poll;
    use std::time::Duration;

    use anyhow::{Context as _, Result};

    const TIMEOUT: Duration = Duration::from_secs(5);

    async fn new_shell() -> Result<brush_core::Shell> {
        Ok(brush_core::Shell::builder()
            .profile(brush_core::ProfileLoadBehavior::Skip)
            .rc(brush_core::RcLoadBehavior::Skip)
            .builtins(crate::default_builtins(crate::BuiltinSet::BashMode))
            .build()
            .await?)
    }

    async fn run(shell: &mut brush_core::Shell, script: &str) -> Result<(u8, String)> {
        let mut stdout = tempfile::tempfile()?;
        let mut params = shell.default_exec_params();
        params.set_fd(1, stdout.try_clone()?.into());
        let result = tokio::time::timeout(
            TIMEOUT,
            shell.run_string(script, &brush_core::SourceInfo::default(), &params),
        )
        .await??;
        stdout.rewind()?;
        let mut output = String::new();
        stdout.read_to_string(&mut output)?;
        Ok((result.exit_code.into(), output))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn process_substitution_wait_status_and_eof_are_portable() -> Result<()> {
        let mut shell = new_shell().await?;
        let (status, output) = run(
            &mut shell,
            r#"
                count=0
                trap 'count=$((count + 1))' CHLD
                exec 3> >(trap 'echo exit; exit 9' EXIT; while read -r line; do echo "$line"; done; exit 5)
                pid=$!
                jobs
                echo hi >&3
                exec 3>&-
                wait "$pid"
                echo "first:$?"
                wait "$pid"
                echo "again:$?"
                echo "children:$count"
                wait
                wait "$pid" 2>/dev/null
                echo "cleared:$?"
            "#,
        )
        .await?;
        assert_eq!(status, 0);
        assert_eq!(
            output,
            "hi\nexit\nfirst:9\nagain:9\nchildren:1\ncleared:127\n"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wait_all_leaves_older_running_substitutions_alone() -> Result<()> {
        let mut shell = new_shell().await?;
        let (status, output) = run(
            &mut shell,
            r#"
                exec 3> >(read -r line; exit 7)
                older=$!
                : <(exit 4)
                latest=$!
                wait
                wait "$latest" 2>/dev/null
                echo "cleared:$?"
                echo release >&3
                exec 3>&-
                wait "$older"
                echo "older:$?"
            "#,
        )
        .await?;
        assert_eq!(status, 0);
        assert_eq!(output, "cleared:127\nolder:7\n");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wait_next_selects_a_running_process_substitution() -> Result<()> {
        let mut shell = new_shell().await?;
        let _ = run(&mut shell, "exec 3> >(read -r line; exit 6); pid=$!").await?;
        let params = shell.default_exec_params();
        let mut writer = params.try_fd(&shell, 3).context("substitution writer")?;
        let mut wait = Box::pin(run(&mut shell, "wait -n -p who"));
        std::future::poll_fn(|cx| {
            assert!(wait.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        writer.write_all(b"release\n")?;
        assert_eq!(wait.await?.0, 6);
        let pid = shell.env_str("pid").context("substitution PID")?;
        assert_eq!(shell.env_str("who"), Some(pid));
        assert_eq!(run(&mut shell, "wait \"$pid\"").await?.0, 6);
        assert_eq!(run(&mut shell, "wait -n -p who").await?.0, 127);
        assert_eq!(shell.env_str("who"), None);
        assert_eq!(run(&mut shell, "wait -n -p who \"$pid\"").await?.0, 6);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_signal_interrupts_a_process_substitution_wait_without_losing_status() -> Result<()> {
        let mut shell = new_shell().await?;
        let _ = run(
            &mut shell,
            "trap 'echo trapped' USR1; exec 3> >(read -r line; exit 6); pid=$!; who=old",
        )
        .await?;
        let params = shell.default_exec_params();
        let mut writer = params.try_fd(&shell, 3).context("substitution writer")?;
        let signals = shell.signals().clone();
        let signal = brush_core::sys::signal::Signal::SIGUSR1;
        let mut wait = Box::pin(run(&mut shell, "wait -p who \"$pid\""));
        std::future::poll_fn(|cx| {
            assert!(wait.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        signals.send(signal)?;
        let (status, output) = wait.await?;
        assert_eq!(i32::from(status), 128 + signal as i32);
        assert_eq!(output, "trapped\n");
        assert_eq!(shell.env_str("who"), None);
        writer.write_all(b"release\n")?;
        assert_eq!(run(&mut shell, "wait \"$pid\"").await?.0, 6);
        assert_eq!(run(&mut shell, "wait \"$pid\"").await?.0, 6);
        Ok(())
    }
}
