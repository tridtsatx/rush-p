//! Execution support for shell.

use std::path::Path;

use crate::{
    ExecutionControlFlow, ExecutionParameters, ExecutionResult, ProcessGroupPolicy, SourceInfo,
    arithmetic::Evaluatable as _, callstack, error, interp::Execute as _, openfiles,
};

impl<SE: crate::extensions::ShellExtensions> crate::Shell<SE> {
    /// Returns the default execution parameters for this shell.
    pub fn default_exec_params(&self) -> ExecutionParameters {
        let mut params = ExecutionParameters::default();

        params.process_group_policy = if self.options.enable_job_control {
            ProcessGroupPolicy::NewProcessGroup
        } else {
            ProcessGroupPolicy::SameProcessGroup
        };

        params
    }

    pub(super) async fn source_if_exists(
        &mut self,
        path: impl AsRef<Path>,
        params: &ExecutionParameters,
    ) -> Result<bool, error::Error> {
        let path = path.as_ref();
        if path.exists() {
            // TODO(startup): an `exit` in a startup file should end the shell, but
            // `load_config` has no way to tell its caller to stop; until it does, the
            // file's result is dropped. Tracked by the compat case "exit in an rc file
            // ends the shell".
            let _ = self
                .source_script(path, std::iter::empty::<String>(), params)
                .await?;
            Ok(true)
        } else {
            tracing::debug!("skipping non-existent file: {}", path.display());
            Ok(false)
        }
    }

    /// Source the given file as a shell script, returning the execution result.
    ///
    /// # Arguments
    ///
    /// * `path` - The path to the file to source.
    /// * `args` - The arguments to pass to the script as positional parameters.
    /// * `params` - Execution parameters.
    pub async fn source_script<S: Into<String>, P: AsRef<Path>, I: Iterator<Item = S>>(
        &mut self,
        path: P,
        args: I,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        self.parse_and_execute_script_file(
            path.as_ref(),
            args,
            params,
            callstack::ScriptCallType::Source,
        )
        .await
    }

    /// Source an already parsed program, as [`Self::source_script`] sources a file: in a
    /// script's call frame, with `args` as its positional parameters. A library sourced by
    /// many scripts then needs parsing only once.
    ///
    /// Parsing is the caller's job. A parse error never reaches this function, so it is not
    /// reported as fatal the way [`Self::source_script`] reports one. The program also keeps
    /// the [`Self::parser_options`] it was parsed with (e.g., extended globbing), so a cache
    /// of parsed programs should be keyed on them.
    ///
    /// # Arguments
    ///
    /// * `program` - The parsed program to run.
    /// * `source_info` - Where the program came from, for its call frame and errors.
    /// * `args` - The arguments to pass to the script as positional parameters.
    /// * `params` - Execution parameters.
    pub async fn source_program<S: Into<String>, I: Iterator<Item = S>>(
        &mut self,
        program: &brush_parser::ast::Program,
        source_info: &crate::SourceInfo,
        args: I,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        self.run_in_script_frame(
            callstack::ScriptCallType::Source,
            source_info,
            args,
            Ok(program),
            params,
        )
        .await
    }

    /// Parse and execute the given file as a shell script, returning the execution result.
    ///
    /// # Arguments
    ///
    /// * `path` - The path to the file to source.
    /// * `args` - The arguments to pass to the script as positional parameters.
    /// * `params` - Execution parameters.
    /// * `call_type` - The type of script call being made.
    async fn parse_and_execute_script_file<
        S: Into<String>,
        P: AsRef<Path>,
        I: Iterator<Item = S>,
    >(
        &mut self,
        path: P,
        args: I,
        params: &ExecutionParameters,
        call_type: callstack::ScriptCallType,
    ) -> Result<ExecutionResult, error::Error> {
        let path = path.as_ref();
        tracing::debug!("sourcing: {}", path.display());

        let mut options = std::fs::File::options();
        options.read(true);

        let opened_file: openfiles::OpenFile = self
            .open_file(&options, false, path, params)
            .map_err(|e| error::ErrorKind::FailedSourcingFile(path.to_owned(), e))?;

        if opened_file.is_dir() {
            return Err(error::ErrorKind::FailedSourcingFile(
                path.to_owned(),
                std::io::Error::from(std::io::ErrorKind::IsADirectory),
            )
            .into());
        }

        let source_info = crate::SourceInfo::from(path.to_owned());

        // A script in UTF-8 runs as a string does, so that its lines can change how the lines
        // after them parse; anything else is parsed whole.
        let mut script = vec![];
        let mut reader = opened_file;
        std::io::Read::read_to_end(&mut reader, &mut script)
            .map_err(|e| error::ErrorKind::FailedSourcingFile(path.to_owned(), e))?;
        let script = match String::from_utf8(script) {
            Ok(text) => {
                let mut frame = self.enter_script(call_type, &source_info, args.map(Into::into));
                let result = frame
                    .run_text(text, ParseCaching::No, &source_info, params)
                    .await?;
                return Ok(end_script_return(result));
            }
            Err(not_utf8) => not_utf8.into_bytes(),
        };

        let parse_result = self.parse(script.as_slice());
        self.run_in_script_frame(call_type, &source_info, args, parse_result, params)
            .await
    }

