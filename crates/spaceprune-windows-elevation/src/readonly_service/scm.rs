use super::*;
use crate::{ElevationError, TrustedExecutable};
use std::{
    io,
    mem::size_of,
    ptr, thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_ALREADY_EXISTS, ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_DOES_NOT_EXIST,
        ERROR_SERVICE_MARKED_FOR_DELETE, ERROR_SERVICE_NOT_ACTIVE, GetLastError, HANDLE, LocalFree,
        WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        CreateWellKnownSid, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, SECURITY_MAX_SID_SIZE,
        WinBuiltinAdministratorsSid,
    },
    Storage::FileSystem::DELETE,
    System::{
        Services::*,
        Threading::{
            AddSIDToBoundaryDescriptor, ClosePrivateNamespace, CreateBoundaryDescriptorW,
            CreateMutexW, CreatePrivateNamespaceW, DeleteBoundaryDescriptor, OpenPrivateNamespaceW,
            ReleaseMutex, WaitForSingleObject,
        },
    },
};

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

struct AdminSecurityDescriptor(PSECURITY_DESCRIPTOR);
impl AdminSecurityDescriptor {
    fn new() -> Result<Self, ElevationError> {
        let sddl = wide("D:P(A;;GA;;;SY)(A;;GA;;;BA)");
        let mut sd = ptr::null_mut();
        // SAFETY: Valid NUL-terminated SDDL string; allocated descriptor is freed via LocalFree.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &raw mut sd,
                ptr::null_mut(),
            )
        } == 0
            || sd.is_null()
        {
            return Err(ElevationError::Unavailable);
        }
        Ok(Self(sd))
    }
    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}
impl Drop for AdminSecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: Descriptor was allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe {
            LocalFree(self.0);
        }
    }
}

struct AdminNamespace {
    boundary: HANDLE,
    namespace: HANDLE,
}
impl AdminNamespace {
    fn open(attributes: &SECURITY_ATTRIBUTES) -> Result<Self, ElevationError> {
        // Bind the private namespace to Builtin Administrators so no unprivileged local process
        // can pre-create or squat on the lifecycle mutex.
        let mut boundary = unsafe {
            CreateBoundaryDescriptorW(wide("SpacePrune.ReadonlyService.AdminBoundary").as_ptr(), 0)
        };
        if boundary.is_null() {
            return Err(ElevationError::Unavailable);
        }
        let mut sid = [0_u8; SECURITY_MAX_SID_SIZE as usize];
        let mut sid_size = sid.len() as u32;
        // SAFETY: `sid` has SECURITY_MAX_SID_SIZE capacity and `boundary` is valid.
        if unsafe {
            CreateWellKnownSid(
                WinBuiltinAdministratorsSid,
                ptr::null_mut(),
                sid.as_mut_ptr().cast(),
                &raw mut sid_size,
            )
        } == 0
            || unsafe { AddSIDToBoundaryDescriptor(&raw mut boundary, sid.as_mut_ptr().cast()) }
                == 0
        {
            unsafe {
                DeleteBoundaryDescriptor(boundary);
            }
            return Err(ElevationError::Unavailable);
        }
        let alias = wide("SpacePruneAdmin");
        // SAFETY: `attributes`, `boundary`, and `alias` remain valid for the duration of the call.
        let mut namespace =
            unsafe { CreatePrivateNamespaceW(attributes, boundary, alias.as_ptr()) };
        if namespace.is_null() {
            let err = unsafe { GetLastError() };
            if err == ERROR_ALREADY_EXISTS {
                // SAFETY: Opens the existing administrator-bounded private namespace.
                namespace = unsafe { OpenPrivateNamespaceW(boundary, alias.as_ptr()) };
            }
        }
        if namespace.is_null() {
            unsafe {
                DeleteBoundaryDescriptor(boundary);
            }
            return Err(ElevationError::Unavailable);
        }
        Ok(Self {
            boundary,
            namespace,
        })
    }
}
impl Drop for AdminNamespace {
    fn drop(&mut self) {
        // SAFETY: Namespace handle is closed before deleting its boundary descriptor.
        unsafe {
            ClosePrivateNamespace(self.namespace, 0);
            DeleteBoundaryDescriptor(self.boundary);
        }
    }
}

