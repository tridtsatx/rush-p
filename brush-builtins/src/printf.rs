use std::{ffi::OsString, io::Write, ops::ControlFlow};
use uucore::format;

use brush_core::{Error, ErrorKind, ExecutionResult, builtins, escape, expansion};

mod numeric;

/// Format a string.
#[derive(winnow_args::Args)]
#[arg(disable_help_flag, disable_version_flag, disable_help_subcommand)]
pub(crate) struct PrintfCommand {
    /// If specified, the output of the command is assigned to this variable.
    #[arg(short = 'v', allow_hyphen_values)]
    output_variables: Vec<String>,

    /// Format string + arguments to the format string.
    #[arg(positional, stop_flags, required)]
    format_and_args: Vec<String>,
}

brush_winnow_args_adapter::impl_parse_args!(PrintfCommand);

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for PrintfCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        // Every -v name must be valid, not just the last one, which is used.
        let parser_options = context.shell.parser_options();
        if let Some(invalid) = self
            .output_variables
            .iter()
            .find(|name| !valid_output_variable(name, &parser_options))
        {
            writeln!(
                context.stderr(),
                "{}: `{invalid}': not a valid identifier",
                context.command_name
            )?;
            return Ok(ExecutionResult::new(2));
        }

        // An argument that isn't a number (`%d abc`) is reported on the shell's stderr, is formatted
        // as bash does, and makes the exit status 1. What the check of the arguments can't foresee
        // is still reported by uucore itself, in its exit code.
        uucore::error::set_exit_code(0);

        // Worded as bash words it: `bash: printf: x: invalid number`.
        let message_prefix = match context.shell.current_shell_name() {
            Some(shell_name) => std::format!("{shell_name}: {}", context.command_name),
            None => context.command_name.clone(),
        };

        let all_numbers_valid;
        if let Some(variable_name) = self.output_variables.last() {
            // Format to a u8 vector.
            let mut result: Vec<u8> = vec![];
            all_numbers_valid = format(
                self.format_and_args.as_slice(),
                &mut result,
                &message_prefix,
                context.stderr(),
            )?;

            // Convert to a string.
            let result_str = String::from_utf8(result).map_err(|_| {
                brush_core::ErrorKind::PrintfInvalidUsage("invalid UTF-8 output".into())
            })?;

            // Assign to the selected variable.
            expansion::assign_to_named_parameter(
                context.shell,
                &context.params,
                variable_name,
                result_str,
            )
            .await?;
        } else {
            all_numbers_valid = format(
                self.format_and_args.as_slice(),
                context.stdout(),
                &message_prefix,
                context.stderr(),
            )?;
            context.stdout().flush()?;
        }

        Ok(ExecutionResult::new(u8::from(
            !all_numbers_valid || uucore::error::get_exit_code() != 0,
        )))
    }
}

/// Whether `name` is a variable name, or one followed by a non-empty `[subscript]`,
/// by the grammar of an assignment's name. The subscript isn't evaluated here.
fn valid_output_variable(name: &str, options: &brush_parser::ParserOptions) -> bool {
    use brush_parser::ast::{AssignmentName, AssignmentValue};
    match brush_parser::word::parse_scalar_assignment(&format!("{name}="), options) {
        Ok(assignment) if !assignment.append => {
            matches!(&assignment.value, AssignmentValue::Scalar(word) if word.value.is_empty())
                && match assignment.name {
                    AssignmentName::VariableName(_) => true,
                    AssignmentName::ArrayElementName(_, index) => !index.is_empty(),
                }
        }
        _ => false,
    }
}

/// Formats to `writer`. Numbers that aren't valid are reported to `stderr`, prefixed with
/// `command_name`, before anything is written; returns whether there were none.
fn format(
    format_and_args: &[String],
    writer: impl Write,
    command_name: &str,
    stderr: impl Write,
) -> Result<bool, brush_core::Error> {
    match format_and_args {
        // Handle format string with arguments using uucore
        [fmt, args @ ..] => format_via_uucore(fmt, args.iter(), writer, command_name, stderr),
        // Handle case with no format string (we shouldn't be able to get here since parsing
        // fails when the format string is missing)
        [] => Err(ErrorKind::PrintfInvalidUsage("missing operand".into()).into()),
    }
}

