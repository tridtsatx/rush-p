//! The `select` loop, as bash runs it when its input isn't a terminal.

use std::io::Write as _;

use brush_parser::ast;

use super::{Execute as _, assign_loop_variable, expand_words};
use crate::results::ExecutionResult;
use crate::shell::Shell;
use crate::{ExecutionParameters, error, extensions};

/// The prompt shown when PS3 isn't set.
const DEFAULT_PROMPT: &str = "#? ";

/// Runs a `select` loop. Like bash: the numbered menu and the PS3 prompt go to standard error,
/// and each line read from standard input goes to REPLY and picks a value by its number (or
/// none, for anything else) before the body runs. An empty line shows the menu again; the end
/// of input ends the loop with status 1, after a newline on standard output.
pub(super) async fn execute(
    clause: &ast::ForClauseCommand,
    shell: &mut Shell<impl extensions::ShellExtensions>,
    params: &ExecutionParameters,
) -> Result<ExecutionResult, error::Error> {
    let values = if let Some(unexpanded_values) = &clause.values {
        expand_words(shell, params, unexpanded_values).await?
    } else {
        shell.current_shell_args().to_vec()
    };

    let mut result = ExecutionResult::success();
    if values.is_empty() {
        return Ok(result);
    }

    let mut show_menu = true;
    loop {
        let mut stderr = params.stderr(shell);
        if show_menu {
            for (number, value) in (1..).zip(&values) {
                writeln!(stderr, "{number}) {value}")?;
            }
        }
        let prompt = shell
            .env_str("PS3")
            .map_or_else(|| DEFAULT_PROMPT.to_owned(), |p| p.into_owned());
        write!(stderr, "{prompt}")?;
        stderr.flush()?;

        let Some(reply) = read_reply(params.stdin(shell))? else {
            writeln!(params.stdout(shell))?;
            result = ExecutionResult::general_error();
            break;
        };

        shell.env_mut().update_or_add(
            "REPLY",
            crate::variables::ShellValueLiteral::Scalar(reply.clone()),
            |_| Ok(()),
            crate::env::EnvironmentLookup::Anywhere,
            crate::env::EnvironmentScope::Global,
        )?;

        show_menu = reply.is_empty();
        if show_menu {
            continue;
        }

        let picked = reply
            .trim()
            .parse::<usize>()
            .ok()
            .and_then(|number| values.get(number.checked_sub(1)?))
            .cloned()
            .unwrap_or_default();
        assign_loop_variable(shell, &clause.variable_name, picked)?;

        result = clause.body.list.execute(shell, params).await?;
        if result.is_return_or_exit() {
            break;
        }

        let is_break = result.is_break();
        result.next_control_flow = result.next_control_flow.try_decrement_loop_levels();
        if is_break || result.is_continue() {
            break;
        }
    }

    shell.set_last_exit_status(result.exit_code.into());
    Ok(result)
}

/// Reads one line, without its newline, a byte at a time so that input after it stays for
/// the commands that follow. `None` at the end of input.
fn read_reply(mut input: impl std::io::Read) -> Result<Option<String>, error::Error> {
    let mut line = vec![];
    let mut byte = [0u8];
    loop {
        if input.read(&mut byte)? == 0 {
            if line.is_empty() {
                return Ok(None);
            }
            break;
        }
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
    }
    Ok(Some(String::from_utf8_lossy(&line).into_owned()))
}
