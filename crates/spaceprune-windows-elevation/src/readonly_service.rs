//! Configuration and lifecycle of the optional read-only metadata service.

use std::path::{Path, PathBuf};
#[allow(unsafe_code)]
mod dispatcher;
#[allow(unsafe_code)]
mod peer_access;
#[allow(unsafe_code)]
mod registry;
#[allow(unsafe_code)]
mod scm;
pub use dispatcher::run_windows_service_dispatcher;
pub use peer_access::allow_service_identity_query;
pub use registry::{is_packaged_msix_process, read_readonly_service_config};
pub use scm::{
    install_readonly_service, install_readonly_service_with_progress,
    query_readonly_service_status, uninstall_readonly_service,
};

/// Last operation reached by a service install. Values are stable helper exit codes.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceInstallStep {
    /// Verify the installed helper and elevated caller.
    Verify = 41,
    /// Acquire the administrator-only lifecycle lock.
    Lock = 42,
    /// Connect to the local service control manager.
    Manager = 43,
    /// Create the registration or update a verified existing registration.
    Register = 44,
    /// Store the authorized Windows account and the trusted binary path.
    Account = 45,
    /// Start the service and wait for its running state.
    Start = 46,
}

/// Stable SCM registration name.
pub const READONLY_SERVICE_NAME: &str = "SpacePruneReadonlyService";
/// Human-readable service name in the SCM.
pub const READONLY_SERVICE_DISPLAY_NAME: &str = "SpacePrune Read-only Metadata Service";
/// Local-only service endpoint.
pub const READONLY_SERVICE_PIPE: &str = r"\\.\pipe\SpacePrune.ReadonlyService";
/// Start the metadata helper under SCM control.
pub const READONLY_SERVICE_RUN_ARGUMENT: &str = "--spaceprune-windows-readonly-service";
/// Register the installed metadata helper for one account.
pub const READONLY_SERVICE_INSTALL_ARGUMENT: &str = "--install-readonly-service";
/// Remove the optional service registration.
pub const READONLY_SERVICE_UNINSTALL_ARGUMENT: &str = "--uninstall-readonly-service";

/// Observed service availability for the requesting account and helper generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadonlyServiceState {
    /// The service has no SCM registration.
    NotInstalled,
    /// Running with the expected account configuration and helper.
    Running,
    /// Registered correctly but currently inactive.
    Stopped,
    /// The account or helper configuration needs refreshing.
    NeedsUpdate,
    /// A different account is authorized to use the installed helper.
    OtherAccount,
    /// The service is starting, stopping, or awaiting deletion.
    Pending,
    /// The registration could not be inspected.
    Unavailable,
}

/// Non-elevated view of SCM registration and account configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadonlyServiceStatus {
    /// Readiness for the caller.
    pub state: ReadonlyServiceState,
    /// Parsed executable from the actual SCM command line.
    pub configured_binary: Option<PathBuf>,
    /// Account from the machine-wide configuration.
    pub authorized_user_sid: Option<String>,
}

/// Accept canonical local, domain, and Microsoft Entra account SIDs, excluding built-in, logon and service SIDs.
pub fn is_valid_windows_sid(value: &str) -> bool {
    let Some(parts) = value
        .strip_prefix("S-1-5-21-")
        .or_else(|| value.strip_prefix("S-1-12-1-"))
    else {
        return false;
    };
    (8..=128).contains(&value.len())
        && parts.split('-').count() == 4
        && parts.split('-').all(|n| {
            !n.is_empty()
                && (n == "0" || !n.starts_with('0'))
                && n.bytes().all(|b| b.is_ascii_digit())
                && n.parse::<u32>().is_ok()
        })
}

/// Build the single supported SCM command line.
pub fn format_service_command_line(helper_path: &Path) -> String {
    use std::os::windows::ffi::OsStrExt;
    let units = helper_path.as_os_str().encode_wide().collect::<Vec<_>>();
    format!(
        "{} {}",
        String::from_utf16_lossy(&crate::quote_windows_argument(&units)),
        READONLY_SERVICE_RUN_ARGUMENT
    )
}

/// Parse an absolute executable and the exact service argument, rejecting ambiguous commands.
pub fn parse_service_binary_path(command_line: &str) -> Option<PathBuf> {
    let prefix = command_line
        .trim_end()
        .strip_suffix(READONLY_SERVICE_RUN_ARGUMENT)?;
    if !prefix.ends_with([' ', '\t']) {
        return None;
    }
    let value = prefix.trim();
    let value = if let Some(rest) = value.strip_prefix('"') {
        rest.strip_suffix('"')?
    } else if value.contains([' ', '\t']) {
        return None;
    } else {
        value
    };
    let path = PathBuf::from(value);
    (!value.contains(['"', '\0', '\r', '\n']) && path.is_absolute()).then_some(path)
}

