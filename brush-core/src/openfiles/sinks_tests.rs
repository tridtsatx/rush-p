use std::io::{Read as _, Seek as _};

use super::*;

fn contents(mut file: std::fs::File) -> io::Result<Vec<u8>> {
    file.rewind()?;
    let mut bytes = vec![];
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[test]
fn aliases_share_the_prefix_and_mark_only_the_first_excess_byte() -> io::Result<()> {
    let file = tempfile::tempfile()?;
    let mut out = OutputSink::new(file.try_clone()?.into(), 4);
    let mut alias = out.clone();
    out.write_all(b"ab")?;
    alias.write_all(b"cd")?;
    out.write_all(b"")?;
    assert_eq!(file.metadata()?.len(), 4);
    alias.write_all(b"ef")?;
    out.write_all(b"gh")?;
    assert_eq!(
        contents(file)?,
        b"abcd\n[command output truncated at 4 bytes]\n"
    );
    Ok(())
}

#[test]
fn zero_budget_still_drains_binary_writes() -> io::Result<()> {
    let file = tempfile::tempfile()?;
    let mut out = OutputSink::new(file.try_clone()?.into(), 0);
    for _ in 0..1024 {
        out.write_all(&[0xff; 8192])?;
    }
    assert_eq!(
        contents(file)?,
        b"\n[command output truncated at 0 bytes]\n"
    );
    Ok(())
}

#[test]
fn saved_descriptors_share_the_new_budget_after_a_redirect() -> io::Result<()> {
    let file = tempfile::tempfile()?;
    let mut root = OpenFiles::default();
    root.set_fd(1, file.try_clone()?.into());
    root.limit_output(2);
    let Some(out) = root.try_stdout().cloned() else {
        return Err(io::Error::other("missing stdout"));
    };
    root.set_fd(3, out);
    for _ in 0..2 {
        let mut command = OpenFiles::default();
        command.start_command(&root);
        let mut stdout = command
            .remove_fd(1)
            .ok_or_else(|| io::Error::other("missing stdout"))?;
        let mut saved = command
            .remove_fd(3)
            .ok_or_else(|| io::Error::other("missing alias"))?;
        stdout.write_all(b"a")?;
        saved.write_all(b"bc")?;
    }
    assert_eq!(
        contents(file)?,
        b"ab\n[command output truncated at 2 bytes]\nab\n[command output truncated at 2 bytes]\n"
    );
    Ok(())
}

#[tokio::test]
async fn process_exit_drains_pending_bytes_without_waiting_for_other_writers() -> io::Result<()> {
    let file = tempfile::tempfile()?;
    let out = OutputSink::new(file.try_clone()?.into(), 3);
    let (reader, mut writer) = sys::pipes::pipe()?;
    let (stop, done) = oneshot::channel();
    writer.write_all(b"prefix")?;
    drop(stop);
    drain(reader.into(), OpenFile::Output(Box::new(out)), done).await?;
    drop(writer);
    assert_eq!(
        contents(file)?,
        b"pre\n[command output truncated at 3 bytes]\n"
    );
    Ok(())
}
