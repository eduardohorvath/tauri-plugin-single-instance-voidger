// Copyright 2019-2023 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

//! Voidger Phase 0 fork of 2.4.3 windows.rs (B-min):
//! Create the named Event **before** CreateMutexW so the mailbox is openable as
//! soon as ownership is observable. Secondaries never return Ok(()) from setup.
//! `--launch-to-tray` does not activate. COPYDATA uses a bounded
//! SendMessageTimeoutW. Mutex ownership is held until DestroyWindow returns.
//! Abandoned-mutex recovery uses a **bounded** WaitForSingleObject (not
//! INFINITE). There is no infinite wait on Event, mutex, or HWND send.

#[cfg(feature = "semver")]
use crate::semver_compat::semver_compat_string;

use crate::SingleInstanceCallback;
use std::ffi::CStr;
use std::time::Duration;
use tauri::{
    plugin::{self, TauriPlugin},
    AppHandle, Manager, RunEvent, Runtime,
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, GetLastError, SetLastError, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, HWND, LPARAM,
        LRESULT, WAIT_ABANDONED, WAIT_OBJECT_0, WPARAM,
    },
    System::{
        DataExchange::COPYDATASTRUCT,
        LibraryLoader::GetModuleHandleW,
        Threading::{
            CreateEventW, CreateMutexW, OpenEventW, ReleaseMutex, ResetEvent, SetEvent,
            WaitForSingleObject, EVENT_MODIFY_STATE,
        },
    },
    UI::WindowsAndMessaging::{
        self as w32wm, CreateWindowExW, DefWindowProcW, DestroyWindow, FindWindowW,
        RegisterClassExW, SendMessageTimeoutW, CREATESTRUCTW, GWLP_USERDATA, GWL_STYLE,
        WINDOW_LONG_PTR_INDEX, WM_COPYDATA, WM_CREATE, WM_DESTROY, WNDCLASSEXW, WS_EX_LAYERED,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_OVERLAPPED, WS_POPUP, WS_VISIBLE,
    },
};

const WMCOPYDATA_SINGLE_INSTANCE_DATA: usize = 1542;
const LAUNCH_TO_TRAY_ARG: &str = "--launch-to-tray";
const EVENT_RETRY_SLICES: u32 = 20;
const EVENT_RETRY_MS: u64 = 25;
const HWND_POLL_SLICES: u32 = 20;
const HWND_POLL_MS: u32 = 25;
const COPYDATA_TIMEOUT_MS: u32 = 500;

struct MutexHandle(isize);
struct EventHandle(isize);
struct TargetWindowHandle(isize);

struct UserData<R: Runtime> {
    app: AppHandle<R>,
    callback: Box<SingleInstanceCallback<R>>,
}

impl<R: Runtime> UserData<R> {
    unsafe fn from_hwnd_raw(hwnd: HWND) -> *mut Self {
        GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Self
    }

    unsafe fn from_hwnd<'a>(hwnd: HWND) -> &'a mut Self {
        &mut *Self::from_hwnd_raw(hwnd)
    }

    fn run_callback(&mut self, args: Vec<String>, cwd: String) {
        (self.callback)(&self.app, args, cwd)
    }
}

