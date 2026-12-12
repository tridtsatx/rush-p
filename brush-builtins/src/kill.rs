use std::io::Write;
use std::str::FromStr as _;

use brush_core::extensions::ProcessSignaler as _;
use brush_core::traps::TrapSignal;
use brush_core::{ExecutionExitCode, ExecutionResult, builtins};

/// Signal a job or process.
#[derive(winnow_args::Args)]
#[arg(
    disable_help_short,
    disable_version_flag,
    disable_help_subcommand,
    unknown_flags = "value"
)]
pub(crate) struct KillCommand {
    /// Name of the signal to send.
    #[arg(short = 's', value_name = "SIG_NAME")]
    signal_name: Option<String>,

    /// Number of the signal to send.
    #[arg(short = 'n', value_name = "SIG_NUM")]
    signal_number: Option<String>,

    /// List known signal names.
    #[allow(
        clippy::duplicated_attributes,
        reason = "winnow-args treats a second `short` as another letter for the same flag"
    )]
    #[arg(short = 'l', short = 'L')]
    list_signals: bool,

    #[arg(positional, allow_negative_numbers, stop_flags)]
    args: Vec<String>,
}

brush_winnow_args_adapter::impl_parse_args!(KillCommand, keep_double_dash = args);

/// What `kill` sends: a signal, or nothing (`-0`, `-s 0`), which only checks that the
/// target is there.
#[derive(Clone, Copy)]
enum Sending {
    Signal(TrapSignal),
    Check,
}

/// A signal specification as `kill` takes one: a name with or without `SIG`, or a number.
fn parse_sigspec(spec: &str) -> Option<Sending> {
    if spec.parse::<i32>() == Ok(0) {
        return Some(Sending::Check);
    }
    match TrapSignal::from_str(spec) {
        Ok(signal @ TrapSignal::Signal(_)) => Some(Sending::Signal(signal)),
        Ok(TrapSignal::Exit | TrapSignal::Debug | TrapSignal::Err | TrapSignal::Return)
        | Err(_) => None,
    }
}

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for KillCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        mut context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<brush_core::ExecutionResult, Self::Error> {
        // With -l, the remaining args are signals (or exit statuses) to look up.
        if self.list_signals {
            return print_signals(&context, self.args.as_ref());
        }

        let mut sending = None;
        for spec in [&self.signal_name, &self.signal_number]
            .into_iter()
            .flatten()
        {
            let Some(parsed) = parse_sigspec(spec) else {
                writeln!(
                    context.stderr(),
                    "{}: {spec}: invalid signal specification",
                    context.command_name
                )?;
                return Ok(ExecutionResult::general_error());
            };
            sending = Some(parsed);
        }

        // A first operand `-SIG` (`-TERM`, `-SIGTERM`, `-9`, `-0`) names the signal.
        let mut targets = self.args.as_slice();
        if sending.is_none()
            && let Some((first, rest)) = targets.split_first()
            && first != "--"
            && let Some(spec) = first.strip_prefix('-')
            && !spec.is_empty()
        {
            let Some(parsed) = parse_sigspec(spec) else {
                writeln!(
                    context.stderr(),
                    "{}: {spec}: invalid signal specification",
                    context.command_name
                )?;
                return Ok(ExecutionResult::general_error());
            };
            sending = Some(parsed);
            targets = rest;
        }

        // `--` also disambiguates a negative group ID from a signal number.
        if let [separator, rest @ ..] = targets
            && separator == "--"
        {
            targets = rest;
        }

        if targets.is_empty() {
            writeln!(
                context.stderr(),
                "{}: usage: kill [-s sigspec | -n signum | -sigspec] pid | jobspec ... or kill -l [sigspec]",
                context.command_name
            )?;
            return Ok(ExecutionExitCode::InvalidUsage.into());
        }

        let sending = match sending {
            Some(sending) => sending,
            None => Sending::Signal(TrapSignal::from_str("TERM")?),
        };

        let mut result = ExecutionResult::success();
        for target in targets {
            if let Err(message) = send(&mut context, target, sending).await {
                writeln!(context.stderr(), "{}: {message}", context.command_name)?;
                result = ExecutionResult::general_error();
            }
        }
        Ok(result)
    }
}