struct LifecycleLock {
    mutex: OwnedHandle,
    _namespace: AdminNamespace,
}
impl LifecycleLock {
    fn acquire() -> Result<Self, ElevationError> {
        let descriptor = AdminSecurityDescriptor::new()?;
        let attributes = descriptor.attributes();
        let namespace = AdminNamespace::open(&attributes)?;
        // SAFETY: Admin-only namespace and descriptor remain live; returned handle is owned.
        let raw = unsafe {
            CreateMutexW(
                &raw const attributes,
                0,
                wide(r"SpacePruneAdmin\ReadonlyService.Lifecycle").as_ptr(),
            )
        };
        if raw.is_null() {
            return Err(ElevationError::Unavailable);
        }
        let mutex = unsafe { OwnedHandle::from_raw_handle(raw) };
        // SAFETY: The handle stays live until after the wait and any subsequent release.
        match unsafe { WaitForSingleObject(raw, 30_000) } {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Self {
                mutex,
                _namespace: namespace,
            }),
            WAIT_TIMEOUT => Err(ElevationError::TimedOut),
            _ => Err(ElevationError::Unavailable),
        }
    }
}
impl Drop for LifecycleLock {
    fn drop(&mut self) {
        // SAFETY: Only a successful wait on the calling thread constructs this guard.
        unsafe {
            ReleaseMutex(self.mutex.as_raw_handle());
        }
    }
}