    /// Runs a script's program in a new call frame for the script, as every way of running
    /// a script file or a parsed program as a script does: enters the frame, runs the
    /// program (or reports why it failed to parse), reports any error, and ends the
    /// script's `return` at the script's boundary.
    ///
    /// # Arguments
    ///
    /// * `call_type` - The type of script call being made.
    /// * `source_info` - Where the script came from, for its call frame and errors.
    /// * `args` - The arguments to pass to the script as positional parameters.
    /// * `parse_result` - The script's parsed program, or the error parsing it failed with.
    /// * `params` - Execution parameters.
    async fn run_in_script_frame<
        S: Into<String>,
        I: Iterator<Item = S>,
        P: std::borrow::Borrow<brush_parser::ast::Program>,
    >(
        &mut self,
        call_type: callstack::ScriptCallType,
        source_info: &crate::SourceInfo,
        args: I,
        parse_result: Result<P, brush_parser::ParseError>,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let result = self
            .enter_script(call_type, source_info, args.map(Into::into))
            .run_parsed_result(parse_result, source_info, params)
            .await?;

        Ok(end_script_return(result))
    }

    /// Executes the given string as a shell program, returning the resulting exit status.
    ///
    /// # Arguments
    ///
    /// * `command` - The command to execute.
    /// * `source_info` - Information about the source of the command text.
    /// * `params` - Execution parameters.
    pub async fn run_string<S: Into<String>>(
        &mut self,
        command: S,
        source_info: &crate::SourceInfo,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        self.run_text(command.into(), ParseCaching::Yes, source_info, params)
            .await
    }

    /// Runs the text of a shell program. Like bash, which reads and runs a program a line at a
    /// time, the whole lines before a syntax error run before the error is reported, and when
    /// they change how the shell parses (`shopt -s extglob`), the rest is parsed again.
    async fn run_text(
        &mut self,
        text: String,
        caching: ParseCaching,
        source_info: &crate::SourceInfo,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        let parse_result = self.parse_text(&text, caching);

        if let Err(brush_parser::ParseError::ParsingNear(position)) = &parse_result {
            // Boxed: a rare path, kept out of every caller's future.
            let ran = Box::pin(self.run_lines_before_error(
                &text,
                position.line,
                caching,
                source_info,
                params,
            ))
            .await?;
            if let Some(result) = ran {
                return Ok(result);
            }
        }
        drop(text);

        self.run_parsed_result(parse_result, source_info, params)
            .await
    }

    /// Runs the whole lines of `text` before the syntax error at `line`. Returns the result
    /// when that ends the program or, as they changed how the shell parses, the rest ran too;
    /// `None` when the syntax error is still to be reported.
    async fn run_lines_before_error(
        &mut self,
        text: &str,
        line: usize,
        caching: ParseCaching,
        source_info: &crate::SourceInfo,
        params: &ExecutionParameters,
    ) -> Result<Option<ExecutionResult>, error::Error> {
        let Some(program) =
            lines_before(text, line).and_then(|before| self.parse_text(before, caching).ok())
        else {
            return Ok(None);
        };

        let parser_options = self.parser_options();
        let result = self
            .run_parsed_result(Ok(program), source_info, params)
            .await?;
        if !matches!(result.next_control_flow, ExecutionControlFlow::Normal) {
            return Ok(Some(result));
        }
        if self.parser_options() == parser_options {
            return Ok(None);
        }

        let rest = blank_lines_before(text, line);
        Box::pin(self.run_text(rest, caching, source_info, params))
            .await
            .map(Some)
    }

    /// Parses the text of a shell program.
    fn parse_text(
        &self,
        text: &str,
        caching: ParseCaching,
    ) -> Result<brush_parser::ast::Program, brush_parser::ParseError> {
        match caching {
            ParseCaching::Yes => self.parse_string(text),
            ParseCaching::No => self.parse(text.as_bytes()),
        }
    }

    /// Executes the given command, provided to a shell executable on the command
    /// line (i.e., via `-c`).
    ///
    /// It is expected that the shell will not be used for any further execution
    /// after this command; this function will perform any necessary shell exit
    /// handling.
    ///
    /// # Arguments
    ///
    /// * `command` - The command to execute.
    pub async fn run_dash_c_command<S: Into<String>>(
        &mut self,
        command: S,
    ) -> Result<ExecutionResult, error::Error> {
        self.start_command_string_mode();

        // Execute the command string.
        let params = self.default_exec_params();
        let source_info = SourceInfo::from("-c");
        let signals = self.signals.clone();
        let mut result =
            crate::signals::until_ended(&signals, self.run_string(command, &source_info, &params))
                .await?;

        self.end_command_string_mode()?;

        // Give the shell a chance to run on-exit tasks. An `exit` there sets the shell's
        // status; a failure there doesn't change the command's outcome.
        if let Ok(Some(status)) = self.run_exit_trap().await {
            result.exit_code = status.into();
        }

        Ok(result)
    }

