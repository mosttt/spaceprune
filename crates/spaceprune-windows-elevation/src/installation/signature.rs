//! Verify the held file's Authenticode signature without requesting network access or UI.
use std::{
    fs::File,
    mem::size_of,
    os::windows::{ffi::OsStrExt, io::AsRawHandle},
    path::Path,
    ptr,
};
use windows_sys::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO,
    WTD_CACHE_ONLY_URL_RETRIEVAL, WTD_CHOICE_FILE, WTD_DISABLE_MD2_MD4, WTD_REVOKE_NONE,
    WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE, WinVerifyTrust,
};

pub(super) fn verified_leaf_der(path: &Path, file: &File) -> Option<Vec<u8>> {
    use windows_sys::Win32::Security::WinTrust::{
        WTHelperGetProvCertFromChain, WTHelperGetProvSignerFromChain, WTHelperProvDataFromStateData,
    };
    // SAFETY: On successful verification these borrowed records belong to the live trust state.
    // Follow signer zero's leaf, excluding countersigners and certificates merely bundled in PKCS#7.
    with_verified_state(path, file, |state| unsafe {
        let chain = WTHelperProvDataFromStateData(state);
        if chain.is_null() {
            return None;
        }
        let signer = WTHelperGetProvSignerFromChain(chain, 0, 0, 0);
        if signer.is_null() {
            return None;
        }
        let cert = WTHelperGetProvCertFromChain(signer, 0)
            .as_ref()?
            .pCert
            .as_ref()?;
        if cert.pbCertEncoded.is_null() || cert.cbCertEncoded == 0 {
            return None;
        }
        Some(std::slice::from_raw_parts(cert.pbCertEncoded, cert.cbCertEncoded as usize).to_vec())
    })
}
pub(super) fn signed_image(path: &Path, file: &File) -> bool {
    with_verified_state(path, file, |_| Some(())).is_some()
}

fn with_verified_state<T>(
    path: &Path,
    file: &File,
    inspect: impl FnOnce(windows_sys::Win32::Foundation::HANDLE) -> Option<T>,
) -> Option<T> {
    let path: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: path.as_ptr(),
        hFile: file.as_raw_handle(),
        ..Default::default()
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 {
            pFile: &raw mut info,
        },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL | WTD_DISABLE_MD2_MD4,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: The path, file, and policy inputs remain valid until provider state is closed below.
    let status = unsafe { WinVerifyTrust(ptr::null_mut(), &mut action, (&raw mut data).cast()) };
    let result = if status == 0 {
        inspect(data.hWVTStateData)
    } else {
        None
    };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    // SAFETY: Close the state from the matching verification call, including failure paths.
    unsafe {
        WinVerifyTrust(ptr::null_mut(), &mut action, (&raw mut data).cast());
    }
    result
}
