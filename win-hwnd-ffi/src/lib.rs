#![deny(unsafe_op_in_unsafe_fn)]

use raw_window_handle::{HasWindowHandle, RawWindowHandle};

pub fn extract_win32_hwnd(source: &impl HasWindowHandle) -> Option<isize> {
    match source.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}

pub fn show_and_focus_hwnd(hwnd: isize) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::HWND;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW,
        };
        if hwnd == 0 {
            return;
        }
        let raw = hwnd as HWND;
        // SAFETY: `raw` is a valid top-level Win32 `HWND` obtained from `winit` via `HasWindowHandle`.
        unsafe {
            let cmd = if IsIconic(raw) != 0 {
                SW_RESTORE
            } else {
                SW_SHOW
            };
            let _ = ShowWindow(raw, cmd);
            let _ = SetForegroundWindow(raw);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
    }
}

pub fn hide_hwnd(hwnd: isize) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::HWND;
        use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};
        if hwnd == 0 {
            return;
        }
        let raw = hwnd as HWND;
        // SAFETY: `raw` is a valid top-level Win32 `HWND` obtained from `winit` via `HasWindowHandle`.
        unsafe {
            let _ = ShowWindow(raw, SW_HIDE);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = hwnd;
    }
}