fn same_path(left: &Path, right: &Path) -> bool {
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(a), Ok(b)) => a == b,
        _ => left.as_os_str().eq_ignore_ascii_case(right.as_os_str()),
    }
}

/// Check whether a held, verified image has the installed service role under native Program Files.
pub fn is_readonly_service_helper(image: &crate::TrustedExecutable) -> bool {
    image
        .path()
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("spaceprune-readonly-helper.exe"))
        && crate::native_program_files_directory()
            .and_then(|root| std::fs::canonicalize(root).ok())
            .is_some_and(|root| image.path().starts_with(root))
}

/// Classify the observed registration without accessing the SCM.
pub fn classify_readonly_service(
    scm_running: bool,
    configured_binary: Option<&Path>,
    authorized_user_sid: Option<&str>,
    expected_helper_path: Option<&Path>,
    current_user_sid: Option<&str>,
) -> ReadonlyServiceState {
    use ReadonlyServiceState::*;
    if configured_binary.is_none() && authorized_user_sid.is_none() && !scm_running {
        return NotInstalled;
    }
    if current_user_sid.is_none() {
        return Unavailable;
    }
    if !configured_binary
        .zip(expected_helper_path)
        .is_some_and(|(a, b)| same_path(a, b))
        || !authorized_user_sid.is_some_and(is_valid_windows_sid)
    {
        return NeedsUpdate;
    }
    if authorized_user_sid != current_user_sid {
        return OtherAccount;
    }
    if scm_running { Running } else { Stopped }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    const SID: &str = "S-1-5-21-1-2-3-1001";
    #[test]
    fn accepts_only_canonical_domain_account_sid_syntax() {
        assert!(is_valid_windows_sid(SID));
        assert!(is_valid_windows_sid("S-1-12-1-1-0-4294967295-42"));
        for bad in [
            "S-1-5-18",
            "S-1-15-2-1-2-3-4",
            "S-1-12-1-01-2-3-4",
            "S-1-12-1-1-2-3-4)(A;;GA;;;WD)",
            "S-1-12-1-1-2-3-a",
            "S-1-5-32-544",
            "S-1-5-21-1--3-4",
            "S-1-5-21-1-2-3-01",
            "S-1-5-21-1-2-3-4294967296",
            " S-1-5-21-1-2-3-4",
            "S-1-5-21-1-2-3-4)(A;;GA;;;WD)",
        ] {
            assert!(!is_valid_windows_sid(bad));
        }
    }
    #[test]
    fn scm_command_requires_exact_argument_and_unambiguous_image() {
        for path in [r"C:\Program Files\read only.exe", r"C:\helper.exe"] {
            let cmd = format_service_command_line(Path::new(path));
            assert_eq!(
                parse_service_binary_path(&cmd).as_deref(),
                Some(Path::new(path))
            );
            assert_eq!(parse_service_binary_path(&(cmd + " extra")), None);
        }
        assert!(
            parse_service_binary_path(&format!("helper.exe {READONLY_SERVICE_RUN_ARGUMENT}"))
                .is_none()
        );
    }
    #[test]
    fn classifies_registration_generation_account_and_running_state() {
        use ReadonlyServiceState::*;
        let image = Some(Path::new(r"C:\installed.exe"));
        let sid = Some(SID);
        assert_eq!(
            classify_readonly_service(true, image, sid, Some(Path::new(r"C:\previous.exe")), sid),
            NeedsUpdate
        );
        assert_eq!(
            classify_readonly_service(true, image, sid, image, Some("S-1-5-21-1-2-3-1002")),
            OtherAccount
        );
        assert_eq!(
            classify_readonly_service(true, image, sid, Some(Path::new(r"c:\INSTALLED.EXE")), sid),
            Running
        );
        assert_eq!(
            classify_readonly_service(false, None, None, image, sid),
            NotInstalled
        );
        assert_eq!(
            classify_readonly_service(true, image, sid, image, sid),
            Running
        );
        assert_eq!(
            classify_readonly_service(false, image, sid, image, sid),
            Stopped
        );
        assert_eq!(
            classify_readonly_service(true, image, sid, None, sid),
            NeedsUpdate
        );
        assert_eq!(
            classify_readonly_service(true, image, None, image, sid),
            NeedsUpdate
        );
        assert_eq!(
            classify_readonly_service(true, image, sid, image, None),
            Unavailable
        );
    }
}
