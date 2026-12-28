use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Component, Path, Prefix};
use std::ptr;

use windows_sys::Win32::Foundation::SetLastError;
use windows_sys::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows_sys::Win32::UI::Shell::{
    SHOpenFolderAndSelectItems, SHParseDisplayName, ShellExecuteW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows_sys::w;

use super::Action;

pub(super) fn dispatch(action: Action, path: &Path) -> io::Result<()> {
    let path = shell_path(path)?;
    // SAFETY: Both shell operations may use COM. The dispatch thread
    // enters a single-threaded apartment with a null reserved pointer.
    let status = unsafe {
        CoInitializeEx(
            ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };
    check_hresult(status)?;

    let result = match action {
        Action::Open => open(&path),
        Action::Reveal => reveal(&path),
    };
    // SAFETY: This balances the successful call to `CoInitializeEx`,
    // including `S_FALSE`, on the same thread.
    unsafe { CoUninitialize() };
    result
}

fn open(path: &[u16]) -> io::Result<()> {
    // SAFETY: The verb and path are terminated UTF-16 strings that
    // stay live across the call. Optional inputs may be null.
    let status = unsafe {
        SetLastError(0);
        ShellExecuteW(
            ptr::null_mut(),
            w!("open"),
            path.as_ptr(),
            ptr::null(),
            ptr::null(),
            SW_SHOWNORMAL,
        )
    } as isize;
    if status > 32 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() != Some(0) {
        return Err(error);
    }
    Err(io::Error::other(format!(
        "ShellExecuteW failed with code {status}"
    )))
}

fn reveal(path: &[u16]) -> io::Result<()> {
    let mut item = ptr::null_mut();
    // SAFETY: The path is terminated UTF-16, `item` is writable, and
    // no bind context or attributes are needed.
    let status = unsafe {
        SHParseDisplayName(
            path.as_ptr(),
            ptr::null_mut(),
            &raw mut item,
            0,
            ptr::null_mut(),
        )
    };
    check_hresult(status)?;
    if item.is_null() {
        return Err(io::Error::other("SHParseDisplayName returned no item"));
    }

    // SAFETY: `SHParseDisplayName` returned an absolute item ID list.
    // With zero children, Explorer selects the item itself in its
    // parent folder. The call borrows the list, which we then free.
    let status = unsafe {
        let status = SHOpenFolderAndSelectItems(item, 0, ptr::null(), 0);
        CoTaskMemFree(item.cast());
        status
    };
    check_hresult(status)
}

pub(crate) fn shell_path(path: &Path) -> io::Result<Vec<u16>> {
    let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains a NUL character",
        ));
    }
    if let Some(Component::Prefix(prefix)) = path.components().next() {
        // The shell accepts ordinary drive and UNC paths. Remove
        // `\\?\` from a drive path or `?\UNC\` after the UNC slashes.
        let removed_prefix = match prefix.kind() {
            Prefix::VerbatimDisk(_) => 0..4,
            Prefix::VerbatimUNC(..) => 2..8,
            _ => 0..0,
        };
        if !removed_prefix.is_empty() {
            let mut ordinary = wide.clone();
            ordinary.drain(removed_prefix);
            let candidate = OsString::from_wide(&ordinary);
            // SECURITY: Keep verbatim spelling if normalization would
            // change the target, such as a file with a trailing dot.
            if std::path::absolute(&candidate)
                .is_ok_and(|normalized| normalized.as_os_str() == candidate)
            {
                wide = ordinary;
            }
        }
    }
    wide.push(0);
    Ok(wide)
}

fn check_hresult(status: i32) -> io::Result<()> {
    if status < 0 {
        return Err(io::Error::from_raw_os_error(status));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_path_encodes_drive_and_unc_names() {
        for (input, expected) in [
            (r"C:\Media\L'été clip.jpg", r"C:\Media\L'été clip.jpg"),
            (r"\\?\C:\Media\L'été clip.jpg", r"C:\Media\L'été clip.jpg"),
            (
                r"\\server\share\-L'été clip.jpg",
                r"\\server\share\-L'été clip.jpg",
            ),
            (
                r"\\?\UNC\server\share\-L'été clip.jpg",
                r"\\server\share\-L'été clip.jpg",
            ),
        ] {
            let expected: Vec<_> = expected.encode_utf16().chain([0]).collect();
            assert_eq!(shell_path(Path::new(input)).unwrap(), expected, "{input}");
        }
    }

    #[test]
    fn shell_path_preserves_names_that_require_verbatim_spelling() {
        let path = r"\\?\C:\Media\clip.jpg.";
        let expected: Vec<_> = path.encode_utf16().chain([0]).collect();
        assert_eq!(shell_path(Path::new(path)).unwrap(), expected);
    }

    #[test]
    fn shell_path_preserves_unpaired_surrogates() {
        let mut path: Vec<_> = r"C:\Media\".encode_utf16().collect();
        path.extend([0xd800]);
        path.extend(".jpg".encode_utf16());
        let native = OsString::from_wide(&path);
        path.push(0);
        assert_eq!(shell_path(Path::new(&native)).unwrap(), path);
    }

    #[test]
    fn shell_path_rejects_embedded_nuls() {
        let error = shell_path(Path::new("C:\\clip.jpg\0extra")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}
