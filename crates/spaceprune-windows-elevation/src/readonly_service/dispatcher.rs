use super::{READONLY_SERVICE_NAME, wide};
use crate::ElevationError;
use std::{
    ffi::c_void,
    ptr,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};
use windows_sys::Win32::System::Services::*;

static STOP: AtomicBool = AtomicBool::new(false);
type Serve = fn(&AtomicBool, fn() -> Result<(), u32>) -> Result<(), u32>;
static SERVE: OnceLock<Serve> = OnceLock::new();
static STATUS: Mutex<(usize, u32)> = Mutex::new((0, SERVICE_STOPPED));

fn report(handle: usize, state: u32, exit_code: u32) -> Result<(), u32> {
    let status = SERVICE_STATUS {
        dwWin32ExitCode: exit_code,
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        },
        dwWaitHint: if matches!(state, SERVICE_START_PENDING | SERVICE_STOP_PENDING) {
            15000
        } else {
            0
        },
        dwCheckPoint: u32::from(matches!(
            state,
            SERVICE_START_PENDING | SERVICE_STOP_PENDING
        )),
        ..Default::default()
    };
    // SAFETY: The handler registration owns this handle until SERVICE_STOPPED is reported.
    if unsafe { SetServiceStatus(handle as _, &status) } == 0 {
        Err(unsafe { windows_sys::Win32::Foundation::GetLastError() })
    } else {
        Ok(())
    }
}

unsafe extern "system" fn control(code: u32, _: u32, _: *mut c_void, _: *mut c_void) -> u32 {
    let mut status = STATUS.lock().unwrap_or_else(|e| e.into_inner());
    if status.0 == 0 || status.1 == SERVICE_STOPPED {
        return 0;
    }
    match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            STOP.store(true, Ordering::Release);
            status.1 = SERVICE_STOP_PENDING;
        }
        SERVICE_CONTROL_INTERROGATE => (),
        _ => return windows_sys::Win32::Foundation::ERROR_CALL_NOT_IMPLEMENTED,
    }
    let _ = report(status.0, status.1, 0);
    0
}
unsafe extern "system" fn service_main(_: u32, _: *mut *mut u16) {
    {
        let mut status = STATUS.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: Handler has static lifetime and requires no context pointer.
        let handle = unsafe {
            RegisterServiceCtrlHandlerExW(
                wide(READONLY_SERVICE_NAME).as_ptr(),
                Some(control),
                ptr::null(),
            )
        };
        if handle.is_null() {
            return;
        }
        *status = (handle as usize, SERVICE_START_PENDING);
    }
    let result = (|| {
        let handle = STATUS.lock().unwrap_or_else(|e| e.into_inner()).0;
        report(handle, SERVICE_START_PENDING, 0)?;
        SERVE
            .get()
            .ok_or(windows_sys::Win32::Foundation::ERROR_INVALID_FUNCTION)?(&STOP, ready)
    })();
    let mut status = STATUS.lock().unwrap_or_else(|e| e.into_inner());
    let handle = status.0;
    *status = (0, SERVICE_STOPPED);
    let _ = report(handle, SERVICE_STOPPED, result.err().unwrap_or(0));
}

fn ready() -> Result<(), u32> {
    let mut status = STATUS.lock().unwrap_or_else(|e| e.into_inner());
    if status.1 == SERVICE_START_PENDING {
        report(status.0, SERVICE_RUNNING, 0)?;
        status.1 = SERVICE_RUNNING;
    }
    Ok(())
}

/// Join the SCM dispatcher on the helper main thread and serve until Windows requests shutdown.
pub fn run_windows_service_dispatcher(serve: Serve) -> Result<(), ElevationError> {
    SERVE.set(serve).map_err(|_| ElevationError::Unavailable)?;
    let mut name = wide(READONLY_SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: Both the terminated service table and name remain live until the dispatcher exits.
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        Err(ElevationError::Unavailable)
    } else {
        Ok(())
    }
}
