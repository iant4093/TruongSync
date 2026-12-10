//! Cross-platform battery detection and thread-safe RAII sleep prevention during active transfers.

#[cfg(target_os = "macos")]
use std::process::{Child, Command, Stdio};

pub fn is_on_battery() -> bool {
    on_battery().unwrap_or(false)
}

/// Battery state when detectable: `Some(true)` on battery, `Some(false)` on AC,
/// `None` when detection failed/unknown (callers that must respect a
/// no-battery-sync policy should treat `None` as blocked).
pub fn on_battery() -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        let out = Command::new("/usr/bin/pmset")
            .args(["-g", "batt"])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
        if text.contains("'battery power'") {
            Some(true)
        } else if text.contains("'ac power'") {
            Some(false)
        } else {
            None
        }
    }
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
        let mut status = SYSTEM_POWER_STATUS::default();
        if unsafe { GetSystemPowerStatus(&mut status) }.is_ok() {
            // ACLineStatus: 0 = offline/battery, 1 = online/AC, 255 = unknown.
            return match status.ACLineStatus {
                0 => Some(true),
                1 => Some(false),
                _ => None,
            };
        }
        None
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        None
    }
}

/// Keeps the system awake while active SD moves, backups, or uploads are running.
/// Automatically releases the OS assertion on drop, safely across any thread.
pub struct SleepGuard {
    #[cfg(target_os = "macos")]
    child: Option<Child>,
    #[cfg(target_os = "windows")]
    handle: Option<isize>,
}

impl SleepGuard {
    pub fn acquire(enabled: bool) -> Self {
        if !enabled {
            return Self::inactive();
        }
        #[cfg(target_os = "macos")]
        {
            let pid = std::process::id().to_string();
            let child = Command::new("/usr/bin/caffeinate")
                .args(["-i", "-w", &pid])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| tracing::warn!(error = %e, "caffeinate spawn failed; sleep prevention unavailable"))
                .ok();
            Self { child }
        }
        #[cfg(target_os = "windows")]
        {
            use windows::core::PWSTR;
            use windows::Win32::Foundation::CloseHandle;
            use windows::Win32::System::Power::{
                PowerCreateRequest, PowerRequestSystemRequired, PowerSetRequest,
            };
            use windows::Win32::System::Threading::{
                POWER_REQUEST_CONTEXT_SIMPLE_STRING, REASON_CONTEXT, REASON_CONTEXT_0,
            };
            // Handle-based PowerCreateRequest is thread-agnostic & refcounted (safe across Tokio threads).
            let mut reason_w: Vec<u16> = "TruongSync active transfer"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let ctx = REASON_CONTEXT {
                Version: 0, // POWER_REQUEST_CONTEXT_VERSION
                Flags: POWER_REQUEST_CONTEXT_SIMPLE_STRING,
                Reason: REASON_CONTEXT_0 {
                    SimpleReasonString: PWSTR(reason_w.as_mut_ptr()),
                },
            };
            // Log exactly once, at the call that actually failed (the old
            // outer blanket warning misattributed PowerSetRequest failures
            // as PowerCreateRequest failures).
            let handle = match unsafe { PowerCreateRequest(&ctx) } {
                Ok(h) => {
                    if unsafe { PowerSetRequest(h, PowerRequestSystemRequired) }.is_ok() {
                        Some(h.0 as isize)
                    } else {
                        tracing::warn!("PowerSetRequest failed; sleep prevention unavailable");
                        let _ = unsafe { CloseHandle(h) };
                        None
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "PowerCreateRequest failed; sleep prevention unavailable");
                    None
                }
            };
            Self { handle }
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Self {}
        }
    }

    fn inactive() -> Self {
        #[cfg(target_os = "macos")]
        {
            Self { child: None }
        }
        #[cfg(target_os = "windows")]
        {
            Self { handle: None }
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Self {}
        }
    }
}

impl Drop for SleepGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        if let Some(ref mut child) = self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
        #[cfg(target_os = "windows")]
        if let Some(raw) = self.handle.take() {
            use windows::Win32::Foundation::{CloseHandle, HANDLE};
            use windows::Win32::System::Power::{PowerClearRequest, PowerRequestSystemRequired};
            let h = HANDLE(raw as *mut core::ffi::c_void);
            unsafe {
                let _ = PowerClearRequest(h, PowerRequestSystemRequired);
                let _ = CloseHandle(h);
            }
        }
    }
}
