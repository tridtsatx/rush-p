//! Filesystem utilities

pub use super::platform::fs::*;

use std::path::{Path, PathBuf};

/// Resolves `path` to its canonical absolute form as a shell shows it: on Windows, without
/// the `\\?\` prefix the system adds (`C:\x`, `\\server\share\x`).
pub fn canonicalize(path: &Path) -> std::io::Result<PathBuf> {
    Ok(strip_verbatim_prefix(path.canonicalize()?))
}

/// `path` without a `\\?\` (or `\\?\UNC\`) prefix in front of a drive or a share.
pub fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(std::format!(r"\\{share}"));
    }
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => path,
    }
}

/// Extension trait for path-related filesystem operations.
pub trait PathExt {
    /// Returns true if the path exists and is readable by the current user.
    fn readable(&self) -> bool;
    /// Returns true if the path exists and is writable by the current user.
    fn writable(&self) -> bool;
    /// Returns true if the path exists and is executable by the current user.
    ///
    /// On Windows, this returns true if *either* the path itself is a file with
    /// a `PATHEXT` extension *or* appending some `PATHEXT` extension resolves
    /// to an existing file. To recover the actual on-disk path in the
    /// latter case, use [`resolve_executable`] which takes ownership
    /// and avoids copies on platforms where no resolution is needed.
    fn executable(&self) -> bool;

    /// Returns true if the path exists and is a block device.
    fn exists_and_is_block_device(&self) -> bool;
    /// Returns true if the path exists and is a character device.
    fn exists_and_is_char_device(&self) -> bool;
    /// Returns true if the path exists and is a FIFO (named pipe).
    fn exists_and_is_fifo(&self) -> bool;
    /// Returns true if the path exists and is a socket.
    fn exists_and_is_socket(&self) -> bool;
    /// Returns true if the path exists and has the setgid bit set.
    fn exists_and_is_setgid(&self) -> bool;
    /// Returns true if the path exists and has the setuid bit set.
    fn exists_and_is_setuid(&self) -> bool;
    /// Returns true if the path exists and has the sticky bit set.
    fn exists_and_is_sticky_bit(&self) -> bool;

    /// Returns the device ID and inode number for the path.
    fn get_device_and_inode(&self) -> Result<(u64, u64), crate::error::Error>;
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::strip_verbatim_prefix;

    #[test]
    fn verbatim_prefixes_are_dropped_before_drives_and_shares() {
        let strip = |p: &str| strip_verbatim_prefix(PathBuf::from(p));
        assert_eq!(strip(r"\\?\C:\x\y"), PathBuf::from(r"C:\x\y"));
        assert_eq!(
            strip(r"\\?\UNC\srv\share\x"),
            PathBuf::from(r"\\srv\share\x")
        );
        assert_eq!(strip(r"\\?\Volume{1}\x"), PathBuf::from(r"\\?\Volume{1}\x"));
        assert_eq!(strip("/home/x"), PathBuf::from("/home/x"));
    }
}