/// Sends to one target: a job (`%1`), or a process ID, which is the shell's own (`$$`,
/// `$BASHPID`) or a shell it is a subshell of, a background job's (`$!`), or another
/// process's. Errors are worded as bash words them.
async fn send(
    context: &mut brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
    target: &str,
    sending: Sending,
) -> Result<(), String> {
    let signaler = context.shell.process_signaler().clone();
    if target.starts_with('%') {
        let Some(job) = context.shell.jobs_mut().resolve_job_spec(target) else {
            return Err(format!("{target}: no such job"));
        };
        let outcome = match sending {
            Sending::Check => job.check_signalable(),
            Sending::Signal(signal) => job.kill(signal, &signaler),
        };
        return outcome.map_err(|error| format!("{target}: {}", describe(&error)));
    }

    let Ok(pid) = brush_core::int_utils::parse::<i32>(target, 10) else {
        return Err(format!("{target}: arguments must be process or job IDs"));
    };
    let process_error = |error: &brush_core::Error| format!("({pid}) - {}", describe(error));

    if pid <= 0 {
        let signal = match sending {
            Sending::Check => None,
            Sending::Signal(TrapSignal::Signal(signal)) => Some(signal),
            Sending::Signal(other) => return Err(format!("{other}: invalid signal specification")),
        };
        return context
            .shell
            .signals()
            .signal_group(pid, signal, &signaler)
            .await
            .map_err(|error| process_error(&error));
    }

    let shell_target = context
        .shell
        .signals()
        .in_lineage(pid)
        .or_else(|| brush_core::signals::SignalTarget::job_shell(pid));
    if let Some(job) = context.shell.jobs_mut().job_by_pid(pid) {
        return match sending {
            Sending::Check => job.check_signalable(),
            Sending::Signal(signal) => job.kill(signal, &signaler),
        }
        .map_err(|error| process_error(&error));
    }
    if let Some(shell) = shell_target {
        return match sending {
            Sending::Check => Ok(()),
            Sending::Signal(TrapSignal::Signal(signal)) => shell.send(signal),
            Sending::Signal(other) => {
                Err(brush_core::ErrorKind::InvalidSignal(other.to_string()).into())
            }
        }
        .map_err(|error| process_error(&error));
    }

    match sending {
        Sending::Check => signaler.check_process(pid),
        Sending::Signal(signal) => signaler.signal_process(pid, signal),
    }
    .map_err(|error| process_error(&error))
}

/// The reason a signal could not be sent, as bash (and `strerror`) words it.
fn describe(error: &brush_core::Error) -> String {
    match error.kind() {
        brush_core::ErrorKind::NoSuchProcess => "No such process".to_owned(),
        brush_core::ErrorKind::PermissionDenied => "Operation not permitted".to_owned(),
        brush_core::ErrorKind::NotSupportedOnThisPlatform(_) => {
            "Operation not supported".to_owned()
        }
        _ => error.to_string(),
    }
}

fn print_signals(
    context: &brush_core::ExecutionContext<'_, impl brush_core::ShellExtensions>,
    signals: &[String],
) -> Result<ExecutionResult, brush_core::Error> {
    let mut exit_code = ExecutionResult::success();
    if !signals.is_empty() {
        for s in signals {
            // If the user gives us a code, we print the name; if they give a name, we print its
            // code.
            enum PrintSignal {
                Name(&'static str),
                Num(i32),
            }

            let signal = if let Ok(mut n) = s.parse::<i32>() {
                // Like bash, take a number above 128 as the exit status of a command
                // that a signal ended, and look up that signal.
                if n > 128 {
                    n -= 128;
                }

                // bash compatibility. `SIGHUP` -> `HUP`
                TrapSignal::try_from(n)
                    .map(|s| {
                        PrintSignal::Name(s.as_str().strip_prefix("SIG").unwrap_or(s.as_str()))
                    })
                    // Report the operand as given, not the number left after taking off 128.
                    .map_err(|_| brush_core::ErrorKind::InvalidSignal(s.clone()).into())
            } else {
                TrapSignal::try_from(s.as_str()).map(|sig| {
                    i32::try_from(sig).map_or(PrintSignal::Name(sig.as_str()), PrintSignal::Num)
                })
            };

            match signal {
                Ok(PrintSignal::Num(n)) => {
                    writeln!(context.stdout(), "{n}")?;
                }
                Ok(PrintSignal::Name(s)) => {
                    writeln!(context.stdout(), "{s}")?;
                }
                Err(e) => {
                    writeln!(context.stderr(), "{e}")?;
                    exit_code = ExecutionResult::general_error();
                }
            }
        }
    } else {
        return brush_core::traps::format_signals(
            context.stdout(),
            TrapSignal::iterator().filter(|s| !matches!(s, TrapSignal::Exit)),
        )
        .map(|()| ExecutionResult::success());
    }

    Ok(exit_code)
}
