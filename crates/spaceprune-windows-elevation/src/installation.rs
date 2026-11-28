//! Distinguish signed package data from administrator-protected executable authority.
mod acl;
mod pinned;
mod signature;
pub use signature::service_accepts_self_issued_signer;

use pinned::PinnedFile;
use std::{fs::File, path::Path};

/// A signed file held against modification or replacement. This alone never authorizes execution.
pub struct SignedFile {
    pin: PinnedFile,
}
impl SignedFile {
    /// Canonical, locally pinned file path.
    pub fn path(&self) -> &Path {
        &self.pin.path
    }
    /// Read-only handle to the exact bytes whose signature was checked.
    pub fn file(&self) -> &File {
        self.pin.file()
    }
}

/// An administrator-owned, signed native image held until the elevated process starts.
pub struct TrustedExecutable {
    image: SignedFile,
}
impl TrustedExecutable {
    /// Canonical executable path protected by this guard.
    pub fn path(&self) -> &Path {
        self.image.path()
    }
    /// Read the already verified executable through the held handle when matching an exact payload.
    pub fn file(&self) -> &File {
        self.image.file()
    }
}

pub(super) fn trusted_executable(path: &Path) -> Option<TrustedExecutable> {
    let pin = PinnedFile::open(path, true)?;
    let image = signed(pin)?;
    Some(TrustedExecutable { image })
}

pub(super) fn signed_file(path: &Path) -> Option<SignedFile> {
    signed(PinnedFile::open(path, false)?)
}

fn signed(pin: PinnedFile) -> Option<SignedFile> {
    signature::signed_image(&pin.path, pin.file()).then_some(SignedFile { pin })
}

/// Read the embedded leaf signer while the verified executable and its ancestors are pinned.
pub fn executable_signer_cert_der(path: &Path) -> Option<Vec<u8>> {
    let pin = PinnedFile::open(path, false)?;
    signature::verified_leaf_der(&pin.path, pin.file())
}

/// Return whether `path` is a local, non-reparse executable under native Program Files owned by administrators.
pub fn is_admin_protected_executable(path: &Path) -> bool {
    PinnedFile::open_native_installed(path).is_some()
}

/// Authenticate a kernel-reported pipe peer against its primary token and executable image.
pub fn verify_process_peer(
    pid: u32,
    expected_account_sid: &str,
    expected_signer_der: Option<&[u8]>,
    expected_image_path: Option<&Path>,
) -> bool {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    // SAFETY: No inherited handle or caller-owned pointer is supplied.
    let raw = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    if raw.is_null() {
        return false;
    }
    // SAFETY: OpenProcess returned a new owned handle, held through all identity checks.
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    if !crate::LogonIdentity::for_process(process.as_raw_handle())
        .is_ok_and(|id| id.account_sid() == expected_account_sid)
    {
        return false;
    }
    if expected_signer_der.is_some() {
        use windows_sys::Win32::{
            Foundation::APPMODEL_ERROR_NO_PACKAGE, Storage::Packaging::Appx::GetPackageFullName,
        };
        let mut length = 0;
        // SAFETY: Query the package identity of the same held peer, without an output buffer.
        if unsafe { GetPackageFullName(process.as_raw_handle(), &mut length, std::ptr::null_mut()) }
            != APPMODEL_ERROR_NO_PACKAGE
        {
            return false;
        }
    }
    let Some(path) = query_image_path(&process) else {
        return false;
    };
    // Signature or pinned-image authentication requires an administrator-owned native Program Files
    // executable so an unprivileged caller cannot replace the file at `path` after process creation.
    let pin = if expected_signer_der.is_some() || expected_image_path.is_some() {
        PinnedFile::open_native_installed(&path)
    } else {
        PinnedFile::open(&path, false)
    };
    let Some(pin) = pin else {
        return false;
    };
    let Some(path) = query_image_path(&process) else {
        return false;
    };
    // SAFETY: The process handle grants SYNCHRONIZE and remains held through verification.
    if unsafe { WaitForSingleObject(process.as_raw_handle(), 0) }
        != windows_sys::Win32::Foundation::WAIT_TIMEOUT
        || std::fs::canonicalize(path).ok().as_deref() != Some(&pin.path)
    {
        return false;
    }
    expected_image_path
        .is_none_or(|expected| std::fs::canonicalize(expected).ok().as_deref() == Some(&pin.path))
        && expected_signer_der.is_none_or(|der| {
            signature::verified_leaf_der(&pin.path, pin.file()).as_deref() == Some(der)
        })
}

fn query_image_path(process: &std::os::windows::io::OwnedHandle) -> Option<std::path::PathBuf> {
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
    use windows_sys::Win32::System::Threading::QueryFullProcessImageNameW;
    let mut image = vec![0u16; 32768];
    let mut length = image.len() as u32;
    // SAFETY: The writable buffer covers length UTF-16 units.
    if unsafe {
        QueryFullProcessImageNameW(process.as_raw_handle(), 0, image.as_mut_ptr(), &mut length)
    } == 0
    {
        return None;
    }
    Some(std::ffi::OsString::from_wide(&image[..length as usize]).into())
}
