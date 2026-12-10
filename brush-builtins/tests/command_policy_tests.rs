//! Integration tests for judging commands and redirections through a host's
//! `CommandPolicy`, and for the errors the shell reports as bash does.

#![cfg(test)]
#![allow(clippy::panic_in_result_fn)]

use std::path::Path;

use anyhow::Result;
use brush_builtins::{BuiltinSet, ShellBuilderExt as _};
use brush_core::extensions::{
    CommandPolicy, DefaultErrorFormatter, DefaultPathMapper, DefaultProcessLauncher,
    DefaultProcessSignaler, DefaultTaskSpawner, PolicyCommand, PolicyDenial, PolicyRedirect,
    ShellExtensionsImpl,
};

/// Denies a command with the word `forbidden` among its arguments, any command run in a
/// directory named `jail`, and writing a file whose name ends in `.locked`.
#[derive(Clone, Default)]
struct TestPolicy;

impl CommandPolicy for TestPolicy {
    fn check_command(&self, command: &PolicyCommand<'_>) -> Result<(), PolicyDenial> {
        if command.working_dir.ends_with("jail") {
            return Err(PolicyDenial::new("nothing runs in jail"));
        }
        if command
            .args
            .iter()
            .any(|arg| arg.to_string() == "forbidden")
        {
            return Err(PolicyDenial::new("a forbidden word"));
        }
        Ok(())
    }

    fn check_redirect(&self, redirect: &PolicyRedirect<'_>) -> Result<(), PolicyDenial> {
        let locked = redirect.path.to_string_lossy().ends_with(".locked");
        if locked && redirect.writes {
            return Err(PolicyDenial::new(format!(
                "locked (truncates: {})",
                redirect.truncates
            )));
        }
        Ok(())
    }
}

type Host = ShellExtensionsImpl<
    DefaultErrorFormatter,
    DefaultProcessLauncher,
    DefaultTaskSpawner,
    DefaultPathMapper,
    DefaultProcessSignaler,
    TestPolicy,
>;

/// What a script left behind: its status, and the files `out` and `err` it wrote in
/// `root`.
struct Outcome {
    status: u8,
    out: String,
    err: String,
}

/// Runs `script` in `root` with its standard output and error going to the files `out`
/// and `err` there.
async fn run(root: &Path, script: &str, substitution_limit: Option<usize>) -> Result<Outcome> {
    let mut shell = brush_core::Shell::builder_with_extensions::<Host>()
        .default_builtins(BuiltinSet::BashMode)
        .shell_name("bash".to_owned())
        .maybe_max_command_substitution_bytes(substitution_limit)
        .working_dir(root.to_path_buf())
        .build()
        .await?;
    let params = shell.default_exec_params();
    let script = format!("{{\n{script}\n}} >out 2>err");
    let result = shell
        .run_string(script, &brush_core::SourceInfo::default(), &params)
        .await?;
    let read = |name: &str| std::fs::read_to_string(root.join(name)).unwrap_or_default();
    Ok(Outcome {
        status: u8::from(result.exit_code),
        out: read("out"),
        err: read("err"),
    })
}

#[tokio::test]
async fn a_denied_command_fails_after_expansion_and_the_script_goes_on() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let script = r#"
        word=forbidden
        echo "$word"
        echo "status $?"
        f() { echo "in f"; }
        f forbidden
        echo "status $?"
        echo allowed
    "#;
    let outcome = run(dir.path(), script, None).await?;

    assert_eq!(outcome.out, "status 126\nstatus 126\nallowed\n");
    assert_eq!(
        outcome.err,
        "error: echo: denied by policy: a forbidden word\n\
         error: f: denied by policy: a forbidden word\n"
    );
    assert_eq!(outcome.status, 0);
    Ok(())
}

#[tokio::test]
async fn a_denied_command_ends_the_script_under_errexit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let outcome = run(dir.path(), "set -e\necho forbidden\necho after", None).await?;

    assert_eq!(outcome.out, "");
    assert_eq!(outcome.status, 126);
    Ok(())
}

#[tokio::test]
async fn the_policy_sees_the_working_directory_the_command_runs_in() -> Result<()> {
    let dir = tempfile::tempdir()?;
    std::fs::create_dir(dir.path().join("jail"))?;
    let outcome = run(
        dir.path(),
        "cd jail\necho inside\ncd ..\necho outside",
        None,
    )
    .await?;

    // `cd ..` itself runs in jail.
    assert_eq!(outcome.out, "");
    assert!(
        outcome
            .err
            .contains("echo: denied by policy: nothing runs in jail"),
        "{}",
        outcome.err
    );
    Ok(())
}

#[tokio::test]
async fn a_denied_redirection_leaves_the_file_as_it_was() -> Result<()> {
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("keep.locked"), "kept\n")?;
    let script = r#"
        echo new > keep.locked
        echo "status $?"
        echo more >> keep.locked
        echo "status $?"
        read -r line < keep.locked
        echo "$line"
    "#;
    let outcome = run(dir.path(), script, None).await?;

    assert_eq!(outcome.out, "status 1\nstatus 1\nkept\n");
    assert_eq!(
        outcome.err,
        "error: keep.locked: denied by policy: locked (truncates: true)\n\
         error: keep.locked: denied by policy: locked (truncates: false)\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("keep.locked"))?,
        "kept\n"
    );
    Ok(())
}

#[tokio::test]
async fn an_invalid_option_is_reported_as_bash_does() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let outcome = run(dir.path(), "cd -Q\necho \"status $?\"", None).await?;

    assert_eq!(outcome.out, "status 2\n");
    let mut lines = outcome.err.lines();
    assert_eq!(lines.next(), Some("error: cd: -Q: invalid option"));
    assert!(
        lines
            .next()
            .is_some_and(|l| l.starts_with("cd: usage: cd ")),
        "{}",
        outcome.err
    );
    Ok(())
}

#[tokio::test]
async fn builtin_errors_start_with_the_shell_name() -> Result<()> {
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("f"), "")?;
    let script = "let\ncd /no/such/dir_zz\ncd f\nlocal x=1\ntype nope_zz";
    let outcome = run(dir.path(), script, None).await?;

    assert_eq!(
        outcome.err,
        "bash: let: expression expected\n\
         bash: cd: /no/such/dir_zz: No such file or directory\n\
         bash: cd: f: Not a directory\n\
         bash: local: can only be used in a function\n\
         bash: type: nope_zz: not found\n"
    );
    Ok(())
}

#[tokio::test]
async fn a_command_substitution_keeps_at_most_its_limit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let script = r#"
        x=$(for i in 1 2 3 4 5 6 7 8 9; do echo "$i"; done)
        printf '%s|' "$x"
        y=$(echo 1234)
        printf '%s\n' "$y"
    "#;
    let outcome = run(dir.path(), script, Some(5)).await?;

    // `1\n2\n3` is five bytes; `1234\n` fits.
    assert_eq!(outcome.out, "1\n2\n3|1234\n");
    assert_eq!(
        outcome.err,
        "error: warning: command substitution: output cut at 5 bytes\n"
    );
    Ok(())
}