fn format_via_uucore(
    format_string: &str,
    args: impl Iterator<Item = impl Into<OsString>>,
    mut writer: impl Write,
    command_name: &str,
    mut stderr: impl Write,
) -> Result<bool, brush_core::Error> {
    // Convert string arguments to FormatArgument::Unparsed
    let mut format_args: Vec<_> = args
        .map(|s| format::FormatArgument::Unparsed(s.into()))
        .collect();

    // Parse format string once.
    let format_items = parse_format_string(format_string)?;

    // uucore would report a bad number on the process's stderr; settle them ourselves instead.
    let bad_numbers = numeric::resolve_bad_numbers(&format_items, &mut format_args);
    for bad in &bad_numbers {
        writeln!(
            stderr,
            "{command_name}: {}: {}",
            bad.arg,
            bad.reason.message()
        )?;
    }

    run_format(
        &format_items,
        &format_args,
        |(item, backslash_quote), args| {
            if let (format::FormatItem::Spec(format::Spec::QuotedString { position }), true) =
                (item, *backslash_quote)
            {
                let arg = args.next_string(*position).to_string_lossy();
                let quoted = quote_printf_q(&arg);
                write!(writer, "{quoted}")?;
                return Ok(ControlFlow::Continue(()));
            }

            item.write(&mut writer, args).map_err(|e| match e {
                // Propagate I/O errors directly so they can be handled appropriately
                format::FormatError::IoError(io_err) => Error::from(io_err),
                // Wrap other format errors
                other => Error::from(ErrorKind::PrintfInvalidUsage(std::format!(
                    "printf formatting error: {other}"
                ))),
            })
        },
    )?;

    Ok(bad_numbers.is_empty())
}

/// Runs through the format items once per batch of arguments, handing each item to `each` along
/// with the arguments; `each` can stop the batch by returning `Break`.
fn run_format<'a, E>(
    format_items: &[ParsedFormatItem],
    format_args: &'a [format::FormatArgument],
    mut each: impl FnMut(
        &ParsedFormatItem,
        &mut format::FormatArguments<'a>,
    ) -> Result<ControlFlow<()>, E>,
) -> Result<(), E> {
    // Wrap the format arguments.
    let mut format_args_wrapper = format::FormatArguments::new(format_args);

    // Determine whether the format string contains any specifiers that consume arguments. If it
    // doesn't, then we must only run through it once -- even when extra arguments are provided --
    // since otherwise we'd loop forever waiting for arguments that will never be consumed. This
    // matches the behavior of other shells, which print such a format string exactly once.
    let format_consumes_args = format_items
        .iter()
        .any(|(item, _)| matches!(item, format::FormatItem::Spec(_)));

    // Keep going until we've exhausted all format arguments. Also make sure to run at least once
    // even if there's no format arguments.
    while format_args.is_empty() || !format_args_wrapper.is_exhausted() {
        // Process all format items, in order. We'll bail when we're told to stop.
        for item in format_items {
            if each(item, &mut format_args_wrapper)? == ControlFlow::Break(()) {
                break;
            }
        }

        // If the format string doesn't consume any arguments, stop now; otherwise we'd reprocess
        // it forever since no arguments will ever be consumed.
        if !format_consumes_args {
            break;
        }

        // Start next batch if not exhausted
        if !format_args_wrapper.is_exhausted() {
            format_args_wrapper.start_next_batch();
        }

        if format_args.is_empty() {
            break;
        }
    }

    Ok(())
}

fn quote_printf_q(s: &str) -> String {
    // Like bash's, this escapes commas too, so the result is safe even inside a brace
    // expansion.
    let options = escape::QuoteOptions::builder()
        .preferred_mode(escape::QuoteMode::BackslashEscape)
        .quote_commas(true)
        .build();
    escape::quote(s, &options).into_owned()
}

