//! Terminal utilities. Windows has no terminal settings or process groups to offer, so these are
//! the stubs, except for the parent process ID.

use windows_sys::Win32::{
    Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
    System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    },
};

use crate::sys;

pub use crate::sys::stubs::terminal::*;

/// Get the process ID of this process's parent.
///
/// Windows doesn't have a call for it; the process list records the parent of every process.
pub fn get_parent_process_id() -> Option<sys::process::ProcessId> {
    let own_id = std::process::id();
    let mut entry = PROCESSENTRY32W {
        dwSize: u32::try_from(size_of::<PROCESSENTRY32W>()).ok()?,
        ..Default::default()
    };

    // SAFETY: takes no pointers; the handle it returns is checked, and closed below.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return None;
    }

    // SAFETY: `snapshot` is a valid snapshot handle, and `entry` is a `PROCESSENTRY32W` with
    // `dwSize` set, as the call requires.
    let mut found = unsafe { Process32FirstW(snapshot, &raw mut entry) } != 0;
    let mut parent_id = None;
    while found {
        if entry.th32ProcessID == own_id {
            parent_id = Some(entry.th32ParentProcessID);
            break;
        }
        // SAFETY: as above.
        found = unsafe { Process32NextW(snapshot, &raw mut entry) } != 0;
    }

    // SAFETY: `snapshot` is a handle this function owns, and isn't used after this.
    unsafe { CloseHandle(snapshot) };

    parent_id.and_then(|id| sys::process::ProcessId::try_from(id).ok())
}

#[cfg(test)]
mod tests {
    #[test]
    fn parent_process_id_is_known() {
        assert!(super::get_parent_process_id().is_some_and(|id| id != 0));
    }
}
