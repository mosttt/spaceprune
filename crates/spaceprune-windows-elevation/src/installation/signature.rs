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

/// For a self-issued Authenticode signer, require the same certificate in the machine
/// root store before offering a LocalSystem service. Issued signers still undergo normal
/// WinVerifyTrust checks at startup. No user or machine trust store is modified.
pub fn service_accepts_self_issued_signer(verified_der: &[u8]) -> bool {
    use windows_sys::Win32::Security::Cryptography::*;
    let Ok(length) = u32::try_from(verified_der.len()) else {
        return false;
    };
    // SAFETY: CryptoAPI owns each returned context/store until the matching free/close.
    // The DER input is borrowed for the duration of this call.
    unsafe {
        let leaf = CertCreateCertificateContext(X509_ASN_ENCODING, verified_der.as_ptr(), length);
        if leaf.is_null() {
            return false;
        }
        let eligible = (|| {
            let info = (*leaf).pCertInfo.as_ref()?;
            if CertCompareCertificateName(X509_ASN_ENCODING, &info.Issuer, &info.Subject) == 0 {
                return Some(true);
            }
            let root: Vec<u16> = "ROOT".encode_utf16().chain(Some(0)).collect();
            let store = CertOpenStore(
                CERT_STORE_PROV_SYSTEM_W,
                0,
                0,
                CERT_SYSTEM_STORE_LOCAL_MACHINE
                    | CERT_STORE_OPEN_EXISTING_FLAG
                    | CERT_STORE_READONLY_FLAG,
                root.as_ptr().cast(),
            );
            if store.is_null() {
                return None;
            }
            let matched = CertFindCertificateInStore(
                store,
                X509_ASN_ENCODING,
                0,
                CERT_FIND_EXISTING,
                leaf.cast(),
                ptr::null(),
            );
            let same = matched.as_ref().is_some_and(|cert| {
                cert.cbCertEncoded == length
                    && !cert.pbCertEncoded.is_null()
                    && std::slice::from_raw_parts(cert.pbCertEncoded, verified_der.len())
                        == verified_der
            });
            if !matched.is_null() {
                CertFreeCertificateContext(matched);
            }
            CertCloseStore(store, 0);
            Some(same)
        })()
        .unwrap_or(false);
        CertFreeCertificateContext(leaf);
        eligible
    }
}

#[cfg(test)]
mod machine_trust_tests {
    use super::*;
    #[test]
    fn invalid_signer_is_never_eligible() {
        assert!(!service_accepts_self_issued_signer(&[]));
        assert!(!service_accepts_self_issued_signer(b"not a certificate"));
    }
    #[test]
    #[ignore = "Requires a signed test executable whose self-issued certificate is only trusted by the current user"]
    fn a_current_user_only_signer_is_ineligible_for_a_service() {
        let path = std::env::var_os("SPACEPRUNE_TEST_USER_SIGNED_EXE").unwrap();
        let der = super::super::executable_signer_cert_der(Path::new(&path))
            .expect("valid Authenticode signer");
        assert!(!service_accepts_self_issued_signer(&der));
    }
}