pub fn init<R: Runtime>(callback: Box<SingleInstanceCallback<R>>) -> TauriPlugin<R> {
    plugin::Builder::new("single-instance")
        .setup(|app, _api| {
            #[allow(unused_mut)]
            let mut id = app.config().identifier.clone();
            #[cfg(feature = "semver")]
            {
                id.push('_');
                id.push_str(semver_compat_string(&app.package_info().version).as_str());
            }

            let class_name = encode_wide(format!("{id}-sic"));
            let window_name = encode_wide(format!("{id}-siw"));
            let mutex_name = encode_wide(format!("{id}-sim"));
            let event_name = encode_wide(format!("{id}-sia"));

            // Event first: when CreateMutexW publishes ownership, OpenEventW
            // on a secondary must already succeed (plus a short retry).
            let hevent = unsafe {
                CreateEventW(
                    std::ptr::null(),
                    1, // manual-reset
                    0, // unsignaled
                    event_name.as_ptr(),
                )
            };
            if hevent.is_null() {
                return Err(err("CreateEventW failed"));
            }

            // CreateMutexW may not clear the last error. CreateEventW returns
            // ERROR_ALREADY_EXISTS when the named Event already exists; that
            // must not be read as mutex ownership.
            unsafe { SetLastError(ERROR_SUCCESS) };
            let hmutex = unsafe { CreateMutexW(std::ptr::null(), 1, mutex_name.as_ptr()) };
            let mutex_already_exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
            if hmutex.is_null() {
                unsafe { CloseHandle(hevent) };
                return Err(err("CreateMutexW failed"));
            }

            if mutex_already_exists {
                match recover_or_handoff(hmutex, hevent, &event_name, &class_name, &window_name) {
                    SecondaryAction::Exit => {
                        unsafe {
                            CloseHandle(hmutex);
                            CloseHandle(hevent);
                        }
                        app.cleanup_before_exit();
                        std::process::exit(0);
                    }
                    SecondaryAction::BecomePrimary => {
                        // Bounded wait granted ownership (WAIT_ABANDONED or
                        // WAIT_OBJECT_0). Continue as primary with this handle.
                    }
                }
            }

            app.manage(MutexHandle(hmutex as _));
            app.manage(EventHandle(hevent as _));

            let userdata = UserData {
                app: app.clone(),
                callback,
            };
            let userdata = Box::into_raw(Box::new(userdata));
            let hwnd = create_event_target_window::<R>(&class_name, &window_name, userdata);
            if hwnd.is_null() {
                unsafe {
                    ReleaseMutex(hmutex);
                    CloseHandle(hmutex);
                    CloseHandle(hevent);
                    drop(Box::from_raw(userdata));
                }
                return Err(err("CreateWindowExW failed"));
            }
            app.manage(TargetWindowHandle(hwnd as _));

            // Drain a click that landed in the mutex→HWND gap.
            if unsafe { WaitForSingleObject(hevent, 0) } == WAIT_OBJECT_0 {
                unsafe { ResetEvent(hevent) };
                unsafe {
                    UserData::<R>::from_hwnd(hwnd)
                        .run_callback(synthetic_manual_argv(), String::new());
                }
            }

            Ok(())
        })
        .on_event(|app, event| {
            if let RunEvent::Exit = event {
                destroy(app);
            }
        })
        .build()
}

enum SecondaryAction {
    Exit,
    BecomePrimary,
}

fn recover_or_handoff(
    hmutex: windows_sys::Win32::Foundation::HANDLE,
    mut hevent: windows_sys::Win32::Foundation::HANDLE,
    event_name: &[u16],
    class_name: &[u16],
    window_name: &[u16],
) -> SecondaryAction {
    let silent = std::env::args().any(|arg| arg == LAUNCH_TO_TRAY_ARG);

    for _ in 0..HWND_POLL_SLICES {
        let hwnd = unsafe { FindWindowW(class_name.as_ptr(), window_name.as_ptr()) };
        if !hwnd.is_null() {
            if !silent {
                let _ = send_copydata(hwnd);
            }
            return SecondaryAction::Exit;
        }

        // Bounded wait: WAIT_ABANDONED / WAIT_OBJECT_0 means we now own the
        // mutex (dead or released owner) and may become primary. WAIT_TIMEOUT
        // means a live owner still holds it — keep polling HWND.
        let wait = unsafe { WaitForSingleObject(hmutex, HWND_POLL_MS) };
        if wait == WAIT_ABANDONED || wait == WAIT_OBJECT_0 {
            return SecondaryAction::BecomePrimary;
        }
    }

    if hevent.is_null() {
        hevent = open_event_with_retry(event_name);
    }
    if !silent && !hevent.is_null() {
        unsafe { SetEvent(hevent) };
    } else if !silent && hevent.is_null() {
        tracing::error!("single_instance secondary could not open activation event");
    }
    SecondaryAction::Exit
}

fn open_event_with_retry(event_name: &[u16]) -> windows_sys::Win32::Foundation::HANDLE {
    for _ in 0..EVENT_RETRY_SLICES {
        let handle = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, event_name.as_ptr()) };
        if !handle.is_null() {
            return handle;
        }
        std::thread::sleep(Duration::from_millis(EVENT_RETRY_MS));
    }
    std::ptr::null_mut()
}

