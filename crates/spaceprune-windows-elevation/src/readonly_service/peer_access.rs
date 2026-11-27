//! A standard user needs query access to authenticate a LocalSystem pipe server.
use super::{is_valid_windows_sid, wide};
use crate::ElevationError;
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr,
};
use windows_sys::Win32::{
    Foundation::{ERROR_SUCCESS, HANDLE, LocalFree},
    Security::{Authorization::*, DACL_SECURITY_INFORMATION, TOKEN_QUERY},
    Storage::FileSystem::{READ_CONTROL, WRITE_DAC},
    System::Threading::{
        GetCurrentProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    },
};

struct Allocation(*mut std::ffi::c_void);
impl Drop for Allocation {
    fn drop(&mut self) {
        // SAFETY: Each allocation comes from a security API that specifies LocalFree.
        unsafe {
            LocalFree(self.0);
        }
    }
}

/// Allow the configured account to inspect this service's image path and primary token.
/// Adds only query access to live objects owned by this process, without changing token privileges.
pub fn allow_service_identity_query(sid: &str) -> Result<(), ElevationError> {
    if !is_valid_windows_sid(sid)
        || !crate::LogonIdentity::current()
            .is_ok_and(|id| id.account_sid() == "S-1-5-18" && id.session_id() == 0)
    {
        return Err(ElevationError::Unavailable);
    }
    let mut account = ptr::null_mut();
    // SAFETY: The validated SID is terminated and the output receives an owned allocation.
    if unsafe { ConvertStringSidToSidW(wide(sid).as_ptr(), &mut account) } == 0 {
        return Err(ElevationError::Unavailable);
    }
    let account = Allocation(account);
    // SAFETY: The current process pseudo-handle remains valid and must not be closed.
    let process = unsafe { GetCurrentProcess() };
    let mut token = ptr::null_mut();
    // SAFETY: The process is current and the output receives a new real token handle.
    if unsafe { OpenProcessToken(process, READ_CONTROL | WRITE_DAC, &mut token) } == 0 {
        return Err(ElevationError::Unavailable);
    }
    // SAFETY: Ownership was transferred by OpenProcessToken.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    grant_query(
        process,
        &account,
        PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
    )?;
    grant_query(token.as_raw_handle(), &account, TOKEN_QUERY)
}

fn grant_query(handle: HANDLE, account: &Allocation, rights: u32) -> Result<(), ElevationError> {
    let mut old = ptr::null_mut();
    let mut descriptor = ptr::null_mut();
    // SAFETY: The target handle is held for READ_CONTROL and all requested outputs are writable.
    if unsafe {
        GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut old,
            ptr::null_mut(),
            &mut descriptor,
        )
    } != ERROR_SUCCESS
    {
        return Err(ElevationError::Unavailable);
    }
    let _descriptor = Allocation(descriptor);
    if old.is_null() {
        return Err(ElevationError::Unavailable);
    }
    let entry = EXPLICIT_ACCESS_W {
        grfAccessPermissions: rights,
        grfAccessMode: GRANT_ACCESS,
        Trustee: TRUSTEE_W {
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_USER,
            ptstrName: account.0.cast(),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut acl = ptr::null_mut();
    // SAFETY: The existing ACL, SID, and entry remain valid throughout the merge.
    if unsafe { SetEntriesInAclW(1, &entry, old, &mut acl) } != ERROR_SUCCESS {
        return Err(ElevationError::Unavailable);
    }
    let acl = Allocation(acl.cast());
    // SAFETY: Only the DACL changes; the merged ACL is held until Windows copies it.
    if unsafe {
        SetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            acl.0.cast(),
            ptr::null(),
        )
    } != ERROR_SUCCESS
    {
        return Err(ElevationError::Unavailable);
    }
    Ok(())
}
