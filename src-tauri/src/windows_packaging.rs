//! Package identity detection for MSIX builds (Microsoft Store).
//!
//! A binary started from an MSIX package runs with a package identity: its
//! install folder under `WindowsApps` is read-only, updates come from the
//! Store, and file associations, autostart and the CLI alias are declared in
//! the package manifest instead of the registry. Every behaviour that differs
//! between the Store build and the MSI / NSIS / portable builds is gated on
//! [`is_packaged`], so those builds keep their current behaviour unchanged.

use std::sync::OnceLock;

/// Install-format name reported for a binary running from an MSIX package.
pub const MSIX_INSTALL_FORMAT: &str = "msix";

/// True when the running process has a package identity (MSIX install).
///
/// Always false off Windows. The answer cannot change during the life of a
/// process, so it is computed once.
pub fn is_packaged() -> bool {
    static PACKAGED: OnceLock<bool> = OnceLock::new();
    *PACKAGED.get_or_init(detect_package_identity)
}

#[cfg(windows)]
fn detect_package_identity() -> bool {
    use windows::core::PWSTR;
    use windows::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName;

    let mut len: u32 = 0;
    // SAFETY: a zero length with a null buffer is the documented size query;
    // the call writes only to `len`. An unpackaged process gets
    // APPMODEL_ERROR_NO_PACKAGE, a packaged one ERROR_INSUFFICIENT_BUFFER.
    let rc = unsafe { GetCurrentPackageFullName(&mut len, PWSTR::null()) };
    package_query_means_packaged(rc.0)
}

#[cfg(not(windows))]
fn detect_package_identity() -> bool {
    false
}

/// Interpret the return code of the `GetCurrentPackageFullName` size query.
#[cfg(any(windows, test))]
fn package_query_means_packaged(code: u32) -> bool {
    const ERROR_SUCCESS: u32 = 0;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    matches!(code, ERROR_SUCCESS | ERROR_INSUFFICIENT_BUFFER)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_query_codes_map_to_package_identity() {
        // ERROR_INSUFFICIENT_BUFFER: packaged, buffer too small for the name.
        assert!(package_query_means_packaged(122));
        assert!(package_query_means_packaged(0));
        // APPMODEL_ERROR_NO_PACKAGE: plain MSI / NSIS / portable process.
        assert!(!package_query_means_packaged(15700));
        // Any other failure must not switch the app into Store mode.
        assert!(!package_query_means_packaged(87));
    }

    #[cfg(not(windows))]
    #[test]
    fn never_packaged_off_windows() {
        assert!(!is_packaged());
    }
}
