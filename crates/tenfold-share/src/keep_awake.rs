//! Keep the system from going to sleep while a store is served (`serve --keep-awake`,
//! the app's Share screen). Windows only; elsewhere [`KeepAwake::active`] is false.

/// Holds the "system required" state until dropped.
pub struct KeepAwake {
    active: bool,
}

impl KeepAwake {
    /// Ask the system to stay awake. Check [`KeepAwake::active`] for the result.
    pub fn start() -> Self {
        Self {
            active: request(true),
        }
    }

    /// Whether the request took effect.
    pub fn active(&self) -> bool {
        self.active
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        if self.active {
            request(false);
        }
    }
}

/// `on`: keep the system awake (not the display) until called with `false`, from the
/// same thread, or the process exits. Returns whether the call succeeded.
#[cfg(windows)]
fn request(on: bool) -> bool {
    use windows_sys::Win32::System::Power::{
        SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED,
    };
    let flags = if on {
        ES_CONTINUOUS | ES_SYSTEM_REQUIRED
    } else {
        ES_CONTINUOUS
    };
    // SAFETY: SetThreadExecutionState takes a flag word by value and touches no memory
    // of ours; it returns the previous state, or 0 on failure. The state belongs to the
    // calling thread and ends with it or with the call that clears it (Drop above).
    let previous = unsafe { SetThreadExecutionState(flags) };
    previous != 0
}

#[cfg(not(windows))]
fn request(_on: bool) -> bool {
    false
}