    /// Executes the given script file, returning the resulting exit status.
    ///
    /// It is expected that the shell will not be used for any further execution
    /// after this command; this function will perform any necessary shell exit
    /// handling.
    ///
    /// # Arguments
    ///
    /// * `script_path` - The path to the script file to execute.
    /// * `args` - The arguments to pass to the script as positional parameters.
    pub async fn run_script<S: Into<String>, P: AsRef<Path>, I: Iterator<Item = S>>(
        &mut self,
        script_path: P,
        args: I,
    ) -> Result<ExecutionResult, error::Error> {
        let params = self.default_exec_params();
        let signals = self.signals.clone();
        let run = self.parse_and_execute_script_file(
            script_path.as_ref(),
            args,
            &params,
            callstack::ScriptCallType::Run,
        );
        let mut result = crate::signals::until_ended(&signals, run).await?;

        // Give the shell a chance to run on-exit tasks. An `exit` there sets the shell's
        // status; a failure there doesn't change the script's outcome.
        if let Ok(Some(status)) = self.run_exit_trap().await {
            result.exit_code = status.into();
        }

        Ok(result)
    }

    pub(crate) async fn run_parsed_result<P: std::borrow::Borrow<brush_parser::ast::Program>>(
        &mut self,
        parse_result: Result<P, brush_parser::ParseError>,
        source_info: &crate::SourceInfo,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        // If parsing succeeded, run the program. If there's a parse error, it's fatal (per spec).
        let result = match parse_result {
            Ok(prog) => prog.borrow().execute(self, params).await,
            Err(parse_err) => Err(error::Error::from(error::ErrorKind::ParseError(
                parse_err,
                source_info.clone(),
            ))
            .into_fatal()),
        };

        // Report any errors.
        match result {
            Ok(result) => Ok(result),
            Err(err) => {
                let _ = self.display_error(&mut params.stderr(self), &err);

                let result = err.into_result(self);
                self.set_last_exit_status(result.exit_code.into());

                Ok(result)
            }
        }
    }

    /// Executes the given parsed shell program, returning the resulting exit status.
    ///
    /// # Arguments
    ///
    /// * `program` - The program to execute.
    /// * `params` - Execution parameters.
    pub async fn run_program(
        &mut self,
        program: brush_parser::ast::Program,
        params: &ExecutionParameters,
    ) -> Result<ExecutionResult, error::Error> {
        program.execute(self, params).await
    }

    /// Evaluate the given arithmetic expression, returning the result.
    pub fn eval_arithmetic(
        &mut self,
        expr: &brush_parser::ast::ArithmeticExpr,
    ) -> Result<i64, error::Error> {
        Ok(expr.eval(self)?)
    }
}

/// The text of `text`'s lines before 1-based line `line`, if there are any.
/// Whether a program's text is parsed through the cache of parsed strings: a script file's
/// isn't, so that the cache holds no whole scripts.
#[derive(Clone, Copy)]
enum ParseCaching {
    Yes,
    No,
}

/// Uses up a `return` that ended a script at the script's boundary. All other control flow is
/// preserved.
const fn end_script_return(mut result: ExecutionResult) -> ExecutionResult {
    if matches!(
        result.next_control_flow,
        ExecutionControlFlow::ReturnFromFunctionOrScript
    ) {
        result.next_control_flow = ExecutionControlFlow::Normal;
    }
    result
}

/// Returns `text` with the lines before the given (1-based) line left empty, so that the rest
/// parses with its line numbers unchanged.
fn blank_lines_before(text: &str, line: usize) -> String {
    let rest = lines_before(text, line)
        .map_or(text, |before| text.get(before.len()..).unwrap_or_default());
    "\n".repeat(line.saturating_sub(1)) + rest
}

fn lines_before(text: &str, line: usize) -> Option<&str> {
    let end = text
        .match_indices('\n')
        .nth(line.checked_sub(2)?)
        .map(|(index, _)| index + 1)?;
    text.get(..end)
}

#[cfg(test)]
mod tests {
    use super::{blank_lines_before, lines_before};

    #[test]
    fn lines_before_a_line() {
        assert_eq!(lines_before("a\nb\nc", 3), Some("a\nb\n"));
        assert_eq!(lines_before("a\nb\nc", 2), Some("a\n"));
        assert_eq!(lines_before("a\nb", 1), None);
        assert_eq!(lines_before("a", 5), None);
    }

    #[test]
    fn blank_lines_before_a_line() {
        assert_eq!(blank_lines_before("a\nb\nc", 3), "\n\nc");
        assert_eq!(blank_lines_before("a\nb\nc", 1), "a\nb\nc");
    }
}