type ParsedFormatItem = (format::FormatItem<format::EscapedChar>, bool);

fn parse_format_string(format_string: &str) -> Result<Vec<ParsedFormatItem>, brush_core::Error> {
    let format_items: Result<Vec<_>, _> = format::parse_spec_and_escape(format_string.as_bytes())
        .map(|result| match result {
            Ok(item @ format::FormatItem::Spec(format::Spec::QuotedString { .. })) => {
                Ok((item, true))
            }
            Ok(item) => Ok((item, false)),
            // Fixed q/Q modifiers are deliberately ignored; dynamic modifiers remain unsupported
            // until uucore exposes quoted-string metadata.
            Err(format::FormatError::SpecError(spec, span))
                if matches!(spec.last(), Some(b'q' | b'Q'))
                    && !spec.contains(&b'*')
                    && !spec.contains(&b'$') =>
            {
                let mut bare_q: &[u8] = b"q";
                let item = format::Spec::parse(&mut bare_q)
                    .map(format::FormatItem::Spec)
                    .map_err(|spec| format::FormatError::SpecError(spec.to_vec(), span))?;
                Ok((item, !spec.contains(&b'#')))
            }
            Err(error) => Err(error),
        })
        .collect();

    // Observe any errors we encountered along the way.
    let format_items = format_items
        .map_err(|e| ErrorKind::PrintfInvalidUsage(format!("printf parsing error: {e}")))?;

    Ok(format_items)
}

