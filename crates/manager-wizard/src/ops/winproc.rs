//! In-process Windows process probes: "is this pid running?" and "what
//! executable image is it?" answered with `OpenProcess` and friends
//! instead of spawning `tasklist.exe`.
//!
//! The lifecycle monitor and the status ops ask these questions every
//! few seconds for the gateway and PostgreSQL. A `tasklist` child per
//! question costs a process launch, a `conhost.exe` and a Defender scan
//! each time (about two launches a second at steady state); an
//! `OpenProcess` call costs microseconds and starts nothing.
//!
//! What `tasklist` could do that a bare `OpenProcess` cannot: name a
//! process the caller has no right to open (another user's service, a
//! protected process). Those fall back to a Toolhelp process snapshot —
//! still in-process, only taken on that rare path, never in the steady
//! state for a process the app can open.

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};

/// `GetExitCodeProcess`'s "has not exited" value.
const STILL_ACTIVE: u32 = 259;
/// `QueryFullProcessImageNameW` failed for want of buffer.
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

/// What a pid's image is, as far as the OS will say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Image {
    /// The executable's file name (`postgres.exe`).
    Name(String),
    /// No such process (never existed, or has exited).
    NoSuchProcess,
    /// A process exists (or might) but the OS would not say what it is.
    Unknown,
}

/// An open process handle, closed on drop.
struct Proc {
    handle: HANDLE,
    /// Opened with SYNCHRONIZE: exit can be asked of the handle itself.
    can_wait: bool,
}

impl Drop for Proc {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.handle) };
    }
}

impl Proc {
    /// Open `pid` for the probes. SYNCHRONIZE is requested so exit is a
    /// wait on the process object (`GetExitCodeProcess` alone reads a
    /// process that really exited with code 259 as still running); a
    /// process that refuses it is retried with the query right alone.
    /// The error is the Win32 code of the last failed attempt.
    fn open(pid: u32) -> Result<Proc, u32> {
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        };
        if !handle.is_null() {
            return Ok(Proc {
                handle,
                can_wait: true,
            });
        }
        let err = unsafe { GetLastError() };
        if err != ERROR_ACCESS_DENIED {
            return Err(err);
        }
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return Err(unsafe { GetLastError() });
        }
        Ok(Proc {
            handle,
            can_wait: false,
        })
    }

    /// The process has not exited.
    fn running(&self) -> bool {
        if self.can_wait {
            match unsafe { WaitForSingleObject(self.handle, 0) } {
                WAIT_TIMEOUT => return true,
                WAIT_OBJECT_0 => return false,
                _ => {} // WAIT_FAILED: ask the exit code instead.
            }
        }
        let mut code: u32 = 0;
        let ok = unsafe { GetExitCodeProcess(self.handle, &mut code) };
        ok != 0 && code == STILL_ACTIVE
    }

    /// The executable's full path, when the OS gives one (it does not
    /// for the System process, for example).
    fn image_path(&self) -> Option<String> {
        for capacity in [1024usize, 32 * 1024] {
            let mut buf = vec![0u16; capacity];
            let mut len = buf.len() as u32;
            let ok =
                unsafe { QueryFullProcessImageNameW(self.handle, 0, buf.as_mut_ptr(), &mut len) };
            if ok != 0 {
                return Some(String::from_utf16_lossy(&buf[..len as usize]));
            }
            if unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER {
                return None;
            }
        }
        None
    }
}

