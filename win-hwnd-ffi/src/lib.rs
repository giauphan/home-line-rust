#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(windows)]
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Arc;
#[cfg(windows)]
use std::time::{Duration, Instant};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};

#[cfg(windows)]
static MUTEX_HANDLE: AtomicIsize = AtomicIsize::new(0);
#[cfg(windows)]
static SHOW_EVENT_HANDLE: AtomicIsize = AtomicIsize::new(0);
#[cfg(windows)]
static STOP_LISTENER: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
const APP_USER_MODEL_ID: &str = "FreeHomeLine.Desktop.App";
#[cfg(windows)]
const SINGLE_INSTANCE_MUTEX: &str = "Local\\FreeHomeLine.SingleInstance.Mutex.v1";
#[cfg(windows)]
const SINGLE_INSTANCE_EVENT: &str = "Local\\FreeHomeLine.SingleInstance.ShowEvent.v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstanceAcquireResult {
    Primary,
    SecondarySignaledExisting,
}

#[cfg(windows)]
fn wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn init_windows_app_id() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
        let id = wide_nul(APP_USER_MODEL_ID);
        // SAFETY: `id` is a valid NUL-terminated UTF-16 string valid for the duration of the call.
        unsafe {
            let _ = SetCurrentProcessExplicitAppUserModelID(id.as_ptr());
        }
    }
}

pub fn acquire_single_instance(
    notify_existing_to_show: bool,
    wait_for_exit_ms: u64,
) -> InstanceAcquireResult {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS};
        use windows_sys::Win32::System::Threading::{CreateEventW, CreateMutexW, SetEvent};
        use windows_sys::Win32::UI::WindowsAndMessaging::{AllowSetForegroundWindow, ASFW_ANY};

        let mutex_name = wide_nul(SINGLE_INSTANCE_MUTEX);
        let event_name = wide_nul(SINGLE_INSTANCE_EVENT);
        let deadline = Instant::now() + Duration::from_millis(wait_for_exit_ms);

        loop {
            // SAFETY: Standard Win32 named mutex creation with valid NUL-terminated UTF-16 name.
            let (h_mutex, last_err) = unsafe {
                let h = CreateMutexW(core::ptr::null(), 0, mutex_name.as_ptr());
                let err = GetLastError();
                (h, err)
            };

            if h_mutex.is_null() {
                return InstanceAcquireResult::Primary;
            }

            if last_err == ERROR_ALREADY_EXISTS {
                // SAFETY: `h_mutex` is a non-null Win32 handle just returned by `CreateMutexW`.
                unsafe {
                    let _ = CloseHandle(h_mutex);
                }
                if Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }

                if notify_existing_to_show {
                    // SAFETY: Grants foreground activation permission to the running primary process
                    // and signals its named auto-reset wakeup event.
                    unsafe {
                        let _ = AllowSetForegroundWindow(ASFW_ANY);
                        let h_ev = CreateEventW(core::ptr::null(), 0, 0, event_name.as_ptr());
                        if !h_ev.is_null() {
                            let _ = SetEvent(h_ev);
                            let _ = CloseHandle(h_ev);
                        }
                    }
                    std::thread::sleep(Duration::from_millis(45));
                }
                return InstanceAcquireResult::SecondarySignaledExisting;
            }

            // SAFETY: Valid NUL-terminated UTF-16 event name; creates auto-reset wakeup event.
            let h_ev = unsafe { CreateEventW(core::ptr::null(), 0, 0, event_name.as_ptr()) };
            STOP_LISTENER.store(false, Ordering::SeqCst);
            MUTEX_HANDLE.store(h_mutex as isize, Ordering::SeqCst);
            if !h_ev.is_null() {
                SHOW_EVENT_HANDLE.store(h_ev as isize, Ordering::SeqCst);
            }
            return InstanceAcquireResult::Primary;
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (notify_existing_to_show, wait_for_exit_ms);
        InstanceAcquireResult::Primary
    }
}

pub fn spawn_wakeup_listener(on_wakeup: Arc<dyn Fn() + Send + Sync>) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{WaitForSingleObject, INFINITE};

        let ev_raw = SHOW_EVENT_HANDLE.load(Ordering::SeqCst);
        if ev_raw == 0 {
            return;
        }
        let _ = std::thread::Builder::new()
            .name("homeline-single-instance".to_string())
            .spawn(move || {
                while !STOP_LISTENER.load(Ordering::SeqCst) {
                    let cur = SHOW_EVENT_HANDLE.load(Ordering::SeqCst);
                    if cur == 0 {
                        break;
                    }
                    // SAFETY: `cur` is a valid Win32 Event HANDLE kept open until `release_single_instance`.
                    let wait_res = unsafe { WaitForSingleObject(cur as HANDLE, INFINITE) };
                    if STOP_LISTENER.load(Ordering::SeqCst) {
                        break;
                    }
                    if wait_res == WAIT_OBJECT_0 {
                        on_wakeup();
                    } else {
                        break;
                    }
                }
            });
    }
    #[cfg(not(windows))]
    {
        let _ = on_wakeup;
    }
}

pub fn release_single_instance() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        use windows_sys::Win32::System::Threading::SetEvent;

        STOP_LISTENER.store(true, Ordering::SeqCst);
        let ev = SHOW_EVENT_HANDLE.swap(0, Ordering::SeqCst);
        if ev != 0 {
            // SAFETY: `ev` was exclusively owned in `SHOW_EVENT_HANDLE` via atomic swap.
            unsafe {
                let _ = SetEvent(ev as HANDLE);
                let _ = CloseHandle(ev as HANDLE);
            }
        }
        let mtx = MUTEX_HANDLE.swap(0, Ordering::SeqCst);
        if mtx != 0 {
            // SAFETY: `mtx` was exclusively owned in `MUTEX_HANDLE` via atomic swap.
            unsafe {
                let _ = CloseHandle(mtx as HANDLE);
            }
        }
    }
}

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