#[cfg(test)]
#[expect(clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use anyhow::Result;

    fn sprintf_via_uucore(
        format_string: &str,
        args: impl Iterator<Item = impl Into<OsString>>,
    ) -> Result<String> {
        Ok(sprintf_reporting(format_string, args)?.0)
    }

    /// Output, what was reported on stderr, and whether every number was valid.
    fn sprintf_reporting(
        format_string: &str,
        args: impl Iterator<Item = impl Into<OsString>>,
    ) -> Result<(String, String, bool)> {
        let mut result = vec![];
        let mut stderr = vec![];
        let valid = format_via_uucore(format_string, args, &mut result, "printf", &mut stderr)?;

        Ok((
            String::from_utf8(result)?,
            String::from_utf8(stderr)?,
            valid,
        ))
    }

    fn assert_reports(
        format_string: &str,
        args: &[&str],
        expected_output: &str,
        expected_stderr: &str,
    ) -> Result<()> {
        let (output, stderr, valid) = sprintf_reporting(format_string, args.iter())?;
        assert_eq!(output, expected_output);
        assert_eq!(stderr, expected_stderr);
        assert_eq!(valid, expected_stderr.is_empty());
        Ok(())
    }

    #[test]
    fn test_basic_sprintf() -> Result<()> {
        assert_eq!(sprintf_via_uucore("%s", std::iter::once(&"xyz"))?, "xyz");
        assert_eq!(sprintf_via_uucore(r"%d\n", std::iter::once(&"1"))?, "1\n");

        Ok(())
    }

    #[test]
    fn test_sprintf_without_args() -> Result<()> {
        let empty: [&str; 0] = [];

        assert_eq!(sprintf_via_uucore("xyz", empty.iter())?, "xyz");
        assert_eq!(sprintf_via_uucore("%s|", empty.iter())?, "|");

        Ok(())
    }

    #[test]
    fn test_sprintf_with_cycles() -> Result<()> {
        assert_eq!(sprintf_via_uucore("%s|", ["x", "y"].iter())?, "x|y|");

        Ok(())
    }

    #[test]
    fn test_numbers_that_are_valid_are_left_alone() -> Result<()> {
        assert_reports(
            "%d|%u|%x|%f\n",
            &["-5", "7", "0x1f", "2.5"],
            "-5|7|1f|2.500000\n",
            "",
        )?;
        assert_reports("%d %d %d\n", &[" 5", "010", "+3"], "5 8 3\n", "")?;
        assert_reports("%u\n", &["-1"], "18446744073709551615\n", "")?;
        assert_reports("%s|%c|%b\n", &["abc", "xyz", "a\\tb"], "abc|x|a\tb\n", "")
    }

    #[test]
    fn test_invalid_number() -> Result<()> {
        assert_reports(
            "%d|%s|%.1f\n",
            &["x", "y", "z"],
            "0|y|0.0\n",
            "printf: x: invalid number\nprintf: z: invalid number\n",
        )?;
        assert_reports(
            "%x %u %o\n",
            &["x", "y", "z"],
            "0 0 0\n",
            "printf: x: invalid number\nprintf: y: invalid number\nprintf: z: invalid number\n",
        )?;
        assert_reports("%d\n", &[""], "0\n", "printf: : invalid number\n")
    }

    #[test]
    fn test_partial_number() -> Result<()> {
        assert_reports(
            "%d\n",
            &["12abc"],
            "12\n",
            "printf: 12abc: invalid number\n",
        )?;
        assert_reports("%d\n", &["1.5"], "1\n", "printf: 1.5: invalid number\n")?;
        assert_reports("%i\n", &["5 "], "5\n", "printf: 5 : invalid number\n")
    }

    #[test]
    fn test_number_out_of_range() -> Result<()> {
        assert_reports(
            "%d\n",
            &["99999999999999999999"],
            "9223372036854775807\n",
            "printf: 99999999999999999999: Numerical result out of range\n",
        )?;
        assert_reports(
            "%d\n",
            &["-99999999999999999999"],
            "-9223372036854775808\n",
            "printf: -99999999999999999999: Numerical result out of range\n",
        )?;
        assert_reports(
            "%u\n",
            &["18446744073709551616"],
            "18446744073709551615\n",
            "printf: 18446744073709551616: Numerical result out of range\n",
        )
    }

    #[test]
    fn test_character_constants() -> Result<()> {
        assert_reports("%d %d\n", &["'A", "\"A"], "65 65\n", "")?;
        // What follows the character is ignored, silently.
        assert_reports("%d\n", &["'AB"], "65\n", "")?;
        assert_reports("%d\n", &["'"], "0\n", "")?;
        assert_reports("%f\n", &["'A"], "65.000000\n", "")
    }

    #[test]
    fn test_conversions_that_read_no_number() -> Result<()> {
        assert_reports("%c|%s|%b|%q\n", &["x", "y", "z", "w"], "x|y|z|w\n", "")?;
        assert_reports("%s\n", &["12abc", "x"], "12abc\nx\n", "")
    }

    #[test]
    fn test_star_width_and_precision() -> Result<()> {
        assert_reports("%*d|\n", &["x", "5"], "5|\n", "printf: x: invalid number\n")?;
        assert_reports(
            "%.*f|\n",
            &["x", "3.14"],
            "3|\n",
            "printf: x: invalid number\n",
        )?;
        assert_reports("%*d|\n", &["4", "5"], "   5|\n", "")?;
        // The value after a width that is fine is checked too.
        assert_reports(
            "%*d|\n",
            &["4", "z"],
            "   0|\n",
            "printf: z: invalid number\n",
        )?;
        // A string isn't a number, but its width is.
        assert_reports(
            "%*s|\n",
            &["w", "str"],
            "str|\n",
            "printf: w: invalid number\n",
        )
    }

    #[test]
    fn test_invalid_numbers_across_batches() -> Result<()> {
        assert_reports(
            "%d %s\n",
            &["1", "x", "y", "z"],
            "1 x\n0 z\n",
            "printf: y: invalid number\n",
        )?;
        assert_reports(
            "%d\n",
            &["1", "x", "3", "y"],
            "1\n0\n3\n0\n",
            "printf: x: invalid number\nprintf: y: invalid number\n",
        )
    }

    #[test]
    fn test_positional_invalid_number() -> Result<()> {
        assert_reports(
            "%2$d %1$d\n",
            &["x", "7"],
            "7 0\n",
            "printf: x: invalid number\n",
        )
    }
}
