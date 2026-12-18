//! `tenfold drop-cache`: make the next read come from disk by emptying the Windows
//! file cache, so a replay or game launch measures a cold start without a reboot.
//!
//! Steps, in order (each needs administrator rights):
//! 1. `SetSystemFileCacheSize(-1, -1, 0)` flushes the system file cache working set,
//!    moving cached file pages that are still active onto the standby (or, if dirty,
//!    modified) list. Flags 0 keeps the current cache limit settings.
//!    Needs `SeIncreaseQuotaPrivilege`.
//! 2. `NtSetSystemInformation(SystemMemoryListInformation = 80, MemoryFlushModifiedList
//!    = 3)` writes dirty pages out so they become standby pages.
//! 3. `NtSetSystemInformation(80, MemoryPurgeStandbyList = 4)` discards the standby
//!    list. Needs `SeProfileSingleProcessPrivilege`, otherwise it returns
//!    STATUS_PRIVILEGE_NOT_HELD.
//!
//! Values from phnt `ntexapi.h` (SYSTEM_INFORMATION_CLASS, SYSTEM_MEMORY_LIST_COMMAND)
//! and Geoff Chappell's notes on ZwSetSystemInformation; SetSystemFileCacheSize is
//! documented on Microsoft Learn. Pages mapped in a running process's working set
//! (for example a mounted store's memory-mapped packs) are not dropped: stop that
//! process first.
//!
//! All system calls sit behind the [`System`] trait, so the decision logic and the
//! messages are tested without touching the machine.

use anyhow::{bail, Result};

/// `SYSTEM_INFORMATION_CLASS::SystemMemoryListInformation`.
#[cfg(any(windows, test))]
pub const SYSTEM_MEMORY_LIST_INFORMATION: i32 = 80;

/// NTSTATUS returned when the caller lacks the required privilege.
#[cfg(any(windows, test))]
pub const STATUS_PRIVILEGE_NOT_HELD: i32 = 0xC000_0061_u32 as i32;

/// The `SYSTEM_MEMORY_LIST_COMMAND` values used here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
#[cfg(any(windows, test))]
pub enum MemoryListCommand {
    FlushModifiedList = 3,
    PurgeStandbyList = 4,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(any(windows, test))]
pub enum Privilege {
    /// `SeProfileSingleProcessPrivilege`, for the standby-list purge.
    ProfileSingleProcess,
    /// `SeIncreaseQuotaPrivilege`, for the file cache flush.
    IncreaseQuota,
}

#[cfg(any(windows, test))]
impl Privilege {
    pub fn name(self) -> &'static str {
        match self {
            Privilege::ProfileSingleProcess => "SeProfileSingleProcessPrivilege",
            Privilege::IncreaseQuota => "SeIncreaseQuotaPrivilege",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
#[cfg(any(windows, test))]
pub enum PrivilegeError {
    /// The token does not hold the privilege (not elevated, or removed by policy).
    NotHeld,
    Other(String),
}

/// The system calls drop-cache makes.
#[cfg(any(windows, test))]
pub trait System {
    /// Whether the process token is elevated (administrator).
    fn is_elevated(&self) -> Result<bool>;
    fn enable(&self, p: Privilege) -> Result<(), PrivilegeError>;
    fn flush_file_cache(&self) -> Result<(), String>;
    /// Returns the NTSTATUS (negative = failure).
    fn memory_list(&self, cmd: MemoryListCommand) -> i32;
}

#[cfg(any(windows, test))]
pub const ELEVATION_HELP: &str = "tenfold drop-cache needs administrator rights, because \
it empties the system-wide file cache. Open an elevated terminal (right-click Windows \
Terminal or PowerShell, choose \"Run as administrator\") and run `tenfold drop-cache` there. \
From a normal PowerShell you can also run: \
Start-Process -Verb RunAs -Wait <path to tenfold.exe> -ArgumentList drop-cache";

#[cfg(any(windows, test))]
fn status_error(step: &str, status: i32) -> anyhow::Error {
    if status == STATUS_PRIVILEGE_NOT_HELD {
        anyhow::anyhow!("{step}: privilege not held (STATUS_PRIVILEGE_NOT_HELD). {ELEVATION_HELP}")
    } else {
        anyhow::anyhow!("{step} failed: NTSTATUS 0x{:08X}", status as u32)
    }
}

/// Run the three steps. Returns a line per completed step.
#[cfg(any(windows, test))]
pub fn drop_cache(sys: &dyn System) -> Result<Vec<&'static str>> {
    if !sys.is_elevated()? {
        bail!("{ELEVATION_HELP}");
    }
    for p in [Privilege::IncreaseQuota, Privilege::ProfileSingleProcess] {
        match sys.enable(p) {
            Ok(()) => {}
            Err(PrivilegeError::NotHeld) => bail!(
                "the process token does not hold {}. {ELEVATION_HELP} If it is already \
                 elevated, a group policy has removed the privilege from administrators.",
                p.name()
            ),
            Err(PrivilegeError::Other(e)) => bail!("enable {}: {e}", p.name()),
        }
    }
    let mut done = Vec::new();
    sys.flush_file_cache()
        .map_err(|e| anyhow::anyhow!("flush the system file cache: {e}"))?;
    done.push("flushed the system file cache working set");
    let s = sys.memory_list(MemoryListCommand::FlushModifiedList);
    if s < 0 {
        return Err(status_error("flush the modified page list", s));
    }
    done.push("wrote out the modified page list");
    let s = sys.memory_list(MemoryListCommand::PurgeStandbyList);
    if s < 0 {
        return Err(status_error("purge the standby list", s));
    }
    done.push("purged the standby list");
    Ok(done)
}

/// The `tenfold drop-cache` command.
pub fn run() -> Result<()> {
    #[cfg(windows)]
    {
        for line in drop_cache(&win::Live)? {
            println!("{line}");
        }
        println!("file cache dropped: the next reads come from disk");
        Ok(())
    }
    #[cfg(not(windows))]
    {
        bail!(
            "tenfold drop-cache is only supported on Windows. On Linux use \
             `sync; echo 3 | sudo tee /proc/sys/vm/drop_caches`."
        )
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_NOT_ALL_ASSIGNED, HANDLE, LUID,
    };
    use windows::Win32::Security::{
        AdjustTokenPrivileges, GetTokenInformation, LookupPrivilegeValueW, TokenElevation,
        LUID_AND_ATTRIBUTES, SE_INCREASE_QUOTA_NAME, SE_PRIVILEGE_ENABLED,
        SE_PROF_SINGLE_PROCESS_NAME, TOKEN_ACCESS_MASK, TOKEN_ADJUST_PRIVILEGES, TOKEN_ELEVATION,
        TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows::Win32::System::Memory::SetSystemFileCacheSize;
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    use super::{
        MemoryListCommand, Privilege, PrivilegeError, System, SYSTEM_MEMORY_LIST_INFORMATION,
    };

    // Not in the `windows` crate (only NtQuerySystemInformation is); ntdll exports it.
    #[link(name = "ntdll", kind = "raw-dylib")]
    unsafe extern "system" {
        fn NtSetSystemInformation(class: i32, info: *mut c_void, len: u32) -> i32;
    }

    /// The current process token, closed on drop.
    struct Token(HANDLE);

    impl Token {
        fn open(access: TOKEN_ACCESS_MASK) -> windows::core::Result<Self> {
            let mut h = HANDLE::default();
            // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no closing, and
            // `h` is a valid out pointer for the duration of the call.
            unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut h)? };
            Ok(Token(h))
        }
    }

