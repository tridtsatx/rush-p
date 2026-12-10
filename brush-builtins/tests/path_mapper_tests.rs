//! Integration tests for mapping script paths through a host's `PathMapper`.

#![cfg(test)]
#![allow(clippy::panic_in_result_fn)]

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use anyhow::Result;
use brush_builtins::{BuiltinSet, ShellBuilderExt as _};
use brush_core::extensions::{
    DefaultErrorFormatter, DefaultProcessLauncher, DefaultTaskSpawner, Device, MappedPath,
    PathMapper, ShellExtensionsImpl,
};

/// Maps `/virt/...` into a directory of the test's, and `/emul/{null,zero,random}` to the
/// devices the shell emulates.
#[derive(Clone, Default)]
struct TestMapper {
    root: PathBuf,
}

impl PathMapper for TestMapper {
    fn map_path<'a>(&self, path: &'a Path) -> MappedPath<'a> {
        match path.to_str() {
            Some("/emul/null") => MappedPath::Device(Device::Null),
            Some("/emul/zero") => MappedPath::Device(Device::Zero),
            Some("/emul/random") => MappedPath::Device(Device::Random),
            _ => match path.strip_prefix("/virt") {
                Ok(rest) => MappedPath::Path(Cow::Owned(self.root.join(rest))),
                Err(_) => MappedPath::Path(Cow::Borrowed(path)),
            },
        }
    }
}

type Host = ShellExtensionsImpl<
    DefaultErrorFormatter,
    DefaultProcessLauncher,
    DefaultTaskSpawner,
    TestMapper,
>;

/// Runs `script` with `/virt` mapped to `root`, returning its status and what it wrote
/// to the file `out` in `root`.
async fn run(root: &Path, script: &str) -> Result<(u8, String)> {
    let mut shell = brush_core::Shell::builder_with_extensions::<Host>()
        .default_builtins(BuiltinSet::BashMode)
        .path_mapper(TestMapper {
            root: root.to_path_buf(),
        })
        .working_dir(root.to_path_buf())
        .build()
        .await?;
    let params = shell.default_exec_params();
    let result = shell
        .run_string(script, &brush_core::SourceInfo::default(), &params)
        .await?;
    let out = std::fs::read_to_string(root.join("out")).unwrap_or_default();
    Ok((u8::from(result.exit_code), out))
}

#[tokio::test]
async fn mapped_paths_serve_cd_redirects_source_and_tests() -> Result<()> {
    let dir = tempfile::tempdir()?;
    std::fs::create_dir(dir.path().join("sub"))?;
    std::fs::write(dir.path().join("lib.sh"), "sourced=yes\n")?;

    let script = r#"
        echo hello > /virt/sub/f
        read -r line < /virt/sub/f
        source /virt/lib.sh
        [ -f /virt/sub/f ] && [ -d /virt/sub ] && [[ -e /virt/sub/f ]] && tested=yes
        cd /virt/sub && [ -f f ] && cd_ok=yes
        echo "$line $sourced $tested $cd_ok" > /virt/out
    "#;
    let (status, out) = run(dir.path(), script).await?;

    assert_eq!(status, 0);
    assert_eq!(out, "hello yes yes yes\n");
    Ok(())
}

#[tokio::test]
async fn emulated_devices_test_as_character_devices() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let script = r#"
        for d in null zero random; do
            [ -e /emul/$d ] && [ -c /emul/$d ] && [ -r /emul/$d ] && [ -w /emul/$d ] \
                && ! [ -f /emul/$d ] && ! [ -d /emul/$d ] && ! [ -s /emul/$d ] \
                && echo "$d ok" >> out
        done
    "#;
    let (status, out) = run(dir.path(), script).await?;

    assert_eq!(status, 0);
    assert_eq!(out, "null ok\nzero ok\nrandom ok\n");
    Ok(())
}

#[tokio::test]
async fn emulated_devices_read_and_discard() -> Result<()> {
    let dir = tempfile::tempdir()?;
    // `read` stops at a NUL-free delimiter it never sees, so `-N` counts what came.
    let script = r#"
        read -r line < /emul/null; echo "null:${#line}:$?" > out
        echo discarded > /emul/zero && echo discarded >> /emul/random && echo "writes ok" >> out
        IFS= read -r -d x -N 5 r < /emul/random; echo "random:$?" >> out
        exec 3< /emul/zero
        exec 3<&-
        echo "zero closed" >> out
    "#;
    let (status, out) = run(dir.path(), script).await?;

    assert_eq!(status, 0, "{out}");
    assert_eq!(out, "null:0:1\nwrites ok\nrandom:0\nzero closed\n");
    Ok(())
}
