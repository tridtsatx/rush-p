use std::io::Write;
use std::path::{Path, PathBuf};

use brush_core::{ExecutionResult, builtins, error};

/// Change the current shell working directory.
#[derive(winnow_args::Args)]
#[arg(disable_help_short, disable_version_flag, disable_help_subcommand)]
pub(crate) struct CdCommand {
    /// Force following symlinks.
    #[arg(short = 'L', overrides = "-P")]
    force_follow_symlinks: bool,

    /// Use physical dir structure without following symlinks.
    #[arg(short = 'P', overrides = "-L")]
    use_physical_dir: bool,

    /// Exit with non zero exit status if current working directory resolution fails.
    #[arg(short = 'e')]
    exit_on_failed_cwd_resolution: bool,

    /// Show file with extended attributes as a dir with extended
    /// attributes.
    #[arg(short = '@')]
    file_with_xattr_as_dir: bool,

    /// By default it is the value of the HOME shell variable. If `TARGET_DIR` is "-", it is
    /// converted to $OLDPWD.
    #[arg(positional)]
    target_dir: Option<PathBuf>,
}

brush_winnow_args_adapter::impl_parse_args!(CdCommand);

impl<SE: brush_core::ShellExtensions> builtins::Builtin<SE> for CdCommand {
    type Error = brush_core::Error;

    async fn execute(
        self,
        context: brush_core::ExecutionContext<'_, SE>,
    ) -> Result<ExecutionResult, Self::Error> {
        // TODO(cd): implement 'cd -@'
        if self.file_with_xattr_as_dir {
            return error::unimp("cd -@");
        }

        let mut should_print = false;
        let mut target_dir = if let Some(target_dir) = &self.target_dir {
            // `cd -', equivalent to `cd $OLDPWD'
            if target_dir.as_os_str() == "-" {
                should_print = true;
                if let Some(oldpwd) = context.shell.env_str("OLDPWD") {
                    PathBuf::from(oldpwd.to_string())
                } else {
                    context.report_error("OLDPWD not set")?;
                    return Ok(ExecutionResult::general_error());
                }
            } else {
                // TODO(cd): remove clone, and use temporary lifetime extension after rust 1.75
                target_dir.clone()
            }
        // `cd' without arguments is equivalent to `cd $HOME'
        } else {
            if let Some(home_var) = context.shell.env_str("HOME") {
                PathBuf::from(home_var.to_string())
            } else {
                context.report_error("HOME not set")?;
                return Ok(ExecutionResult::general_error());
            }
        };

        if self.use_physical_dir
            || context
                .shell
                .options()
                .do_not_resolve_symlinks_when_changing_dir
        {
            // -e is only relevant in physical mode.
            if self.exit_on_failed_cwd_resolution {
                return error::unimp("cd -e");
            }

            target_dir = match brush_core::sys::fs::canonicalize(
                &context.shell.absolute_path(&target_dir),
            ) {
                Ok(path) => path,
                Err(err) => return report_failed_change(&context, &target_dir, err.into()),
            };
        }

        if let Err(err) = context.shell.set_working_dir(&target_dir) {
            return report_failed_change(&context, &target_dir, err);
        }

        // Bash compatibility
        // https://www.gnu.org/software/bash/manual/bash.html#index-cd
        // If a non-empty directory name from CDPATH is used, or if '-' is the first argument, and
        // the directory change is successful, the absolute pathname of the new working
        // directory is written to the standard output.
        if should_print {
            writeln!(context.stdout(), "{}", target_dir.display())?;
        }

        Ok(ExecutionResult::success())
    }
}

/// Reports a directory that `cd` (or `pushd`) can't change to as bash does, naming it as
/// the script did: `bash: cd: /x: No such file or directory`. Errors that aren't about the
/// directory are returned.
pub(crate) fn report_failed_change<SE: brush_core::ShellExtensions>(
    context: &brush_core::ExecutionContext<'_, SE>,
    dir: &Path,
    err: brush_core::Error,
) -> Result<ExecutionResult, brush_core::Error> {
    let message = match err.kind() {
        error::ErrorKind::NotADirectory(_) => "Not a directory".to_owned(),
        error::ErrorKind::IoError(io_err) => error::io_error_message(io_err),
        _ => return Err(err),
    };
    context.report_error(format_args!("{}: {message}", dir.display()))?;
    Ok(ExecutionResult::general_error())
}