fn send_copydata(hwnd: HWND) -> bool {
    let cwd = std::env::current_dir().unwrap_or_default();
    let cwd = cwd.to_str().unwrap_or_default();
    let args = std::env::args().collect::<Vec<String>>().join("|");
    let data = format!("{cwd}|{args}\0");
    let bytes = data.as_bytes();
    let cds = COPYDATASTRUCT {
        dwData: WMCOPYDATA_SINGLE_INSTANCE_DATA,
        cbData: bytes.len() as _,
        lpData: bytes.as_ptr() as _,
    };
    let mut result: usize = 0;
    let sent = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_COPYDATA,
            0,
            &cds as *const _ as _,
            w32wm::SMTO_ABORTIFHUNG,
            COPYDATA_TIMEOUT_MS,
            &mut result,
        )
    };
    sent != 0
}

fn synthetic_manual_argv() -> Vec<String> {
    std::env::args()
        .filter(|arg| arg != LAUNCH_TO_TRAY_ARG)
        .collect()
}

fn err(msg: &str) -> Box<dyn std::error::Error> {
    Box::new(std::io::Error::other(msg))
}

/// Release order: destroy the IPC HWND **while the mutex is still owned**,
/// then close the Event, then ReleaseMutex. Releasing the mutex first would
/// let a new primary create a second IPC window beside a still-live HWND.
pub fn destroy<R: Runtime, M: Manager<R>>(manager: &M) {
    if let Some(hwnd) = manager.try_state::<TargetWindowHandle>() {
        unsafe { DestroyWindow(hwnd.0 as _) };
    }
    if let Some(hevent) = manager.try_state::<EventHandle>() {
        unsafe { CloseHandle(hevent.0 as _) };
    }
    if let Some(hmutex) = manager.try_state::<MutexHandle>() {
        unsafe {
            ReleaseMutex(hmutex.0 as _);
            CloseHandle(hmutex.0 as _);
        }
    }
}

unsafe extern "system" fn single_instance_window_proc<R: Runtime>(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CREATE => {
            let create_struct = &*(lparam as *const CREATESTRUCTW);
            let userdata = create_struct.lpCreateParams as *const UserData<R>;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, userdata as _);
            0
        }

        WM_COPYDATA => {
            let cds_ptr = lparam as *const COPYDATASTRUCT;
            if (*cds_ptr).dwData == WMCOPYDATA_SINGLE_INSTANCE_DATA {
                let userdata = UserData::<R>::from_hwnd(hwnd);

                let data = CStr::from_ptr((*cds_ptr).lpData as _).to_string_lossy();
                let mut s = data.split('|');
                let cwd = s.next().unwrap();
                let args = s.map(|s| s.to_string()).collect();

                userdata.run_callback(args, cwd.to_string());
            }
            1
        }

        WM_DESTROY => {
            let userdata = UserData::<R>::from_hwnd_raw(hwnd);
            drop(Box::from_raw(userdata));
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn create_event_target_window<R: Runtime>(
    class_name: &[u16],
    window_name: &[u16],
    userdata: *const UserData<R>,
) -> HWND {
    unsafe {
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(single_instance_window_proc::<R>),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: GetModuleHandleW(std::ptr::null()),
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };

        RegisterClassExW(&class);

        let hwnd = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_TOOLWINDOW,
            class_name.as_ptr(),
            window_name.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            GetModuleHandleW(std::ptr::null()),
            userdata as _,
        );
        if !hwnd.is_null() {
            SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_VISIBLE | WS_POPUP) as isize);
        }
        hwnd
    }
}

pub fn encode_wide(string: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    std::os::windows::prelude::OsStrExt::encode_wide(string.as_ref())
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(target_pointer_width = "32")]
#[allow(non_snake_case)]
unsafe fn SetWindowLongPtrW(hwnd: HWND, index: WINDOW_LONG_PTR_INDEX, value: isize) -> isize {
    w32wm::SetWindowLongW(hwnd, index, value as _) as _
}

#[cfg(target_pointer_width = "64")]
#[allow(non_snake_case)]
unsafe fn SetWindowLongPtrW(hwnd: HWND, index: WINDOW_LONG_PTR_INDEX, value: isize) -> isize {
    w32wm::SetWindowLongPtrW(hwnd, index, value)
}

#[cfg(target_pointer_width = "32")]
#[allow(non_snake_case)]
unsafe fn GetWindowLongPtrW(hwnd: HWND, index: WINDOW_LONG_PTR_INDEX) -> isize {
    w32wm::GetWindowLongW(hwnd, index) as _
}

#[cfg(target_pointer_width = "64")]
#[allow(non_snake_case)]
unsafe fn GetWindowLongPtrW(hwnd: HWND, index: WINDOW_LONG_PTR_INDEX) -> isize {
    w32wm::GetWindowLongPtrW(hwnd, index)
}
