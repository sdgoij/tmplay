//! Attaches a Windows GUI-subsystem process to the console that launched it.
//!
//! [`windows_subsystem = "windows"`](https://doc.rust-lang.org/reference/runtime.html)
//! gives Explorer the GUI binary it expects, but a GUI-subsystem process is not
//! attached to its parent's console: its standard handles are invalid and
//! `is_terminal()` is false. A command run from a prompt would then look
//! windowless to `mode()` and pick the GPUI path, and errors would vanish.
//! `AttachConsole(ATTACH_PARENT_PROCESS)` attaches to the parent console when
//! one exists, and opening `CONIN$`/`CONOUT$` read-write and installing them
//! with `SetStdHandle` restores the terminal handles. A double-clicked process
//! has no parent console: `AttachConsole` fails and the window path stays.
//!
//! Handles the caller redirected to a file or pipe are kept: `tmplay --version
//! > out.txt` must write the file, not the console.

// The Win32 console attach is the one exception to the workspace's denied
// `unsafe` in this crate. Every call is a direct kernel32 call whose two
// arguments are either constants or an owned console handle.
#![allow(unsafe_code)]

use std::fs::{File, OpenOptions};
use std::os::windows::io::AsRawHandle;

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{FILE_TYPE_DISK, FILE_TYPE_PIPE, GetFileType};
use windows_sys::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, GetConsoleMode, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE,
    STD_OUTPUT_HANDLE, SetStdHandle,
};

/// Attaches the process to its parent console and replaces the standard
/// handles when there is one. A no-op when launched from Explorer or another
/// console-less parent.
pub fn attach_parent() {
    // SAFETY: AttachConsole only reads the process's parent; the constant asks
    // for the parent process and the return value says whether a console
    // exists.
    if unsafe { AttachConsole(ATTACH_PARENT_PROCESS) } == 0 {
        return;
    }

    for (selector, name) in [
        (STD_INPUT_HANDLE, "CONIN$"),
        (STD_OUTPUT_HANDLE, "CONOUT$"),
        (STD_ERROR_HANDLE, "CONOUT$"),
    ] {
        if !needs_console_handle(selector) {
            continue;
        }
        let Ok(console) = OpenOptions::new().read(true).write(true).open(name) else {
            continue;
        };
        install(selector, console);
    }
}

/// Whether a standard handle slot has no usable console handle. A redirected
/// file or pipe is kept; a console handle that already has a console mode is
/// kept; null, invalid and unattached character handles are replaced.
fn needs_console_handle(selector: u32) -> bool {
    // SAFETY: the selector is one of the STD_* constants passed by the caller.
    let handle = unsafe { GetStdHandle(selector) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return true;
    }
    // SAFETY: `handle` came from GetStdHandle and is only queried.
    let kind = unsafe { GetFileType(handle) };
    !keeps_existing_handle(kind, console_mode_ok(handle))
}

/// The decision `needs_console_handle` makes, split out so a test can cover
/// redirected files, pipes and unattached character handles without a console.
fn keeps_existing_handle(file_type: u32, console_mode_ok: bool) -> bool {
    file_type == FILE_TYPE_DISK || file_type == FILE_TYPE_PIPE || console_mode_ok
}

/// Whether `GetConsoleMode` accepts the handle.
fn console_mode_ok(handle: HANDLE) -> bool {
    let mut mode = 0u32;
    // SAFETY: `handle` came from GetStdHandle; `mode` is a live local.
    unsafe { GetConsoleMode(handle, &mut mode) != 0 }
}

/// Gives one standard handle slot a console handle. The opened `File` owns the
/// OS handle, so it is leaked on purpose: a standard handle lives for the rest
/// of the process, and dropping the `File` would close it.
fn install(selector: u32, console: File) {
    let handle = console.as_raw_handle() as HANDLE;
    // SAFETY: `handle` is a live console handle opened above, and leaking the
    // `File` keeps it valid after this function returns.
    unsafe {
        SetStdHandle(selector, handle);
    }
    std::mem::forget(console);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_redirected_handle_is_kept_and_an_unattached_character_handle_is_replaced() {
        assert!(keeps_existing_handle(FILE_TYPE_DISK, false), "a redirected file");
        assert!(keeps_existing_handle(FILE_TYPE_PIPE, false), "a redirected pipe");
        assert!(keeps_existing_handle(2, true), "a console handle with a mode");
        assert!(
            !keeps_existing_handle(2, false),
            "an unattached character handle is not a console this process can use"
        );
    }
}
