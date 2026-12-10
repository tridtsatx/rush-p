//! Process substitutions reaching Windows programs, which can't open `/dev/fd/N`,
//! as named pipes. Only programs: a plain shell has no builtins.

#![cfg(windows)]
#![cfg(test)]
#![allow(clippy::panic_in_result_fn)]

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;

/// How long a script or a polled condition may take.
const TIMEOUT: Duration = Duration::from_secs(30);

/// Runs `script` in a new shell in `dir`, returning its exit status.
async fn run(dir: &Path, script: &str) -> Result<u8> {
    let mut shell = brush_core::Shell::builder()
        .working_dir(dir.to_path_buf())
        .build()
        .await?;
    let params = shell.default_exec_params();
    let source = brush_core::SourceInfo::default();
    let run = shell.run_string(script, &source, &params);
    let result = tokio::time::timeout(TIMEOUT, run).await??;
    Ok(u8::from(result.exit_code))
}

/// The contents of `path` once it has some, with Unix line endings.
fn wait_for_text(path: &Path) -> String {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        if !text.is_empty() || Instant::now() >= deadline {
            return text.replace("\r\n", "\n");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_substitutions_are_named_pipes_for_programs() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let out = dir.path().join("out.txt");

    // `type` opens a file to look at it before it opens it to read.
    let status = run(
        dir.path(),
        "cmd.exe /c type <(cmd.exe /c echo one) > out.txt",
    )
    .await?;
    assert_eq!((status, wait_for_text(&out).as_str()), (0, "one\n"));

    // Several at once, each its own pipe (`type` names each file on stderr).
    let status = run(
        dir.path(),
        "cmd.exe /c type <(cmd.exe /c echo a) <(cmd.exe /c echo b) > out.txt 2> names.txt",
    )
    .await?;
    let names = wait_for_text(&dir.path().join("names.txt"));
    assert_eq!(
        (status, wait_for_text(&out).as_str()),
        (0, "a\nb\n"),
        "{names}"
    );
    assert!(names.contains(r"\\.\pipe\rush-p-"), "{names}");

    // A program that reads it once, straight away.
    let status = run(
        dir.path(),
        "sort.exe <(cmd.exe /c \"echo b& echo a\") > out.txt",
    )
    .await?;
    assert_eq!((status, wait_for_text(&out).as_str()), (0, "a\nb\n"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pipe_the_program_never_opens_closes_when_it_exits() -> Result<()> {
    let dir = tempfile::tempdir()?;
    // The list fills the pipe and blocks until its reading end closes; only then does
    // it get to write the file.
    let status = run(
        dir.path(),
        r#"cmd.exe /c rem <(cmd.exe /c "for /l %i in (1,1,50000) do @echo %i"; cmd.exe /c "echo done> done.txt")"#,
    )
    .await?;
    assert_eq!(status, 0);
    assert_eq!(wait_for_text(&dir.path().join("done.txt")), "done\n");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn programs_write_to_output_substitutions() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let status = run(
        dir.path(),
        r#"cmd.exe /c "echo hi>" >(findstr.exe . > out.txt)"#,
    )
    .await?;
    assert_eq!(status, 0);
    assert_eq!(wait_for_text(&dir.path().join("out.txt")), "hi\n");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn redirected_substitutions_leave_programs_their_standard_streams() -> Result<()> {
    let dir = tempfile::tempdir()?;
    // Descriptor 63 is no argument here: the program just doesn't get it.
    let status = run(dir.path(), "findstr.exe . < <(cmd.exe /c echo x) > out.txt").await?;
    assert_eq!(
        (status, wait_for_text(&dir.path().join("out.txt")).as_str()),
        (0, "x\n")
    );
    Ok(())
}
