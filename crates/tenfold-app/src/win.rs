//! The few Win32 calls the app needs: a registry string, free disk space, a job object
//! that ends a child process with the app, and a message box for errors before the
//! window exists.

use std::ffi::c_void;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::process::Child;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Registry::{
    RegGetValueW, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// A registry root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hive {
    CurrentUser,
    LocalMachine,
}

/// A `REG_SZ` value, or None if the key or value is missing or not a string.
pub fn registry_string(hive: Hive, key: &str, value: &str) -> Option<String> {
    let hive = match hive {
        Hive::CurrentUser => HKEY_CURRENT_USER,
        Hive::LocalMachine => HKEY_LOCAL_MACHINE,
    };
    let key = wide(key.as_ref());
    let value = wide(value.as_ref());
    let mut len: u32 = 0;
    // SAFETY: the strings are NUL-terminated and outlive the calls. The first call only
    // asks for the size in bytes; the second writes at most `len` bytes into `buf`,
    // which is that large (rounded up to whole u16s).
    unsafe {
        let rc = RegGetValueW(
            hive,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut len,
        );
        if rc != 0 || len == 0 || len > 64 * 1024 {
            return None;
        }
        let mut buf = vec![0u16; (len as usize).div_ceil(2)];
        let rc = RegGetValueW(
            hive,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast::<c_void>(),
            &mut len,
        );
        if rc != 0 {
            return None;
        }
        let chars = (len as usize / 2).min(buf.len());
        let end = buf[..chars].iter().position(|&c| c == 0).unwrap_or(chars);
        Some(String::from_utf16_lossy(&buf[..end]))
    }
}

/// Bytes free for the current user on the drive holding the existing folder `p`.
pub fn free_space(p: &Path) -> io::Result<u64> {
    let path = wide(p.as_os_str());
    let mut free: u64 = 0;
    // SAFETY: `path` is NUL-terminated; the out pointers are valid or null.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut free,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(free)
}

/// A job object that ends every process in it when it is closed, which happens when it
/// is dropped or when this process ends in any way (even a crash).
pub struct KillOnClose(HANDLE);

// SAFETY: a job handle may be used and closed from any thread.
unsafe impl Send for KillOnClose {}
unsafe impl Sync for KillOnClose {}

impl KillOnClose {
    /// Put `child` in a new job that ends it with us.
    pub fn new(child: &Child) -> io::Result<Self> {
        // SAFETY: null attributes and name are allowed. The limit struct is plain data,
        // zeroed and then given the one flag, and passed with its exact size. The
        // child's handle stays valid while we hold `child`.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = KillOnClose(job);
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast::<c_void>(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            if AssignProcessToJobObject(job.0, child.as_raw_handle() as HANDLE) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(job)
        }
    }
}

impl Drop for KillOnClose {
    fn drop(&mut self) {
        // SAFETY: we own the handle and close it once.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// Show an error in a message box (for failures before the window exists: there is no
/// console to print to).
pub fn error_box(title: &str, text: &str) {
    let title = wide(title.as_ref());
    let text = wide(text.as_ref());
    // SAFETY: both strings are NUL-terminated and outlive the call; no owner window.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn reads_a_registry_string() {
        // Present on every Windows installation.
        let v = registry_string(
            Hive::LocalMachine,
            "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion",
            "ProductName",
        );
        assert!(v.is_some_and(|s| s.contains("Windows")));
        assert_eq!(
            registry_string(Hive::LocalMachine, "SOFTWARE\\NoSuchKey\\tenfold", "x"),
            None
        );
    }

    #[test]
    fn job_ends_the_child_when_closed() {
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .spawn()
            .unwrap();
        let job = KillOnClose::new(&child).unwrap();
        assert!(child.try_wait().unwrap().is_none());
        drop(job);
        let t = Instant::now();
        while child.try_wait().unwrap().is_none() {
            assert!(t.elapsed() < Duration::from_secs(10), "child still running");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