struct ServiceConfiguration {
    command: Vec<u16>,
    start_type: u32,
    own_system_process: bool,
}
struct ServiceHandle(SC_HANDLE);
impl Drop for ServiceHandle {
    fn drop(&mut self) {
        // SAFETY: The guard owns exactly one successful SCM or service handle.
        unsafe {
            CloseServiceHandle(self.0);
        }
    }
}
impl ServiceHandle {
    fn new(handle: SC_HANDLE) -> io::Result<Self> {
        if handle.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(handle))
        }
    }
    fn manager(access: u32) -> io::Result<Self> {
        // SAFETY: Both null names select the local active SCM database.
        Self::new(unsafe { OpenSCManagerW(ptr::null(), ptr::null(), access) })
    }
    fn service(&self, access: u32) -> io::Result<Self> {
        // SAFETY: The manager and terminated service name live throughout this call.
        let name = wide(READONLY_SERVICE_NAME);
        Self::new(unsafe { OpenServiceW(self.0, name.as_ptr(), access) })
    }
    fn state(&self) -> io::Result<u32> {
        let mut status = SERVICE_STATUS_PROCESS::default();
        let mut size = 0;
        // SAFETY: The output has exactly the size and alignment of SERVICE_STATUS_PROCESS.
        success(unsafe {
            QueryServiceStatusEx(
                self.0,
                SC_STATUS_PROCESS_INFO,
                (&raw mut status).cast(),
                size_of::<SERVICE_STATUS_PROCESS>() as u32,
                &mut size,
            )
        })?;
        Ok(status.dwCurrentState)
    }
    fn marked_for_delete(self) -> bool {
        unsafe extern "system" fn notification(_: *const std::ffi::c_void) {}
        let mut notify = SERVICE_NOTIFY_2W {
            dwVersion: SERVICE_NOTIFY_STATUS_CHANGE,
            pfnNotifyCallback: Some(notification),
            ..Default::default()
        };
        // An open handle can still query a stopped service after DeleteService succeeds.
        // The notification API reports an existing deletion mark synchronously.
        let code = unsafe {
            NotifyServiceStatusChangeW(self.0, SERVICE_NOTIFY_DELETE_PENDING, &raw mut notify)
        };
        drop(self); // Cancels the notification while its buffer is still valid.
        if code == 0 {
            // SAFETY: Deliver any APC already queued on this thread before releasing the buffer.
            unsafe {
                windows_sys::Win32::System::Threading::SleepEx(0, 1);
            }
        }
        code == ERROR_SERVICE_MARKED_FOR_DELETE
            || notify.dwNotificationStatus == ERROR_SERVICE_MARKED_FOR_DELETE
            || notify.dwNotificationTriggered & SERVICE_NOTIFY_DELETE_PENDING != 0
    }

    fn configured_binary(&self) -> io::Result<Option<PathBuf>> {
        let command = self.configuration()?.command;
        Ok(String::from_utf16(&command[..command.len() - 1])
            .ok()
            .and_then(|s| parse_service_binary_path(&s)))
    }
    fn configuration(&self) -> io::Result<ServiceConfiguration> {
        // The SCM bounds QUERY_SERVICE_CONFIGW and all its strings to 8 KiB.
        let mut buffer = [0usize; 8192 / size_of::<usize>()];
        let config = buffer.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
        let mut size = 0;
        // SAFETY: The aligned output covers the entire documented maximum.
        success(unsafe { QueryServiceConfigW(self.0, config, 8192, &mut size) })?;
        // SAFETY: The successful call initialized the config and both strings inside the buffer.
        let config = unsafe { &*config };
        let string = |p: *const u16| -> io::Result<&[u16]> {
            let offset = (p as usize)
                .checked_sub(buffer.as_ptr() as usize)
                .filter(|n| *n < 8192 && n % 2 == 0)
                .ok_or(io::ErrorKind::InvalidData)?;
            // SAFETY: The checked offset leaves this many aligned UTF-16 units.
            let units = unsafe { std::slice::from_raw_parts(p, (8192 - offset) / 2) };
            let end = units
                .iter()
                .position(|&n| n == 0)
                .ok_or(io::ErrorKind::InvalidData)?;
            Ok(&units[..=end])
        };
        Ok(ServiceConfiguration {
            command: string(config.lpBinaryPathName)?.to_vec(),
            start_type: config.dwStartType,
            own_system_process: config.dwServiceType == SERVICE_WIN32_OWN_PROCESS
                && !config.lpServiceStartName.is_null()
                && string(config.lpServiceStartName)? == wide("LocalSystem"),
        })
    }
    fn set_command(&self, command: &[u16], start_type: u32) -> Result<(), ElevationError> {
        // SAFETY: Both new and saved commands are terminated; other settings are preserved.
        success(unsafe {
            ChangeServiceConfigW(
                self.0,
                SERVICE_NO_CHANGE,
                start_type,
                SERVICE_NO_CHANGE,
                command.as_ptr(),
                ptr::null(),
                ptr::null_mut(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
            )
        })
        .map_err(|_| ElevationError::Unavailable)
    }
    fn start(&self) -> io::Result<()> {
        // SAFETY: No additional arguments are supplied.
        success(unsafe { StartServiceW(self.0, 0, ptr::null()) })
    }
    fn delete(&self) -> Result<(), ElevationError> {
        // SAFETY: The handle names only the fixed service.
        match success(unsafe { DeleteService(self.0) }) {
            Err(e) if !removing(&e) => Err(ElevationError::Unavailable),
            _ => Ok(()),
        }
    }
    fn wait_running(&self) -> Result<(), ElevationError> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let state = self.state().map_err(|_| ElevationError::Unavailable)?;
            if state == SERVICE_RUNNING {
                return Ok(());
            }
            if state == SERVICE_STOPPED {
                return Err(ElevationError::Unavailable);
            }
            if Instant::now() >= deadline {
                return Err(ElevationError::TimedOut);
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
    fn stop(&self) -> Result<(), ElevationError> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let state = match self.state() {
                Ok(state) => state,
                Err(error) if removing(&error) => return Ok(()),
                Err(_) => return Err(ElevationError::Unavailable),
            };
            match state {
                SERVICE_STOPPED => return Ok(()),
                SERVICE_START_PENDING | SERVICE_STOP_PENDING => (),
                _ => {
                    let mut status = SERVICE_STATUS::default();
                    // SAFETY: The handle grants STOP and status is a complete output structure.
                    if let Err(error) = success(unsafe {
                        ControlService(self.0, SERVICE_CONTROL_STOP, &mut status)
                    }) {
                        if removing(&error)
                            || error.raw_os_error() == Some(ERROR_SERVICE_NOT_ACTIVE as i32)
                        {
                            return Ok(());
                        }
                        if error.raw_os_error()
                            != Some(
                                windows_sys::Win32::Foundation::ERROR_SERVICE_CANNOT_ACCEPT_CTRL
                                    as i32,
                            )
                        {
                            return Err(ElevationError::Unavailable);
                        }
                    }
                }
            }
            if Instant::now() >= deadline {
                return Err(ElevationError::TimedOut);
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

fn removing(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error().map(|code| code as u32),
        Some(ERROR_SERVICE_DOES_NOT_EXIST | ERROR_SERVICE_MARKED_FOR_DELETE)
    )
}

fn success(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Inspect the local SCM and registry without starting a process or requesting elevation.
pub fn query_readonly_service_status(
    expected_helper_path: Option<&Path>,
    current_user_sid: Option<&str>,
) -> ReadonlyServiceStatus {
    use ReadonlyServiceState::*;
    let mut result = ReadonlyServiceStatus {
        state: Unavailable,
        configured_binary: None,
        authorized_user_sid: None,
    };
    let Ok(manager) = ServiceHandle::manager(SC_MANAGER_CONNECT) else {
        return result;
    };
    let observed = (|| -> io::Result<_> {
        let service = manager.service(SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG)?;
        let state = service.state()?;
        let binary = service.configured_binary()?;
        Ok((service, state, binary))
    })();
    let (service, state, binary) = match observed {
        Ok(registration) => registration,
        Err(error) => {
            result.state = match error.raw_os_error().map(|e| e as u32) {
                Some(ERROR_SERVICE_DOES_NOT_EXIST) => NotInstalled,
                Some(ERROR_SERVICE_MARKED_FOR_DELETE) => Pending,
                _ => Unavailable,
            };
            return result;
        }
    };
    let config = read_readonly_service_config();
    result.state = classify_registration(
        state,
        binary.as_deref(),
        config.as_ref(),
        expected_helper_path,
        current_user_sid,
    );
    if state == SERVICE_STOPPED && service.marked_for_delete() {
        result.state = Pending;
    }
    result.configured_binary = binary;
    result.authorized_user_sid = config.map(|(sid, _)| sid);
    result
}

fn classify_registration(
    state: u32,
    binary: Option<&Path>,
    config: Option<&(String, PathBuf)>,
    expected: Option<&Path>,
    sid: Option<&str>,
) -> ReadonlyServiceState {
    use ReadonlyServiceState::*;
    match state {
        SERVICE_START_PENDING | SERVICE_STOP_PENDING => return Pending,
        SERVICE_RUNNING | SERVICE_STOPPED => (),
        _ => return Unavailable,
    }
    let Some((authorized, path)) = config else {
        return NeedsUpdate;
    };
    if !binary.is_some_and(|binary| same_path(binary, path)) {
        return NeedsUpdate;
    }
    classify_readonly_service(
        state == SERVICE_RUNNING,
        binary,
        Some(authorized),
        expected,
        sid,
    )
}

fn elevated_direct_build() -> Result<(), ElevationError> {
    (crate::is_elevated() && !is_packaged_msix_process())
        .then_some(())
        .ok_or(ElevationError::Unavailable)
}

/// Register or update the verified read-only helper and wait for startup.
pub fn install_readonly_service(
    helper: &TrustedExecutable,
    authorized_user_sid: &str,
) -> Result<(), ElevationError> {
    install_readonly_service_with_progress(helper, authorized_user_sid, |_| {})
}

/// Register a verified helper, reporting the current stage without granting any additional rights.
pub fn install_readonly_service_with_progress(
    helper: &TrustedExecutable,
    authorized_user_sid: &str,
    mut stage: impl FnMut(ServiceInstallStep),
) -> Result<(), ElevationError> {
    stage(ServiceInstallStep::Verify);
    elevated_direct_build()?;
    stage(ServiceInstallStep::Lock);
    let _lock = LifecycleLock::acquire()?;
    stage(ServiceInstallStep::Verify);
    if !is_valid_windows_sid(authorized_user_sid)
        || !is_readonly_service_helper(helper)
        || helper.path().to_str().is_none()
    {
        return Err(ElevationError::Unavailable);
    }
    stage(ServiceInstallStep::Manager);
    let manager = ServiceHandle::manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)
        .map_err(|_| ElevationError::Unavailable)?;
    stage(ServiceInstallStep::Register);
    let access = SERVICE_QUERY_STATUS
        | SERVICE_QUERY_CONFIG
        | SERVICE_CHANGE_CONFIG
        | SERVICE_START
        | SERVICE_STOP
        | DELETE;
    let local = crate::shell_path::local_path(helper.path()).ok_or(ElevationError::Unavailable)?;
    let command = wide(&format_service_command_line(&local));
    let name = wide(READONLY_SERVICE_NAME);
    let display = wide(READONLY_SERVICE_DISPLAY_NAME);
    let account = wide("LocalSystem");
    let (service, previous) = match manager.service(access) {
        Ok(service) => {
            let configuration = service
                .configuration()
                .map_err(|_| ElevationError::Unavailable)?;
            // A custom service account cannot be restored without its credentials.
            if !configuration.own_system_process {
                return Err(ElevationError::Unavailable);
            }
            let registry = registry::Snapshot::capture()?;
            let was_active = matches!(
                service.state().map_err(|_| ElevationError::Unavailable)?,
                SERVICE_RUNNING | SERVICE_START_PENDING
            );
            service.stop()?;
            (service, Some((configuration, registry, was_active)))
        }
        Err(error) if error.raw_os_error() == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) => {
            // SAFETY: All input strings are terminated and no borrowed pointer survives the call.
            let new = ServiceHandle::new(unsafe {
                CreateServiceW(
                    manager.0,
                    name.as_ptr(),
                    display.as_ptr(),
                    access,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    command.as_ptr(),
                    ptr::null(),
                    ptr::null_mut(),
                    ptr::null(),
                    account.as_ptr(),
                    ptr::null(),
                )
            })
            .map_err(|_| ElevationError::Unavailable)?;
            (new, None)
        }
        Err(_) => return Err(ElevationError::Unavailable),
    };
    let created_new = previous.is_none();
    let update = (|| {
        if created_new {
            let mut description = wide(
                "Provides read-only metadata for protected folders to the authorized Windows account.",
            );
            let info = SERVICE_DESCRIPTIONW {
                lpDescription: description.as_mut_ptr(),
            };
            // SAFETY: The description structure and terminated string remain live during the copy.
            success(unsafe {
                ChangeServiceConfig2W(
                    service.0,
                    SERVICE_CONFIG_DESCRIPTION,
                    (&raw const info).cast(),
                )
            })
            .map_err(|_| ElevationError::Unavailable)?;
        } else {
            service.set_command(&command, SERVICE_AUTO_START)?;
        }
        stage(ServiceInstallStep::Account);
        registry::save(authorized_user_sid, helper.path())?;
        stage(ServiceInstallStep::Start);
        if let Err(error) = service.start() {
            if error.raw_os_error()
                == Some(windows_sys::Win32::Foundation::ERROR_SERVICE_REQUEST_TIMEOUT as i32)
            {
                return Err(ElevationError::TimedOut);
            }
            if error.raw_os_error() != Some(ERROR_SERVICE_ALREADY_RUNNING as i32) {
                return Err(ElevationError::Unavailable);
            }
            // A concurrent SCM start could have loaded the previous account SID before registry::save.
            // Force a clean stop and restart so the running process is guaranteed to load the new SID.
            service.stop()?;
            if let Err(retry) = service.start() {
                if retry.raw_os_error()
                    == Some(windows_sys::Win32::Foundation::ERROR_SERVICE_REQUEST_TIMEOUT as i32)
                {
                    return Err(ElevationError::TimedOut);
                }
                return Err(ElevationError::Unavailable);
            }
        }
        service.wait_running()
    })();
    if update.is_err() {
        let stopped = service.stop();
        if let Some((prior, registry, was_active)) = previous {
            let config = service.set_command(&prior.command, prior.start_type);
            let restored = registry.restore();
            config.and(restored).and(stopped)?;
            if was_active {
                service.start().map_err(|_| ElevationError::Unavailable)?;
                service.wait_running()?;
            }
        } else {
            let deleted = service.delete();
            let removed = registry::remove();
            deleted.and(removed)?;
        }
    }
    update
}

/// Stop and remove the optional service and its account configuration.
pub fn uninstall_readonly_service() -> Result<(), ElevationError> {
    elevated_direct_build()?;
    let _lock = LifecycleLock::acquire()?;
    let manager =
        ServiceHandle::manager(SC_MANAGER_CONNECT).map_err(|_| ElevationError::Unavailable)?;
    match manager.service(SERVICE_STOP | SERVICE_QUERY_STATUS | DELETE) {
        Ok(service) => {
            service.stop()?;
            service.delete()?;
        }
        Err(error) if removing(&error) => (),
        Err(_) => return Err(ElevationError::Unavailable),
    }
    registry::remove()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elevated_service_setup_can_acquire_the_install_guard_and_open_scm_without_changes() {
        if !crate::is_elevated() {
            return;
        }
        let _guard = LifecycleLock::acquire().unwrap_or_else(|error| {
            panic!(
                "Could not acquire the protected installation lock: {error:?}, OS: {}",
                io::Error::last_os_error()
            )
        });
        let _manager = ServiceHandle::manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)
            .expect("Cannot open Service Control Manager for service registration");
    }

    #[test]
    fn pending_transitions_take_precedence_over_incomplete_configuration() {
        for state in [SERVICE_START_PENDING, SERVICE_STOP_PENDING] {
            assert_eq!(
                classify_registration(state, None, None, None, None),
                ReadonlyServiceState::Pending
            );
        }
        assert_eq!(
            classify_registration(SERVICE_STOPPED, None, None, None, None),
            ReadonlyServiceState::NeedsUpdate
        );
    }
}
