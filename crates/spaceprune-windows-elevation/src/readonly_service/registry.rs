use super::{is_valid_windows_sid, wide};
use crate::ElevationError;
use std::{
    ffi::OsString,
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    ptr,
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS,
    },
    Storage::Packaging::Appx::GetCurrentPackageFullName,
    System::Registry::*,
};

const KEY: &str = r"SOFTWARE\SpacePrune\ReadonlyService";

/// Whether the current process has package identity.
pub fn is_packaged_msix_process() -> bool {
    let mut length = 0;
    // SAFETY: This size query accepts a null output buffer.
    matches!(
        unsafe { GetCurrentPackageFullName(&mut length, ptr::null_mut()) },
        ERROR_INSUFFICIENT_BUFFER | ERROR_SUCCESS
    )
}

struct Key(HKEY);
impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: Only owned registry handles enter this guard.
        unsafe {
            RegCloseKey(self.0);
        }
    }
}

const VALUE_NAMES: [&str; 2] = ["HelperPath", "AuthorizedUserSid"];

struct SavedValue {
    kind: u32,
    bytes: Vec<u8>,
}

/// Preserve missing and malformed values as well as valid configurations during repair.
pub(super) struct Snapshot(Option<(Key, [Option<SavedValue>; 2])>);
impl Snapshot {
    pub(super) fn capture() -> Result<Self, ElevationError> {
        let mut raw = ptr::null_mut();
        // SAFETY: The fixed key name and writable output live through this call.
        match unsafe {
            RegOpenKeyExW(
                HKEY_LOCAL_MACHINE,
                wide(KEY).as_ptr(),
                0,
                KEY_QUERY_VALUE | KEY_SET_VALUE | KEY_WOW64_64KEY,
                &mut raw,
            )
        } {
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => return Ok(Self(None)),
            ERROR_SUCCESS => (),
            _ => return Err(ElevationError::Unavailable),
        }
        let key = Key(raw);
        let mut values = [None, None];
        for (slot, name) in values.iter_mut().zip(VALUE_NAMES) {
            let mut bytes = vec![0; 65536];
            let mut length = bytes.len() as u32;
            let mut kind = 0;
            // SAFETY: The byte buffer covers the supplied capacity, including malformed REG_SZ values.
            match unsafe {
                RegQueryValueExW(
                    key.0,
                    wide(name).as_ptr(),
                    ptr::null(),
                    &mut kind,
                    bytes.as_mut_ptr(),
                    &mut length,
                )
            } {
                ERROR_FILE_NOT_FOUND => (),
                ERROR_SUCCESS => {
                    bytes.truncate(length as usize);
                    *slot = Some(SavedValue { kind, bytes });
                }
                _ => return Err(ElevationError::Unavailable),
            }
        }
        Ok(Self(Some((key, values))))
    }

    pub(super) fn restore(self) -> Result<(), ElevationError> {
        let Some((key, values)) = self.0 else {
            return remove();
        };
        for (name, value) in VALUE_NAMES.into_iter().zip(values) {
            let name = wide(name);
            // SAFETY: The exact previous type and bytes were copied from this held key.
            let status = unsafe {
                match value {
                    Some(v) => RegSetValueExW(
                        key.0,
                        name.as_ptr(),
                        0,
                        v.kind,
                        v.bytes.as_ptr(),
                        v.bytes.len() as u32,
                    ),
                    None => match RegDeleteValueW(key.0, name.as_ptr()) {
                        ERROR_FILE_NOT_FOUND => ERROR_SUCCESS,
                        code => code,
                    },
                }
            };
            if status != ERROR_SUCCESS {
                return Err(ElevationError::Unavailable);
            }
        }
        Ok(())
    }
}

fn value(key: &Key, name: &str) -> Option<OsString> {
    let mut buffer = vec![0u16; 32768];
    let mut bytes = (buffer.len() * 2) as u32;
    // SAFETY: The provided capacity is measured in bytes, and only REG_SZ is accepted.
    if unsafe {
        RegGetValueW(
            key.0,
            ptr::null(),
            wide(name).as_ptr(),
            RRF_RT_REG_SZ,
            ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut bytes,
        )
    } != ERROR_SUCCESS
        || bytes < 2
        || !bytes.is_multiple_of(2)
    {
        return None;
    }
    let text = buffer.get(..bytes as usize / 2)?.strip_suffix(&[0])?;
    (!text.contains(&0)).then(|| OsString::from_wide(text))
}

/// Read and validate the machine-wide service configuration without elevation.
pub fn read_readonly_service_config() -> Option<(String, PathBuf)> {
    let mut key = ptr::null_mut();
    // SAFETY: HKLM is predefined and the output receives an owned handle on success.
    if unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            wide(KEY).as_ptr(),
            0,
            KEY_READ | KEY_WOW64_64KEY,
            &mut key,
        )
    } != ERROR_SUCCESS
    {
        return None;
    }
    let key = Key(key);
    let sid = value(&key, "AuthorizedUserSid")?.into_string().ok()?;
    let path = PathBuf::from(value(&key, "HelperPath")?);
    (is_valid_windows_sid(&sid) && path.is_absolute()).then_some((sid, path))
}

pub(super) fn save(sid: &str, path: &Path) -> Result<(), ElevationError> {
    let mut key = ptr::null_mut();
    // SAFETY: Strings are terminated; default ACLs inherit the machine software key protection.
    if unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            wide(KEY).as_ptr(),
            0,
            ptr::null(),
            0,
            KEY_SET_VALUE | KEY_WOW64_64KEY,
            ptr::null(),
            &mut key,
            ptr::null_mut(),
        )
    } != ERROR_SUCCESS
    {
        return Err(ElevationError::Unavailable);
    }
    let key = Key(key);
    // Invalidate the account first. An interrupted update cannot start with a new path and an old grant.
    // SAFETY: The held key grants SET_VALUE and the name is terminated.
    match unsafe { RegDeleteValueW(key.0, wide("AuthorizedUserSid").as_ptr()) } {
        ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => (),
        _ => return Err(ElevationError::Unavailable),
    }
    for (name, text) in [
        (
            "HelperPath",
            path.to_str().ok_or(ElevationError::Unavailable)?,
        ),
        ("AuthorizedUserSid", sid),
    ] {
        let data = wide(text);
        // SAFETY: The byte count includes the terminating wide NUL.
        if unsafe {
            RegSetValueExW(
                key.0,
                wide(name).as_ptr(),
                0,
                REG_SZ,
                data.as_ptr().cast(),
                (data.len() * 2) as u32,
            )
        } != ERROR_SUCCESS
        {
            return Err(ElevationError::Unavailable);
        }
    }
    Ok(())
}

pub(super) fn remove() -> Result<(), ElevationError> {
    // SAFETY: Only the fixed service subkey in the native 64-bit registry view is targeted.
    match unsafe { RegDeleteKeyExW(HKEY_LOCAL_MACHINE, wide(KEY).as_ptr(), KEY_WOW64_64KEY, 0) } {
        ERROR_SUCCESS | ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(()),
        _ => Err(ElevationError::Unavailable),
    }
}
