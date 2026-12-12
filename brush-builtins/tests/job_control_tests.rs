//! Integration tests for signals and jobs that the shell emulates in-process: `kill` to the
//! shell and its subshells, traps, background jobs with process IDs, `wait`, `jobs`, and
//! the host's `ProcessSignaler` and background-job launcher.

#![cfg(test)]
#![allow(clippy::panic_in_result_fn)]

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use brush_builtins::{BuiltinSet, ShellBuilderExt as _};
use brush_core::extensions::{
    DefaultErrorFormatter, DefaultPathMapper, DefaultProcessLauncher, DefaultTaskSpawner,
    ProcessLauncher, ProcessSignaler, ShellExtensionsImpl,
};
use brush_core::processes::{ChildProcess, LaunchRequest};
use brush_core::traps::TrapSignal;

/// What the host was asked to do: signal a foreign process, or stop a background job's
/// processes (and with which signal number).
#[derive(Clone, Default)]
struct Record(Arc<Mutex<Vec<String>>>);

impl Record {
    fn push(&self, entry: String) {
        self.0.lock().unwrap().push(entry);
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

static RECORD: std::sync::LazyLock<Record> = std::sync::LazyLock::new(Record::default);

/// Records every request; a foreign process 4242 exists, any other does not.
#[derive(Clone, Default)]
struct TestSignaler;

impl ProcessSignaler for TestSignaler {
    fn signal_process(&self, pid: i32, signal: TrapSignal) -> Result<(), brush_core::Error> {
        RECORD.push(format!(
            "signal {pid} {}",
            i32::try_from(signal).unwrap_or(-1)
        ));
        if pid == 4242 {
            Ok(())
        } else {
            Err(brush_core::ErrorKind::NoSuchProcess.into())
        }
    }

    fn check_process(&self, pid: i32) -> Result<(), brush_core::Error> {
        RECORD.push(format!("check {pid}"));
        if pid == 4242 {
            Ok(())
        } else {
            Err(brush_core::ErrorKind::NoSuchProcess.into())
        }
    }
}

/// The default launcher, which records the stops of background jobs' launchers.
#[derive(Clone, Default)]
struct TestLauncher {
    background: bool,
}

impl ProcessLauncher for TestLauncher {
    fn spawn(&self, request: LaunchRequest) -> Result<ChildProcess, std::io::Error> {
        DefaultProcessLauncher.spawn(request)
    }

    fn for_background_job(&self) -> Self {
        Self { background: true }
    }

    fn stop(&self, signal: TrapSignal) -> impl Future<Output = ()> + Send {
        if self.background {
            RECORD.push(format!("stop {}", i32::try_from(signal).unwrap_or(-1)));
        }
        std::future::ready(())
    }
}

type Host = ShellExtensionsImpl<
    DefaultErrorFormatter,
    TestLauncher,
    DefaultTaskSpawner,
    DefaultPathMapper,
    TestSignaler,
>;

/// Runs `script` as `bash -c` does, in `dir`; returns its status and what it wrote to
/// `out` there.
async fn run(dir: &Path, script: &str) -> Result<(u8, String)> {
    let mut shell = brush_core::Shell::builder_with_extensions::<Host>()
        .default_builtins(BuiltinSet::BashMode)
        .working_dir(dir.to_path_buf())
        .build()
        .await?;
    let result = shell.run_dash_c_command(script).await?;
    let out = std::fs::read_to_string(dir.join("out")).unwrap_or_default();
    Ok((u8::from(result.exit_code), out))
}

// The tests share RECORD: one test runs them in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signals_and_jobs() -> Result<()> {
    traps_run_for_the_shells_own_signals().await?;
    a_signal_ends_a_subshell_with_its_exit_trap().await?;
    a_broken_pipe_obeys_the_producers_disposition().await?;
    an_untrapped_signal_ends_the_shell_after_its_exit_trap().await?;
    background_jobs_have_pids_to_wait_for_and_kill().await?;
    a_signal_can_reenter_its_own_trap().await?;
    process_substitutions_are_waitable_but_not_jobs().await?;
    wait_n_and_jobs().await?;
    foreign_processes_go_to_the_hosts_signaler().await?;
    group_sends_stay_inside_the_embedded_shell().await?;
    Ok(())
}

async fn traps_run_for_the_shells_own_signals() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let script = r"
        exec > out
        trap 'echo term' TERM
        trap 'echo usr1' 10
        trap '' INT
        kill $$; kill -s USR1 $$; kill -INT $$
        trap -p INT
        echo after
    ";
    let (status, out) = run(dir.path(), script).await?;
    assert_eq!(status, 0);
    assert_eq!(out, "term\nusr1\ntrap -- '' SIGINT\nafter\n");
    Ok(())
}

async fn a_signal_can_reenter_its_own_trap() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let script = r"
        exec > out
        n=0
        trap 'n=$((n + 1)); echo in$n; [ $n -lt 3 ] && kill -USR1 $$; echo out$n' USR1
        kill -USR1 $$
    ";
    let (status, out) = run(dir.path(), script).await?;
    assert_eq!(status, 0);
    assert_eq!(out, "in1\nin2\nin3\nout3\nout3\nout3\n");
    Ok(())
}

async fn process_substitutions_are_waitable_but_not_jobs() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let script = r"
        exec > out
        echo data > >(while read -r line; do echo got:$line; done; exit 7)
        pid=$!
        jobs -p
        wait $pid; echo consumer=$?
        read -r line < <(echo reply; exit 5)
        [ $pid != $! ] && echo $line
        wait $!; echo producer=$?
        echo last > >(read -r line; echo got:$line; exit 9)
        wait; echo all=$?
    ";
    let (status, out) = run(dir.path(), script).await?;
    assert_eq!(status, 0);
    assert_eq!(
        out,
        "got:data\nconsumer=7\nreply\nproducer=5\ngot:last\nall=0\n"
    );
    Ok(())
}

