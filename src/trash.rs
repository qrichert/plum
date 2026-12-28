//! Request a recoverable move for one verified native path.

#[cfg(not(windows))]
use std::{io, path::Path};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::move_file;

// SECURITY: Keep Windows unavailable until the Shell veto has been
// tested with recycling disabled, oversized files and removable media.
pub const fn available() -> bool {
    cfg!(any(target_os = "macos", target_os = "linux"))
}

#[cfg(target_os = "macos")]
pub fn move_file(path: &Path) -> io::Result<()> {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    use std::ptr::NonNull;

    use objc2_foundation::{NSAutoreleasePool, NSFileManager, NSURL};

    let native = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: All Foundation objects stay on this worker thread and
    // are dropped before its autorelease pool.
    let _pool = unsafe { NSAutoreleasePool::new() };
    // SAFETY: The native string lives through URL construction. The
    // URL owns its returned filesystem representation.
    let url = unsafe {
        NSURL::fileURLWithFileSystemRepresentation_isDirectory_relativeToURL(
            NonNull::from(native.as_c_str()).cast(),
            false,
            None,
        )
    };
    // SECURITY: Reject any lossy conversion of the selected name.
    // SAFETY: The URL remains alive while reading its C string.
    if unsafe { CStr::from_ptr(url.fileSystemRepresentation().as_ptr()) } != native.as_c_str() {
        return Err(io::Error::other("Cannot represent this path exactly"));
    }
    NSFileManager::defaultManager()
        .trashItemAtURL_resultingItemURL_error(&url, None)
        .map_err(|error| io::Error::other(error.localizedDescription().to_string()))
}

#[cfg(target_os = "linux")]
pub fn move_file(path: &Path) -> io::Result<()> {
    gio_trash(path, Path::new("gio"))
}

#[cfg(any(target_os = "linux", all(test, target_os = "macos")))]
fn gio_trash(path: &Path, gio: &Path) -> io::Result<()> {
    // SECURITY: Pass one native absolute path. GIO can refuse a move
    // on unsupported volumes. Never fall back to permanent deletion.
    let output = std::process::Command::new(gio)
        .args(["trash", "--"])
        .arg(path)
        .output()
        .map_err(|error| io::Error::other(format!("Cannot run gio trash. {error}")))?;
    if output.status.success() {
        return Ok(());
    }
    let reason = String::from_utf8_lossy(&output.stderr);
    Err(io::Error::other(format!(
        "gio trash failed ({}). {}",
        output.status,
        reason.trim()
    )))
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub fn move_file(_path: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "System Trash is unavailable",
    ))
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::test_support::Fixture;

    #[test]
    fn gio_receives_one_literal_path_and_reports_an_unsupported_volume() {
        let dir = Fixture::new();
        let file = dir.0.join("-'$ #1.jpg");
        fs::write(&file, b"photo").unwrap();
        let gio = dir.0.join("gio");
        fs::write(
            &gio,
            r#"#!/bin/sh
[ "$#" = 3 ] && [ "$1" = trash ] && [ "$2" = -- ] && [ -f "$3" ] || exit 1
echo 'Unsupported volume' >&2
exit 2
"#,
        )
        .unwrap();
        fs::set_permissions(&gio, fs::Permissions::from_mode(0o700)).unwrap();
        let error = gio_trash(&file, &gio).unwrap_err();
        assert!(error.to_string().contains("Unsupported volume"));
        assert_eq!(fs::read(&file).unwrap(), b"photo");
    }

    #[test]
    fn a_missing_gio_leaves_the_file_alone() {
        let dir = Fixture::new();
        let file = dir.0.join("photo.jpg");
        fs::write(&file, b"photo").unwrap();
        assert!(gio_trash(&file, &dir.0.join("missing")).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"photo");
    }
}
