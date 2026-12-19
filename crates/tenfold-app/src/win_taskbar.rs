//! The taskbar button on Windows: progress (`ITaskbarList3`) and a flash when a long
//! job finishes (`FlashWindowEx`). What to show is decided by [`crate::taskbar`];
//! this only puts it on the button.
//!
//! Use from the window's thread (the UI thread), with the window's `HWND` (from the
//! window handle eframe gives the app). Windows creates the taskbar button shortly
//! after the window appears; calls made before that fail silently and the next change
//! is shown, so call [`Taskbar::show`] every frame or on every change: it only talks
//! to the shell when the state changed.

use std::ffi::c_void;

use windows::core::HRESULT;
use windows::Win32::Foundation::{HWND, RPC_E_CHANGED_MODE};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Shell::{
    ITaskbarList3, TaskbarList, TBPFLAG, TBPF_ERROR, TBPF_INDETERMINATE, TBPF_NOPROGRESS,
    TBPF_NORMAL, TBPF_PAUSED,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FlashWindowEx, FLASHWINFO, FLASHW_STOP, FLASHW_TIMERNOFG, FLASHW_TRAY,
};

use crate::taskbar::TaskbarState;

/// The shell's progress flag and value for a state.
fn flag(state: TaskbarState) -> (TBPFLAG, Option<(u64, u64)>) {
    match state {
        TaskbarState::None => (TBPF_NOPROGRESS, None),
        TaskbarState::Indeterminate => (TBPF_INDETERMINATE, None),
        TaskbarState::Normal(d, t) => (TBPF_NORMAL, Some((d, t))),
        TaskbarState::Paused(d, t) => (TBPF_PAUSED, Some((d, t))),
        TaskbarState::Error(d, t) => (TBPF_ERROR, Some((d, t))),
    }
}

/// Progress on one window's taskbar button.
pub struct Taskbar {
    /// Always Some until Drop releases it (before uninitialising COM).
    list: Option<ITaskbarList3>,
    hwnd: HWND,
    shown: Option<TaskbarState>,
    /// This value initialised COM on this thread and must undo it.
    uninit: bool,
}

impl Taskbar {
    /// For the window `hwnd` (its raw handle value). `None` if the shell's taskbar
    /// object is not available (for example no Explorer shell).
    pub fn new(hwnd: isize) -> Option<Self> {
        // SAFETY: CoInitializeEx takes no pointers of ours (reserved must be null). S_OK
        // and S_FALSE both count once and are balanced by CoUninitialize in Drop, on
        // this same thread (Taskbar is not Send: it holds a COM pointer). With
        // RPC_E_CHANGED_MODE COM is already set up another way here; it stays usable
        // and is not ours to undo.
        let hr: HRESULT = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let uninit = hr.is_ok();
        if !uninit && hr != RPC_E_CHANGED_MODE {
            return None;
        }
        // SAFETY: TaskbarList is the CLSID of the shell's taskbar object, which
        // implements ITaskbarList3; the call returns an owned, reference-counted
        // interface (released when dropped). HrInit must come before any other
        // method, as the documentation requires.
        let list = unsafe {
            CoCreateInstance::<_, ITaskbarList3>(&TaskbarList, None, CLSCTX_INPROC_SERVER)
                .and_then(|l| l.HrInit().map(|()| l))
        };
        match list {
            Ok(list) => Some(Self {
                list: Some(list),
                hwnd: HWND(hwnd as *mut c_void),
                shown: None,
                uninit,
            }),
            Err(_) => {
                if uninit {
                    // SAFETY: balances the successful CoInitializeEx above.
                    unsafe { CoUninitialize() };
                }
                None
            }
        }
    }

    /// Show `state` on the button (nothing is sent if it is what was shown last).
    pub fn show(&mut self, state: TaskbarState) {
        if self.shown == Some(state) {
            return;
        }
        let (flag, value) = flag(state);
        let Some(list) = &self.list else { return };
        // SAFETY: `list` is a live, initialised ITaskbarList3; the window handle is a
        // plain value (a closed window makes the calls fail, which is ignored).
        let ok = unsafe {
            let mut ok = list.SetProgressState(self.hwnd, flag).is_ok();
            if let Some((done, total)) = value {
                ok &= list.SetProgressValue(self.hwnd, done, total.max(1)).is_ok();
            }
            ok
        };
        // Remember it only once the shell took it (the button may not exist yet).
        self.shown = ok.then_some(state);
    }
}

impl Drop for Taskbar {
    fn drop(&mut self) {
        if let Some(list) = self.list.take() {
            // SAFETY: as in `show`; clearing the bar is best effort.
            unsafe {
                let _ = list.SetProgressState(self.hwnd, TBPF_NOPROGRESS);
            }
            // Released here, while COM is still initialised on this thread.
            drop(list);
        }
        if self.uninit {
            // SAFETY: balances this value's successful CoInitializeEx, on the same
            // thread (Taskbar is not Send), after its last COM object was released.
            unsafe { CoUninitialize() };
        }
    }
}

/// Flash the window's taskbar button until the window comes to the front (when it is
/// already in front, nothing happens). For the end of a long job: see
/// [`crate::taskbar::should_flash`].
pub fn flash(hwnd: isize) {
    flash_with(hwnd, FLASHW_TRAY | FLASHW_TIMERNOFG);
}

/// Stop a flash started by [`flash`].
pub fn stop_flash(hwnd: isize) {
    flash_with(hwnd, FLASHW_STOP);
}

fn flash_with(hwnd: isize, flags: u32) {
    let info = FLASHWINFO {
        cbSize: size_of::<FLASHWINFO>() as u32,
        hwnd: hwnd as *mut c_void,
        dwFlags: flags,
        uCount: 0,
        dwTimeout: 0,
    };
    // SAFETY: `info` is a fully initialised FLASHWINFO with its own size in cbSize,
    // alive for the call; the handle is a plain value (an invalid one makes the call
    // do nothing).
    unsafe {
        FlashWindowEx(&info);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_map_to_shell_flags() {
        assert_eq!(flag(TaskbarState::None), (TBPF_NOPROGRESS, None));
        assert_eq!(
            flag(TaskbarState::Indeterminate),
            (TBPF_INDETERMINATE, None)
        );
        assert_eq!(
            flag(TaskbarState::Normal(1, 2)),
            (TBPF_NORMAL, Some((1, 2)))
        );
        assert_eq!(
            flag(TaskbarState::Paused(1, 2)),
            (TBPF_PAUSED, Some((1, 2)))
        );
        assert_eq!(flag(TaskbarState::Error(1, 2)), (TBPF_ERROR, Some((1, 2))));
    }

    #[test]
    fn works_without_a_window() {
        // No window is opened: a null handle makes the shell calls fail, which must be
        // harmless. (A machine without the shell gives None.)
        if let Some(mut t) = Taskbar::new(0) {
            t.show(TaskbarState::Normal(1, 2));
            t.show(TaskbarState::None);
        }
        flash(0);
        stop_flash(0);
    }
}