async fn a_signal_ends_a_subshell_with_its_exit_trap() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let script = r"
        exec > out
        trap 'echo parent' TERM EXIT
        ( trap 'echo cleanup' EXIT; kill -TERM $BASHPID; echo survived ); echo rc=$?
        ( [ $BASHPID != $$ ] && echo own-pid; kill $$ ); echo after
    ";
    let (status, out) = run(dir.path(), script).await?;
    assert_eq!(status, 0);
    assert_eq!(out, "cleanup\nrc=143\nown-pid\nparent\nafter\nparent\n");
    Ok(())
}

async fn a_broken_pipe_obeys_the_producers_disposition() -> Result<()> {
    for (disposition, expected) in [
        ("", "write=0\nstages=141 0\n"),
        ("trap '' PIPE;", "write=0\nwrite=1\nwrite=1\nstages=0 0\n"),
        (
            "trap 'echo trap=$? >&3' PIPE;",
            "write=0\ntrap=1\nwrite=1\ntrap=1\nwrite=1\nstages=0 0\n",
        ),
    ] {
        let dir = tempfile::tempdir()?;
        // A builtin reader avoids relying on external programs on Windows.
        let script = format!(
            r"
                exec > out 3>&1
                trap 'echo parent-pipe' PIPE
                {{
                    {disposition}
                    i=0
                    while [ $i -lt 3 ]; do
                        printf '%0262144d\n' 0
                        echo write=$? >&3
                        i=$((i + 1))
                    done
                }} 2>/dev/null | {{ read -r line; }}
                echo stages=${{PIPESTATUS[*]}}
            "
        );
        let (status, out) = run(dir.path(), &script).await?;
        assert_eq!(status, 0, "{out}");
        assert_eq!(out, expected);
    }
    Ok(())
}

async fn an_untrapped_signal_ends_the_shell_after_its_exit_trap() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let script = "exec > out; trap 'echo bye' EXIT; kill -HUP $$; echo not-here";
    let (status, out) = run(dir.path(), script).await?;
    assert_eq!(status, 129);
    assert_eq!(out, "bye\n");
    Ok(())
}

async fn background_jobs_have_pids_to_wait_for_and_kill() -> Result<()> {
    RECORD.take();
    let dir = tempfile::tempdir()?;
    // The busy loops never wait on anything: a signal ends them at their next command.
    let script = r"
        exec > out
        (exit 3) & pid=$!
        [ $pid -gt 4194304 ] && echo pseudo
        wait $pid; echo rc=$?
        while :; do :; done &
        pid=$!
        kill -0 $pid && echo alive
        kill $pid; wait $pid; echo rc=$?
        kill -0 $pid 2>/dev/null || echo gone
        while :; do :; done &
        kill -9 %1; wait %1; echo rc=$?
        wait 12345; echo rc=$?
    ";
    let (status, out) = run(dir.path(), script).await?;
    assert_eq!(status, 0, "{out}");
    assert_eq!(out, "pseudo\nrc=3\nalive\nrc=143\ngone\nrc=137\nrc=127\n");
    let record = RECORD.take();
    assert!(record.contains(&"stop 15".to_owned()), "{record:?}");
    assert!(record.contains(&"stop 9".to_owned()), "{record:?}");
    Ok(())
}

async fn wait_n_and_jobs() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let script = r"
        exec > out
        while :; do :; done &
        (exit 2) &
        wait -n -p which; echo first=$? which-is-pid=$(( which > 4194304 ))
        jobs
        jobs -l | { read -r spec pid state rest; echo $spec $state; }
        pid=$(jobs -p); set -- $pid; echo $#
        disown %1; set -- $(jobs -p); echo $#
        kill $pid; echo killed=$?
        fg; echo fg=$?
    ";
    let (status, out) = run(dir.path(), script).await?;
    assert_eq!(status, 0, "{out}");
    // A compound command is listed over several lines, as bash lists it.
    let expected = "first=2 which-is-pid=1\n\
        [1]+  Running                    while :; do\n    :;\ndone &\n\
        [1]+ Running\n1\n0\nkilled=0\nfg=1\n";
    assert_eq!(out, expected);
    Ok(())
}

async fn group_sends_stay_inside_the_embedded_shell() -> Result<()> {
    RECORD.take();
    let dir = tempfile::tempdir()?;
    let script = r"
        exec > out
        trap 'echo parent' TERM
        (kill 0; echo survived)
        echo sub=$?
        kill -0 0 && echo alive
        kill 0
        echo done
    ";
    let (status, out) = run(dir.path(), script).await?;
    assert_eq!(status, 0);
    assert_eq!(out, "parent\nsub=143\nalive\nparent\ndone\n");
    assert_eq!(RECORD.take(), Vec::<String>::new());
    Ok(())
}

async fn foreign_processes_go_to_the_hosts_signaler() -> Result<()> {
    RECORD.take();
    let dir = tempfile::tempdir()?;
    let script = r"
        exec > out 2>&1
        kill -USR2 4242; echo rc=$?
        kill -0 4242; echo rc=$?
        kill 4243; echo rc=$?
        kill -s FOO 4242; echo rc=$?
    ";
    let (status, out) = run(dir.path(), script).await?;
    assert_eq!(status, 0);
    assert_eq!(
        out,
        "rc=0\nrc=0\nkill: (4243) - No such process\nrc=1\nkill: FOO: invalid signal specification\nrc=1\n"
    );
    assert_eq!(
        RECORD.take(),
        ["signal 4242 12", "check 4242", "signal 4243 15"]
    );
    Ok(())
}