/// The file-name part of a Windows path (`C:\pg\bin\postgres.exe` →
/// `postgres.exe`); a bare name is returned as is.
pub(crate) fn file_name_of(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

/// The executable file name in a Toolhelp entry's NUL-padded `szExeFile`.
pub(crate) fn exe_name_from_wide(wide: &[u16]) -> String {
    let end = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    String::from_utf16_lossy(&wide[..end])
}

/// Look `pid` up in a Toolhelp process snapshot: `Some(Some(name))`
/// when listed, `Some(None)` when the snapshot was taken and the pid is
/// not in it, `None` when no snapshot could be taken. One enumeration
/// per call; used only for processes `OpenProcess` refuses.
fn snapshot_lookup(pid: u32) -> Option<Option<String>> {
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap == INVALID_HANDLE_VALUE || snap.is_null() {
        return None;
    }
    let snap = Proc {
        handle: snap,
        can_wait: false,
    };
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut more = unsafe { Process32FirstW(snap.handle, &mut entry) } != 0;
    while more {
        if entry.th32ProcessID == pid {
            return Some(Some(exe_name_from_wide(&entry.szExeFile)));
        }
        more = unsafe { Process32NextW(snap.handle, &mut entry) } != 0;
    }
    Some(None)
}

/// Whether a process with `pid` is running right now.
///
/// A process the caller may not open (`ERROR_ACCESS_DENIED`) still
/// exists — `tasklist` listed those — so it is confirmed against a
/// process snapshot rather than reported dead. An unknown pid
/// (`ERROR_INVALID_PARAMETER`) is not running.
pub(crate) fn is_alive(pid: u32) -> bool {
    match Proc::open(pid) {
        Ok(p) => p.running(),
        Err(ERROR_INVALID_PARAMETER) => false,
        // Cannot open it: it is there if the snapshot lists it, and
        // assumed there when no snapshot can be taken.
        Err(_) => snapshot_lookup(pid).is_none_or(|found| found.is_some()),
    }
}

/// The executable image of `pid`.
///
/// A process that has exited reads as [`Image::NoSuchProcess`] even
/// while another process still holds a handle to it. A process the
/// caller may not open, or whose path the OS withholds, is named from
/// a process snapshot instead.
pub(crate) fn image_of(pid: u32) -> Image {
    let from_snapshot = |pid| match snapshot_lookup(pid) {
        Some(Some(name)) => Image::Name(name),
        Some(None) => Image::NoSuchProcess,
        None => Image::Unknown,
    };
    match Proc::open(pid) {
        Ok(p) => {
            if !p.running() {
                return Image::NoSuchProcess;
            }
            match p.image_path() {
                Some(path) => Image::Name(file_name_of(&path).to_string()),
                None => from_snapshot(pid),
            }
        }
        Err(ERROR_INVALID_PARAMETER) => Image::NoSuchProcess,
        Err(_) => from_snapshot(pid),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    fn own_exe_name() -> String {
        let exe = std::env::current_exe().unwrap();
        exe.file_name().unwrap().to_string_lossy().into_owned()
    }

    /// A child that lives for a while without needing a console.
    fn sleeper() -> Child {
        Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn ping")
    }

    #[test]
    fn own_process_is_alive_and_named() {
        let pid = std::process::id();
        assert!(is_alive(pid));
        assert_eq!(image_of(pid), Image::Name(own_exe_name()));
    }

    #[test]
    fn a_running_child_is_alive_until_it_exits() {
        let mut child = sleeper();
        let pid = child.id();
        assert!(is_alive(pid));
        match image_of(pid) {
            Image::Name(n) => assert!(n.eq_ignore_ascii_case("ping.exe"), "named {n}"),
            other => panic!("expected ping.exe, got {other:?}"),
        }
        child.kill().unwrap();
        child.wait().unwrap();
        // Reaped and its handle closed: the pid names nothing.
        let deadline = Instant::now() + Duration::from_secs(5);
        while is_alive(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!is_alive(pid));
        assert_eq!(image_of(pid), Image::NoSuchProcess);
    }

    #[test]
    fn an_exited_process_whose_handle_is_still_held_is_not_alive() {
        // The std Child keeps its handle until dropped, so the process
        // object outlives the process: OpenProcess still succeeds.
        let mut child = Command::new("cmd")
            .args(["/C", "exit", "259"]) // 259 == STILL_ACTIVE
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        assert!(!is_alive(pid), "exit code 259 must not read as running");
        assert_eq!(image_of(pid), Image::NoSuchProcess);
    }

    #[test]
    fn a_pid_that_cannot_exist_is_not_alive() {
        // Pids are multiples of 4; 2 is never one.
        assert!(!is_alive(2));
        assert_eq!(image_of(2), Image::NoSuchProcess);
    }

    #[test]
    fn a_process_the_caller_cannot_inspect_is_still_named() {
        // The System process (pid 4) has no image path and refuses
        // most rights: the snapshot path must still say it exists and
        // what it is called.
        assert!(is_alive(4));
        assert_eq!(image_of(4), Image::Name("System".to_string()));
    }

    #[test]
    fn probing_does_not_launch_a_process_per_call() {
        // `tasklist` costs tens of milliseconds a call; 2000 in-process
        // probes finish in a small fraction of a second. A generous
        // bound keeps this stable on a loaded machine.
        let pid = std::process::id();
        let started = Instant::now();
        for _ in 0..2000 {
            assert!(is_alive(pid));
            assert!(matches!(image_of(pid), Image::Name(_)));
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "4000 probes took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn path_and_wide_name_helpers() {
        assert_eq!(file_name_of(r"C:\pg\bin\postgres.exe"), "postgres.exe");
        assert_eq!(file_name_of("C:/pg/bin/postgres.exe"), "postgres.exe");
        assert_eq!(file_name_of("postgres.exe"), "postgres.exe");
        let mut wide = [0u16; 260];
        for (i, c) in "python.exe".encode_utf16().enumerate() {
            wide[i] = c;
        }
        assert_eq!(exe_name_from_wide(&wide), "python.exe");
        assert_eq!(exe_name_from_wide(&[]), "");
    }
}