    impl Drop for Token {
        fn drop(&mut self) {
            // SAFETY: self.0 came from OpenProcessToken and is closed exactly once, here.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    pub struct Live;

    impl System for Live {
        fn is_elevated(&self) -> anyhow::Result<bool> {
            let t = Token::open(TOKEN_QUERY)?;
            let mut e = TOKEN_ELEVATION::default();
            let mut ret = 0u32;
            // SAFETY: `e` is a TOKEN_ELEVATION and the length passed is its size; `ret` is a
            // valid out pointer; the token is open with TOKEN_QUERY.
            unsafe {
                GetTokenInformation(
                    t.0,
                    TokenElevation,
                    Some(&mut e as *mut TOKEN_ELEVATION as *mut c_void),
                    size_of::<TOKEN_ELEVATION>() as u32,
                    &mut ret,
                )?
            };
            Ok(e.TokenIsElevated != 0)
        }

        fn enable(&self, p: Privilege) -> Result<(), PrivilegeError> {
            let name = match p {
                Privilege::ProfileSingleProcess => SE_PROF_SINGLE_PROCESS_NAME,
                Privilege::IncreaseQuota => SE_INCREASE_QUOTA_NAME,
            };
            let other = |e: windows::core::Error| PrivilegeError::Other(e.to_string());
            let t = Token::open(TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY).map_err(other)?;
            let mut luid = LUID::default();
            // SAFETY: `name` is a static NUL-terminated wide string from the windows crate,
            // a null system name means the local system, and `luid` is a valid out pointer.
            unsafe { LookupPrivilegeValueW(PCWSTR::null(), name, &mut luid) }.map_err(other)?;
            let tp = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            // SAFETY: `tp` is a fully initialised TOKEN_PRIVILEGES with one entry that lives
            // across the call; no previous state is requested; the token is open with
            // TOKEN_ADJUST_PRIVILEGES. GetLastError is read straight after, on the same
            // thread, which is how the API reports a privilege the token does not hold.
            let (res, last) = unsafe {
                let r = AdjustTokenPrivileges(t.0, false, Some(&tp), 0, None, None);
                (r, GetLastError())
            };
            res.map_err(other)?;
            if last == ERROR_NOT_ALL_ASSIGNED {
                return Err(PrivilegeError::NotHeld);
            }
            Ok(())
        }

        fn flush_file_cache(&self) -> Result<(), String> {
            // SAFETY: value arguments only. (SIZE_T)-1 for both sizes flushes the system
            // file cache working set; flags 0 leaves the cache limit settings unchanged.
            unsafe { SetSystemFileCacheSize(usize::MAX, usize::MAX, 0) }.map_err(|e| e.to_string())
        }

        fn memory_list(&self, cmd: MemoryListCommand) -> i32 {
            let mut c = cmd as i32;
            // SAFETY: `info` points to a live 4-byte SYSTEM_MEMORY_LIST_COMMAND for the whole
            // call and `len` is exactly its size.
            unsafe {
                NtSetSystemInformation(
                    SYSTEM_MEMORY_LIST_INFORMATION,
                    &mut c as *mut i32 as *mut c_void,
                    size_of::<i32>() as u32,
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Records calls instead of making them.
    struct Fake {
        elevated: bool,
        held: bool,
        purge_status: i32,
        /// Enabling a privilege fails with this (a failure other than "not held").
        enable_error: Option<String>,
        calls: RefCell<Vec<String>>,
    }

    impl Fake {
        fn new(elevated: bool, held: bool, purge_status: i32) -> Self {
            Fake {
                elevated,
                held,
                purge_status,
                enable_error: None,
                calls: RefCell::default(),
            }
        }
    }

    impl System for Fake {
        fn is_elevated(&self) -> Result<bool> {
            self.calls.borrow_mut().push("is_elevated".into());
            Ok(self.elevated)
        }
        fn enable(&self, p: Privilege) -> Result<(), PrivilegeError> {
            self.calls.borrow_mut().push(format!("enable {}", p.name()));
            if let Some(e) = &self.enable_error {
                return Err(PrivilegeError::Other(e.clone()));
            }
            if self.held {
                Ok(())
            } else {
                Err(PrivilegeError::NotHeld)
            }
        }
        fn flush_file_cache(&self) -> Result<(), String> {
            self.calls.borrow_mut().push("flush_file_cache".into());
            Ok(())
        }
        fn memory_list(&self, cmd: MemoryListCommand) -> i32 {
            self.calls
                .borrow_mut()
                .push(format!("memory_list {}", cmd as i32));
            match cmd {
                MemoryListCommand::FlushModifiedList => 0,
                MemoryListCommand::PurgeStandbyList => self.purge_status,
            }
        }
    }

    #[test]
    fn not_elevated_stops_before_any_system_change() {
        let f = Fake::new(false, true, 0);
        let e = drop_cache(&f).unwrap_err().to_string();
        assert!(e.contains("administrator rights"), "{e}");
        assert!(e.contains("Run as administrator"), "{e}");
        assert!(e.contains("-Verb RunAs"), "{e}");
        assert_eq!(*f.calls.borrow(), ["is_elevated"]);
    }

    #[test]
    fn privilege_not_held_names_it() {
        let f = Fake::new(true, false, 0);
        let e = drop_cache(&f).unwrap_err().to_string();
        assert!(e.contains("SeIncreaseQuotaPrivilege"), "{e}");
        assert!(e.contains("group policy"), "{e}");
        assert!(!f
            .calls
            .borrow()
            .iter()
            .any(|c| c.starts_with("memory_list")));
    }

    #[test]
    fn privilege_failure_is_reported_and_stops_before_any_change() {
        let mut f = Fake::new(true, true, 0);
        f.enable_error = Some("access denied".into());
        let e = drop_cache(&f).unwrap_err().to_string();
        assert_eq!(e, "enable SeIncreaseQuotaPrivilege: access denied");
        assert_eq!(
            *f.calls.borrow(),
            ["is_elevated", "enable SeIncreaseQuotaPrivilege"]
        );
    }

    #[test]
    fn purge_refused_maps_to_elevation_help() {
        let f = Fake::new(true, true, STATUS_PRIVILEGE_NOT_HELD);
        let e = drop_cache(&f).unwrap_err().to_string();
        assert!(e.contains("STATUS_PRIVILEGE_NOT_HELD"), "{e}");
        assert!(e.contains("Run as administrator"), "{e}");
        let f = Fake::new(true, true, 0xC000_0022_u32 as i32);
        let e = drop_cache(&f).unwrap_err().to_string();
        assert!(e.contains("0xC0000022"), "{e}");
    }

    #[test]
    fn steps_run_in_order() {
        let f = Fake::new(true, true, 0);
        assert_eq!(drop_cache(&f).unwrap().len(), 3);
        assert_eq!(
            *f.calls.borrow(),
            [
                "is_elevated",
                "enable SeIncreaseQuotaPrivilege",
                "enable SeProfileSingleProcessPrivilege",
                "flush_file_cache",
                "memory_list 3",
                "memory_list 4",
            ]
        );
    }

    #[test]
    fn constants_match_phnt() {
        assert_eq!(SYSTEM_MEMORY_LIST_INFORMATION, 80);
        assert_eq!(MemoryListCommand::FlushModifiedList as i32, 3);
        assert_eq!(MemoryListCommand::PurgeStandbyList as i32, 4);
        assert_eq!(STATUS_PRIVILEGE_NOT_HELD as u32, 0xC000_0061);
    }

    #[cfg(not(windows))]
    #[test]
    fn unsupported_off_windows() {
        let e = run().unwrap_err().to_string();
        assert!(e.contains("only supported on Windows"), "{e}");
    }
}
